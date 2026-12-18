# RTP 语音桥

[English](README.md) · [日本語](README_JP.md)

浏览器和 SIP 话机可以加入同一个语音房间。Rust 网关负责接入，C++ 引擎负责混音，PostgreSQL 保存业务数据。

<p align="center">
  <a href=".github/screenshots/admin-panel.png"><img src=".github/screenshots/admin-panel.png" width="64%" alt="管理台运行概览，当前两路通话，媒体节点在线"></a>
  <a href=".github/screenshots/voice-room.png"><img src=".github/screenshots/voice-room.png" width="33%" alt="语音房间 123，两个 WebRTC 端点已连接"></a>
</p>

## 启动

在 Linux 上安装 Docker Compose、OpenSSL 和 curl，在仓库根目录执行以下命令。首次运行会生成 `.env`，后续启动沿用原密码和令牌。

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

返回 `ok` 即可打开网页。默认只允许本机访问。`migrate` 完成数据库迁移后会正常退出。

## 通话

1. 打开[语音房间](http://127.0.0.1:9501/)，将 `.env` 中 `RTP_TOKEN=` 后面的值填入「访问令牌」。
2. 输入显示名，选择房间 `123`，点击「加入房间」并允许使用麦克风。
3. 另开标签页加入同一房间，或用本机 SIP 话机拨打 `sip:9123@127.0.0.1:5060`。拨号规则为 `9` 加房间号。

使用同一令牌登录[管理台](http://127.0.0.1:9501/admin)，可创建普通账号、管理房间和邀请分机。请勿向其他人分发管理员令牌。

## 常用命令

```sh
docker compose ps -a                         # 查看状态
docker compose logs -f gateway media migrate # 查看日志
docker compose down                          # 停止并保留数据
docker compose up -d --build                 # 重新启动或更新
```

## 源码启动（可选）

准备 Rust 1.89+、C++20、CMake 3.20+、Make、OpenSSL 3 开发包和 PostgreSQL 16。在终端设置 `DATABASE_URL`、`MEDIA_TOKEN` 和 `RTP_TOKEN`。`DATABASE_URL` 指向已创建的数据库，例如 `postgresql://user:password@127.0.0.1:5432/rtp`。

```sh
cmake -S media-engine -B media-engine/build -DCMAKE_BUILD_TYPE=Release
cmake --build media-engine/build --parallel
(cd gateway && cargo build --locked && target/debug/rtp-bridge migrate)
```

从仓库根目录打开两个终端，使用相同的环境变量，先运行 `media-engine/build/rtp-media`，再在另一终端运行 `(cd gateway && target/debug/rtp-bridge)`。网页地址同上。

[配置项](docker-compose.yml) · [媒体双向 TLS](media-engine/README.md#media-mutual-tls) · [测试流程](.github/workflows/rtc.yml)
