#pragma once

#include "protocol.hpp"
#include <algorithm>
#include <atomic>
#include <chrono>
#include <map>
#include <mutex>

namespace service {
constexpr unsigned handshake_slots = 128;

// Shared by all workers. Only control operations take this lock. The audio
// clock, PCM copies and per-room mixing never touch the admission ledger.
class Connections {
    using Clock = std::chrono::steady_clock;
    using Expirations = std::multimap<Clock::time_point, std::uint16_t>;
    struct Hold {
        unsigned left;
        Expirations::iterator expiry;
    };
    std::mutex mutex_;
    unsigned used_ = 0; // active plus unclaimed seats
    std::map<std::uint16_t, unsigned> active_;
    std::map<std::uint16_t, Hold> holds_;
    Expirations expirations_;

    void expire(Clock::time_point now) {
        while (!expirations_.empty() && expirations_.begin()->first <= now) {
            auto entry = holds_.find(expirations_.begin()->second);
            used_ -= entry->second.left;
            holds_.erase(entry);
            expirations_.erase(expirations_.begin());
        }
    }

public:
    const unsigned limit;
    std::atomic<unsigned> total{0};
    explicit Connections(unsigned capacity) : limit(capacity) {}

    bool accepting() const { return total.load() < limit + handshake_slots; }
    unsigned usage() {
        std::lock_guard lock(mutex_);
        expire(Clock::now());
        return used_;
    }

    // A retry asks for a total room size, including peers already admitted.
    wire::Status hold(std::uint16_t room, std::uint64_t count) {
        std::lock_guard lock(mutex_);
        return hold_locked(room, count);
    }

    // An in-band request runs on the audio worker. Never wait for a
    // competing admission there. Busy does not grant any seats.
    wire::Status try_hold(std::uint16_t room, std::uint8_t count) {
        std::unique_lock lock(mutex_, std::try_to_lock);
        return lock ? hold_locked(room, count) : wire::Status::busy;
    }

private:
    wire::Status hold_locked(std::uint16_t room, std::uint64_t count) {
        if (!room || !count || count > audio::max_members)
            return wire::Status::invalid;
        const auto now = Clock::now();
        expire(now);
        const auto active = active_.contains(room) ? active_.at(room) : 0u;
        if (active >= count)
            return wire::Status::accepted;
        const auto needed = static_cast<unsigned>(count) - active;
        const auto existing = holds_.find(room);
        const auto held = existing == holds_.end() ? 0u : existing->second.left;
        const auto seats = std::max(needed, held);
        if (seats - held > limit - used_)
            return wire::Status::overloaded;
        if (existing != holds_.end())
            expirations_.erase(existing->second.expiry);
        holds_[room] = {seats, expirations_.emplace(now + std::chrono::seconds(5), room)};
        used_ += seats - held;
        return wire::Status::accepted;
    }

public:
    bool admit(std::uint16_t room) {
        std::lock_guard lock(mutex_);
        expire(Clock::now());
        if (auto it = holds_.find(room); it != holds_.end()) {
            if (!--it->second.left) {
                expirations_.erase(it->second.expiry);
                holds_.erase(it);
            }
        } else {
            if (used_ == limit)
                return false;
            ++used_;
        }
        ++active_[room];
        return true;
    }

    void release(std::uint16_t room, unsigned count) {
        if (!count)
            return;
        std::lock_guard lock(mutex_);
        used_ -= count;
        if (!(active_.at(room) -= count))
            active_.erase(room);
    }
};
} // namespace service
