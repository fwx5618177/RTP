#pragma once
#include "admission.hpp"
#include <algorithm>
#include <map>
#include <type_traits>
#include <vector>

namespace service {
// One authenticated socket owns a subset of one room. Only its worker
// mutates these channels. Input records may omit silent members.
template<class F> class Members {
    Connections& slots_;
    bool adaptive_;
    bool holds_ = false;
    std::uint16_t room_id_{};
    // Map nodes keep stable addresses across joins, including mixed RTM1/RTM2 rooms.
    std::map<std::uint64_t, audio::AudioChannel<F>> channels_;
    std::vector<std::uint8_t> acks_;

public:
    static constexpr std::size_t lane_size = 8 + sizeof(F);
    explicit Members(Connections& slots, bool adaptive = false)
        : slots_(slots), adaptive_(adaptive && std::is_same_v<F, audio::StereoFrame>) {}
    Members(const Members&) = delete;
    ~Members() { slots_.release(room_id_, channels_.size()); }
    bool empty() const { return channels_.empty(); }
    void enable_holds() { holds_ = true; }
    // Zero is invalid here. Control records use a separate fixed layout.
    std::size_t record_size(std::uint8_t header) const {
        const bool compact = header & wire::identical_channels;
        const unsigned count = header & ~wire::identical_channels;
        if ((compact && !adaptive_) || !count || count > audio::max_members)
            return 0;
        return 1 + count * (compact ? 8 + sizeof(F) / 2 : lane_size);
    }
    void release(audio::Room& room) {
        for (auto& [id, channel] : channels_)
            room.leave(channel);
    }
    void encode(std::vector<std::uint8_t>& out, bool grouped) {
        if (grouped) {
            bool compact = false;
            if constexpr (std::is_same_v<F, audio::StereoFrame>) {
                compact = adaptive_ && std::all_of(channels_.begin(), channels_.end(),
                    [](const auto& entry) { return wire::identical(entry.second.output); });
            }
            const auto stride = compact ? 8 + sizeof(F) / 2 : lane_size;
            out.resize(acks_.size() + 1 + channels_.size() * stride);
            std::copy(acks_.begin(), acks_.end(), out.begin());
            auto* dst = out.data() + acks_.size();
            acks_.clear();
            *dst++ = static_cast<std::uint8_t>(channels_.size()) |
                     (compact ? wire::identical_channels : 0);
            for (const auto& [id, channel] : channels_) {
                wire::write_id(dst, id);
                if constexpr (std::is_same_v<F, audio::StereoFrame>) {
                    if (compact) {
                        wire::pack(channel.output, dst + 8);
                        dst += stride;
                        continue;
                    }
                }
                wire::encode(
                    channel.output,
                    std::span(dst + 8, sizeof(F)).template first<sizeof(F)>());
                dst += lane_size;
            }
        } else {
            out.resize(sizeof(F));
            wire::encode(channels_.begin()->second.output,
                         std::span(out).template first<sizeof(F)>());
        }
    }
    wire::Status add(audio::Room& room, std::uint16_t room_id, std::uint64_t id) {
        if (channels_.contains(id))
            return wire::Status::busy;
        room_id_ = room_id;
        auto& channel = channels_[id];
        channel.id = id;
        if (!room.join(channel)) {
            channels_.erase(id);
            return wire::Status::busy;
        }
        if (slots_.admit(room_id))
            return wire::Status::accepted;
        room.leave(channel);
        channels_.erase(id);
        return wire::Status::overloaded;
    }

    bool control(audio::Room& room, std::span<const std::uint8_t> input) {
        const auto id = wire::read_id(input.data() + 2);
        if (input[1] == 2) {
            auto it = channels_.find(id);
            // Closing the socket is the way to release its last member.
            if (it == channels_.end() || channels_.size() == 1)
                return false;
            room.leave(it->second);
            channels_.erase(it);
            slots_.release(room_id_, 1);
            return true;
        }
        if (acks_.size() >= wire::control_size * audio::max_members)
            return false;
        std::uint8_t status;
        if (input[1] == 1) {
            status = static_cast<std::uint8_t>(add(room, room_id_, id));
        } else if (input[1] == 3) {
            status = 4;
        } else if (input[1] == wire::hold_request && holds_ && !empty()) {
            // The room is bound by the authenticated hello. Echo the
            // seven-byte request ID and requested total without modification.
            status = wire::hold_flag | static_cast<std::uint8_t>(slots_.try_hold(room_id_, input[9]));
        } else {
            return false;
        }
        acks_.push_back(0);
        acks_.push_back(status);
        acks_.insert(acks_.end(), input.begin() + 2, input.begin() + wire::control_size);
        return true;
    }

    bool ingest(std::span<const std::uint8_t> input, bool grouped) {
        if (!grouped) {
            channels_.begin()->second.input.push(wire::decode<F>(input.template first<sizeof(F)>()));
            return true;
        }
        auto* src = input.data() + 1;
        std::uint64_t previous = 0;
        const bool compact = input[0] & wire::identical_channels;
        const unsigned count = input[0] & ~wire::identical_channels;
        const auto stride = compact ? 8 + sizeof(F) / 2 : lane_size;
        for (unsigned i = 0; i < count; ++i, src += stride) {
            auto id = wire::read_id(src);
            auto it = channels_.find(id);
            if (it == channels_.end() || (i && id <= previous))
                return false;
            previous = id;
            if constexpr (std::is_same_v<F, audio::StereoFrame>) {
                if (compact) {
                    it->second.input.push(wire::expand(src + 8));
                    continue;
                }
            }
            it->second.input.push(wire::decode<F>(
                std::span(src + 8, sizeof(F)).template first<sizeof(F)>()));
        }
        return true;
    }
};
} // namespace service
