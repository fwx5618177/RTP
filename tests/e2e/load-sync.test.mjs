import test from "node:test";
import assert from "node:assert/strict";
import { setTimeout as delay } from "node:timers/promises";
import { pairedRound, receiverProfile } from "./load-sync.mjs";

test("failed local rounds report every available final sample without counting missing stations", async () => {
  const { localFailure } = await import("./load-sync.mjs");
  const sample = {
    peers: 2, lost: 1, received: 500, samples: 98, weakToneSamples: 1,
    maxConsecutiveWeak: 1, maxAudioStallMs: 250, maxAudioStallEndMs: 470,
    maxJitterMs: 12, maxSilenceMs: 40, minPacketsPerSecond: 48,
    token: "omit",
  };
  const reports = new Map([[0, sample], [2, {...sample, maxAudioStallMs: 105, maxAudioStallEndMs: 820}]]);
  const info = localFailure(4, reports);
  assert.deepEqual(info.missingReports, [1, 3]);
  assert.equal(info.totals.peers, 4);
  assert.equal(info.totals.lost, 2);
  assert.equal(info.totals.maxAudioStallMs, 250);
  assert.equal(info.totals.maxAudioStallEndMs, 470);
  assert.equal(info.totals.token, undefined);
  assert.equal(localFailure(2, new Map()).totals, null);
});

for (const early of [0, 1]) {
  test("side " + early + " waits before sampling and before hanging up", async () => {
    const ready = [],
      finished = [];
    const connect = async (side) => {
      if (side !== early) await delay(80);
      ready.push(side);
      return side;
    };
    const measure = async (side) => {
      assert.equal(ready.length, 2);
      if (side !== early) await delay(80);
      finished.push(side);
    };
    let peer;
    await pairedRound(
      0,
      0,
      "case",
      (port) => {
        peer = pairedRound(1, port, "case", () => connect(1), measure).then(() =>
          assert.equal(finished.length, 2),
        );
        return connect(0);
      },
      measure,
    );
    assert.equal(finished.length, 2);
    await peer;
    assert.deepEqual(finished.sort(), [0, 1]);
  });
}

for (const stage of ["ready", "finished"]) {
  for (const failed of [0, 1]) {
    test("side " + failed + " propagates its " + stage + " failure", async () => {
      let measurements = 0;
      const step = (side, name) => {
        if (name === "finished") measurements++;
        if (side === failed && name === stage) throw Error("local failure");
      };
      const failure = (side) => (side === failed ? /local failure/ : /peer failed/);
      let peer;
      await assert.rejects(
        pairedRound(
          0,
          0,
          "case",
          (port) => {
            peer = assert.rejects(
              pairedRound(
                1,
                port,
                "case",
                () => step(1, "ready"),
                () => step(1, "finished"),
              ),
              failure(1),
            );
            step(0, "ready");
          },
          () => step(0, "finished"),
        ),
        failure(0),
      );
      await peer;
      assert.equal(measurements, stage === "ready" ? 0 : 2);
    });
  }
}

test("2500 rooms map to 40 pairs with contiguous, disjoint room ranges", async () => {
  const { partition } = await import("./load-sync.mjs");
  const ranges = Array.from({ length: 40 }, (_, i) => partition(30000, 2500, 40, i));
  assert.deepEqual(
    ranges.flatMap(({ first, rooms }) => Array.from({ length: rooms }, (_, i) => first + i)),
    Array.from({ length: 2500 }, (_, i) => 30000 + i),
  );
  assert.ok(ranges.every((range) => range.rooms <= 64));
  for (const args of [
    [1, 65, 1, 0],
    [1, 1, 2, 0],
    [65535, 2, 1, 0],
    [1, 40, 2, 2],
  ])
    assert.throws(() => partition(...args));
});

test("independent pairs sample concurrently and report all streams", async () => {
  const ready = new Set(),
    done = new Set();
  const peers = [];
  const connect = async (index) => {
    if (index === 3) await delay(150);
    ready.add(index);
    return index;
  };
  const measure = async (index) => {
    assert.equal(ready.size, 4);
    if (index === 1) await delay(120);
    done.add(index);
    return {
      peers: index + 1,
      lost: 1,
      received: 100,
      samples: 100,
      weakToneSamples: 0,
      minPacketsPerSecond: 50 - index,
      maxConsecutiveWeak: 0,
      maxAudioStallMs: index,
      maxJitterMs: 1,
      maxSilenceMs: index,
    };
  };
  const result = await pairedRound(
    0,
    0,
    "many",
    (port) => {
      for (let i = 1; i < 4; i++)
        peers.push(
          pairedRound(i, port, "many", () => connect(i), measure, 4).then(() =>
            assert.equal(done.size, 4),
          ),
        );
      return connect(0);
    },
    measure,
    4,
  );
  await Promise.all(peers);
  assert.equal(result.peers, 10);
  assert.equal(result.received, 400);
  assert.equal(result.minPacketsPerSecond, 47);
  assert.equal(result.maxAudioStallMs, 3);
});

test("a failing third worker fails all four workers without sampling", async () => {
  const peers = [];
  let samples = 0;
  const measure = () => {
    samples++;
  };
  const leader = pairedRound(
    0,
    0,
    "failmany",
    (port) => {
      for (let i = 1; i < 4; i++)
        peers.push(
          assert.rejects(
            pairedRound(
              i,
              port,
              "failmany",
              () => {
                if (i === 2) throw Error("microphone failed");
              },
              measure,
              4,
            ),
            i === 2 ? /microphone failed/ : /peer failed/,
          ),
        );
    },
    measure,
    4,
  );
  await assert.rejects(leader, /peer failed/);
  await Promise.all(peers);
  assert.equal(samples, 0);
});

test("render quantum meter measures missing input across blocks and resets per round", async () => {
  const { meter } = await import("./silence.mjs");
  const observations = [];
  class Processor {
    port = { postMessage: (data) => observations.push(data) };
  }
  const Meter = meter(Processor, 48000);
  const microphone = new Meter();
  const pcm = new Float32Array(128);
  const process = () => microphone.process([[pcm]], [[new Float32Array(128)]]);
  microphone.port.onmessage({ data: "start" });
  for (let n = 0; n < 15; n++) process();
  pcm.fill(0.02);
  process();
  for (let i = 0; i < 12; i++) microphone.process([[]], [[pcm]]);
  microphone.port.onmessage({ data: "stop" });
  assert.equal(observations.at(-1).maxSilenceMs, 40);
  assert.equal(observations.at(-1).samples, 28 * 128);
  microphone.port.onmessage({ data: "start" });
  process();
  microphone.port.onmessage({ data: "stop" });
  assert.equal(observations.at(-1).maxSilenceMs, 0);
});

test("only native drivers accept day-long measurements", async () => {
  const { validDuration } = await import("./load-sync.mjs");
  assert.equal(validDuration(true, 86400), true);
  assert.equal(validDuration(true, 86401), false);
  assert.equal(validDuration(false, 601), false);
  assert.equal(validDuration(false, 600), true);
  assert.equal(validDuration(true, 4), false);
  assert.equal(validDuration(true, 4, 2), true);
  assert.equal(validDuration(true, 8.5), false);
});

for (const failure of ["none", "partition", "count", "station", "quality", "release"]) {
  test(
    "separate fault controller waits for every load station, failure=" + failure,
    { timeout: 4000 },
    async () => {
      const { coordinatedRound } = await import("./load-sync.mjs");
      const { promise, resolve } = Promise.withResolvers();
      const failures = [];
      const config = {
        onFailure: (sample) => failures.push(sample),
        driver: "native",
        base: 30000,
        rooms: 3,
        shards: 2,
        seconds: 9,
        expected: "127.0.0.1",
        silence: 100,
      };
      const ready = new Set(),
        released = new Set();
      const controller = coordinatedRound(null, 0, config, resolve, () => {
        assert.equal(ready.size, 4);
        if (failure === "partition") throw Error("partition refused");
      });
      const port = await Promise.race([promise, controller]);
      const tasks = [0, 1, 2, 3].map((index) =>
        coordinatedRound(
          index,
          port,
          config,
          async () => {
            if (index === 3) await delay(30);
            ready.add(index);
          },
          (_, publish) => {
            if (failure === "station" && index === 2) throw Error("decoder failed");
            const report = {
              peers: failure === "count" ? 3 : index < 2 ? 2 : 4,
              lost: 0,
              received: 100,
              samples: 1300,
              weakToneSamples: 0,
              minPacketsPerSecond: 49,
              maxConsecutiveWeak: 0,
              maxAudioStallMs: index,
              maxAudioStallEndMs: 300 - 20 * index,
              maxWireStallMs: 4 - index,
              maxWireStallEndMs: 50 + index,
              maxSendStallMs: index === 2 ? 7 : index,
              maxSendStallEndMs: 100 + index,
              maxThreadStallMs: index === 1 ? 8 : index,
              maxThreadStallEndMs: 200 + index,
              maxRuntimeStallMs: index === 0 ? 6 : index,
              maxRuntimeStallEndMs: 300 + index,
              maxJitterMs: 1,
              maxSilenceMs: failure === "quality" && index === 1 ? 160 : 0,
              privateData: "local-only",
            };
            if (report.maxSilenceMs > 100) {
              publish(report);
              throw Error("audio limit exceeded");
            }
            return report;
          },
          async () => {
            if (index === 0) await delay(35);
            if (failure === "release" && index === 0) throw Error("hangup failed");
            released.add(index);
          },
        ),
      );
      const results = await Promise.allSettled([controller, ...tasks]);
      assert.equal(released.size, failure === "release" ? 3 : 4);
      assert.ok(
        results.every(({ status }) => status === (failure === "none" ? "fulfilled" : "rejected")),
      );
      if (failure === "none") {
        assert.deepEqual(failures, []);
        assert.equal(results[0].value.peers, 12);
        assert.equal(results[0].value.received, 400);
        assert.equal(results[0].value.maxAudioStallMs, 3);
        assert.equal(results[0].value.maxAudioStallEndMs, 240);
        assert.equal(results[0].value.maxWireStallEndMs, 50);
        assert.equal(results[0].value.maxSendStallEndMs, 102);
        assert.equal(results[0].value.maxThreadStallMs, 8);
        assert.equal(results[0].value.maxThreadStallEndMs, 201);
        assert.equal(results[0].value.maxRuntimeStallMs, 6);
        assert.equal(results[0].value.maxRuntimeStallEndMs, 300);
      } else {
        assert.match(results[0].reason.message, /partition refused|seat count|peer failed/);
        assert.equal(failures.length, 1);
        const [sample] = failures;
        assert.equal(sample.phase, failure === "release" ? "released" : "finished");
        assert.equal(sample.totals.received, failure === "station" ? 300 : 400);
        assert.equal(sample.totals.maxSilenceMs, failure === "quality" ? 160 : 0);
        assert.equal(sample.totals.maxAudioStallEndMs, 240);
        assert.equal(sample.totals.maxSendStallEndMs, failure === "station" ? 103 : 102);
        assert.deepEqual(sample.missingReports, failure === "station" ? [2] : []);
        const failed = { release: [0], quality: [1], station: [2], count: [0, 1, 2, 3] };
        assert.deepEqual(sample.failedStations, failed[failure] ?? []);
        assert.ok(!JSON.stringify(sample).includes("local-only"));
      }
    },
  );
}

test("bounded audio ordering is an explicit native receiver option", () => {
  assert.equal(receiverProfile(true), "default");
  assert.equal(receiverProfile(true, "gateway"), "gateway");
  assert.throws(() => receiverProfile(false, "gateway"), /native only/);
  assert.throws(() => receiverProfile(true, "invalid"), /RTP_LOAD_REORDER/);
});
