// End-to-end mixer pacing and room isolation against a private loopback server.
#include "fixture.hpp"
#include "readiness.hpp"
#include <algorithm>
#include <atomic>
#include <charconv>
#include <thread>

namespace {
using Clock = std::chrono::steady_clock;
struct Metrics {
    std::array<std::uint64_t, 1001> gaps{};
    std::uint64_t frames{}, invalid{}, missing{}, closed{}, blocked{};
};
struct State {
    Bytes packet, input;
    std::vector<Bytes> expected;
    std::vector<std::uint64_t> heard;
    State(int lanes, int lane)
        : packet(lanes == 1 ? 320 : 1 + lane * lanes), input(packet.size()), expected(lanes),
          heard(lanes) {}
    std::size_t offset{};
    Clock::time_point last{};
    std::uint64_t frames{};
};

int number(std::string_view value, int min, int max) {
    int result = 0;
    auto end = value.data() + value.size();
    auto parsed = std::from_chars(value.data(), end, result);
    check(parsed.ec == std::errc{} && parsed.ptr == end && result >= min && result <= max,
          "invalid load parameter");
    return result;
}

struct Load {
    std::uint16_t port;
    int rooms, members, seconds, drivers, lanes, lane;
    char format;
    std::atomic<int> ready{0};
    std::atomic<bool> failed{false};
    std::atomic<Clock::time_point> begin{Clock::time_point::max()};

    void run(int index, Metrics& metrics) {
        std::vector<Peer> peers;
        const bool compact = format == '4';
        const auto header = lanes | (compact ? wire::identical_channels : 0);

        const int capacity = (rooms + drivers - 1) / drivers * (members / lanes);
        peers.reserve(capacity);
        Readers readers(capacity);
        std::vector<State> state;
        state.reserve(capacity);
        const Bytes silence(lane - 8);
        int room = 1 + index;
        // Admit one room per turn, keeping early streams flowing during setup.
        while (!failed) {
            const bool joining = room <= rooms;
            if (joining) {
                for (int member = 0; member < members; member += lanes) {
                    auto& peer = peers.emplace_back(port);
                    auto request = hello(room, member + 1);
                    if (lanes > 1)
                        request[3] = format;
                    if (lane > 328) {
                        const int size = 800 * 1024;
                        check(!setsockopt(peer.socket_fd(), SOL_SOCKET, SO_SNDBUF, &size, sizeof(size)) &&
                              !setsockopt(peer.socket_fd(), SOL_SOCKET, SO_RCVBUF, &size, sizeof(size)), "load socket buffers");
                    }
                    peer.join(request);
                    auto& s = state.emplace_back(lanes,lane);
                    if (lanes > 1) {
                        Bytes joins;
                        for (int j = 2; j <= lanes; ++j)
                            joins.insert(joins.end(),
                                         {0, 1, 0, 0, 0, 0, 0, 0, 0, static_cast<std::uint8_t>(j)});
                        peer.write_bytes(joins);
                        for (int j = 2; j <= lanes; ++j)
                            peer.expect_join(j, 0, lane, compact);
                        s.input[0] = header;
                        for (int j = 0; j < lanes; ++j)
                            s.input[8 + lane * j] = j + 1;
                    }
                    // Exercise every grouped channel with a distinct nonzero
                    // signal. The expected mix uses the arithmetic series sum.
                    for (int j = 0; j < lanes; ++j) {
                        const int sent = lanes > 1 ? room + j : (member == 0 ? room : 0);
                        const int total = lanes > 1 ? lanes * room + lanes * (lanes - 1) / 2 : room;
                        auto signal = [this](int level) {
                            Bytes bytes(lane - 8);
                            for (std::size_t n = 0; n < bytes.size(); n += 2) {
                                const auto sample = static_cast<std::uint16_t>(n % 4 ? level : -level);
                                bytes[n] = sample;
                                bytes[n+1] = sample >> 8;
                            }
                            return bytes;
                        };
                        auto bytes = signal(sent);
                        std::copy(bytes.begin(), bytes.end(),
                                  s.input.begin() + (lanes == 1 ? 0 : 9 + lane * j));
                        s.expected[j] = signal(total - sent);
                    }
                    readers.watch(peer.socket_fd(), state.size() - 1);
                }
                room += drivers;
                if (room > rooms)
                    ++ready;
            }
            // Coalesce readiness within the histogram's 1 ms resolution.
            std::this_thread::sleep_for(1ms);
            const int n = readers.wait(joining ? 0 : 20);
            const auto now = Clock::now();
            auto start = begin.load();
            const bool measuring = now >= start;
            if (measuring && now - start >= std::chrono::seconds(seconds))
                break;
            for (int pos = 0; pos < n; ++pos) {
                const auto i = readers.index(pos);
                auto fd = peers[i].socket_fd();
                if (fd < 0)
                    continue;
                auto& s = state[i];
                auto size =
                    recv(fd, s.packet.data() + s.offset, s.packet.size() - s.offset, MSG_DONTWAIT);
                if (size < 0 && (errno == EAGAIN || errno == EINTR || errno == EWOULDBLOCK))
                    continue;
                if (size <= 0) {
                    peers[i].disconnect();
                    ++metrics.closed;
                    continue;
                }
                s.offset += size;
                if (compact)
                    check(s.packet[0] == header, "unexpected RTM4 frame size or encoding");
                if (s.offset != s.packet.size())
                    continue;
                s.offset = 0;
                const auto& input = s.input;
                if (send(fd, input.data(), input.size(), MSG_DONTWAIT) !=
                    static_cast<ssize_t>(input.size())) {
                    ++metrics.blocked;
                    peers[i].disconnect();
                    continue;
                }
                if (!measuring)
                    continue;
                if (s.last != Clock::time_point{}) {
                    auto gap = std::chrono::round<std::chrono::milliseconds>(now - s.last);
                    metrics.gaps[std::min(gap, 1000ms).count()] += lanes;
                }
                s.last = now;
                metrics.frames += lanes;
                ++s.frames;
                if (lanes > 1 && s.packet[0] != header)
                    ++metrics.invalid;
                for (int j = 0; j < lanes; ++j) {
                    const auto& tone = s.expected[j];
                    const auto start = lanes == 1 ? 0 : 9 + lane * j;
                    if (lanes > 1 &&
                        !std::equal(s.packet.begin() + start - 8, s.packet.begin() + start,
                                    s.input.begin() + start - 8))
                        ++metrics.invalid;
                    const auto audio = s.packet.begin() + start;
                    if (std::equal(silence.begin(), silence.end(), audio))
                        continue;
                    if (!std::equal(tone.begin(), tone.end(), audio))
                        ++metrics.invalid;
                    else
                        ++s.heard[j];
                }
            }
        }
        for (std::size_t i = 0; i < state.size(); ++i) {
            for (int j = 0; j < lanes; ++j) {
                if (state[i].frames < 45u * seconds ||
                    (state[i].expected[j] != silence && state[i].heard[j] < 45u * seconds))
                    ++metrics.missing;
            }
        }
    }
};

void benchmark(const char* path, int rooms, int members, int seconds, std::string_view protocol) {
    const int count = rooms * members;
    check(count <= 4096, "at most 4096 connections");
    Server server;
    const auto port = server.start(path);
    const auto drivers = std::min({rooms, 8, (count + 127) / 128});
    const auto format = protocol.empty() ? '1' : protocol.back();
    // RTM4 exercises duplicate L/R with a different signal on every lane.
    // The RTM3 case sends opposite channels to exercise uncompressed PCM.
    const int lane = format == '4' ? 1928 : format == '3' ? 3848 : 328;
    Load load{port, rooms, members, seconds, drivers, protocol.empty() ? 1 : members, lane, format};
    std::vector<Metrics> results(drivers);
    std::vector<std::thread> threads;
    try {
        for (int i = 0; i < drivers; ++i)
            threads.emplace_back([&, i] {
                try {
                    load.run(i, results[i]);
                } catch (const std::exception& e) {
                    std::cerr << "driver: " << e.what() << '\n';
                    load.failed = true;
                }
            });
    } catch (...) {
        load.failed = true;
        for (auto& t : threads)
            t.join();
        throw;
    }
    const auto deadline = Clock::now() + 30s;
    while (!load.failed && load.ready != drivers && Clock::now() < deadline)
        std::this_thread::sleep_for(5ms);
    if (load.ready != drivers)
        load.failed = true;
    load.begin = Clock::now() + 600ms;
    for (auto& t : threads)
        t.join();
    check(!load.failed, "could not start all drivers");
    Metrics total;
    for (const auto& m : results) {
        total.frames += m.frames;
        total.closed += m.closed;
        total.missing += m.missing;
        total.invalid += m.invalid;
        total.blocked += m.blocked;
        for (std::size_t i = 0; i < m.gaps.size(); ++i)
            total.gaps[i] += m.gaps[i];
    }
    std::uint64_t intervals = 0, late = 0;
    for (std::size_t i = 0; i < total.gaps.size(); ++i) {
        intervals += total.gaps[i];
        if (i > 40)
            late += total.gaps[i];
    }
    auto percentile = [&](int pct) {
        std::uint64_t accum = 0;
        for (std::size_t i = 0; i < total.gaps.size(); ++i) {
            accum += total.gaps[i];
            if (accum * 100 >= intervals * pct)
                return i;
        }
        return total.gaps.size() - 1;
    };
    const double fps = static_cast<double>(total.frames) / count / seconds;
    std::cout << "streams=" << count << " connections=" << count / load.lanes
              << " seconds=" << seconds << " fps=" << fps << " p50_ms=" << percentile(50)
              << " p99_ms=" << percentile(99) << " gaps_over_40ms=" << late
              << " invalid_audio=" << total.invalid << " missing=" << total.missing
              << " closed=" << total.closed << " driver_blocked=" << total.blocked << std::endl;
    check(!total.closed && !total.invalid && !total.blocked && !total.missing && fps >= 45,
          "load check failed");
}
} // namespace
int main(int argc, char** argv) {
    std::signal(SIGPIPE, SIG_IGN);
    try {
        const std::string_view protocol = argc == 6 ? argv[5] : "";
        check(argc == 5 || (argc == 6 && (protocol == "rtm2" || protocol == "rtm3" || protocol == "rtm4")),
              "usage: media-load /path/to/rtp-media rooms members seconds [rtm2|rtm3|rtm4]");
        benchmark(argv[1], number(argv[2], 1, 2048), number(argv[3], 2, 100),
                  number(argv[4], 1, 3600), protocol);
    } catch (const std::exception& e) {
        std::cerr << e.what() << '\n';
        return 1;
    }
}
