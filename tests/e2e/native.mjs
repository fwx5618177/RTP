// Rust load driver. Only the parent exchanges aggregate counters with
// other stations. Speech packets flow directly over WebRTC.
import { spawn } from "node:child_process";
import { once } from "node:events";
import { createInterface } from "node:readline";
import assert from "node:assert/strict";
import { isIPv4 } from "node:net";
import { coordinatedRound, pairedRound, partition, validDuration, receiverProfile } from "./load-sync.mjs";

const config = process.env;
const total = Number(process.argv[2]);
const seconds = Number(process.argv[3]);
const side = Number(config.RTP_LOAD_SIDE);
const shards = Number(config.RTP_LOAD_SHARDS ?? 1);
const shard = Number(config.RTP_LOAD_SHARD ?? 0);
const base = Number(config.RTP_LOAD_FIRST_ROOM ?? 30000);
const { first, rooms } = partition(base, total, shards, shard, 256);
const port = Number(config.RTP_LOAD_SYNC_PORT);
const ramp = Number(config.RTP_LOAD_RAMP_MS ?? 100);
const bind = config.RTP_LOAD_BIND_IP ?? "127.0.0.1";
const expected = config.RTP_LOAD_EXPECT_IP ?? "127.0.0.1";
const silence = Number(config.RTP_LOAD_MAX_SILENCE_MS ?? 100);
const controller = config.RTP_LOAD_COORDINATOR;
assert.ok(controller === undefined || controller === "native");
assert.ok(config.RTP_LOAD_NATIVE_BIN && config.RTP_LOAD_TOKEN);
assert.ok(Number.isFinite(silence) && silence >= 0, "invalid silence limit");
assert.ok(isIPv4(bind) && isIPv4(expected) && bind !== "0.0.0.0" && expected !== "0.0.0.0");
assert.ok([0, 1].includes(side) && validDuration(true, seconds, 2));
assert.ok(Number.isInteger(port) && port > 0 && port <= 65535);
assert.ok(Number.isInteger(ramp) && ramp >= 0 && ramp <= 5000);
const origins = config.RTP_LOAD_ORIGINS.split(",").map((input) => {
  const url = new URL(input);
  assert.ok(
    url.href === url.origin + "/" &&
      (url.protocol === "https:" ||
        (url.protocol === "http:" && ["127.0.0.1", "localhost"].includes(url.hostname))),
  );
  return url.origin;
});
assert.ok(origins.length === 2 && origins[0] !== origins[1]);
const reorder = receiverProfile(true, config.RTP_LOAD_REORDER);
const index = shard * 2 + side;
const key = ["native", base, total, shards, seconds, reorder].join("-");
let driver, closed, lines;
async function read() {
  const { done, value } = await lines.next();
  if (done) {
    const [code, reason] = await closed;
    if (reason instanceof Error) throw reason;
    throw Error("load driver stopped early (" + (reason ?? code) + ")");
  }
  const parsed = JSON.parse(value);
  console.log(JSON.stringify({ shard, side, ...parsed }));
  return parsed;
}
async function connect() {
  driver = spawn(config.RTP_LOAD_NATIVE_BIN, [], {
    env: {
      PATH: config.PATH,
      TOKIO_WORKER_THREADS: config.RTP_LOAD_THREADS ?? "2",
      RTP_LOAD_REORDER: reorder,
      RTP_LOAD_ORIGIN: origins[side],
      RTP_LOAD_TOKEN: config.RTP_LOAD_TOKEN,
      RTP_LOAD_BIND_IP: bind,
      RTP_LOAD_EXPECT_IP: expected,
      RTP_LOAD_SIDE: String(side),
      RTP_LOAD_FIRST_ROOM: String(first),
      RTP_LOAD_COUNT: String(rooms),
      RTP_LOAD_SECONDS: String(seconds),
      RTP_LOAD_RAMP_MS: String(ramp),
    },
    stdio: ["pipe", "pipe", "inherit"],
  });
  // Spawn errors can arrive before the rendezvous has completed.
  closed = once(driver, "close").catch((error) => [null, error]);
  driver.stdin.on("error", () => {}); // read() and the exit code handle a failed station
  lines = createInterface({ input: driver.stdout })[Symbol.asyncIterator]();
  const hello = await read();
  assert.equal(hello.ready, rooms * 2);
  assert.equal(hello.reorder, reorder, "native receiver profile mismatch");
}
async function measure(_, publish) {
  console.log(JSON.stringify({ shard, side, measuring: true }));
  driver.stdin.write("measure\n");
  let report = await read();
  while (report.progressSeconds !== undefined) {
    assert.equal(report.cumulative.peers, rooms * 2);
    report = await read();
  }
  publish?.(report);
  assert.equal(report.peers, rooms * 2);
  assert.ok(report.samples >= seconds * 5 * report.peers, "insufficient decoded audio");
  assert.ok(report.maxSilenceMs <= silence, "decoded silence exceeded limit");
  assert.ok(report.maxAudioStallMs <= silence, "packet delivery stall exceeded limit");
  assert.ok(report.maxConsecutiveWeak < 2, "consecutive tone loss");
  assert.ok(report.weakToneSamples / report.samples < 0.01, "weak tones reached 1%");
  assert.ok(report.minPacketsPerSecond >= 45, "endpoint below 45 packets/s");
  assert.ok(report.lost / (report.lost + report.received) < 0.01, "packet loss reached 1%");
  return report;
}
async function release(check = true) {
  if (!driver) return;
  driver.stdin.end("stop\n");
  driver = undefined;
  const [code] = await closed;
  if (check) assert.equal(code, 0, "native load driver failed");
}
let succeeded = false;
try {
  const summary = controller
    ? await coordinatedRound(
        index,
        port,
        {
          driver: controller,
          base,
          rooms: total,
          shards,
          seconds,
          expected,
          reorder,
          silence,
        },
        connect,
        measure,
        release,
      )
    : await pairedRound(index, port, key, connect, measure, shards * 2, true);
  if (index === 0 && !controller) {
    assert.equal(summary.peers, total * 4);
    console.log(
      JSON.stringify({
        distributed: true,
        native: true,
        stations: shards * 2,
        totalRooms: total,
        ...summary,
      }),
    );
  }
  succeeded = true;
} finally {
  await release(succeeded);
}
