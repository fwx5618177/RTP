// One coordinator on loopback, reached via private tunnels. Only numeric
// counters cross this boundary. Never forward a gateway token or SDP.
import { createServer } from "node:http";
import { once } from "node:events";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";
import { isIPv4 } from "node:net";

const host = "127.0.0.1";
const timeout = 65000;
const sums = ["peers", "lost", "received", "samples", "weakToneSamples"];
const maxima = ["maxConsecutiveWeak", "maxAudioStallMs", "maxJitterMs", "maxSilenceMs"];
const minimum = "minPacketsPerSecond";
const fields = [...sums, ...maxima, minimum];

export function receiverProfile(native, value = "default") {
  assert.ok(value === "default" || (native && value === "gateway"),
    "RTP_LOAD_REORDER must be default or gateway (native only)");
  return value;
}

// Only the native driver supports day-long runs and periodic snapshots.
export function validDuration(native, seconds, minimum = 8) {
  return Number.isInteger(seconds) && seconds >= minimum && seconds <= (native ? 86400 : 600);
}

export function partition(base, total, shards, index, limit = 64) {
  assert.ok(
    [base, total, shards, index].every(Number.isInteger),
    "integer shard and room settings required",
  );
  assert.ok(base > 0 && base + total <= 65536, "invalid room range");
  assert.ok(
    shards > 0 && shards <= 128 && index >= 0 && index < shards,
    "invalid shard index or count",
  );
  assert.ok(total >= shards && total <= limit * shards, "each pair needs 1.." + limit + " rooms");
  const offset = (i) => Math.floor((total * i) / shards);
  return { first: base + offset(index), rooms: offset(index + 1) - offset(index) };
}

const diagnostics = ["maxSendStall", "maxWireStall", "maxThreadStall", "maxRuntimeStall"];
function counters(value) {
  if (value == null) return null;
  const result = {};
  for (const field of fields) {
    const n = value[field];
    if (!Number.isFinite(n) || n < 0 || (sums.includes(field) && !Number.isSafeInteger(n)))
      throw Error("invalid load counters");
    result[field] = n;
  }
  for (const name of diagnostics) {
    const ms = value[name + "Ms"];
    const at = value[name + "EndMs"];
    if (ms === undefined && at === undefined) continue;
    if (!Number.isFinite(ms) || ms < 0 || !Number.isSafeInteger(at) || at < 0)
      throw Error("invalid stall counters");
    result[name + "Ms"] = ms;
    result[name + "EndMs"] = at;
  }
  if (value.maxAudioStallEndMs !== undefined) {
    const at = value.maxAudioStallEndMs;
    if (!Number.isSafeInteger(at) || at < 0) throw Error("invalid stall time");
    result.maxAudioStallEndMs = at;
  }
  return result;
}
function aggregate(reports) {
  if (reports.every((r) => !r)) return null;
  if (reports.some((r) => !r)) throw Error("missing load counters");
  const result = {};
  for (const k of sums) result[k] = reports.reduce((total, r) => total + r[k], 0);
  for (const k of maxima) result[k] = Math.max(...reports.map((r) => r[k]));
  // Keep the timestamp paired with its stall. The latest stall could be
  // on a different station and considerably shorter than the worst one.
  const worst = reports.find((r) => r.maxAudioStallMs === result.maxAudioStallMs);
  if (worst.maxAudioStallEndMs !== undefined) result.maxAudioStallEndMs = worst.maxAudioStallEndMs;
  for (const name of diagnostics) {
    const ms = name + "Ms";
    const at = name + "EndMs";
    if (!reports.every((r) => r[ms] !== undefined)) continue;
    const peak = reports.reduce((a, b) => (b[ms] > a[ms] ? b : a));
    result[ms] = peak[ms];
    result[at] = peak[at];
  }
  result[minimum] = Math.min(...reports.map((r) => r[minimum]));
  return result;
}

// A local station prints its final counters before enforcing its quality
// thresholds. Keep those observations even if the rendezvous rejects the run.
export function localFailure(stations, reports) {
  const missingReports = [];
  const samples = [];
  for (let id = 0; id < stations; id++) {
    const sample = counters(reports.get(id));
    if (sample) samples.push(sample);
    else missingReports.push(id);
  }
  return { missingReports, totals: aggregate(samples) };
}

// A station may arrive before the leader has launched Firefox, or while
// the leader is closing the previous round's listener. Retry only the
// rendezvous, never the actual calls.
async function rendezvous(url, headers) {
  const signal = AbortSignal.timeout(timeout);
  for (;;) {
    try {
      const response = await fetch(url, { method: "POST", headers, redirect: "error", signal });
      if (response.status !== 425) return response;
    } catch (error) {
      if (!["ECONNREFUSED", "ECONNRESET", "UND_ERR_SOCKET"].includes(error.cause?.code))
        throw error;
    }
    await delay(200, undefined, { signal });
  }
}

export function pairedRound(index, port, key, connect, measure, stations = 2, align = false) {
  return round({ index, port, key, connect, measure, stations, align });
}

// The controller owns the disposable gateways and the fault proxy. It
// does not place calls or contribute counters, including for station 0.
export async function coordinatedRound(index, port, config, connect, measure, release) {
  const { driver, base, rooms, shards, seconds, expected, silence } = config;
  assert.ok(["native", "firefox"].includes(driver) && isIPv4(expected));
  assert.ok(validDuration(driver === "native", seconds));
  assert.ok(Number.isFinite(silence) && silence >= 0);
  const seats = (id) =>
    2 * partition(base, rooms, shards, id >> 1, driver === "native" ? 256 : 64).rooms;
  seats(0);
  const reorder = receiverProfile(driver === "native", config.reorder);
  const key = ["controlled", driver, base, rooms, shards, seconds, expected, silence, reorder].join("-");
  return round({
    index,
    port,
    key,
    connect,
    measure,
    stations: shards * 2,
    align: true,
    controller: { seats, seconds, release, onFailure: config.onFailure },
  });
}

async function round({ index, port, key, connect, measure, stations, align, controller }) {
  assert.ok(Number.isInteger(stations) && stations >= 2 && stations <= 256);
  const observer = !!controller && index === null;
  const first = controller ? 0 : 1;
  assert.ok(observer || (Number.isInteger(index) && index >= 0 && index < stations));
  const path = "/rtp-load/" + key + "/";
  // Keep only allowlisted measurements, independent of the pass/fail
  // decision. A failed quality check or hangup still has useful data.
  const reportsById = new Map();
  let server, waiting;
  if (observer || (!controller && index === 0)) {
    server = createServer((req, res) => {
      const id = Number(req.headers["x-rtp-station"]);
      const result = req.headers["x-rtp-result"];
      let report;
      try {
        report = counters(JSON.parse(req.headers["x-rtp-counters"] ?? "null"));
      } catch {
        return res.writeHead(400).end();
      }
      if (
        req.method !== "POST" ||
        req.headers.origin ||
        !Number.isInteger(id) ||
        id < first ||
        id >= stations ||
        !["pass", "fail"].includes(result) ||
        req.headers["transfer-encoding"] ||
        Number(req.headers["content-length"] ?? 0) !== 0
      ) {
        return res.writeHead(400).end();
      }
      if (!waiting || req.url !== path + waiting.phase) return res.writeHead(425).end();
      if (waiting.replies.has(id)) return res.writeHead(409).end();
      if (observer && waiting.phase === "finished" && report) reportsById.set(id, report);
      waiting.replies.set(id, { res, passed: result === "pass", report });
      if (waiting.replies.size === stations - first) waiting.ready.resolve();
    });
    server.listen(port, host);
    await once(server, "listening");
  }
  async function run(phase, work) {
    if (server) waiting = { phase, ready: Promise.withResolvers(), replies: new Map() };
    const replies = waiting?.replies;
    let failure,
      value,
      report = null;
    try {
      value = await work((sample) => {
        report = counters(sample);
      });
      if (phase === "finished") report = counters(value);
    } catch (error) {
      failure = error;
    }
    try {
      let passed, summary;
      if (server) {
        const { ready } = waiting;
        await Promise.race([
          ready.promise,
          delay(
            timeout + (observer && phase === "finished" ? controller.seconds * 1000 : 0),
            undefined,
            { ref: false },
          ).then(() => {
            throw Error(
              "timed out at " +
                phase +
                " waiting for stations " +
                [...Array(stations).keys()].filter((i) => i >= first && !replies.has(i)),
            );
          }),
        ]);
        waiting = undefined;
        const peers = [...replies.values()];
        for (const peer of peers) if (peer.res.destroyed) peer.passed = false;
        passed = peers.every((p) => p.passed);
        if (!failure && passed) {
          try {
            if (observer && phase === "finished") {
              for (const [id, reply] of replies) {
                assert.equal(reply.report?.peers, controller.seats(id), "wrong station seat count");
              }
            }
            const reports = peers.map((p) => p.report);
            if (!observer) reports.unshift(report);
            summary = aggregate(reports);
          } catch (error) {
            failure = error;
          }
        }
        await Promise.all(
          peers
            .filter((p) => !p.res.destroyed)
            .map(({ res }) => {
              const sent = once(res, "finish");
              res.writeHead(failure || !passed ? 412 : 204, { Connection: "close" }).end();
              return sent;
            }),
        );
      } else {
        const response = await rendezvous("http://" + host + ":" + port + path + phase, {
          "X-RTP-Station": String(index),
          "X-RTP-Result": failure ? "fail" : "pass",
          "X-RTP-Counters": JSON.stringify(report),
        });
        if (![204, 412].includes(response.status))
          throw Error("incompatible or duplicate load station");
        passed = response.status === 204;
      }
      if (!passed) throw Error("peer failed its load checks at " + phase);
      if (failure) throw failure;
      return phase === "finished" ? summary : value;
    } catch (error) {
      if (observer && controller.onFailure) {
        const failedStations = [],
          missingReports = [];
        for (let id = 0; id < stations; id++) {
          const reply = replies.get(id);
          if (!reportsById.has(id)) missingReports.push(id);
          if (
            !reply?.passed ||
            (phase === "finished" && reply.report?.peers !== controller.seats(id))
          ) {
            failedStations.push(id);
          }
        }
        controller.onFailure({
          phase,
          failedStations,
          missingReports,
          totals: aggregate([...reportsById.values()]),
        });
      }
      throw failure ?? error;
    }
  }
  try {
    if (align) await run("start", () => (observer ? connect(server.address().port) : undefined));
    const ready = await run("ready", () =>
      observer ? undefined : connect(server?.address().port),
    );
    if (!controller) return await run("finished", () => measure(ready));
    // The gateways must remain available for all DELETEs after the last
    // audio sample. A hangup failure invalidates the controller result too.
    let result, failure;
    try {
      result = await run("finished", (publish) => measure(ready, publish));
    } catch (error) {
      failure = error;
    }
    try {
      await run("released", () => (observer ? undefined : controller.release()));
    } catch (error) {
      failure ??= error;
    }
    if (failure) throw failure;
    return result;
  } finally {
    server?.close();
    server?.closeAllConnections();
  }
}
