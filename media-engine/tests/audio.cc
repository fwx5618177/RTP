#include <rtp_media/audio.hpp>

#include <array>
#include <cmath>
#include <cstdlib>
#include <numbers>
#include <iostream>
#include <limits>

namespace {

void check(bool value, const char* message) {
    if (!value) {
        std::cerr << message << '\n';
        std::exit(1);
    }
}

audio::Frame constant(std::int16_t value) {
    audio::Frame frame;
    frame.fill(value);
    return frame;
}

void subtract_before_saturating() {
    audio::Room room;
    room.mix_minus();
    audio::Channel a, b, c;
    b.id = 1;
    c.id = 2;
    check(room.join(a), "join first member");
    a.input.push(constant(777));
    room.mix_minus();
    check(a.output == constant(0), "one listener must hear silence");

    check(room.join(b) && room.join(c), "join two more members");
    auto loud = constant(30000);
    loud[159] = -30000;
    a.input.push(loud);
    b.input.push(constant(22000));
    c.input.push(constant(-10000));
    room.mix_minus();
    check(a.output == constant(12000), "own input must be removed before clipping");
    check(b.output[0] == 20000 && b.output[159] == std::numeric_limits<std::int16_t>::min(),
          "negative saturation");
    check(c.output[0] == std::numeric_limits<std::int16_t>::max() && c.output[159] == -8000,
          "positive saturation");

    room.mix_minus();
    check(a.output == constant(0) && b.output == constant(0) && c.output == constant(0),
          "missing audio must not replay");
}

void bounded_playout() {
    audio::Playout queue;
    check(queue.pop() == constant(0), "underflow should be silent");
    queue.push(constant(1));
    queue.push(constant(2));
    queue.push(constant(3));
    check(queue.pop() == constant(2), "discard oldest frame on overflow");
    queue.push(constant(4));
    check(queue.pop() == constant(3) && queue.pop() == constant(4), "retain frame order");
    check(queue.pop() == constant(0), "silence after draining");
}

void mixed_bandwidth() {
    audio::Room room;
    audio::Channel phone;
    audio::StereoChannel music;
    music.id = 1;
    check(room.join(phone) && room.join(music), "join mixed rates");
    auto peak = [&](unsigned hz) {
        audio::StereoFrame pcm{};
        for (std::size_t n = 0; n < pcm.size() / 2; ++n) {
            pcm[2*n] = pcm[2*n+1] = static_cast<std::int16_t>(
                12000 * std::sin(2 * std::numbers::pi * hz * n / 48000.));
        }
        // Use a full second frame to exclude the 2ms startup delay.
        for (int i = 0; i < 2; ++i) {
            music.input.push(pcm);
            room.mix_minus();
        }
        check(music.output == audio::StereoFrame{}, "resampling leaked self audio");
        return *std::max_element(phone.output.begin(), phone.output.end());
    };
    check(peak(1000) > 11500, "telephone speech band attenuated");
    check(peak(7000) < 12, "7kHz aliased to 1kHz in telephone audio");
    room.leave(music);
    music.id = 2;
    check(room.join(music), "replace stereo speaker");
    room.mix_minus();
    check(phone.output == constant(0), "departed speaker left a filter tail");
}

void full_room() {
    audio::Room room;
    std::array<audio::Channel, audio::max_members> channels;
    for (std::size_t i = 0; i < channels.size(); ++i) {
        auto& member = channels[i];
        member.id = i;
        check(room.join(member), "room should accept 100 distinct channels");
        auto peak = constant(32767);
        peak.back() = -32768;
        member.input.push(peak);
    }
    room.mix_minus();
    for (auto& member : channels) {
        check(member.output.front() == 32767 && member.output.back() == -32768, "wide sum");
        room.leave(member);
    }
    check(room.empty(), "all members removed");
}

void limiter() {
    audio::Room room;
    audio::Channel a, b, c;
    b.id = 1;
    c.id = 2;
    check(room.join(a) && room.join(b) && room.join(c), "join limiter test");
    auto speech = constant(30000);
    speech[1] = -15000;
    a.input.push(speech);
    b.input.push(speech);
    room.mix_minus(true);
    check(a.output == speech && b.output == speech, "own speech must not affect gain");
    check(c.output[0] >= 32766 && c.output[1] == -16383, "scale entire frame by peak");
    a.input.push(constant(10000));
    room.mix_minus(true);
    check(c.output[0] > 5500 && c.output[0] < 6500, "release gain gradually");
    for (int i = 0; i < 150; ++i) {
        room.mix_minus(true);
    }
    a.input.push(constant(10000));
    room.mix_minus(true);
    check(c.output == constant(10000), "recover exact unity gain after silence");
}

} // namespace

int main() {
    subtract_before_saturating();
    bounded_playout();
    mixed_bandwidth();
    full_room();
    limiter();
}
