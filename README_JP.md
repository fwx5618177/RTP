# RTP 音声ブリッジ

[English](README.md) · [简体中文](README_ZH.md)

ブラウザーと SIP 電話機で同じルームに参加できます。Rust ゲートウェイが通話を処理し、C++ エンジンが音声を合成します。データは PostgreSQL に保存します。

<p align="center">
  <a href=".github/screenshots/admin-panel.png"><img src=".github/screenshots/admin-panel.png" width="64%" alt="管理画面の稼働状況。通話中の端末は 2 台、ミキサーはオンライン"></a>
  <a href=".github/screenshots/voice-room.png"><img src=".github/screenshots/voice-room.png" width="33%" alt="音声ルーム 123 に WebRTC 端末 2 台が接続中"></a>
</p>

## 起動

Linux に Docker Compose、OpenSSL、curl をインストールし、リポジトリのルートで実行します。初回に作成される `.env` は次回以降も使用します。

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

`ok` が返れば同じホストから画面を開けます。`migrate` はデータベースの更新が完了すると正常終了します。

## 通話

1. [通話画面](http://127.0.0.1:9501/)を開き、`.env` の `RTP_TOKEN=` より後の値を「访问令牌」に入力します。
2. 表示名とルーム番号 `123` を入力し、「加入房间」を押してマイクの使用を許可します。
3. 別のタブから同じルームに参加するか、同じホストの SIP 電話機から `sip:9123@127.0.0.1:5060` に発信します。ダイヤル番号は `9` にルーム番号を続けます。

同じトークンで[管理画面](http://127.0.0.1:9501/admin)にログインすると、ユーザーの作成、ルームの管理、内線の招待ができます。管理者トークンは他の人に共有しないでください。

## よく使うコマンド

```sh
docker compose ps -a                         # 状態の確認
docker compose logs -f gateway media migrate # ログの確認
docker compose down                          # データを残して停止
docker compose up -d --build                 # 再起動または更新
```

## ソースから起動する場合

Rust 1.89 以上、C++20 コンパイラー、CMake 3.20 以上、Make、OpenSSL 3 の開発用ファイル、PostgreSQL 16 を用意します。環境変数 `DATABASE_URL`、`MEDIA_TOKEN`、`RTP_TOKEN` を設定します。`DATABASE_URL` には作成済みのデータベースの URL（例 `postgresql://user:password@127.0.0.1:5432/rtp`）を指定します。

```sh
cmake -S media-engine -B media-engine/build -DCMAKE_BUILD_TYPE=Release
cmake --build media-engine/build --parallel
(cd gateway && cargo build --locked && target/debug/rtp-bridge migrate)
```

同じ環境変数を設定した端末を 2 つ開きます。リポジトリのルートから、最初の端末で `media-engine/build/rtp-media`、もう一方で `(cd gateway && target/debug/rtp-bridge)` を実行します。通話画面の URL は上記と同じです。

[設定](docker-compose.yml) · [メディアの相互 TLS](media-engine/README.md#media-mutual-tls) · [テスト](.github/workflows/rtc.yml)
