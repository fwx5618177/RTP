#pragma once

#include "protocol.hpp"
#include <vector>

namespace service {
// One authenticated read-only connection. Hold only this tick's data plus
// the socket's pending write. Sequence numbers expose dropped snapshots.
class Recording final : public audio::Capture {
    std::uint64_t sequence_ = 0;
    static constexpr std::size_t header = 9 + sizeof(audio::StereoFrame);

public:
    std::vector<std::uint8_t> bytes;
    void begin() {
        bytes.resize(header);
        wire::write_id(bytes.data(), sequence_++);
        bytes[8] = 0;
    }
    void track(std::uint64_t id, std::span<const std::int16_t> pcm) override {
        auto start = bytes.size();
        bytes.resize(start + 9 + pcm.size_bytes());
        ++bytes[8];
        auto* dst = bytes.data() + start;
        wire::write_id(dst, id);
        dst[8] = pcm.size() == audio::samples ? 1 : 2;
        for (auto sample : pcm) {
            dst[9] = static_cast<std::uint8_t>(sample);
            dst[10] = static_cast<std::uint16_t>(sample) >> 8;
            dst += 2;
        }
    }
    void mix(const audio::StereoFrame& frame) override {
        wire::encode(frame, std::span(bytes).subspan<9, sizeof(frame)>());
    }
};
} // namespace service
