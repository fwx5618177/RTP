// Use a separate migrated PostgreSQL database for each test suite.
import { spawn } from "node:child_process";
import { once } from "node:events";
import { resolve } from "node:path";

export const binary = process.env.RTP_TEST_GATEWAY_BIN
  ? resolve(process.env.RTP_TEST_GATEWAY_BIN)
  : resolve(process.env.CARGO_TARGET_DIR || "gateway/target", "debug", "rtp-bridge");
const database = process.env.RTP_TEST_DATABASE_URL;
if (!database) throw Error("Set RTP_TEST_DATABASE_URL to an empty, migrated test database");
export const testEnv = {
  DATABASE_URL: database,
  RTP_SQL_DIR: resolve("database/queries"),
  RTP_FRONTEND_DIR: resolve("frontend"),
  MEDIA_ADDR: process.env.MEDIA_ADDR,
  MEDIA_TOKEN: process.env.MEDIA_TOKEN,
  RTP_STATS_INTERVAL_SECS: "1",
  PATH: process.env.PATH,
};

export async function startBridge(token, options = {}) {
  const proc = spawn(binary, [], {
    env: {
      ...testEnv,
      ...options,
      SIP_BIND_IP: "127.0.0.1",
      SIP_PEERS: "127.0.0.1",
      HTTP_PORT: options.HTTP_PORT || "0",
      SIP_PORT: "0",
      HTTP_BIND_IP: "127.0.0.1",
      RTP_TOKEN: token,
    },
    stdio: ["ignore", "pipe", "inherit"],
  });
  const closed = new Promise((resolve) => proc.once("close", resolve));
  async function stop(signal = "SIGTERM") {
    if (proc.exitCode === null && proc.signalCode === null) proc.kill(signal);
    await closed;
  }
  try {
    await once(proc, "spawn");
    const [first] = await Promise.race([
      once(proc.stdout, "data", { signal: AbortSignal.timeout(5000) }),
      closed.then(() => []),
    ]);
    const [ready, http, sip] = String(first).trim().split(" ");
    if (ready !== "listening" || !sip) throw Error("Bridge failed to start");
    return {
      pid: proc.pid,
      url: "http://" + http,
      sipPort: Number(sip.split(":")[1]),
      stop, closed,
      suspend: () => proc.kill("SIGSTOP"),
    };
  } catch (error) {
    await stop();
    if (error.code === "ENOENT") throw Error("Run cargo build --locked in gateway first");
    throw error;
  }
}

// Each test owns its engines. Never terminate an external service.
export async function startMedia(options = {}) {
  const path = process.env.RTP_TEST_MEDIA_BIN || resolve("media-engine/build/rtp-media");
  const child = spawn(path, [], {
    env: { PATH: testEnv.PATH, MEDIA_TOKEN: testEnv.MEDIA_TOKEN, ...options, MEDIA_BIND_IP: "127.0.0.1", MEDIA_PORT: "0" },
    stdio: ["ignore", "pipe", "inherit"],
  });
  const done = new Promise((resolve) => child.once("close", resolve));
  const stop = async (signal = "SIGTERM") => {
    if (child.exitCode === null && child.signalCode === null) child.kill(signal);
    await done;
  };
  try {
    await once(child, "spawn");
    const [first] = await Promise.race([
      once(child.stdout, "data", {signal: AbortSignal.timeout(5000)}),
      done.then(() => []),
    ]);
    const address = /^listening (127\.0\.0\.1:\d+)$/.exec(String(first).trim())?.[1];
    if (!address) throw Error("Media service failed to start");
    return {address, stop, pid: child.pid};
  } catch (error) {
    await stop();
    throw error;
  }
}
