// Real local or cross-host WebRTC, with independent peer connections and Opus encoders.
// Four senders per room, two gateways, one shared RTM3/TLS mixer.
import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { coordinatedRound, pairedRound, partition } from "./load-sync.mjs";
import { source as worklet } from "./silence.mjs";
import { launchFirefox } from "./firefox.mjs";
import { randomBytes } from "node:crypto";
import { issueCertificates } from "./media-tls.mjs";

const totalRooms = Number(process.argv[2] ?? 2);
const shards = Number(process.env.RTP_LOAD_SHARDS ?? 1);
const shard = Number(process.env.RTP_LOAD_SHARD ?? 0);
const base = Number(process.env.RTP_LOAD_FIRST_ROOM ?? 30000);
const { first, rooms } = partition(base, totalRooms, shards, shard);
const rounds = Number(process.env.RTP_LOAD_ROUNDS ?? 1);
assert.ok(Number.isInteger(rounds) && rounds >= 1 && rounds <= 100, "rounds must be 1..100");
const seconds = Number(process.argv[3] ?? 5);
assert.ok(Number.isInteger(rooms) && rooms >= 1 && rooms <= 64, "rooms must be 1..64");
assert.ok(Number.isInteger(seconds) && seconds >= 2 && seconds <= 600, "seconds must be 2..600");
const workers = Number(process.env.RTP_LOAD_WORKERS ?? Math.ceil(rooms / 12));

assert.ok(Number.isInteger(first) && first > 0 && first + rooms <= 65536, "invalid room range");
assert.ok(
  Number.isInteger(workers) && workers >= 1 && workers <= Math.min(rooms, 8),
  "invalid Firefox worker count",
);
const external = process.env.RTP_LOAD_ORIGINS !== undefined;
const fault = process.env.RTP_LOAD_FAILOVER ?? "0";
assert.ok(["0", "1", "up", "down"].includes(fault), "invalid RTP_LOAD_FAILOVER mode");
const failover = fault !== "0";
assert.ok(
  !failover || (!external && rounds === 1 && seconds >= 5),
  "failover requires local test mixers, one round and at least five seconds",
);
const split = process.env.RTP_LOAD_SIDE;
assert.ok(
  split === undefined || (external && ["0", "1"].includes(split)),
  "RTP_LOAD_SIDE needs external gateway index 0 or 1",
);
const syncPort = Number(process.env.RTP_LOAD_SYNC_PORT ?? 0);
assert.ok(
  process.env.RTP_LOAD_SYNC_PORT === undefined ||
    (split !== undefined && Number.isInteger(syncPort) && syncPort > 0 && syncPort <= 65535),
  "RTP_LOAD_SYNC_PORT requires split workers and a valid loopback port",
);
assert.ok(
  shards === 1 || (syncPort && split !== undefined),
  "multiple shards require RTP_LOAD_SIDE and RTP_LOAD_SYNC_PORT",
);
const sides = split === undefined ? [0, 1] : [Number(split)];
const count = Number(process.env.RTP_LOAD_SIDE0_PEERS ?? 2);
assert.ok(
  [1, 2, 3].includes(count) && (count === 2 || split !== undefined),
  "a 1:3 or 3:1 split requires RTP_LOAD_SIDE on both hosts",
);
const silenceLimit = Number(process.env.RTP_LOAD_MAX_SILENCE_MS ?? 100);
assert.ok(Number.isFinite(silenceLimit) && silenceLimit >= 0, "invalid silence limit");
const speakers = [[0, 1, 2, 3].slice(0, count), [0, 1, 2, 3].slice(count)];
// Launch Firefox before the shared start time. Provisioning a slower host
// must not consume the other host's ICE and audio readiness window.
const startAt = process.env.RTP_LOAD_START_AT;
if (startAt !== undefined) {
  assert.ok(
    external &&
      /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{3})?Z$/.test(startAt) &&
      Number.isFinite(Date.parse(startAt)),
    "RTP_LOAD_START_AT needs an external cluster and UTC timestamp",
  );
}
const rampMs = Number(process.env.RTP_LOAD_RAMP_MS ?? (external ? 500 : 0));
assert.ok(Number.isInteger(rampMs) && rampMs >= 0 && rampMs <= 5000, "invalid room ramp interval");
const origins = [];
if (external) {
  for (const input of process.env.RTP_LOAD_ORIGINS.split(",")) {
    const url = new URL(input.trim());
    assert.ok(
      url.href === url.origin + "/" &&
        (url.protocol === "https:" ||
          (url.protocol === "http:" && ["127.0.0.1", "localhost"].includes(url.hostname))),
      "use HTTPS or a local signaling tunnel",
    );
    origins.push(url.origin);
  }
  assert.ok(
    origins.length === 2 && origins[0] !== origins[1],
    "supply two distinct test gateway origins",
  );
}
const token = external ? process.env.RTP_LOAD_TOKEN : randomBytes(24).toString("hex");
assert.ok(token?.trim(), "set RTP_LOAD_TOKEN for your test cluster");
const expected = process.env.RTP_LOAD_EXPECT_IP;
const controller = process.env.RTP_LOAD_COORDINATOR;
assert.ok(
  controller === undefined ||
    (controller === "firefox" && syncPort && expected && count === 2 && rounds === 1),
  "a separate Firefox controller requires synchronized 2:2 stations and one round",
);
const expectedPorts = process.env.RTP_LOAD_EXPECT_PORTS?.split(",").map(Number);
if (expectedPorts)
  assert.ok(
    external &&
      expectedPorts.length === 2 &&
      expectedPorts.every((p) => Number.isInteger(p) && p > 0 && p <= 65535),
    "expect one UDP port per external gateway",
  );
const relay = process.env.RTP_LOAD_RELAY === "1";
assert.ok(!relay || external, "relay mode needs an external gateway with TURN");
const browsers = [],
  pages = [],
  bridges = [];
let work, mixer, spare, proxy, profile;

async function disrupt() {
  const { capacity } = await import("./media-lab.mjs");
  const seats = rooms * 4;
  assert.equal((await capacity(mixer, profile))[0], seats, "missing primary seats");
  assert.equal((await capacity(spare, profile))[0], seats, "missing standby seats");
  if (proxy) proxy.partitionAll(fault, rooms * 2);
  else await mixer.stop("SIGKILL");
  // Check the engines directly, bypassing the simulated partition.
  // A blackholed standby connection also has to expire.
  await delay(700);
  if (proxy) assert.equal((await capacity(mixer, profile))[0], 0, "isolated seats still in use");
  assert.equal((await capacity(spare, profile))[0], seats, "lost seats after failover");
}

async function prepare({
  rooms,
  first,
  side,
  speakers,
  token,
  worker,
  workers,
  rampMs,
  relay,
  worklet,
}) {
  // Keep the worker clock alive between batches. Each call still gets a
  // fresh microphone, encoder, ICE transport and receiving analyser.
  const audio = (window.loadAudio ??= new AudioContext());
  await Promise.race([
    audio.resume(),
    new Promise((_, fail) =>
      setTimeout(() => fail(Error("Firefox audio did not start, check the audio backend")), 5000),
    ),
  ]);
  const headers = { Authorization: "Bearer " + token, "Content-Type": "application/json" };
  if (!window.silenceInstalled) {
    const url = URL.createObjectURL(new Blob([worklet], { type: "text/javascript" }));
    try {
      await audio.audioWorklet.addModule(url);
    } finally {
      URL.revokeObjectURL(url);
    }
    window.silenceInstalled = true;
  }
  const peers = [];
  window.silence = (phase) =>
    Promise.all(
      peers.map(
        ({ probe }) =>
          new Promise((resolve, reject) => {
            const timer = setTimeout(() => reject(Error("render meter timeout")), 3000);
            probe.port.onmessage = ({ data }) => {
              clearTimeout(timer);
              resolve(data);
            };
            probe.port.postMessage(phase);
          }),
      ),
    );
  let config = {};
  if (relay) {
    const ice = await fetch("/api/ice", { headers, redirect: "error" });
    if (!ice.ok) throw Error("ICE configuration unavailable");
    const { iceServers } = await ice.json();
    if (!iceServers.some((server) => /^turns?:/.test(server.urls)))
      throw Error("No TURN server configured");
    config = { iceServers, iceTransportPolicy: "relay" };
  }
  const frequency = (room, speaker) => 400 + speaker * 380 + (room % 12) * 26;
  async function dial(room, index) {
    // Check every speaker on the opposite gateway at least once. With
    // asymmetric workers the lone listener must hear all three tones.
    const others = speakers[1 - side];
    const targets = speakers[side].length === 1 ? others : [others[index % others.length]];
    const pc = new RTCPeerConnection(config);
    const started = performance.now();
    const failures = [];
    pc.onicecandidateerror = (e) => failures.push(e.errorCode);
    const mic = audio.createMediaStreamDestination();
    const gain = audio.createGain();
    gain.gain.value = 0.18;
    const tone = audio.createOscillator();
    tone.frequency.value = frequency(first + room, index);
    tone.connect(gain).connect(mic);
    tone.start();
    pc.addTrack(mic.stream.getAudioTracks()[0], mic.stream);
    const meter = audio.createAnalyser();
    meter.fftSize = 4096;
    meter.smoothingTimeConstant = 0;
    const bins = new Float32Array(meter.frequencyBinCount);
    const probe = new AudioWorkletNode(audio, "silence");
    probe.connect(audio.destination);
    let source;
    pc.ontrack = (e) => {
      source = audio.createMediaStreamSource(new MediaStream([e.track]));
      source.connect(meter);
      source.connect(probe);
    };
    const path = "/api/rooms/" + (first + room) + "/webrtc";
    await pc.setLocalDescription(await pc.createOffer());
    const response = await fetch(path, {
      redirect: "error",
      method: "POST",
      headers,
      body: JSON.stringify(pc.localDescription),
    });
    if (!response.ok) throw Error("admission returned " + response.status);
    const { sdp, id } = await response.json();
    const peer = {
      pc,
      room: first + room,
      index,
      stop() {
        tone.stop();
        tone.disconnect();
        gain.disconnect();
        source?.disconnect();
        probe.disconnect();
        probe.port.close();
        for (const sender of pc.getSenders()) sender.track?.stop();
        pc.close();
      },
      failures,
      meter,
      probe,
      bins,
      path: path + "/" + id,
      target: targets.map((id) => frequency(first + room, id)),
      connectedMs: null,
    };
    peers.push(peer);
    pc.onconnectionstatechange = () => {
      if (pc.connectionState === "connected")
        peer.connectedMs ??= Math.round(performance.now() - started);
    };
    await pc.setRemoteDescription({ type: "answer", sdp });
  }
  // Collect extra evidence only on a weak window. The nearby spectrum
  // and total level are diagnostics, never substitutes for the tone check.
  const waveform = new Float32Array(4096);
  function inspectDip(meter, bins, target) {
    const binHz = audio.sampleRate / meter.fftSize;
    const peaks = target.map((hz) => {
      let best = Math.round(hz / binHz);
      for (let i = Math.ceil((hz - 100) / binHz); i * binHz <= hz + 100; i++) {
        if (bins[i] > bins[best]) best = i;
      }
      return { hz: Math.round(best * binHz), db: bins[best] };
    });
    meter.getFloatTimeDomainData(waveform);
    let energy = 0;
    for (const sample of waveform) energy += sample * sample;
    return { peaks, rms: Math.sqrt(energy / waveform.length) };
  }
  window.sample = async (previous, round) =>
    Promise.all(
      peers.map(async ({ pc, room, index, failures, meter, bins, target, connectedMs }, i) => {
        meter.getFloatFrequencyData(bins);
        const levels = target.map((hz) => {
          const peak = Math.round((hz * meter.fftSize) / audio.sampleRate);
          return Math.max(bins[peak - 1], bins[peak], bins[peak + 1]);
        });
        const db = Math.min(...levels);
        // Keep measuring every decoded tone every 100ms. Distribute
        // getStats over five windows to avoid a synchronized cross-process
        // stats burst. On a dip or connection change refresh immediately.
        const last = previous?.[i];
        if (last && (round + i) % 5 && db > -45 && pc.connectionState === "connected") {
          return {
            ...last,
            db,
            levels,
            heard: true,
            dip: undefined,
            audioTime: audio.currentTime,
            time: performance.now(),
          };
        }
        const stats = await pc.getStats();
        const entries = [...stats.values()];
        const pair = entries.find(
          (s) =>
            s.type === "candidate-pair" && (s.selected || s.nominated) && s.state === "succeeded",
        );
        const remote = stats.get(pair?.remoteCandidateId);
        const incoming = entries.find((s) => s.type === "inbound-rtp");
        const outgoing = entries.find((s) => s.type === "outbound-rtp");
        return {
          room,
          index,
          diagnostics:
            pc.connectionState === "connected"
              ? undefined
              : [
                  pc.iceConnectionState,
                  pc.iceGatheringState,
                  failures,
                  entries.filter((s) => s.type === "local-candidate").map((s) => s.candidateType),
                ],
          candidate: stats.get(pair?.localCandidateId)?.candidateType ?? null,
          side,
          connectedMs,
          statsTime: performance.now(),
          port: remote?.port ?? null,
          remote: remote?.address ?? remote?.ip ?? null,
          connected: pc.connectionState === "connected",
          opus: stats.get(incoming?.codecId)?.mimeType?.toLowerCase() === "audio/opus",
          target,
          db,
          levels,
          dip: db > -45 ? undefined : inspectDip(meter, bins, target),
          concealed: incoming?.concealedSamples,
          inserted: incoming?.insertedSamplesForDeceleration,
          removed: incoming?.removedSamplesForAcceleration,
          heard: db > -45,
          sent: outgoing?.packetsSent ?? 0,
          received: incoming?.packetsReceived ?? 0,
          lost: incoming?.packetsLost ?? 0,
          jitter: (incoming?.jitter ?? 0) * 1000,
          audioTime: audio.currentTime,
          time: performance.now(),
        };
      }),
    );
  window.release = async () => {
    window.release = undefined;
    window.sample = undefined;
    window.silence = undefined;
    const results = await Promise.allSettled(
      peers.splice(0).map(async ({ stop, path }) => {
        stop();
        const response = await fetch(path, { method: "DELETE", headers, redirect: "error" });
        if (!response.ok && response.status !== 404)
          throw Error("release returned " + response.status);
      }),
    );
    for (const result of results) if (result.status === "rejected") throw result.reason;
  };
  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  if (rampMs) await wait(worker * rampMs);
  for (let r = 0; r < rooms; r++) {
    if (r && rampMs) await wait(workers * rampMs);
    await Promise.all(speakers[side].map((index) => dial(r, index)));
  }
}

// Sample independently inside each Firefox page. Only the initial ICE
// selection and one summary per page need to cross WebDriver BiDi.
async function observe({ seconds, expected, expectedPorts, relay }) {
  // A split worker can spend seconds waiting for its peer. Exclude
  // that time and its packets from all measurement deltas.
  await window.silence("start");
  const start = await window.sample();
  const consecutive = start.map(() => 0);
  const history = start.map(() => []);
  const until = performance.now() + seconds * 1000;
  let previous = start;
  let round = 0,
    final = false;
  let samples = 0,
    maxSampleGapMs = 0,
    maxAudioStallMs = 0,
    weakToneSamples = 0;
  let maxConsecutiveWeak = 0,
    maxJitterMs = 0,
    worstDip = null;
  do {
    await new Promise((resolve) => setTimeout(resolve, 100));
    final = performance.now() >= until;
    const current = await window.sample(final ? undefined : previous, ++round);
    if (current.length !== start.length) throw Error("peer count changed during measurement");
    for (const [i, state] of current.entries()) {
      if (
        !state.connected ||
        !state.opus ||
        (expected && state.remote !== expected) ||
        (expectedPorts && state.port !== expectedPorts[state.side]) ||
        (relay && state.candidate !== "relay")
      )
        throw Error("Opus connection or ICE path changed " + JSON.stringify(state));
      const last = previous[i];
      const gap = state.time - last.time;
      const clock = (state.audioTime - last.audioTime) * 1000;
      maxSampleGapMs = Math.max(maxSampleGapMs, gap);
      maxAudioStallMs = Math.max(maxAudioStallMs, gap - clock);
      maxJitterMs = Math.max(maxJitterMs, state.jitter);
      samples++;
      // A single FFT window can dip as the receiver resamples Opus.
      // Count every dip and keep consecutive windows per listener.
      consecutive[i] = state.heard ? 0 : consecutive[i] + 1;
      if (state.heard) {
        history[i].length = 0;
      } else {
        weakToneSamples++;
        const sample = {
          ...state.dip,
          db: state.db,
          levels: state.levels,
          concealed: state.concealed === undefined ? null : state.concealed - last.concealed,
          inserted: state.inserted === undefined ? null : state.inserted - last.inserted,
          removed: state.removed === undefined ? null : state.removed - last.removed,
          sinceMs: Math.round(state.time - start[i].time),
          intervalMs: Math.round(gap),
          statsIntervalMs: Math.round(state.statsTime - last.statsTime),
          audioMs: Math.round(clock),
          sent: state.sent - last.sent,
          received: state.received - last.received,
          lost: state.lost - last.lost,
        };
        if (history[i].length === 4) history[i].shift();
        history[i].push(sample);
        if (consecutive[i] > maxConsecutiveWeak) {
          maxConsecutiveWeak = consecutive[i];
          worstDip = {
            room: state.room,
            listener: state.index,
            target: state.target,
            ...sample,
            // BiDi serializes repeated objects as references. Keep the
            // last window independent of the summary's levels and peaks.
            windows: structuredClone(history[i]),
          };
        }
      }
    }
    previous = current;
  } while (!final);
  const quanta = await window.silence("stop");
  if (quanta.some((q) => q.samples < seconds * window.loadAudio.sampleRate * 0.9))
    throw Error("audio thread did not render the measurement window");
  const maxSilenceMs = Math.max(...quanta.map((q) => q.maxSilenceMs));
  const deltas = (key) => previous.map((s, i) => s[key] - start[i][key]);
  const elapsed = deltas("time");
  const rate = (key) => deltas(key).map((delta, i) => (1000 * delta) / elapsed[i]);
  const tx = rate("sent"),
    rx = rate("received");
  return {
    samples,
    weakToneSamples,
    maxConsecutiveWeak,
    worstDip,
    maxJitterMs,
    maxSampleGapMs,
    maxSilenceMs,
    maxAudioStallMs,
    minAudioClockRate: Math.min(...rate("audioTime")),
    minSentPerSecond: Math.min(...tx),
    minReceivedPerSecond: Math.min(...rx),
    totalRate: tx.reduce((sum, sent, i) => sum + Math.min(sent, rx[i]), 0),
    lost: deltas("lost").reduce((sum, count) => sum + Math.max(0, count), 0),
    received: deltas("received").reduce((sum, count) => sum + count, 0),
  };
}

async function connectRound(number) {
  const started = performance.now();
  await Promise.all(pages.map(({ page, ...args }) => page.evaluate(prepare, { ...args, token })));
  const deadline = Date.now() + 15000;
  let start;
  do {
    await delay(250);
    start = (
      await Promise.all(pages.map(({ page }) => page.evaluate(() => window.sample())))
    ).flat();
    if (start.every((s) => s.connected && s.opus && s.heard)) break;
  } while (Date.now() < deadline);
  assert.equal(
    start.length,
    sides.reduce((n, side) => n + speakers[side].length * rooms, 0),
  );
  const connected = start.filter((s) => s.connected).length;
  console.log(
    JSON.stringify({
      round: number,
      readyMs: Math.round(performance.now() - started),
      requested: start.length,
      connected,
      withAudio: start.filter((s) => s.heard).length,
      workers,
      rampMs,
    }),
  );
  const ports = sides.map((side) => [
    ...new Set(start.filter((s) => s.side === side).map((s) => s.port)),
  ]);
  const endpoints = [...new Set(start.map((s) => s.remote))];
  const candidates = [...new Set(start.map((s) => s.candidate))];
  const cold = start.filter((s) => !s.connected || !s.opus || !s.heard);
  assert.equal(cold.length, 0, "streams not ready " + JSON.stringify(cold.slice(0, 3)));
  if (!external)
    for (const selected of ports) {
      assert.ok(
        selected.length === 1 && selected[0] > 0,
        "each gateway should share a single UDP port",
      );
    }
  if (expectedPorts)
    assert.deepEqual(
      ports,
      sides.map((side) => [expectedPorts[side]]),
      "unexpected selected UDP port",
    );
  if (expected) assert.deepEqual(endpoints, [expected], "unexpected selected ICE endpoint");
  if (relay) assert.deepEqual(candidates, ["relay"], "TURN relay not in use");
  return { number, start, ports, endpoints, candidates };
}

async function measureRound({ number, start, ports, endpoints, candidates }, publish) {
  console.log(JSON.stringify({ round: number, measuring: true, sides }));
  const measurement = Promise.all(
    pages.map(({ page }) => page.evaluate(observe, { seconds, expected, expectedPorts, relay })),
  );
  const [reports] = await Promise.all([
    measurement,
    failover ? delay(500 * seconds, undefined, { ref: false }).then(disrupt) : undefined,
  ]);
  const sum = (key) => reports.reduce((total, s) => total + s[key], 0);
  const min = (key) => Math.min(...reports.map((s) => s[key]));
  const max = (key) => Math.max(...reports.map((s) => s[key]));
  const maxConsecutiveWeak = max("maxConsecutiveWeak");
  const minPacketsPerSecond = Math.min(min("minSentPerSecond"), min("minReceivedPerSecond"));
  const samples = sum("samples"),
    weakToneSamples = sum("weakToneSamples");
  const loss = sum("lost"),
    received = sum("received");
  const report = {
    shard,
    shards,
    rooms,
    workers,
    first,
    round: number,
    sides,
    peersPerSide: speakers.map((ids) => ids.length),
    endpoints,
    ports: ports.map((values) => (values.length === 1 ? values[0] : null)),
    connectP95Ms: start.map((s) => s.connectedMs).sort((a, b) => a - b)[
      Math.ceil(start.length * 0.95) - 1
    ],
    candidates,
    peers: start.length,
    seconds,
    localFaultInjected: failover,
    localFault: fault === "1" ? "kill" : proxy ? fault : undefined,
    minAudioClockRate: min("minAudioClockRate"),
    minSentPerSecond: min("minSentPerSecond"),
    minReceivedPerSecond: min("minReceivedPerSecond"),
    minPacketsPerSecond,
    meanPacketsPerSecond: sum("totalRate") / start.length,
    maxSampleGapMs: max("maxSampleGapMs"),
    maxSilenceMs: max("maxSilenceMs"),
    maxAudioStallMs: max("maxAudioStallMs"),
    worstDip: reports.find((s) => s.maxConsecutiveWeak === maxConsecutiveWeak).worstDip,
    lost: loss,
    received,
    maxJitterMs: max("maxJitterMs"),
    samples,
    weakToneSamples,
    maxConsecutiveWeak,
  };
  console.log(JSON.stringify(report));
  publish?.(report);
  // Keep both sides transmitting until the other worker has measured
  // its final sample, even when an assertion below is going to fail.
  if (split !== undefined && !syncPort) await delay(3000);
  assert.ok(
    reports.every(
      (s, i) => s.samples >= seconds * 5 * pages[i].rooms * speakers[pages[i].side].length,
    ),
    "a worker sampled less than five times per second",
  );
  assert.ok(
    report.maxSilenceMs <= silenceLimit,
    "decoded audio silence exceeded " + silenceLimit + " ms",
  );
  assert.ok(maxConsecutiveWeak < 2, "a cross-gateway tone was weak in consecutive samples");
  assert.ok(weakToneSamples / samples < 0.01, "weak cross-gateway tones reached 1% of samples");
  assert.ok(minPacketsPerSecond >= 45, "a bidirectional stream fell below 45 packets/s");
  assert.ok(loss / (loss + received) < 0.01, "aggregate inbound loss reached 1%");
  return report;
}

try {
  if (!external) {
    const { startBridge, startMedia } = await import("./bridge.mjs");
    work = await mkdtemp(join(tmpdir(), "rtp-webrtc-load-"));
    const certs = issueCertificates(work);
    mixer = await startMedia(certs.engine);
    if (failover) {
      profile = certs.gateway;
      spare = await startMedia(certs.engine);
      if (fault !== "1") {
        const { link } = await import("./media-lab.mjs");
        proxy = await link(mixer.address);
      }
    }
    for (let side = 0; side < 2; ++side) {
      const bridge = await startBridge(token, {
        ...certs.gateway,
        MEDIA_ADDR: spare
          ? [proxy?.address ?? mixer.address, spare.address].join(",")
          : mixer.address,
        MEDIA_HOT_STANDBY: spare ? "1" : "0",
        RTC_PORT: "0",
      });
      bridges.push(bridge);
      origins.push(bridge.url);
    }
  }
  for (let w = 0; w < workers; w++) {
    const browser = await launchFirefox(
      !external ||
        (!relay && expected === "127.0.0.1") ||
        (relay && process.env.RTP_LOAD_TUNNEL === "1"),
      (seconds + 60) * 1000 + rooms * rampMs,
    );
    browsers.push(browser);
    const offset = Math.floor((w * rooms) / workers);
    for (const side of sides) {
      const page = await browser.newPage();
      const health = await page.goto(origins[side] + "/health");
      assert.ok(
        health?.ok() && new URL(page.url()).origin === origins[side],
        "unexpected gateway origin",
      );
      pages.push({
        page,
        side,
        speakers,
        worker: w,
        workers,
        rampMs,
        worklet,
        relay,
        first: first + offset,
        rooms: Math.floor(((w + 1) * rooms) / workers) - offset,
      });
    }
  }
  if (startAt !== undefined) {
    const remaining = Date.parse(startAt) - Date.now();
    assert.ok(remaining >= 0 && remaining <= 2 ** 31 - 1, "missed or out-of-range load start time");
    console.log(JSON.stringify({ ready: true, sides, startAt }));
    await delay(remaining);
  }
  for (let i = 1; i <= rounds; i++) {
    const release = () => Promise.all(pages.map(({ page }) => page.evaluate(() => window.release())));
    if (syncPort) {
      const key = [base, totalRooms, shards, count, seconds, rounds, i].join("-");
      const index = 2 * shard + Number(split);
      const summary = controller ? await coordinatedRound(
        index, syncPort, {
          driver: controller, base, rooms: totalRooms, shards, seconds, expected, silence: silenceLimit,
        }, () => connectRound(i), measureRound, release,
      ) : await pairedRound(
        index,
        syncPort,
        key,
        () => connectRound(i),
        measureRound,
        2 * shards,
        true,
      );
      if (index === 0 && !controller) {
        assert.equal(summary.peers, totalRooms * 4, "incomplete distributed run");
        console.log(
          JSON.stringify({
            distributed: true,
            stations: shards * 2,
            totalRooms,
            round: i,
            ...summary,
          }),
        );
      }
    } else {
      await measureRound(await connectRound(i));
    }
    if (!controller) await release();
  }
  console.log(
    external
      ? "PASS: external gateway Firefox Opus and SRTP"
      : "PASS: cross-gateway Firefox Opus and SRTP with mutual TLS on RTM3",
  );
} finally {
  await Promise.allSettled(pages.map(({ page }) => page.evaluate(() => window.release?.())));
  await Promise.allSettled(pages.map(({ page }) => page.evaluate(() => window.loadAudio?.close())));
  await Promise.allSettled(browsers.map((b) => b.close()));
  await Promise.all(bridges.map((s) => s.stop()));
  await proxy?.stop();
  await mixer?.stop();
  await spare?.stop();
  if (work) await rm(work, { recursive: true, force: true });
}
