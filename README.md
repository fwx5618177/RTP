# RTP voice bridge

[简体中文](README_ZH.md) · [日本語](README_JP.md)

Browsers and SIP phones can talk in the same room. A Rust gateway handles calls, a C++ engine mixes audio and PostgreSQL stores application data.

<p align="center">
  <a href=".github/screenshots/admin-panel.png"><img src=".github/screenshots/admin-panel.png" width="64%" alt="Admin console showing two active calls and a healthy mixer"></a>
  <a href=".github/screenshots/voice-room.png"><img src=".github/screenshots/voice-room.png" width="33%" alt="Voice room 123 with two connected WebRTC participants"></a>
</p>

## First call on Linux

Install Docker Compose, OpenSSL and curl. Run the following from the repository root. The first run creates `.env`. Keep it for subsequent starts.

```sh
test -e .env || (
  umask 077
  cat > .env <<EOF
POSTGRES_PASSWORD=$(openssl rand -hex 24)
MEDIA_TOKEN=$(openssl rand -hex 32)
RTP_TOKEN=$(openssl rand -hex 32)
EOF
)
docker compose up -d --build
curl -fsS --retry 10 --retry-delay 1 --retry-connrefused http://127.0.0.1:9501/health
```

When the health check returns `ok`, the web interface is ready on this host. The `migrate` container exits after applying the database migrations.

1. Open the [room page](http://127.0.0.1:9501/). Paste the value after `RTP_TOKEN=` in `.env` into the access token field (访问令牌).
2. Enter a display name, select room `123`, click **加入房间** and allow microphone access.
3. Join the same room from another tab or dial `sip:9123@127.0.0.1:5060` from a local SIP phone. Dial `9` followed by the room number.

Use the same token in the [admin console](http://127.0.0.1:9501/admin) to create accounts, manage rooms and invite extensions. Keep the admin token private.

## Manage the stack

```sh
docker compose ps -a                         # Check status
docker compose logs -f gateway media migrate # Follow logs
docker compose down                          # Stop and keep data
docker compose up -d --build                 # Start again or update
```

## Run from source (optional)

Install Rust 1.89+, a C++20 compiler, CMake 3.20+, Make, OpenSSL 3 development files and PostgreSQL 16. Export `DATABASE_URL`, `MEDIA_TOKEN` and `RTP_TOKEN`. Point `DATABASE_URL` at an existing database, for example `postgresql://user:password@127.0.0.1:5432/rtp`.

```sh
cmake -S media-engine -B media-engine/build -DCMAKE_BUILD_TYPE=Release
cmake --build media-engine/build --parallel
(cd gateway && cargo build --locked && target/debug/rtp-bridge migrate)
```

Open two terminals at the repository root with the same environment. Start `media-engine/build/rtp-media` in the first and `(cd gateway && target/debug/rtp-bridge)` in the second. Use the room link above.

[Configuration](docker-compose.yml) · [Media mutual TLS](media-engine/README.md#media-mutual-tls) · [Tests](.github/workflows/rtc.yml)
