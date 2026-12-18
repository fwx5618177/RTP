#pragma once

#include <rtp_media/audio.hpp>
#include <cstdint>

namespace service::schedule {
inline constexpr unsigned batches = 32;
inline constexpr auto step =
    std::chrono::duration_cast<std::chrono::microseconds>(audio::period) / batches;
static_assert(step * batches == audio::period);

// Scale the high bits of the Fibonacci hash to the entire tick schedule.
// Low-bit modulo puts regularly spaced IDs into the same bursts.
constexpr unsigned bucket(std::uint16_t room, unsigned workers) {
    const std::uint32_t hash = room * 2654435769u;
    return static_cast<unsigned>((std::uint64_t{hash} * batches * workers) >> 32);
}
constexpr unsigned slot(std::uint16_t room) {
    return bucket(room, 1);
}
constexpr unsigned worker(std::uint16_t room, unsigned workers) {
    return bucket(room, workers) % workers;
}

// Written only by the worker and read after join. Keep the two maxima
// independent: a late start can also be caused by the previous batch.
struct Timing {
    using Point = std::chrono::steady_clock::time_point;
    struct Interval {
        Point::duration peak{};
        Point at{};
        std::uint64_t overruns{};

        void record(Point begin, Point end) {
            if (end - begin >= audio::period) ++overruns;
            if (end - begin > peak) {
                peak = end - begin;
                at = end;
            }
        }
    };
    Interval late, work, delivery, gap, incomplete;
    std::uint64_t count{}, mixes{}, abandoned{};

    void record(Point scheduled, Point begin, Point end) {
        ++count;
        late.record(scheduled, begin);
        work.record(begin, end);
    }
};

// One per connection, with a worker-local aggregate. Only a complete
// audio write advances the cadence. Handshakes and control replies never
// start this clock. A partial TLS write retains the original start time.
class MixClock {
    using Point = Timing::Point;
    Timing* worker_ = nullptr;
    Point queued_{}, last_{};

public:
    bool pending() const { return worker_ != nullptr; }
    void begin(Timing& worker, Point at) {
        worker_ = &worker;
        queued_ = at;
    }
    void finish(Point at) {
        ++worker_->mixes;
        worker_->delivery.record(queued_, at);
        if (last_ != Point{}) worker_->gap.record(last_, at);
        last_ = at;
        worker_ = nullptr;
    }
    void abandon(Point at) {
        ++worker_->abandoned;
        worker_->incomplete.record(queued_, at);
        worker_ = nullptr;
    }
};
} // namespace service::schedule
