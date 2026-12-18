#include <rtp_media/audio.hpp>

#include <cmath>
#include <limits>
#include <numbers>

namespace audio {
namespace {
template <std::size_t N> using Sum = std::array<std::int32_t, N>;

// Blackman-windowed sinc with 3.6 kHz cutoff. Normalize each polyphase
// branch so a constant telephone input remains constant at all six phases.
constexpr int ratio = 6;
constexpr int taps = 193;
const auto filter = [] {
    constexpr auto pi = std::numbers::pi;
    constexpr auto cutoff = 3600. / 48000.;
    std::array<float, taps> kernel{};
    for (int phase = 0; phase < ratio; ++phase) {
        double sum = 0;
        for (int i = phase; i < taps; i += ratio) {
            const double t = i - taps / 2;
            const double a = 2 * pi * i / (taps - 1);
            const double sinc = t == 0 ? 2 * cutoff : std::sin(2 * pi * cutoff * t) / (pi * t);
            kernel[i] = static_cast<float>(sinc * (.42 - .5 * std::cos(a) + .08 * std::cos(2*a)));
            sum += kernel[i];
        }
        for (int i = phase; i < taps; i += ratio)
            kernel[i] /= static_cast<float>(sum);
    }
    return kernel;
}();

// Each bus already contains every source at its native rate. Convert each
// aggregate once, before adding either to the other (no feedback or self echo).
void bridge(Sum<samples>& phone, Sum<stereo_samples>& stereo,
            std::array<float, 32>& up, std::array<float, 192>& down) {
    static_assert(stereo_samples == samples * ratio * 2);
    std::array<float, 32 + samples> low;
    std::array<float, 192 + stereo_samples / 2> high;
    std::copy(up.begin(), up.end(), low.begin());
    std::copy(down.begin(), down.end(), high.begin());
    std::copy(phone.begin(), phone.end(), low.begin() + up.size());
    for (std::size_t i = 0; i < stereo.size() / 2; ++i)
        high[down.size() + i] = .5f * (stereo[2*i] + stereo[2*i+1]);
    std::copy_n(low.end() - up.size(), up.size(), up.begin());
    std::copy_n(high.end() - down.size(), down.size(), down.begin());
    for (std::size_t i = 0; i < samples; ++i) {
        float acc = 0;
        for (int k = 0; k < taps; ++k)
            acc += filter[k] * high[down.size() + i * ratio - k];
        phone[i] += static_cast<int>(std::lround(acc / ratio));
        for (int phase = 0; phase < ratio; ++phase) {
            float sample = 0;
            for (int k = phase; k < taps; k += ratio)
                sample += filter[k] * low[up.size() + i - k / ratio];
            auto value = static_cast<int>(std::lround(sample));
            const auto j = (i * ratio + phase) * 2;
            stereo[j] += value;
            stereo[j+1] += value;
        }
    }
}

template<class C, std::size_t N>
void collect(const std::vector<C*>& channels, Sum<N>& sum) {
    for (auto* channel : channels) {
        channel->output = channel->input.pop();
        for (std::size_t i = 0; i < N; ++i) sum[i] += channel->output[i];
    }
}

template<class C, std::size_t N>
void render(const std::vector<C*>& channels, const Sum<N>& sum, bool limit) {
    using Sample = std::numeric_limits<std::int16_t>;
    static_assert(max_members * 32768 <= std::numeric_limits<std::int32_t>::max());
    for (auto* channel : channels) {
        auto& frame = channel->output;
        // Linked gain preserves stereo balance. Subtract self before measuring.
        if (limit) {
            std::int32_t peak = Sample::max();
            for (std::size_t i = 0; i < N; ++i)
                peak = std::max(peak, std::abs(sum[i] - frame[i]));
            const float ceiling = static_cast<float>(Sample::max()) / peak;
            channel->gain = std::min(ceiling, channel->gain + 0.1f * (1 - channel->gain));
            if ((1 - channel->gain) * Sample::max() < 0.5f) channel->gain = 1;
        }
        for (std::size_t i = 0; i < N; ++i) {
            auto other = sum[i] - frame[i];
            if (limit) other = static_cast<std::int32_t>(other * channel->gain);
            frame[i] = static_cast<std::int16_t>(
                std::clamp<std::int32_t>(other, Sample::min(), Sample::max()));
        }
    }
}
} // namespace

bool Room::available(std::uint64_t id) const {
    auto duplicate = [id](auto* channel) { return channel->id == id; };
    return channels_.size() + stereo_.size() < max_members &&
           std::none_of(channels_.begin(), channels_.end(), duplicate) &&
           std::none_of(stereo_.begin(), stereo_.end(), duplicate);
}

bool Room::join(Channel& channel) {
    if (!available(channel.id)) return false;
    channels_.push_back(&channel);
    return true;
}

bool Room::join(StereoChannel& channel) {
    if (!available(channel.id)) return false;
    stereo_.push_back(&channel);
    return true;
}

void Room::leave(Channel& channel) {
    std::erase(channels_, &channel);
    up_.fill(0);
    if (channels_.empty()) down_.fill(0);
}

void Room::leave(StereoChannel& channel) {
    std::erase(stereo_, &channel);
    down_.fill(0);
    if (stereo_.empty()) up_.fill(0);
}

void Room::mix_minus(bool limit, Capture* capture) noexcept {
    Sum<samples> phone{};
    collect(channels_, phone);
    if (capture) {
        for (auto* channel : channels_) capture->track(channel->id, channel->output);
    }
    if (!stereo_.empty() || capture) {
        Sum<stereo_samples> stereo{};
        collect(stereo_, stereo);
        if (!channels_.empty()) bridge(phone, stereo, up_, down_);
        if (capture) {
            for (auto* channel : stereo_) capture->track(channel->id, channel->output);
            StereoFrame mix;
            for (std::size_t i=0; i<mix.size(); ++i)
                mix[i] = static_cast<std::int16_t>(std::clamp(stereo[i], -32768, 32767));
            capture->mix(mix);
        }
        render(stereo_, stereo, limit);
    }
    render(channels_, phone, limit);
}

} // namespace audio
