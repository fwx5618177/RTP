#include "server.hpp"
#include <rtp_media/audio.hpp>
#include "membership.hpp"
#include "group_input.hpp"
#include "recording.hpp"
#include "schedule.hpp"
#include <memory>
#include "transport.hpp"

#include <array>
#include <atomic>
#include <condition_variable>
#include <mutex>
#include <thread>

#include <arpa/inet.h>
#include <fcntl.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <sys/socket.h>
#include <unistd.h>

#include <algorithm>
#include <cerrno>
#include <charconv>
#include <chrono>
#include <csignal>
#include <cstdlib>
#include <iostream>
#include <list>
#include <map>
#include <stdexcept>
#include <string>
#include <string_view>
#include <system_error>
#include <vector>
#include <variant>

namespace {

using namespace std::chrono_literals;
using Clock = std::chrono::steady_clock;
struct Room : audio::Room {
    std::weak_ptr<service::Recording> recorder;
    void tick(bool limit) {
        auto observer = recorder.lock();
        if (observer) observer->begin();
        mix_minus(limit, observer.get());
    }
};
using Rooms = std::map<std::uint16_t, Room>;
constexpr unsigned max_connections = 4096;
using service::Connections;
using Narrow = service::Members<audio::Frame>;
using Stereo = service::Members<audio::StereoFrame>;
using Membership = std::variant<Narrow, Stereo>;
constexpr auto write_timeout = 500ms;
std::string_view env(const char* key, const char* fallback = "") {
    const auto* value = std::getenv(key);
    return value ? value : fallback;
}

struct Config {
    std::string_view token = env("MEDIA_TOKEN");
    std::string_view ip = env("MEDIA_BIND_IP", "127.0.0.1");
    sockaddr_in address{};
    bool limit;
    bool timing;
    unsigned workers =
        setting("MEDIA_WORKERS", std::clamp(std::thread::hardware_concurrency(), 1u, 4u), 64);
    unsigned capacity = setting("MEDIA_MAX_CONNECTIONS", max_connections, max_connections);

    static unsigned setting(const char* key, unsigned fallback, unsigned maximum) {
        const char* value = std::getenv(key);
        if (!value)
            return fallback;
        const auto last = value + std::string_view(value).size();
        unsigned parsed{};
        auto result = std::from_chars(value, last, parsed);
        if (result.ec != std::errc{} || result.ptr != last || parsed < 1 || parsed > maximum) {
            throw std::invalid_argument(std::string(key) + " must be between 1 and " +
                                        std::to_string(maximum));
        }
        return parsed;
    }

    Config() {
        if (token.empty() || token.size() > wire::max_token) {
            throw std::invalid_argument("MEDIA_TOKEN must contain 1 to 255 bytes");
        }
        address.sin_family = AF_INET;
        if (inet_pton(AF_INET, ip.data(), &address.sin_addr) != 1) {
            throw std::invalid_argument("MEDIA_BIND_IP must be an IPv4 address");
        }
        const auto port = env("MEDIA_PORT", "9700");
        std::uint16_t number{};
        const auto end = port.data() + port.size();
        const auto parsed = std::from_chars(port.data(), end, number);
        if (parsed.ec != std::errc{} || parsed.ptr != end) {
            throw std::invalid_argument("MEDIA_PORT must be an integer from 0 to 65535");
        }
        address.sin_port = htons(number);
        const auto limiter = env("MEDIA_LIMITER", "0");
        if (limiter != "0" && limiter != "1") {
            throw std::invalid_argument("MEDIA_LIMITER must be 0 or 1");
        }
        limit = limiter == "1";
        const auto profile = env("MEDIA_WORKER_TIMING", "0");
        if (profile != "0" && profile != "1")
            throw std::invalid_argument("MEDIA_WORKER_TIMING must be 0 or 1");
        timing = profile == "1";
    }
};

bool nonblocking(int fd) {
    int flags = fcntl(fd, F_GETFL);
    return flags != -1 && fcntl(fd, F_SETFL, flags | O_NONBLOCK) != -1;
}

bool retryable() { return errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR; }

[[noreturn]] void fail(const char* operation) {
    throw std::system_error(errno, std::generic_category(), operation);
}

int listen_on(const Config& config) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd == -1) {
        fail("socket");
    }
    const int yes = 1;
    if (!nonblocking(fd) || setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &yes, sizeof(yes))) {
        fail("configure listener");
    }
    auto address = config.address;
    socklen_t size = sizeof(address);
    auto* endpoint = reinterpret_cast<sockaddr*>(&address);
    if (bind(fd, endpoint, size) || listen(fd, 1024) || getsockname(fd, endpoint, &size)) {
        fail("listen");
    }
    std::cout << "listening " << config.ip << ':' << ntohs(address.sin_port) << std::endl;
    return fd;
}

class Client {
public:
    Client(int fd, SSL_CTX* ctx, Connections& slots)
        : stream_(fd, ctx), slots_(slots), members_(std::in_place_type<Narrow>, slots) {
        ++slots_.total;
    }
    Client(const Client&) = delete;
    Client& operator=(const Client&) = delete;
    ~Client() {
        if (mix_clock_.pending()) mix_clock_.abandon(Clock::now());
        --slots_.total;
    }

    pollfd interest() const { return stream_.interest(phase_ != Phase::closing, pending_ != 0); }

    bool ready() const { return phase_ == Phase::routed; }

    bool service(short events, Clock::time_point now, std::string_view token,
                 Rooms* rooms = nullptr) {
        if (events & (POLLERR | POLLHUP | POLLNVAL))
            return false;
        if ((phase_ == Phase::hello || phase_ == Phase::holds || pending_) && now >= deadline_)
            return false;
        if (pending_ && stream_.writable(events) && !flush())
            return false;
        if (phase_ == Phase::holds && pending_)
            return true; // A partial TLS write retains ownership of out_.
        return phase_ == Phase::closing || !stream_.readable(events) || receive(now, token, rooms);
    }

    std::uint16_t room() const { return room_id_; }
    wire::Status join(Rooms& rooms) {
        if (recording_) {
            auto it = rooms.find(room_id_);
            if (it == rooms.end() || !it->second.recorder.expired())
                return wire::Status::busy;
            it->second.recorder = recording_;
            return wire::Status::accepted;
        }
        auto [room, created] = rooms.try_emplace(room_id_);
        const auto status = std::visit([&](auto& members) { return members.add(room->second, room_id_, first_); }, members_);
        if (created && status != wire::Status::accepted)
            rooms.erase(room);
        return status;
    }
    bool confirm(wire::Status status) { return reply(status, Clock::now()); }

    void leave(Rooms& rooms) {
        if (std::visit([](auto& members) { return members.empty(); }, members_))
            return;
        auto room = rooms.find(room_id_);
        std::visit([&](auto& members) { members.release(room->second); }, members_);
        if (room->second.empty()) {
            if (auto tap = room->second.recorder.lock()) tap->bytes.clear();
            rooms.erase(room);
        }
    }

    bool queue_mix(Clock::time_point now, service::schedule::Timing* timing) {
        // Finish any partial write before starting another frame. A slow
        // reader misses ticks instead of growing a queue of stale audio.
        if (phase_ == Phase::joined && !pending_) {
            if (recording_) {
                if (recording_->bytes.empty()) return false;
                out_.swap(recording_->bytes);
                recording_->bytes.clear();
            } else {
                std::visit([&](auto& members) { members.encode(out_, grouped_); }, members_);
                if (timing) mix_clock_.begin(*timing, Clock::now());
            }
            pending_ = out_.size();
            deadline_ = now + write_timeout;
            // Most clients are writable now. Poll only for a blocked write.
            if (stream_.writable(POLLOUT))
                return flush();
        }
        return true;
    }

private:
    enum class Phase { hello, holds, routed, joined, closing };
    static constexpr unsigned hold_batch = 8;
    unsigned requests_left_ = 64;
    transport::Connection stream_;
    Connections& slots_;
    Membership members_;
    std::shared_ptr<service::Recording> recording_;
    bool grouped_ = false;
    service::GroupInput grouped_input_;
    service::schedule::MixClock mix_clock_;
    std::uint64_t first_{};
    Phase phase_ = Phase::hello;
    Clock::time_point deadline_ = Clock::now() + 5s;
    std::uint16_t room_id_{};
    std::vector<std::uint8_t> in_ = std::vector<std::uint8_t>(sizeof(wire::Buffer));
    std::size_t received_ = 0;
    std::size_t expected_ = wire::header_size;
    std::vector<std::uint8_t> out_{0};
    std::size_t offset_ = 0;
    std::size_t pending_ = 0;

    bool flush() {
        auto sent = stream_.write(std::span(out_).subspan(offset_, pending_));
        if (sent <= 0)
            return sent < 0;
        offset_ += sent;
        pending_ -= sent;
        if (pending_) {
            return true;
        }
        if (mix_clock_.pending()) mix_clock_.finish(Clock::now());
        offset_ = 0;
        return phase_ != Phase::closing;
    }

    bool reply(wire::Status status, Clock::time_point now) {
        phase_ = status == wire::Status::accepted ? Phase::joined : Phase::closing;
        out_[0] = static_cast<std::uint8_t>(status);
        pending_ = 1;
        deadline_ = now + write_timeout;
        received_ = 0;
        expected_ = sizeof(wire::Buffer);
        return flush();
    }

    bool receive_holds(Clock::time_point now) {
        // TCP and TLS may split a request or coalesce a whole pipeline.
        // Return all complete statuses immediately, preserving wire order.
        const auto limit = 3 * std::min(hold_batch, requests_left_);
        auto bytes = stream_.read(std::span(in_).first(limit).subspan(received_));
        if (bytes <= 0)
            return bytes < 0;
        received_ += bytes;
        if (received_ < 3)
            return true;
        pending_ = received_ / 3;
        for (std::size_t i = 0; i < pending_; ++i) {
            auto row = in_.data() + 3 * i;
            const auto room = static_cast<std::uint16_t>(row[0] << 8 | row[1]);
            out_[i] = static_cast<std::uint8_t>(slots_.hold(room, row[2]));
        }
        received_ %= 3;
        std::copy_n(in_.data() + 3 * pending_, received_, in_.data());
        requests_left_ -= pending_;
        deadline_ = now + 5s;
        if (!requests_left_)
            phase_ = Phase::closing;
        return flush();
    }

    bool receive(Clock::time_point now, std::string_view token, Rooms* rooms) {
        if (phase_ == Phase::holds)
            return receive_holds(now);
        if (grouped_) {
            if (!rooms) return false;
            auto& room = rooms->at(room_id_);
            return std::visit([&](auto& members) {
                return grouped_input_.receive(in_, stream_, members, room);
            }, members_);
        }
        unsigned audio_records = 0;
        for (unsigned reads = 0; reads < 8; ++reads) {
            auto bytes = stream_.read(std::span(in_).subspan(received_, expected_ - received_));
            if (bytes <= 0)
                return bytes < 0;
            received_ += bytes;
            if (received_ < expected_)
                continue;
            if (phase_ == Phase::hello) {
                if (expected_ == wire::header_size && in_[14] != 0) {
                    expected_ += in_[14];
                    continue;
                }
                wire::Identity id{};
                const bool record = in_[3] == 'A';
                const auto key = record ? env("MEDIA_RECORD_TOKEN") : token;
                if (key.empty() || (record && key == token) || !wire::authenticate(in_, key, id))
                    return reply(wire::Status::invalid, now);
                if (in_[3] == 'H') {
                    if (id.room || id.member)
                        return reply(wire::Status::invalid, now);
                    phase_ = Phase::holds;
                    deadline_ = now + 5s;
                    received_ = 0;
                    out_.resize(hold_batch);
                    out_[0] = 0;
                    pending_ = 1;
                    return flush();
                }
                if (id.reserve) {
                    out_[0] = static_cast<std::uint8_t>(slots_.hold(id.room, id.member));
                    pending_ = 1;
                    phase_ = Phase::closing;
                    deadline_ = now + write_timeout;
                    return flush();
                }
                if (id.probe) {
                    // An authenticated probe does not allocate a room or a media slot.
                    const auto used = slots_.usage();
                    out_ = {0, static_cast<std::uint8_t>(used >> 8),
                            static_cast<std::uint8_t>(used),
                            static_cast<std::uint8_t>(slots_.limit >> 8),
                            static_cast<std::uint8_t>(slots_.limit)};
                    pending_ = out_.size();
                    phase_ = Phase::closing;
                    deadline_ = now + write_timeout;
                    return flush();
                }
                if (record) recording_ = std::make_shared<service::Recording>();
                grouped_ = id.grouped;
                if (id.stereo) members_.emplace<Stereo>(slots_, id.adaptive);
                if (id.grouped_holds)
                    std::visit([](auto& members) { members.enable_holds(); }, members_);
                if ((grouped_ || record) && !stream_.enable_groups(id.stereo || record))
                    return false;
                room_id_ = id.room;
                first_ = id.member;
                phase_ = Phase::routed;
                return true;
            }
            if (recording_) return false;
            received_ = 0;
            if (!std::visit([&](auto& members) { return members.ingest(in_, false); }, members_))
                return false;
            if (++audio_records == 2)
                return true;
        }
        return true;
    }
};

using Clients = std::list<Client>; // Stable channel addresses while rooms reference them.

void accept_clients(int listener, Clients& clients, Clock::time_point& retry_after, SSL_CTX* ctx,
                    Connections& slots) {
    for (int i = 0; i < 32 && slots.accepting(); ++i) {
        int fd = accept(listener, nullptr, nullptr);
        if (fd < 0) {
            if (!retryable() && errno != ECONNABORTED) {
                // Avoid a busy loop if the process runs out of descriptors.
                retry_after = Clock::now() + 250ms;
            }
            return;
        }
        const int yes = 1;
        const int receive_buffer = 16384;
        const int buffer = ctx ? 16384 : 4 * sizeof(wire::Buffer);
        if (!nonblocking(fd) || setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &yes, sizeof(yes)) ||
            setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &buffer, sizeof(buffer)) ||
            setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &receive_buffer, sizeof(receive_buffer))) {
            close(fd);
            continue;
        }
        try {
            clients.emplace_back(fd, ctx, slots);
        } catch (...) {
            close(fd);
            throw;
        }
    }
}

// A room has one owner and one clock. Spread room ticks over the 20 ms
// period instead of waking every connection on each socket readiness event.
using service::schedule::batches;
using service::schedule::step;

struct Batch {
    Rooms rooms;
    Clients clients;

    void add(Clients& pending, Clients::iterator it) {
        auto admitted = it->join(rooms);
        if (admitted == wire::Status::busy) {
            // A member may have disconnected between two ticks. Reap EOF
            // before rejecting a reconnect or the last seat in a full room.
            read_inputs(Clock::now(), it->room());
            admitted = it->join(rooms);
        }
        if (it->confirm(admitted)) {
            clients.splice(clients.end(), pending, it);
        } else {
            it->leave(rooms);
            pending.erase(it);
        }
    }

    void read_inputs(Clock::time_point now, int room = -1) {
        // All descriptors are nonblocking. Retry a partial record before
        // touching its buffer, and drain bounded input just before playout.
        for (auto it = clients.begin(); it != clients.end();) {
            if ((room >= 0 && it->room() != room) ||
                it->service(POLLIN | POLLOUT, now, {}, &rooms)) {
                ++it;
            } else {
                it->leave(rooms);
                it = clients.erase(it);
            }
        }
    }
    void tick(Clock::time_point now, bool limit, service::schedule::Timing* timing) {
        read_inputs(now);
        for (auto& [id, room] : rooms)
            room.tick(limit);
        for (auto it = clients.begin(); it != clients.end();) {
            if (it->queue_mix(now, timing)) {
                ++it;
            } else {
                it->leave(rooms);
                it = clients.erase(it);
            }
        }
    }
};

class Worker {
public:
    Worker(const Config& config, std::atomic<bool>& failed, unsigned index)
        : limit_(config.limit), profile_(config.timing), index_(index),
          offset_(std::chrono::duration_cast<Clock::duration>(step) * index / config.workers),
          thread_([this, &failed] {
              try {
                  run();
              } catch (const std::exception& error) {
                  std::cerr << "media worker: " << error.what() << '\n';
                  failed = true;
              }
          }) {}
    ~Worker() {
        {
            std::lock_guard lock(mutex_);
            stop_ = true;
        }
        wake_.notify_one();
        thread_.join();
        if (profile_ && timing_.count)
            report();
    }
    void submit(Clients& pending, Clients::iterator it) {
        std::lock_guard lock(mutex_);
        bool notify = inbox_.empty();
        inbox_.splice(inbox_.end(), pending, it);
        if (notify)
            wake_.notify_one();
    }

private:
    bool limit_;
    bool profile_;
    unsigned index_;
    service::schedule::Timing timing_;
    Clock::duration offset_;
    std::mutex mutex_;
    std::condition_variable wake_;
    Clients inbox_;
    bool stop_ = false;
    std::thread thread_;

    void report() const {
        using namespace std::chrono;
        // Convert only after shutdown. Mixing never logs or reads wall time.
        const auto epoch = system_clock::now().time_since_epoch() - Clock::now().time_since_epoch();
        const auto millis = [epoch](Clock::time_point at) {
            return at == Clock::time_point{} ? 0 : duration_cast<milliseconds>(epoch + at.time_since_epoch()).count();
        };
        const auto& late = timing_.late;
        const auto& work = timing_.work;
        const auto micros = [](auto d) { return duration_cast<microseconds>(d).count(); };
        std::cerr << R"({"mediaWorker":)" << index_ << R"(,"pid":)" << getpid()
                  << R"(,"batches":)" << timing_.count
                  << R"(,"maxStartDelayUs":)" << duration_cast<microseconds>(late.peak).count()
                  << R"(,"startDelayAtMs":)" << millis(late.at)
                  << R"(,"lateBatches":)" << late.overruns
                  << R"(,"maxBatchUs":)" << duration_cast<microseconds>(work.peak).count()
                  << R"(,"batchEndMs":)" << millis(work.at)
                  << R"(,"slowBatches":)" << work.overruns
                  << R"(,"mixWrites":)" << timing_.mixes
                  << R"(,"maxMixWriteUs":)" << micros(timing_.delivery.peak)
                  << R"(,"mixWriteEndMs":)" << millis(timing_.delivery.at)
                  << R"(,"slowMixWrites":)" << timing_.delivery.overruns
                  << R"(,"maxMixGapUs":)" << micros(timing_.gap.peak)
                  << R"(,"mixGapEndMs":)" << millis(timing_.gap.at)
                  << R"(,"incompleteWrites":)" << timing_.abandoned
                  << R"(,"maxIncompleteUs":)" << micros(timing_.incomplete.peak)
                  << R"(,"incompleteEndMs":)" << millis(timing_.incomplete.at) << "}\n";
    }

    void run() {
        std::array<Batch, batches> groups;
        auto next = Clock::now();
        std::size_t cursor = 0;
        bool idle = true;
        for (;;) {
            Clients incoming;
            {
                std::unique_lock lock(mutex_);
                auto ready = [&] { return stop_ || !inbox_.empty(); };
                if (idle) {
                    wake_.wait(lock, ready);
                    auto now = Clock::now();
                    next = now + step - (now.time_since_epoch() - offset_) % step;
                } else {
                    wake_.wait_until(lock, next, ready);
                }
                if (stop_)
                    return;
                incoming.splice(incoming.end(), inbox_);
            }
            while (!incoming.empty()) {
                auto it = incoming.begin();
                groups[service::schedule::slot(it->room())].add(incoming, it);
            }
            idle = std::all_of(groups.begin(), groups.end(),
                               [](const Batch& g) { return g.clients.empty(); });
            auto now = Clock::now();
            if (now < next)
                continue;
            groups[cursor].tick(now, limit_, profile_ ? &timing_ : nullptr);
            if (profile_)
                timing_.record(next, now, Clock::now());
            cursor = (cursor + 1) % batches;
            next += step;
            // Resynchronize after a scheduler pause, never replay skipped frames.
            if (now - next >= audio::period)
                next = now + step;
        }
    }
};
} // namespace

void run_server(const volatile std::sig_atomic_t& stopping) {
    const Config config;
    auto ctx = transport::server_context();
    Connections slots{config.capacity};
    std::atomic<bool> failed{false};
    std::vector<std::unique_ptr<Worker>> workers;
    for (unsigned i = 0; i < config.workers; ++i) {
        workers.push_back(std::make_unique<Worker>(config, failed, i));
    }
    const auto listener = listen_on(config);
    Clients pending;
    std::vector<pollfd> fds;
    Clock::time_point retry_after{};
    while (!stopping && !failed) {
        bool accepting = slots.accepting() && Clock::now() >= retry_after;
        fds.clear();
        fds.push_back({accepting ? listener : -1, POLLIN, 0});
        for (const auto& client : pending)
            fds.push_back(client.interest());
        if (poll(fds.data(), fds.size(), accepting ? 100 : 20) < 0) {
            if (errno == EINTR)
                continue;
            fail("accept poll");
        }
        auto now = Clock::now();
        auto event = fds.begin() + 1;
        for (auto it = pending.begin(); it != pending.end(); ++event) {
            auto current = it++;
            if (!current->service(event->revents, now, config.token)) {
                pending.erase(current);
            } else if (current->ready()) {
                const auto index = service::schedule::worker(current->room(), config.workers);
                workers[index]->submit(pending, current);
            }
        }
        if (fds.front().revents & POLLIN)
            accept_clients(listener, pending, retry_after, ctx.get(), slots);
    }
    close(listener);
    if (failed)
        throw std::runtime_error("media worker stopped");
}
