#pragma once
#include "protocol.hpp"

#include <arpa/inet.h>
#include <netinet/tcp.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

#include <array>
#include <chrono>
#include <csignal>
#include <cstdint>
#include <cstdlib>
#include <iostream>
#include <span>
#include <stdexcept>
#include <string>
#include <vector>

// Exercise the public TCP protocol against the actual process. No server code
// is linked into this test.
namespace {

using Bytes = std::vector<std::uint8_t>;
using Frame = std::array<std::uint8_t, 320>;
using namespace std::chrono_literals;
const std::string token(255, 'a');

void check(bool ok, const char* message) {
    if (!ok) {
        throw std::runtime_error(message);
    }
}

struct Server {
    pid_t pid = -1;

    ~Server() {
        if (pid > 0) {
            kill(pid, SIGTERM);
            waitpid(pid, nullptr, 0);
        }
    }

    std::uint16_t start(const char* path, const char* capacity = nullptr) {
        int output[2];
        check(pipe(output) == 0, "pipe");
        pid = fork();
        check(pid >= 0, "fork");
        if (pid == 0) {
            close(output[0]);
            dup2(output[1], STDOUT_FILENO);
            close(output[1]);
            setenv("MEDIA_TOKEN", token.c_str(), 1);
            setenv("MEDIA_PORT", "0", 1);
            if (capacity)
                setenv("MEDIA_MAX_CONNECTIONS", capacity, 1);
            setenv("MEDIA_RECORD_TOKEN", "capture", 1);
            unsetenv("MEDIA_BIND_IP");
            unsetenv("MEDIA_LIMITER");
            for (auto* name : {"MEDIA_TLS_CA", "MEDIA_TLS_CERT", "MEDIA_TLS_KEY"})
                unsetenv(name);
            execl(path, path, static_cast<char*>(nullptr));
            _exit(127);
        }
        close(output[1]);
        std::string line;
        char byte;
        while (read(output[0], &byte, 1) == 1 && byte != '\n') {
            line.push_back(byte);
        }
        close(output[0]);
        const std::string prefix = "listening 127.0.0.1:";
        check(line.starts_with(prefix), "listener announcement");
        auto port = std::stoi(line.substr(prefix.size()));
        check(port > 0 && port <= 65535, "ephemeral port");
        return static_cast<std::uint16_t>(port);
    }
};

Bytes hello(std::uint16_t room, std::uint64_t member) {
    Bytes message{'R', 'T', 'M', '1'};
    message.push_back(static_cast<std::uint8_t>(room >> 8));
    message.push_back(static_cast<std::uint8_t>(room));
    for (int shift = 56; shift >= 0; shift -= 8) {
        message.push_back(static_cast<std::uint8_t>(member >> shift));
    }
    message.push_back(static_cast<std::uint8_t>(token.size()));
    message.insert(message.end(), token.begin(), token.end());
    return message;
}

class Peer {
public:
    explicit Peer(std::uint16_t port, bool slow = false) {
        fd_ = socket(AF_INET, SOCK_STREAM, 0);
        check(fd_ >= 0, "socket");
        if (slow) {
            int small = 512;
            check(setsockopt(fd_, SOL_SOCKET, SO_RCVBUF, &small, sizeof(small)) == 0,
                  "set small receive window");
        }
        sockaddr_in addr{};
        addr.sin_family = AF_INET;
        addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        addr.sin_port = htons(port);
        const int one = 1;
        check(setsockopt(fd_, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one)) == 0, "TCP_NODELAY");
        const timeval timeout{5, 0};
        check(setsockopt(fd_, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) == 0,
              "receive timeout");
        check(connect(fd_, reinterpret_cast<sockaddr*>(&addr), sizeof(addr)) == 0, "connect");
    }

    int socket_fd() const { return fd_; }
    void disconnect() {
        if (fd_ >= 0)
            close(fd_);
        fd_ = -1;
    }
    ~Peer() { disconnect(); }
    Peer(const Peer&) = delete;
    Peer(Peer&& other) noexcept : fd_(other.fd_) { other.fd_ = -1; }

    void write_bytes(std::span<const std::uint8_t> bytes) {
        while (!bytes.empty()) {
            auto n = send(fd_, bytes.data(), bytes.size(), 0);
            check(n > 0, "send");
            bytes = bytes.subspan(n);
        }
    }

    void expect_status(std::uint8_t expected) {
        std::uint8_t status{};
        check(recv(fd_, &status, 1, 0) == 1 && status == expected, "handshake status");
        if (expected) {
            check(recv(fd_, &status, 1, 0) == 0, "rejected client must be closed");
        }
    }

    void join(const Bytes& message, std::uint8_t expected = 0) {
        write_bytes(message);
        expect_status(expected);
    }

    void read_exact(std::span<std::uint8_t> bytes) {
        check(recv(fd_, bytes.data(), bytes.size(), MSG_WAITALL) ==
                  static_cast<ssize_t>(bytes.size()),
              "read record");
    }

    // A configuration change can race a previously queued mix. Only the
    // matching acknowledgement establishes the new membership boundary.
    void expect_join(std::uint64_t member, std::uint8_t status, int lane = 328, bool compact = false) {
        for (int i = 0; i < 20; ++i) {
            std::uint8_t count{};
            read_exact({&count, 1});
            if (compact && count) {
                check(count & wire::identical_channels, "expected compact join snapshot");
                count &= ~wire::identical_channels;
                check(count > 0, "empty compact snapshot");
            }
            check(count <= 100, "invalid snapshot count");
            if (count) {
                Bytes discard(count * lane);
                read_exact(discard);
                continue;
            }
            std::array<std::uint8_t, 9> reply{};
            read_exact(reply);
            check(reply[0] == status, "unexpected join status");
            for (int j = 8; j > 0; --j, member >>= 8)
                check(reply[j] == (member & 255), "wrong join id");
            return;
        }
        throw std::runtime_error("join not acknowledged");
    }
    Frame read_frame() {
        Frame frame;
        check(recv(fd_, frame.data(), frame.size(), MSG_WAITALL) == 320, "read PCM frame");
        return frame;
    }

private:
    int fd_;
};

} // namespace
