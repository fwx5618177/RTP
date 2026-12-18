#pragma once

#include <rtp_media/audio.hpp>

#include <array>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <string_view>
#include <span>

namespace wire {

constexpr std::size_t header_size = 15;
constexpr std::size_t max_token = 255;
// The high bit in a grouped hello enables room-scoped reservations on
// that same authenticated stream. Legacy mixers reject the extended hello.
constexpr std::uint8_t hold_flag = 0x80;
constexpr std::uint8_t hold_request = 5;
using Buffer = std::array<std::uint8_t, audio::samples * 2>;
static_assert(header_size + max_token <= Buffer{}.size());

enum class Status : std::uint8_t { accepted = 0, invalid = 1, busy = 2, overloaded = 3 };

struct Identity {
    std::uint16_t room;
    std::uint64_t member;
    bool grouped;
    bool stereo;
    bool adaptive;
    bool probe;
    bool reserve;
    bool grouped_holds;
};

// Call with a complete header and its declared token bytes.
inline bool authenticate(std::span<const std::uint8_t> request, std::string_view token,
                         Identity& id) {
    if (request.size() < header_size + token.size() || std::memcmp(request.data(), "RTM", 3) != 0 ||
        request[14] != token.size()) {
        return false;
    }
    const auto version = request[3] & ~hold_flag;
    const bool grouped = version == '2' || version == '3' || version == '4';
    if (!grouped && request[3] != '1' && request[3] != 'A' && request[3] != 'S' &&
        request[3] != 'R' && request[3] != 'H')
        return false;
    unsigned difference = 0;
    for (std::size_t i = 0; i < token.size(); ++i) {
        difference |= request[header_size + i] ^ static_cast<std::uint8_t>(token[i]);
    }
    if (difference) {
        return false;
    }
    id.reserve = request[3] == 'R';
    id.probe = request[3] == 'S';
    id.adaptive = version == '4';
    id.stereo = version == '3' || id.adaptive;
    id.grouped = grouped;
    id.grouped_holds = request[3] & hold_flag;
    id.room = static_cast<std::uint16_t>(request[4] << 8 | request[5]);
    id.member = 0;
    for (std::size_t i = 6; i < 14; ++i) {
        id.member = id.member << 8 | request[i];
    }
    return true;
}

constexpr std::size_t control_size = 10;
constexpr std::uint8_t identical_channels = 0x80;
static_assert(audio::max_members < identical_channels);
constexpr std::size_t lane_size = 8 + sizeof(Buffer);
inline std::uint64_t read_id(const std::uint8_t* bytes) {
    std::uint64_t id = 0;
    for (int i = 0; i < 8; ++i)
        id = (id << 8) | bytes[i];
    return id;
}
inline void write_id(std::uint8_t* bytes, std::uint64_t id) {
    for (int i = 7; i >= 0; --i, id >>= 8)
        bytes[i] = static_cast<std::uint8_t>(id);
}
template<class F = audio::Frame>
inline F decode(std::span<const std::uint8_t, sizeof(F)> bytes) {
    F frame;
    for (std::size_t i = 0; i < frame.size(); ++i) {
        frame[i] = static_cast<std::int16_t>(bytes[2 * i] | bytes[2 * i + 1] << 8);
    }
    return frame;
}

template<class F>
inline void encode(const F& frame, std::span<std::uint8_t, sizeof(F)> bytes) {
    for (std::size_t i = 0; i < frame.size(); ++i) {
        auto sample = static_cast<std::uint16_t>(frame[i]);
        bytes[2 * i] = static_cast<std::uint8_t>(sample);
        bytes[2 * i + 1] = static_cast<std::uint8_t>(sample >> 8);
    }
}

// RTM4 saves half the PCM bytes only when every pair in every lane
// matches exactly. No resampling or lossy downmix is involved.
inline bool identical(const audio::StereoFrame& frame) {
    for (std::size_t i = 0; i < frame.size(); i += 2)
        if (frame[i] != frame[i + 1]) return false;
    return true;
}

inline void pack(const audio::StereoFrame& frame, std::uint8_t* bytes) {
    for (std::size_t i = 0; i < frame.size(); i += 2) {
        auto sample = static_cast<std::uint16_t>(frame[i]);
        bytes[i] = static_cast<std::uint8_t>(sample);
        bytes[i + 1] = static_cast<std::uint8_t>(sample >> 8);
    }
}

inline audio::StereoFrame expand(const std::uint8_t* bytes) {
    audio::StereoFrame frame;
    for (std::size_t i = 0; i < frame.size(); i += 2)
        frame[i] = frame[i + 1] = static_cast<std::int16_t>(bytes[i] | bytes[i + 1] << 8);
    return frame;
}

} // namespace wire
