#pragma once

#include <cerrno>
#include <stdexcept>
#include <vector>
#include <unistd.h>
#ifdef __APPLE__
#include <sys/event.h>
#elif defined(__linux__)
#include <sys/epoll.h>
#else
#include <poll.h>
#endif

// Register each load-generator socket once. Level-triggered delivery lets a
// driver read one frame per turn, even across partial and coalesced reads.
class Readers {
public:
    explicit Readers(int limit) : events_(limit) {
#if defined(__APPLE__) || defined(__linux__)
        if (queue_ < 0)
            throw std::runtime_error("create readiness queue");
#endif
    }
    Readers(const Readers&) = delete;
    ~Readers() {
#if defined(__APPLE__) || defined(__linux__)
        close(queue_);
#endif
    }
    void watch(int fd, std::size_t index) {
#ifdef __APPLE__
        struct kevent change;
        EV_SET(&change, fd, EVFILT_READ, EV_ADD, 0, 0, reinterpret_cast<void*>(index));
        if (kevent(queue_, &change, 1, nullptr, 0, nullptr) < 0)
            throw std::runtime_error("register kevent");
#elif defined(__linux__)
        epoll_event event{};
        event.events = EPOLLIN;
        event.data.u64 = index;
        if (epoll_ctl(queue_, EPOLL_CTL_ADD, fd, &event) < 0)
            throw std::runtime_error("register epoll");
#else
        events_[index] = {fd, POLLIN, 0};
        ++size_;
#endif
    }
    int wait(int ms) {
#ifdef __APPLE__
        const timespec timeout{0, ms * 1000000L};
        int n = kevent(queue_, nullptr, 0, events_.data(), events_.size(), &timeout);
#elif defined(__linux__)
        int n = epoll_wait(queue_, events_.data(), events_.size(), ms);
#else
        int n = poll(events_.data(), size_, ms);
        if (n > 0) {
            ready_.clear();
            for (std::size_t i = 0; i < size_; ++i)
                if (events_[i].revents)
                    ready_.push_back(i);
        }
#endif
        if (n < 0 && errno == EINTR)
            return 0;
        if (n < 0)
            throw std::runtime_error("readiness wait");
        return n;
    }
    std::size_t index(int pos) const {
#ifdef __APPLE__
        return reinterpret_cast<std::size_t>(events_[pos].udata);
#elif defined(__linux__)
        return events_[pos].data.u64;
#else
        return ready_[pos];
#endif
    }

private:
#ifdef __APPLE__
    std::vector<struct kevent> events_;
    int queue_ = kqueue();
#elif defined(__linux__)
    std::vector<epoll_event> events_;
    int queue_ = epoll_create1(EPOLL_CLOEXEC);
#else
    std::vector<pollfd> events_;
    std::size_t size_{};
    std::vector<std::size_t> ready_;
#endif
};
