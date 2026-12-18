#pragma once

#include <openssl/ssl.h>
#include <poll.h>

#include <cstdint>
#include <memory>
#include <span>

namespace transport {
using Context = std::unique_ptr<SSL_CTX, decltype(&SSL_CTX_free)>;
Context server_context();

// Stable address from accept through worker handoff. SSL operations use
// nonblocking sockets and resume with the same buffer after a WANT event.
class Connection {
public:
    Connection(int fd, SSL_CTX* context);
    Connection(const Connection&) = delete;
    ~Connection();
    pollfd interest(bool reading, bool writing) const;
    bool readable(short events) const;
    bool writable(short events) const;
    bool buffered() const;
    bool enable_groups(bool stereo);
    // Positive byte count, -1 for retry, 0 for EOF or permanent failure.
    int read(std::span<std::uint8_t> data);
    int write(std::span<const std::uint8_t> data);

private:
    int result(int bytes, short& wait);
    int fd_;
    std::unique_ptr<SSL, decltype(&SSL_free)> tls_{nullptr, SSL_free};
    short read_wait_ = POLLIN;
    short write_wait_ = POLLOUT;
    bool retry_write_ = false;
};
} // namespace transport
