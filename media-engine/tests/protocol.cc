#include "fixture.hpp"
#include "group_input.hpp"
#include <algorithm>

namespace {
void grouped_reads() {
    struct Input {
        Bytes bytes;
        std::size_t offset = 0, chunk = 4096, calls = 0;
        int read(std::span<std::uint8_t> dst) {
            ++calls;
            const auto n = std::min({bytes.size() - offset, chunk, dst.size()});
            if (!n) return -1; // Would block.
            std::copy_n(bytes.data() + offset, n, dst.data());
            offset += n;
            return static_cast<int>(n);
        }
    };
    struct Sink {
        Bytes seen;
        std::size_t record_size(std::uint8_t count) const {
            return count == 1 ? 329 : 0;
        }
        bool ingest(std::span<const std::uint8_t> row, bool grouped) {
            seen.push_back(row.back());
            return grouped && row.size() == 329;
        }
        bool control(int&, std::span<const std::uint8_t> row) {
            seen.push_back(row.back());
            return row.size() == wire::control_size;
        }
    };
    const auto packet = [](unsigned n) {
        Bytes bytes(329 + wire::control_size);
        bytes[0] = 1;
        bytes[328] = n;
        bytes.back() = n + 10;
        return bytes;
    };
    int room{};
    for (std::size_t fragment : {1, 7, 327, 333, 4096}) {
        Input input{packet(1), 0, fragment};
        Sink sink;
        service::GroupInput parser;
        Bytes storage(sizeof(wire::Buffer));
        auto tick = [&] { return parser.receive(storage, input, sink, room); };
        for (unsigned i = 0; i < 4 && sink.seen.size() < 2; ++i)
            check(tick(), "incomplete first group");
        check(sink.seen == Bytes{1, 11}, "fragmented audio and probe");
        input = Input{packet(2)};
        check(tick() && input.calls <= 2, "warm group needs one read plus would-block");
        check(storage.size() <= 329 + wire::control_size, "unbounded group read-ahead");
        input = Input{};
        for (auto id : {3, 4, 5}) {
            const auto p = packet(id);
            input.bytes.insert(input.bytes.end(), p.begin(), p.end());
        }
        check(tick() && sink.seen == Bytes{1, 11, 2, 12, 3, 13, 4, 14}, "two audio budget");
        check(tick() && sink.seen.back() == 15 && sink.seen.size() == 10, "lost third record");
        input = Input{Bytes{255}};
        check(!tick(), "invalid count");
    }
}

void recording(std::uint16_t port) {
    auto tap = hello(913, 0);
    tap[3] = 'A';
    Peer(port).join(tap, 1); // Ordinary media credential cannot record.
    tap.resize(15);
    tap[14] = 7;
    for (char ch : std::string("capture")) tap.push_back(ch);
    Peer(port).join(tap, 2); // An idle room cannot be monitored in advance.
    Peer member(port), observer(port);
    member.join(hello(913, 27));
    observer.join(tap);
    Peer(port).join(tap, 2);
    Frame voice{};
    for (int i = 0; i < 160; ++i) voice[2*i+1] = 16;
    member.write_bytes(voice);
    int heard = 0;
    Bytes tick(9 + 3840 + 9 + 320);
    for (int i = 0; i < 6; ++i) {
        observer.read_exact(tick);
        check(wire::read_id(tick.data()) == unsigned(i) && tick[8] == 1, "recording clock");
        check(wire::read_id(tick.data()+3849) == 27 && tick[3857] == 1, "recording member format");
        if (std::equal(voice.begin(), voice.end(), tick.begin()+3858)) {
            ++heard;
            check(tick[2010] == 16 && tick[2012] == 16, "room mix includes speaker");
        }
        check(member.read_frame() == Frame{}, "observer never leaks into the mix");
    }
    check(heard == 1, "recorded source missing");
    member.disconnect();
    while (recv(observer.socket_fd(), tick.data(), tick.size(), 0) > 0) {}
    Peer next(port);
    next.join(hello(913, 1));
    check(recv(observer.socket_fd(), tick.data(), tick.size(), 0) == 0, "recording survived room reuse");
}
void fullband(std::uint16_t port) {
    Peer a(port), b(port), phone(port);
    auto wide = hello(812, 1);
    wide[3] = '3';
    a.join(wide);
    Peer(port).join(hello(812, 1), 2);
    wide[13] = 2;
    b.join(wide);
    phone.join(hello(812, 3));
    // Opposite channels cancel exactly when downmixed for the telephone.
    Bytes speech(3849);
    speech[0] = speech[8] = 1;
    for (int i = 0; i < 960; ++i) {
        const int left = (i * 123 % 12000) - 6000;
        speech[9 + i*4] = left;
        speech[10 + i*4] = left >> 8;
        speech[11 + i*4] = -left;
        speech[12 + i*4] = -left >> 8;
    }
    a.write_bytes(std::span(speech).first(257));
    a.write_bytes(std::span(speech).subspan(257));
    speech[8] = 2;
    int heard = 0;
    Bytes self(3849), mix(3849);
    for (int i = 0; i < 8; ++i) {
        a.read_exact(self);
        b.read_exact(mix);
        check(phone.read_frame() == Frame{}, "stereo cancellation at phone");
        check(self[0] == 1 && self[8] == 1, "stereo identity");
        for (auto byte : std::span(self).subspan(9)) check(byte == 0, "stereo self leak");
        heard += mix == speech;
    }
    check(heard == 1, "left/right samples must be preserved once");
    Frame narrow{};
    for (int i = 0; i < 160; ++i) narrow[2*i+1] = 8;
    phone.write_bytes(narrow);
    bool both = false;
    for (int i = 0; i < 8; ++i) {
        a.read_exact(self);
        const auto sample = [&](int n) {return self[9+n*2] | self[10+n*2] << 8;};
        both |= sample(700) == 2048 && sample(701) == 2048;
        check(phone.read_frame() == Frame{}, "phone self leak");
    }
    check(both, "telephone upsampling to both channels");
}

void adaptive_stereo(std::uint16_t port) {
    Peer speaker(port), listener(port), legacy(port);
    auto wide = hello(814, 1);
    wide[3] = '4';
    speaker.join(wide);
    wide[13] = 2;
    listener.join(wide);
    wide[3] = '3';
    wide[13] = 3;
    legacy.join(wide);
    // Alternate compact and full stereo without reconnecting. A difference
    // of one bit in the last sample must keep the whole snapshot stereo.
    Bytes mono(1929), stereo(3849);
    mono[0] = 0x81;
    mono[8] = stereo[0] = stereo[8] = 1;
    for (int i = 0; i < 960; ++i) {
        auto sample = static_cast<std::uint16_t>(i * 131 + 123);
        mono[9 + i * 2] = stereo[9 + i * 4] = stereo[11 + i * 4] = sample;
        mono[10 + i * 2] = stereo[10 + i * 4] = stereo[12 + i * 4] = sample >> 8;
    }
    Bytes expanded = stereo;
    stereo.back() ^= 1;
    speaker.write_bytes(std::span(mono).first(11));
    speaker.write_bytes(std::span(mono).subspan(11));
    speaker.write_bytes(stereo);
    mono[8] = stereo[8] = 2;
    expanded[8] = 3;
    int seen = 0;
    for (int tick = 0; tick < 7; ++tick) {
        Bytes mix(1), old(3849), self(1929);
        listener.read_exact(mix);
        check(mix[0] == 0x81 || mix[0] == 1, "adaptive snapshot header");
        mix.resize(mix[0] == 1 ? 3849 : 1929);
        listener.read_exact(std::span(mix).subspan(1));
        legacy.read_exact(old);
        speaker.read_exact(self);
        check(self[0] == 0x81 && self[8] == 1, "compact silence");
        for (auto byte : std::span(self).subspan(9)) check(!byte, "adaptive self leak");
        if (mix == mono) {
            check(seen++ == 0 && old == expanded, "legacy channel expansion");
        } else if (mix == stereo) {
            expanded.back() ^= 1;
            check(seen++ == 1 && old == expanded, "lossless stereo fallback");
        } else {
            check(mix[0] == 0x81, "unexpected stereo frame");
            for (auto byte : std::span(mix).subspan(9)) check(!byte, "unexpected compact data");
        }
    }
    check(seen == 2, "missing adaptive audio");
    for (auto [protocol, count] : {std::pair{'4', 128}, {'4', 229}, {'3', 129}, {'2', 129}}) {
        Peer bad(port);
        auto request = hello(823, count + protocol);
        request[3] = protocol;
        bad.join(request);
        bad.write_bytes(Bytes{static_cast<std::uint8_t>(count)});
        std::array<std::uint8_t, 4096> discard;
        int n = 0;
        for (int i = 0; i < 8; ++i)
            if ((n = recv(bad.socket_fd(), discard.data(), discard.size(), 0)) <= 0) break;
        check(n == 0, "accepted invalid compact header");
    }
}

void hot_reservations(std::uint16_t port) {
    auto start = hello(0, 0);
    start[3] = 'H';
    auto bad = start;
    bad.back() ^= 1;
    Peer(port).join(bad, 1);
    bad = start;
    bad[13] = 1;
    Peer(port).join(bad, 1);
    Peer control(port);
    control.join(start);
    // A partial request cannot steal the next response. Invalid seat
    // counts do not invalidate subsequent reservations on the same link.
    control.write_bytes(Bytes{0, 72});
    control.write_bytes(Bytes{2, 0, 72, 101, 0, 72, 2, 1, 72, 1, 0, 0, 1});
    Bytes replies(5);
    control.read_exact(replies);
    check(replies == Bytes{0, 1, 0, 0, 1}, "hot reservation sequence");
    Peer first(port), second(port), third(port);
    third.join(hello(328, 1));
    first.join(hello(72, 1));
    second.join(hello(72, 2));
    control.write_bytes(Bytes{0, 72, 2});
    control.expect_status(0);
    // Six replies consumed. Exercise the full pipeline, a partially
    // buffered trailing record, and close exactly on request 64.
    const Bytes burst{0, 72, 1, 0, 72, 0, 1, 72, 1, 0, 0, 1,
                      0, 72, 2, 0, 72, 1, 0, 72, 101, 0, 72, 2};
    for (int n = 0; n < 7; ++n) {
        control.write_bytes(burst);
        Bytes results(8);
        control.read_exact(results);
        check(results == Bytes{0, 1, 0, 1, 0, 0, 1, 0}, "pipelined room results");
    }
    control.write_bytes(Bytes{0, 72, 2, 0, 72});
    control.expect_status(0);
    control.write_bytes(Bytes{2});
    control.expect_status(0);
    std::uint8_t extra{};
    check(recv(control.socket_fd(), &extra, 1, 0) == 0, "RTMH request limit");
}

void reservations(std::uint16_t port) {
    auto request = hello(52, 2);
    request[3] = 'R';
    Peer(port).join(request);
    Peer(port).join(request);
    for (auto count : {0, 101}) {
        auto invalid = hello(52, count);
        invalid[3] = 'R';
        Peer(port).join(invalid, 1);
    }
    request.back() ^= 1;
    Peer(port).join(request, 1);
    Peer one(port), two(port);
    one.join(hello(52, 1));
    two.join(hello(52, 2));
}

void protocol(std::uint16_t port) {
    constexpr auto id = UINT64_C(0xabcdef0123456789);
    auto request = hello(65535, id);
    auto bad = request;
    bad[0] = 'X';
    Peer(port).join(bad, 1);
    bad = request;
    bad.back() ^= 1;
    Peer(port).join(bad, 1);
    bad.resize(15);
    bad[14] = 0;
    Peer(port).join(bad, 1);

    Peer sender(port), listener(port), isolated(port);
    auto bytes = std::span(request);
    sender.write_bytes(bytes.first(11));
    listener.join(hello(65535, id ^ (UINT64_C(1) << 63)));
    sender.write_bytes(bytes.subspan(11, 9));
    isolated.join(hello(255, id));
    sender.write_bytes(bytes.subspan(20));
    sender.expect_status(0);
    Peer(port).join(request, 2);

    Frame speech;
    for (std::size_t i = 0; i < speech.size(); ++i) {
        speech[i] = static_cast<std::uint8_t>(i);
    }
    sender.write_bytes(std::span(speech).first(111));
    check(listener.read_frame() == Frame{}, "partial frame must wait");
    sender.write_bytes(std::span(speech).subspan(111));
    bool heard = false;
    for (int i = 0; i < 8; ++i) {
        auto mix = listener.read_frame();
        if (mix == speech) {
            check(!heard, "input must play only once");
            heard = true;
        } else {
            check(mix == Frame{}, "unexpected mixed frame");
        }
        check(sender.read_frame() == Frame{}, "self audio leaked");
        check(isolated.read_frame() == Frame{}, "audio leaked between rooms");
    }
    check(heard, "missing speech");

    // Leave a peer unread with a small requested TCP window. The active
    // reader must keep receiving paced silence even if the other stalls.
    Peer blocked(port, true);
    blocked.join(hello(65535, 0));
    auto start = std::chrono::steady_clock::now();
    for (int i = 0; i < 60; ++i) {
        check(listener.read_frame() == Frame{}, "clocked silence");
    }
    auto elapsed = std::chrono::steady_clock::now() - start;
    check(elapsed > 800ms && elapsed < 3s, "unexpected tick rate");
}

// A queued probe belongs to the preceding PCM record, even after the
// second record in a burst. The third PCM must still wait for another tick.
void probe_after_burst(std::uint16_t port) {
    Peer group(port);
    auto request = hello(9134, 1);
    request[3] = '2';
    group.join(request);
    Bytes packet;
    for (int nonce = 1; nonce <= 3; ++nonce) {
        const auto base = packet.size();
        packet.resize(base + 329 + 10);
        packet[base] = packet[base + 8] = 1;
        packet[base + 330] = 3;
        packet.back() = static_cast<std::uint8_t>(nonce);
    }
    group.write_bytes(packet);
    group.expect_join(1, 4);
    const Bytes ack{0, 4, 0, 0, 0, 0, 0, 0, 0, 2};
    Bytes reply(ack.size());
    group.read_exact(reply);
    check(reply == ack, "probe after second frame delayed to another mix");
    Bytes mix(329);
    group.read_exact(mix);
    check(mix[0] == 1 && mix[8] == 1, "third audio frame bypassed the tick budget");
    group.expect_join(3, 4);
}

void grouped_holds(std::uint16_t port) {
    for (char version : std::string_view("234")) {
        const auto room = static_cast<std::uint16_t>(4700 + version);
        Peer group(port);
        auto request = hello(room, 41);
        request[3] = 0x80 | version;
        group.join(request);
        const int stride = version == '2' ? 328 : version == '3' ? 3848 : 1928;
        auto hold = [&](std::uint8_t count, std::uint8_t status) {
            const Bytes record{0, 5, 0x10, 0x20, 0, 0, 0, 0, 0, count};
            group.write_bytes(std::span(record).first(6));
            group.write_bytes(std::span(record).subspan(6));
            group.expect_join(UINT64_C(0x1020000000000000) | count, 0x80 | status,
                              stride, version == '4');
        };
        hold(2, 0);
        hold(2, 0);
        hold(0, 1);
        hold(101, 1);
        // The reservation belongs to this room. A second connection
        // can use the held seat, and a normal probe still works.
        Peer second(port);
        second.join(hello(room, 42));
        group.write_bytes(Bytes{0, 3, 0, 0, 0, 0, 0, 0, 0, 9});
        group.expect_join(9, 4, stride, version == '4');
    }
    for (char version : std::string_view("1ARHS")) {
        auto bad = hello(0, 0);
        bad[3] = 0x80 | version;
        Peer(port).join(bad, 1);
    }
}

void limited_holds(const char* path) {
    Server server;
    const auto port = server.start(path, "2");
    Peer group(port);
    auto request = hello(4800, 1);
    request[3] = 0x80 | '2';
    group.join(request);
    const Bytes hold{0, 5, 0, 0, 0, 0, 0, 0, 0, 3};
    group.write_bytes(hold);
    group.expect_join(3, 0x83);
    // Denial must not consume a partial hold. Another room can still join.
    Peer legacy(port);
    request = hello(4801, 2);
    request[3] = '2';
    legacy.join(request);
    group.write_bytes(Bytes{0, 5, 0, 0, 0, 0, 0, 0, 0, 2});
    group.expect_join(2, 0x83);
    legacy.write_bytes(hold);
    std::array<std::uint8_t, 1024> discard;
    for (int i = 0; i < 10; ++i) {
        if (recv(legacy.socket_fd(), discard.data(), discard.size(), 0) == 0)
            return;
    }
    check(false, "unnegotiated grouped hold must close the connection");
}

void multiplex(std::uint16_t port) {
    Peer group(port), legacy(port);
    auto request = hello(313, 1);
    request[3] = '2';
    group.join(request);
    legacy.join(hello(313, 3));
    const Bytes join{0, 1, 0, 0, 0, 0, 0, 0, 0, 2};
    group.write_bytes(std::span(join).first(4));
    group.write_bytes(std::span(join).subspan(4));
    group.expect_join(2, 0);
    group.write_bytes(join);
    group.expect_join(2, 2);
    // A path check must not allocate a seat or collide with a member ID.
    group.write_bytes(Bytes{0, 3, 0, 0, 0, 0, 0, 0, 0, 2});
    group.expect_join(2, 4);
    Peer(port).join(hello(313, 2), 2);
    auto query = hello(0, 0);
    query[3] = 'S';
    Peer health(port);
    health.write_bytes(query);
    std::array<std::uint8_t, 5> snapshot;
    health.read_exact(snapshot);
    check(snapshot == std::array<std::uint8_t, 5>{0, 0, 3, 16, 0},
          "capacity counts members, not sockets");
    query.back() ^= 1;
    Peer(port).join(query, 1);
    // Cross-transport mixing and mix-minus. Members are ordered by ID.
    Bytes input(657);
    input[0] = 2;
    input[8] = 1;
    input[9] = 17;
    input[336] = 2;
    input[337] = 26;
    group.write_bytes(std::span(input).first(104));
    group.write_bytes(std::span(input).subspan(104));
    bool heard = false;
    for (int n = 0; n < 10; ++n) {
        Bytes mix(657);
        group.read_exact(mix);
        check(mix[0] == 2 && mix[8] == 1 && mix[336] == 2, "multiplex identity");
        if (mix[9] || mix[337]) {
            check(!heard && mix[9] == 26 && mix[337] == 17, "incorrect mix-minus");
            heard = true;
        }
    }
    check(heard, "multiplex input lost");
    heard = false;
    for (int n = 0; n < 14; ++n)
        heard |= legacy.read_frame()[0] == 43;
    check(heard, "mixed protocol room");
    auto remove = join;
    remove[1] = 2;
    group.write_bytes(remove);
    group.write_bytes(join);
    group.expect_join(2, 0);
    // A malformed record must tear down all of this socket's channels.
    group.write_bytes(Bytes{101});
    std::array<std::uint8_t, 8192> pending;
    while (recv(group.socket_fd(), pending.data(), pending.size(), 0) > 0) {
    }
    Peer(port).join(hello(313, 1));
    Peer(port).join(hello(313, 2));
}
void pcm_bytes() {
    wire::Buffer bytes{0x00, 0x80, 0x34, 0x12, 0xff, 0xff};
    auto frame = wire::decode(bytes);
    check(frame[0] == -32768 && frame[1] == 0x1234 && frame[2] == -1, "signed little-endian");
    wire::Buffer encoded;
    wire::encode(frame, encoded);
    check(encoded == bytes, "PCM round trip");

    wire::Buffer hello{'R', 'T', 'M', '1', 0xab, 0xcd, 1, 2, 3, 4, 5, 6, 7, 8, 1, 'x'};
    wire::Identity id{};
    check(wire::authenticate(hello, "x", id) && id.room == 0xabcd &&
              id.member == 0x0102030405060708ULL,
          "network-order room and member IDs");
}

void capacity(std::uint16_t port) {
    std::vector<Peer> clients;
    for (int i = 0; i < 100; ++i) {
        clients.emplace_back(port).join(hello(0, i));
    }
    Peer(port).join(hello(0, 100), 2);
    clients.pop_back();
    clients.front().read_frame();
    Peer(port).join(hello(0, 99));
}

} // namespace

int main(int argc, char** argv) {
    pcm_bytes();
    try {
        check(argc == 2, "expected executable path");
        grouped_reads();
        Server server;
        auto port = server.start(argv[1]);
        std::signal(SIGPIPE, SIG_IGN);
        recording(port);
        fullband(port);
        adaptive_stereo(port);
        hot_reservations(port);
        reservations(port);
        protocol(port);
        capacity(port);
        multiplex(port);
        probe_after_burst(port);
        grouped_holds(port);
        limited_holds(argv[1]);
    } catch (const std::exception& e) {
        std::cerr << e.what() << '\n';
        return 1;
    }
}
