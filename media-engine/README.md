# RTP media engine

The C++20 [audio library](src/audio.cc) produces a separate mix for each listener every 20 ms, excluding that listener’s input. The optional [TCP service](service/server.cc) adds admission, timing, [RTM framing](service/protocol.hpp) and mutual TLS on Linux and macOS. The [Rust gateway](../gateway) handles endpoint signaling, WebRTC, SIP and codecs.

Run the build commands below from `media-engine/`. For the complete Linux stack, follow the [gateway and mixer setup](../README.md#first-call-on-linux).

## Use the library

The C++20 target `RtpMedia::rtp_media` provides the public [audio API](include/rtp_media/audio.hpp). Only the optional network service has a [process entry point](service/main.cc). Run the following in this directory to install the static library, headers and CMake package without the service or tests.

```sh
cmake -S . -B build/lib -DRTP_BUILD_SERVER=OFF -DBUILD_TESTING=OFF -DCMAKE_BUILD_TYPE=Release
cmake --build build/lib --parallel
cmake --install build/lib --prefix "$PWD/build/install"
```

Pass the installation prefix in `CMAKE_PREFIX_PATH` when configuring the consuming project. Include `<rtp_media/audio.hpp>` and link the exported target.

```cmake
find_package(RtpMedia CONFIG REQUIRED)
target_link_libraries(my_app PRIVATE RtpMedia::rtp_media)
```

An `audio::Room` accepts `audio::Channel` for 8 kHz mono and `audio::StereoChannel` for 48 kHz stereo. The caller owns the channels and keeps each at a stable address from `join()` to `leave()`. Serialize access to the room, enqueue input frames, call `mix_minus()` every 20 ms and read each channel’s output. Optional `audio::Capture` callbacks run on the mixing thread. Copy any needed samples before the callback returns and do disk I/O elsewhere.

## Run the network service

The service uses C++20, CMake 3.20 or later, POSIX sockets, threads and OpenSSL 3 development headers. Run these commands from this directory. The tests use loopback sockets.

```sh
cmake -S . -B build -DRTP_BUILD_SERVER=ON -DCMAKE_BUILD_TYPE=Release
cmake --build build --parallel
ctest --test-dir build --output-on-failure
export MEDIA_TOKEN="$(openssl rand -hex 32)"
./build/rtp-media
```

Give the client the same `MEDIA_TOKEN` value. The process prints `listening 127.0.0.1:9700` once it has bound the default address. Send SIGINT or SIGTERM to shut it down.

| Variable | Default | Accepted values |
| --- | --- | --- |
| `MEDIA_TOKEN` | Required | Shared secret of 1–255 bytes |
| `MEDIA_RECORD_TOKEN` | Unset | Separate secret for a read-only RTMA recording connection |
| `MEDIA_BIND_IP` | `127.0.0.1` | Local IPv4 address |
| `MEDIA_PORT` | `9700` | Decimal TCP port. Use `0` for an ephemeral port and read the actual port from stdout |
| `MEDIA_WORKERS` | Logical CPU count, capped at 4 | 1–64 room workers |
| `MEDIA_WORKER_TIMING` | `0` | Set to `1` to emit one JSON timing summary per active worker on graceful shutdown |
| `MEDIA_MAX_CONNECTIONS` | 4096 standalone, 2048 in Compose | 1–4096 seats, including members on shared transports and outstanding reservations |
| `MEDIA_TLS_CA` | Unset | PEM trust anchors for client certificates |
| `MEDIA_TLS_CERT` | Unset | Server certificate chain, leaf first |
| `MEDIA_TLS_KEY` | Unset | Matching private key in PEM format |
| `MEDIA_LIMITER` | `0` | `0` for saturating arithmetic, `1` for a peak limiter per listener |

The standalone [Dockerfile](Dockerfile) uses this directory as its build context. Run `docker build -t rtp-media .` here. On a private container network, set `MEDIA_BIND_IP` to the container interface and point the gateway at that service’s TCP address. The default loopback address works with the [Linux host-network stack](../docker-compose.yml).

## Media mutual TLS

Plain RTM sends tokens and audio in cleartext. Keep the port private. For mutual TLS 1.3, set the three TLS paths on both sides. The gateway verifies the server SAN against the host in `MEDIA_ADDR` or the `MEDIA_TLS_NAME` override.

For Compose, place each side’s `ca.pem`, `cert.pem` and `key.pem` in separate directories under the repository root. Use `media-tls/server/` for the mixer and `media-tls/client/` for the gateway. Allow UID 10001 to read the files. Add these lines to `.env`, set the name to match the server certificate and run `docker compose up -d --build`.

```dotenv
MEDIA_TLS_CA=/run/media-tls/ca.pem
MEDIA_TLS_CERT=/run/media-tls/cert.pem
MEDIA_TLS_KEY=/run/media-tls/key.pem
MEDIA_TLS_NAME=media
```

## RTM protocol

The gateway defaults to `MEDIA_PROTOCOL=rtm3`. The mixer accepts all four versions concurrently. Each grouped connection belongs to one gateway, room and audio format. Other gateways can have separate connections to the same room. Upgrade all mixers before enabling new protocol features.

| Gateway mode | Opus leg after decoding | G.711 leg after decoding | Connection |
| --- | --- | --- | --- |
| `rtm1` | 8 kHz mono | 8 kHz mono | One socket per member |
| `rtm2` | 8 kHz mono | 8 kHz mono | Grouped RTM2 |
| `rtm3` | 48 kHz stereo | 8 kHz mono over RTM2 | Grouped by format |
| `rtm4` | 48 kHz stereo with lossless packing | 8 kHz mono over RTM2 | Grouped by format |

### Handshake

Open a full-duplex TCP connection. Complete TLS when enabled and send the following fields consecutively within five seconds of acceptance. The header is 15 bytes, followed by the token.

| Offset | Bytes | Field |
| --- | --- | --- |
| 0 | 4 | ASCII `RTM4`, `RTM3`, `RTMA`, `RTM2`, `RTM1`, `RTMS`, `RTMR` or `RTMH` |
| 4 | 2 | Unsigned room ID, big-endian |
| 6 | 8 | Unsigned member ID or RTMR seat count, big-endian |
| 14 | 1 | Token length in bytes |
| 15 | 1–255 | Token bytes, without a terminator |

The first reply byte is the status. For a media join, `0` means admitted, `1` indicates an invalid request or token, `2` a duplicate member or full room and `3` exhausted node capacity. A rejected handshake closes the connection. A room holds up to 100 members. Closing a media connection releases its IDs and removes an empty room.

### Media records

In RTM1, both directions carry consecutive **320-byte frames**. Each frame holds 160 mono signed 16-bit little-endian PCM samples at 8 kHz. A TCP read can include a partial frame or multiple frames. Send at most one frame per 20 ms and keep reading even when idle. No frame header, timestamp or keepalive is required.

In RTM2, the handshake admits the first member. Each record starts with an unsigned one-byte count.

| Count | Remaining bytes | Meaning |
| --- | --- | --- |
| 1–100 | Repeated 8-byte big-endian member ID and 320-byte PCM frame | One tick, strictly increasing IDs belonging to this socket. The mixer sends every output. Inputs may omit silent members. |
| 0 | Operation `1` followed by an 8-byte member ID | Join the same room. The mixer replies with count zero, a status byte and the same ID before the next snapshot. A rejected addition leaves other members active. |
| 0 | Operation `2` followed by an 8-byte member ID | Remove one member without an acknowledgement. Close the socket to remove its final member. |
| 0 | Operation `3` followed by an 8-byte nonce | Probe the live bidirectional path. The server sends zero, response code `4` and the unchanged nonce before a snapshot. Probes do not allocate members. |

RTM3 uses the same grouped records with 3,840-byte PCM frames. Each frame contains 960 pairs of interleaved left and right signed little-endian 16-bit samples at 48 kHz. A connection carries one format. RTM1, RTM2, RTM3 and RTM4 seats can share a room. The mixer converts the aggregate in each direction once with a 193-tap low-pass filter. The additional filter delay between phone and stereo buses is 2 ms. Stereo traffic requires twelve times the PCM bandwidth per member.

RTM4 retains RTM3 control records and supports both encodings in each direction. Counts 1–100 carry normal stereo. A high count bit of 1 with a low seven-bit count of 1–100 carries 1,920 PCM bytes per ID. Send just the left sample of each pair when all channels in the snapshot are identical to their respective partners. The receiver duplicates each sample into both channels. Other nonzero counts terminate the connection. Earlier protocols reject the high bit.

### Recording

RTMA is an optional read-only tap on a live room. Set a distinct `MEDIA_RECORD_TOKEN` on the gateway and media service. The handshake uses this credential instead of `MEDIA_TOKEN`. Only one tap may observe a room. Each snapshot starts with a big-endian 64-bit tick index, one byte of member count, a 3,840-byte stereo mix, and one record per member. Each member record contains a big-endian 64-bit ID, one byte of format (1 for 8 kHz mono or 2 for 48 kHz stereo), then 320 or 3,840 bytes of input PCM. No tap audio enters the mix. The service closes the tap when the room empties.

### Capacity and failover

The gateway allows one outstanding probe per room transport and checks the exact nonce, independently of member IDs. During a planned migration it mirrors input to the destination while continuing to consume output from the source. A destination can be abandoned before activation if another gateway is unavailable.

With `MEDIA_HOT_STANDBY=1` on the gateways, two independent mixers each admit every room member. Size both for the full load. The standby uses RTM2, RTM3 or RTM4 frames and counts mirrored seats in RTMS. Reservations on promotion include these seats in the requested total. The gateways switch output after the database commits the route.

A snapshot already in flight can include a departed ID. Ignore that output. Malformed records terminate the entire socket. The shared transport reduces the packet rate and makes a stalled socket affect all members on it.

An authenticated `RTMS` handshake with zero room and member IDs requests capacity without admitting a member. On success the server sends status zero followed by two unsigned 16-bit big-endian integers, occupied seats and the configured limit, then closes. Occupied seats include outstanding reservations. Admission still checks the live count.

An authenticated `RTMR` request specifies a nonzero room and its desired total size (1–100). The service replies with one status byte and closes. Status zero holds remaining seats for that room for five seconds. Status 3 means insufficient capacity. Concurrent requests share the same atomic admission limit. Retrying counts existing members and renews the remaining hold. Members claim seats on join, including joins over grouped sockets. Unclaimed seats expire without a gateway cleanup request.

An authenticated `RTMH` handshake with room and member IDs set to zero opens a reservation channel for bursts of hot failovers. After status zero, send a two-byte big-endian room ID and a one-byte total seat count per request. Pipeline up to eight requests, then read one status byte per request in order. Each reservation uses the same rules as RTMR. An invalid count returns status 1 and leaves the channel open. The service closes the channel after 64 replies or five idle seconds. Use a fresh channel if the next batch would exceed the remaining budget. A gateway discards the channel on cancellation and falls back to RTMR if the handshake is rejected by an older mixer.

For RTM2, RTM3 and RTM4 only, the gateway may set bit 7 of byte 3 in the hello to request in-band reservations. The mixer still authenticates the token and admits the first member. An older mixer rejects the extended hello with status 1. The gateway retries the ordinary hello with the same credentials and TLS settings.

On a negotiated group connection, send `00 05`, a seven-byte request ID and the one-byte **total** seat count (1–100). The reply is `00`, then `0x80 | status`, then the same eight bytes. The request can only reserve seats in the authenticated room. The mixer applies the RTMR accounting and expiry rules. Status 0 confirms the reservation, 1 rejects an invalid count, 2 indicates a busy capacity lock, and 3 indicates insufficient capacity. The audio worker never waits for this lock when handling a reservation. A gateway matches the entire reply, including the count, and consumes late replies even after cancellation. An unnegotiated request closes the connection.

### Frame scheduling

- Grouped connections can read a frame and its trailing probe together. Each tick parses at most two PCM records and 100 controls per connection. Prefetched input stays in the same bounded buffer for the next tick.
- Each tick consumes one frame per member. A missing frame contributes silence. The two-frame input queue drops the oldest frame on overflow.
- The mixer sums in 32 bits and subtracts each member before clipping. With the limiter enabled, it scales the whole mix to fit its peak and recovers 10% of the remaining gain per quiet frame.
- A slow reader can have one unfinished write. The engine skips newer output until that write completes and disconnects if the write is still pending after 500 ms. TCP and OS buffers can add latency.
- A stable room hash assigns every member of a room to one worker. Each worker schedules 32 groups at 625 µs intervals. Workers have staggered start times and every room runs at 50 Hz.
- At most `MEDIA_MAX_CONNECTIONS + 128` sockets can be open. Headroom for handshakes lets the service authenticate and return a capacity response when all media slots are taken.

## Worker timing

Each worker handles 32 batches per 20 ms period. With timing enabled, `maxStartDelayUs` measures how late a batch began, including any earlier work and new admissions. `maxBatchUs` measures elapsed time in socket reads, mixing and writes, including time spent off CPU. `lateBatches` and `slowBatches` count intervals of at least 20 ms for each measure. The two counts can overlap.

For audio connections, `mixWrites` counts complete frames. `maxMixWriteUs` measures from encoding completion through the final local socket or TLS write, including retries. `slowMixWrites` counts writes taking at least 20 ms. `maxMixGapUs` is the largest interval between two complete writes on the same connection, including the normal 20 ms period. `incompleteWrites` and `maxIncompleteUs` cover frames still pending when a connection closes. A completed local write does not guarantee receipt at the gateway.

The server writes these counters to stderr after joining the worker. `startDelayAtMs`, `batchEndMs`, `mixWriteEndMs`, `mixGapEndMs` and `incompleteEndMs` are approximate Unix times for the end of each peak interval. Durations use a monotonic clock. The wall-clock conversion happens at shutdown and assumes the host clock has not stepped during the run.

## Load test

The `media-load` target starts a private loopback server. Arguments are server path, room count, members per room, duration in seconds and an optional `rtm2`, `rtm3` or `rtm4` selector. Allow enough file descriptors for both processes.

```sh
MEDIA_WORKERS=4 ./build/media-load ./build/rtp-media 256 16 90 rtm2
MEDIA_WORKERS=4 ./build/media-load ./build/rtp-media 64 16 30
MEDIA_WORKERS=4 ./build/media-load ./build/rtp-media 256 16 90 rtm4
```

The first example sends distinct simultaneous signals on all 4,096 streams over 256 room sockets. The driver checks each member ID and its expected mix excluding self. The second uses 1,024 RTM1 sockets with one speaker per room. The sender must hear silence and other members must hear their own room's signal.

The third uses 4,096 full-band streams with identical left and right samples. Every RTM4 return frame must carry the compact flag, the correct member IDs and the expected 48 kHz mix. Use `rtm3` to exercise opposite left and right samples. The protocol test also alternates compressed and uncompressed records on a single RTM4 connection.

These stream counts describe the test input. The test reports frame rate, arrival gaps and stream errors after warmup. It fails on disconnects, blocked senders, incorrect audio, or fewer than 45 expected frames per second averaged over the run for any stream. `missing` counts streams below this threshold. Check p99 gaps separately for jitter. The client and server share the host. The benchmark covers plaintext TCP and mixing, excluding TLS, codecs, SIP, WebRTC and the Rust gateway.
