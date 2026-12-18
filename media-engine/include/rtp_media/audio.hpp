#pragma once

#include <algorithm>
#include <array>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <vector>
#include <span>

namespace audio {

inline constexpr auto period = std::chrono::milliseconds{20};
inline constexpr std::size_t samples = 8000 * period.count() / 1000;
inline constexpr std::size_t stereo_samples = 48000 * period.count() / 1000 * 2;
inline constexpr std::size_t max_members = 100;
using Frame = std::array<std::int16_t, samples>;
using StereoFrame = std::array<std::int16_t, stereo_samples>; // Interleaved L,R.

// Keep one spare frame for bursts. Never wait for a prefill or replay old speech.
template<class F> class FrameQueue {
public:
    void push(const F& frame) noexcept {
        frames_[next_] = frame;
        next_ = (next_ + 1) % frames_.size();
        count_ = std::min(count_ + 1, frames_.size());
    }
    F pop() noexcept {
        if (!count_) return {};
        const auto oldest = (next_ + frames_.size() - count_) % frames_.size();
        --count_;
        return frames_[oldest];
    }
private:
    std::array<F, 2> frames_{};
    std::size_t next_ = 0;
    std::size_t count_ = 0;
};

using Playout = FrameQueue<Frame>;

template<class F> struct AudioChannel {
    std::uint64_t id = 0;
    FrameQueue<F> input;
    F output{};
    float gain = 1.0f;
};
using Channel = AudioChannel<Frame>;
using StereoChannel = AudioChannel<StereoFrame>;

// Called synchronously on the audio clock. Never block or retain the views.
struct Capture {
    virtual ~Capture() = default;
    virtual void track(std::uint64_t id, std::span<const std::int16_t> pcm) = 0;
    virtual void mix(const StereoFrame& frame) = 0;
};

class Room {
public:
    // Joined channels must stay at a stable address until leave().
    bool join(Channel& channel);
    bool join(StereoChannel& channel);
    void leave(Channel& channel);
    void leave(StereoChannel& channel);
    bool empty() const { return channels_.empty() && stereo_.empty(); }
    void mix_minus(bool limit = false, Capture* capture = nullptr) noexcept;

private:
    bool available(std::uint64_t id) const;
    std::vector<Channel*> channels_;
    std::vector<StereoChannel*> stereo_;
    // Previous 4 ms of each bus, for the causal 193-tap conversion filter.
    std::array<float, 32> up_{};
    std::array<float, 192> down_{};
};

} // namespace audio
