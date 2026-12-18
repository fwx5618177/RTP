// Only the gateways and mixers started here may be disrupted. External
// load stations use private signaling tunnels and direct WebRTC media.
import { spawn } from "node:child_process";
import { createServer, isIPv4 } from "node:net";
import { randomBytes } from "node:crypto";
import { mkdtemp, rm } from "node:fs/promises";
import { once } from "node:events";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";
import { issueCertificates } from "./media-tls.mjs";
import { nativeLink } from "./native-link.mjs";
import { assertSeats, mirrorCounts, capacity, link } from "./media-lab.mjs";
import { startBridge, startMedia } from "./bridge.mjs";
import { coordinatedRound, localFailure, partition as roomRange, validDuration, receiverProfile } from "./load-sync.mjs";

const driver = process.env.RTP_LOAD_COORDINATOR;
const native = driver ? driver === "native" : process.env.RTP_LOAD_NATIVE_BIN;
const reorder = receiverProfile(!!native, process.env.RTP_LOAD_REORDER);
const relay = process.env.RTP_LOAD_LINK ?? "node";
assert.ok(relay === "node" || (relay === "native" && process.env.RTP_LOAD_NATIVE_BIN),
  "set RTP_LOAD_LINK=node or native with a local RTP_LOAD_NATIVE_BIN");
const protocol = process.env.MEDIA_PROTOCOL ?? "rtm3";
assert.ok(["rtm2", "rtm3", "rtm4"].includes(protocol), "use grouped RTM2, RTM3 or RTM4");
const rooms = Number(process.argv[2] ?? 4);
const seconds = Number(process.argv[3] ?? 9);
const fault = process.env.RTP_LOAD_FAILOVER ?? "up";
const listenerFault = process.env.RTP_LOAD_BLOCK_STANDBY_LISTENER ?? "0";
assert.ok(listenerFault === "0" || (listenerFault === "1" && ["up", "down"].includes(fault)),
  "RTP_LOAD_BLOCK_STANDBY_LISTENER=1 requires an up or down partition");
assert.ok(
  ["single", "0", "up", "down"].includes(fault) &&
    validDuration(!!native, seconds),
);
// Keep the external controller explicit. Local and remote runs use the
// same room partitioning, even when shards have unequal sizes.
const shards = Number(process.env.RTP_LOAD_SHARDS ?? (driver ? NaN : 2));
const stations = shards * 2;
const base = driver ? Number(process.env.RTP_LOAD_FIRST_ROOM ?? 30000) : 30000;
const expected = driver ? process.env.RTP_LOAD_EXPECT_IP : "127.0.0.1";
const silence = Number(process.env.RTP_LOAD_MAX_SILENCE_MS ?? 100);
const token = driver ? process.env.RTP_LOAD_TOKEN : randomBytes(24).toString("hex");
const sync = Number(process.env.RTP_LOAD_SYNC_PORT);
const udp = Number(process.env.RTC_PORT);
const udpCount = Number(process.env.RTC_PORT_COUNT ?? 1);
const http = [0, 0];
roomRange(base, rooms, shards, 0, native ? 256 : 64);
assert.ok(rooms <= 1024, "the two test mixers can each host 4096 seats");
assert.ok(Number.isFinite(silence) && silence >= 0);
if (driver !== undefined) {
  assert.ok(["native", "firefox"].includes(driver));
  assert.ok(token?.trim(), "set a dedicated RTP_LOAD_TOKEN on controller and stations");
  assert.ok(
    isIPv4(expected) && expected !== "0.0.0.0",
    "set RTP_LOAD_EXPECT_IP to the local gateway IP",
  );
  const urls = process.env.RTP_LOAD_ORIGINS?.split(",") ?? [];
  assert.equal(urls.length, 2, "set two loopback signaling ports");
  for (const [i, input] of urls.entries()) {
    const url = new URL(input);
    http[i] = Number(url.port);
    assert.equal(input, "http://127.0.0.1:" + http[i], "private signaling must listen on loopback");
  }
  const ports = new Set([...http, sync]);
  assert.ok(
    ports.size === 3 && [...ports].every((p) => Number.isInteger(p) && p > 0 && p <= 65535),
  );
  assert.ok(
    Number.isInteger(udp) &&
      udp > 0 &&
      Number.isInteger(udpCount) &&
      udpCount > 0 &&
      udpCount <= 64 &&
      udp + 2 * udpCount <= 65536,
    "set consecutive RTC_PORT ranges",
  );
}
const dir = await mkdtemp(join(tmpdir(), "rtp-distributed-"));
const services = [];
const keep = async (job) => {
  const service = await job;
  services.push(service);
  return service;
};
try {
  const certs = issueCertificates(dir);
  const engine = {
    ...certs.engine,
    MEDIA_WORKERS: process.env.MEDIA_WORKERS,
    MEDIA_WORKER_TIMING: process.env.MEDIA_WORKER_TIMING,
  };
  const primary = await keep(startMedia(engine));
  const backup = fault === "single" ? null : await keep(startMedia(engine));
  const openLink = relay === "native" ? nativeLink : link;
  const proxy = fault === "0" || !backup ? undefined : await keep(openLink(primary.address));
  const standbyProxy = listenerFault === "1" ? await keep(openLink(backup.address)) : null;
  const options = {
    ...certs.gateway,
    MEDIA_PROTOCOL: protocol,
    MEDIA_WORKER_TIMING: engine.MEDIA_WORKER_TIMING,
    TOKIO_WORKER_THREADS: process.env.TOKIO_WORKER_THREADS,
    RTC_WORKERS: process.env.RTC_WORKERS,
    // Use the same telemetry cadence as a deployment unless explicitly overridden.
    RTP_STATS_INTERVAL_SECS: process.env.RTP_STATS_INTERVAL_SECS ?? "5",
    RTC_OPUS_MODE: process.env.RTC_OPUS_MODE,
    RTC_OPUS_COMPLEXITY: process.env.RTC_OPUS_COMPLEXITY,
    MEDIA_ADDR: backup
      ? (proxy?.address ?? primary.address) + "," + (standbyProxy?.address ?? backup.address)
      : primary.address,
    MEDIA_HOT_STANDBY: backup ? "1" : "0",
    RTC_BIND_IP: expected,
    RTC_PORT_COUNT: process.env.RTC_PORT_COUNT,
  };
  const origins = [];
  for (const side of [0, 1]) {
    const gateway = await keep(
      startBridge(token, {
        ...options,
        HTTP_PORT: String(http[side]),
        RTC_PORT: driver ? String(udp + side * udpCount) : "0",
      }),
    );
    origins.push(gateway.url);
  }
  let port = sync;
  const finalSamples = new Map();
  const measuring = new Set(),
    ready = Promise.withResolvers();
  async function station(i) {
    const child = spawn(
      process.execPath,
      [native ? "tests/e2e/native.mjs" : "tests/e2e/load.mjs", String(rooms), String(seconds)],
      {
        env: {
          PATH: process.env.PATH,
          HOME: process.env.HOME,
          FIREFOX_BIN: process.env.FIREFOX_BIN,
          RTP_LOAD_NATIVE_BIN: native,
          RTP_LOAD_REORDER: reorder,
          RTP_LOAD_THREADS: process.env.RTP_LOAD_THREADS,
          RTP_LOAD_TOKEN: token,
          RTP_LOAD_SHARDS: String(shards),
          RTP_LOAD_MAX_SILENCE_MS: String(silence),
          RTP_LOAD_SHARD: String(i >> 1),
          RTP_LOAD_ORIGINS: origins.join(","),
          RTP_LOAD_EXPECT_IP: "127.0.0.1",
          RTP_LOAD_WORKERS: process.env.RTP_LOAD_WORKERS,
          RTP_LOAD_SIDE: String(i % 2),
          RTP_LOAD_SYNC_PORT: String(port),
          RTP_LOAD_RAMP_MS: process.env.RTP_LOAD_RAMP_MS ?? "120",
        },
        stdio: ["ignore", "pipe", "inherit"],
      },
    );
    const closed = once(child, "close");
    for await (const line of createInterface({ input: child.stdout })) {
      console.log(i, line);
      if (!line.startsWith("{")) continue;
      const report = JSON.parse(line);
      if (native && report.shard === (i >> 1) && report.side === i % 2 && report.peers != null)
        finalSamples.set(i, report);
      if (report.measuring) measuring.add(i);
      if (measuring.size === stations) ready.resolve();
      if (report.distributed) summary = report;
    }
    const [code] = await closed;
    assert.equal(code, 0, "load station " + i + " failed");
  }
  async function readyMirrors(phase, start) {
    const counts = await mirrorCounts(origins, token);
    if (phase && counts.some((n) => n !== rooms * 2)) {
      console.log(
        JSON.stringify({
          mirrorMismatch: phase,
          fault,
          atMs: Math.round(performance.now() - start),
          expectedPerGateway: rooms * 2,
          counts,
        }),
      );
      assert.fail("unexpected mirror count per gateway during " + phase);
    }
    return counts.every((n) => n === rooms * 2);
  }
  // Capacity includes held seats. Require fresh standby mixes on both
  // gateways even in the direct control run without a fault proxy.
  async function checkStandby(start, seats) {
    let checks = 0;
    while (performance.now() - start < seconds * 1000 - 2000) {
      await delay(850);
      await readyMirrors("stability", start);
      checks++;
    }
    assert.ok(checks > 0, "no time left to verify stable mirrors");
    console.log(JSON.stringify({ fault, stableMirrors: seats, checks }));
  }
  async function partition() {
    const start = performance.now();
    if (engine.MEDIA_WORKER_TIMING === "1") {
      console.log(JSON.stringify({
        measurementStartMs: Date.now(),
        primaryPid: primary.pid,
        backupPid: backup?.pid,
      }));
    }
    const before = await proxy?.traffic();
    const seats = rooms * 4;
    const used = async (service) => (await capacity(service, certs.gateway))[0];
    const checkSeats = (phase, service, actual, expected = seats) => assertSeats({
      phase, mixer: service === primary ? "primary" : "backup", fault,
      expected, actual, atMs: Math.round(performance.now() - start),
    });
    await delay(1300);
    // Scraping the gateways also opens ephemeral inventory connections
    // through the fault proxy. Drain those before counting media flows.
    if (backup) await readyMirrors("preflight", start);
    if (proxy) await proxy.drainProbes(rooms * 2);
    if (standbyProxy) await standbyProxy.drainProbes(rooms * 2);
    checkSeats("preflight", primary, await used(primary));
    if (!backup) return;
    checkSeats("preflight", backup, await used(backup));
    if (!proxy) return checkStandby(start, seats);
    const after = await proxy.traffic();
    const elapsed = performance.now() - start;
    // One encrypted mixer link, both directions. Include control records.
    console.log(
      JSON.stringify({
        protocol,
        relay,
        reorder,
        mixerRateHz: protocol === "rtm2" ? 8000 : 48000,
        measuredMs: Math.round(elapsed),
        upBytes: after.up - before.up,
        downBytes: after.down - before.down,
      }),
    );
    const opened = await standbyProxy?.total();
    await standbyProxy?.blockNewConnections(rooms * 2);
    await proxy.partitionAll(fault, rooms * 2);
    const cut = performance.now();
    console.log(JSON.stringify({ fault, blockedLinks: rooms * 2, cutMs: Math.round(cut - start) }));
    await delay(850);
    checkSeats("isolated", primary, await used(primary), 0);
    checkSeats("isolated", backup, await used(backup));
    if (standbyProxy) {
      const blockedHandshakes = (await standbyProxy.total()) - opened;
      assert.ok(blockedHandshakes > 0, "no standby handshakes were blocked");
      console.log(JSON.stringify({ fault, blockedHandshakes }));
      await standbyProxy.heal();
    }
    await proxy.heal();
    const healed = performance.now();
    const deadline = performance.now() + Math.min(12000, seconds * 1000 - 3000);
    for (;;) {
      const restored = await used(primary);
      if (restored === seats && await readyMirrors()) break;
      if (performance.now() >= deadline) {
        checkSeats("healed", primary, restored);
        assert.fail("the mirror did not recover after healing the partition");
      }
      await delay(180);
    }
    checkSeats("healed", backup, await used(backup));
    const restoredMs = Math.round(performance.now() - healed);
    console.log(
      JSON.stringify({
        fault,
        restoredSeats: seats,
        restoredMs,
        healedMs: Math.round(healed - start),
        isolatedMs: Math.round(healed - cut),
      }),
    );
    await checkStandby(start, seats);
  }
  let summary;
  if (driver) {
    summary = await coordinatedRound(
      null,
      port,
      {
        driver,
        base,
        rooms,
        shards,
        seconds,
        expected,
        silence,
        reorder,
        onFailure: (sample) => console.log(JSON.stringify({ loadFailed: true, ...sample })),
      },
      () => console.log(JSON.stringify({ controller: driver, stations, rooms, port })),
      partition,
    );
    console.log(JSON.stringify({ distributed: true, stations, totalRooms: rooms, ...summary }));
  } else {
    const listener = createServer().listen(0, "127.0.0.1");
    await once(listener, "listening");
    port = listener.address().port;
    await new Promise((resolve) => listener.close(resolve));
    const tasks = Array.from({ length: stations }, (_, i) =>
      station(i).catch((e) => {
        ready.reject(e);
        throw e;
      }),
    );
    const results = await Promise.allSettled([...tasks, ready.promise.then(partition)]);
    const errors = results.flatMap((result) =>
      result.status === "rejected" ? [result.reason] : [],
    );
    if (errors.length) {
      if (native) console.log(JSON.stringify({ loadFailed: true, ...localFailure(stations, finalSamples) }));
      throw new AggregateError(errors, "station or partition check failed");
    }
  }
  assert.equal(summary?.peers, rooms * 4);
  console.log(
    (driver
      ? "PASS: " + stations + " external stations and decoded audio"
      : "PASS: " + stations + " independent stations and decoded audio") +
      (proxy
        ? " with " + fault + " partition and recovery"
        : backup
          ? " on two direct links"
          : " on one engine"),
  );
} finally {
  for (const service of services.reverse()) await service.stop();
  await rm(dir, { recursive: true, force: true });
}
