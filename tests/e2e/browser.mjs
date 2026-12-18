// Both Firefox tabs load the bridge’s UI and exchange real WebRTC audio.
import assert from "node:assert/strict";
import { createSocket } from "node:dgram";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join as pathJoin } from "node:path";
import { once } from "node:events";
import { setTimeout as delay } from "node:timers/promises";
import { startBridge, startMedia } from "./bridge.mjs";
import { issueCertificates } from "./media-tls.mjs";
import { launchFirefox } from "./firefox.mjs";

const token = "browser-tests-local";
const recordingDir = await mkdtemp(pathJoin(tmpdir(), "rtp-recording-"));
const logDir = await mkdtemp(pathJoin(tmpdir(), "rtp-logs-"));
const certDir = await mkdtemp(pathJoin(tmpdir(), "rtp-certs-"));
const notices = [];
const hook = createServer(async (request, response) => {
  let body = "";
  for await (const chunk of request) body += chunk;
  notices.push(JSON.parse(body));
  response.writeHead(204).end();
});
let server, remote, primary, standby;
const sip = createSocket("udp4");
const media = createSocket("udp4");
let browser, timer;

async function until(label, check, timeout = 6000) {
  const end = Date.now() + timeout;
  do {
    if (await check()) return;
    await delay(50);
  } while (Date.now() < end);
  throw Error("Timed out waiting for " + label);
}

async function admin(path, method = "GET", payload, gateway = server) {
  const result = await fetch(gateway.url + "/api/" + path, {
    method,
    headers: { authorization: "Bearer " + token, "content-type": "application/json" },
    body: JSON.stringify(payload),
    signal: AbortSignal.timeout(5000),
  });
  assert.ok(result.ok, method + " " + path + " " + result.status);
  return [202, 204].includes(result.status) ? null : result.json();
}

// Replace only the microphone. Capture the real peer to inspect the negotiated codec.
function joinRoom(hz, credential) {
  const request = window.fetch.bind(window);
  window.fetch = async (...args) => {
    const result = await request(...args);
    if (String(args[0]).includes("/webrtc?") && result.ok) {
      window.proof = (await result.clone().json()).resume;
    }
    return result;
  };
  const Socket = window.WebSocket;
  window.WebSocket = class extends Socket {
    constructor(...args) {
      super(...args);
      window.roomEvents = this;
    }
  };
  const Peer = window.RTCPeerConnection;
  window.RTCPeerConnection = class extends Peer {
    constructor(config) {
      super(config);
      window.peer = this;
    }
  };
  navigator.mediaDevices.getUserMedia = async () => {
    const audio = new AudioContext();
    const tone = audio.createOscillator();
    window.tone = tone;
    tone.frequency.value = hz;
    const mic = audio.createMediaStreamDestination();
    const merger = audio.createChannelMerger(2);
    tone.connect(merger, 0, 0);
    tone.connect(merger, 0, 1);
    merger.connect(mic);
    window.merge = merger;
    tone.start();
    window.audio = audio;
    return mic.stream;
  };
  document.querySelector("#token").value = credential;
  document.querySelector("#display").value = "Tone " + hz;
  document.querySelector("#room").value = "123";
  document.querySelector("audio").muted = true;
}

async function join(hz, credential = token, target = server) {
  const page = await browser.newPage();
  page.setDefaultTimeout(8000);
  page.on("pageerror", (error) =>
    console.error("Page error:", String(error).replace(/ticket=[^\s]+/g, "ticket=[redacted]")),
  );
  const response = await page.goto(target.url);
  assert.equal(response.status(), 200);
  await page.evaluate(joinRoom, hz, credential);
  await page.click("#join");
  await until("incoming stream", () =>
    page.evaluate(
      () =>
        document.querySelector("audio").srcObject?.active &&
        peer.connectionState === "connected" &&
        window.roomEvents?.readyState === WebSocket.OPEN,
    ),
  );
  await attachMeter(page);
  return page;
}

async function attachMeter(page) {
  await page.evaluate(() => {
    const src = audio.createMediaStreamSource(document.querySelector("audio").srcObject);
    window.meter = audio.createAnalyser();
    src.connect(meter);
    const split = audio.createChannelSplitter(2);
    src.connect(split);
    window.sides = [0, 1].map((i) => {
      const monitor = audio.createAnalyser();
      split.connect(monitor, i);
      return monitor;
    });
  });
}

function hear(page, hz) {
  return until(hz + " Hz in Firefox", () =>
    page.evaluate((frequency) => {
      const bins = new Float32Array(meter.frequencyBinCount);
      meter.getFloatFrequencyData(bins);
      return bins[Math.round((frequency * meter.fftSize) / audio.sampleRate)] > -35;
    }, hz),
  );
}

async function participants(n) {
  await until(n + " room members", async () => (await admin("rooms/123")).participants === n, 2000);
}

async function phone() {
  for (const socket of [media, sip]) {
    socket.bind(0, "127.0.0.1");
    await once(socket, "listening");
  }
  function send(method, body = "") {
    const msg = [
      method + " sip:9123@localhost SIP/2.0",
      "Via: SIP/2.0/UDP 127.0.0.1:" + sip.address().port + ";branch=z9hG4bKabc",
      "From: <sip:6001@localhost>;tag=test",
      "To: <sip:9123@localhost>",
      "Call-ID: cross-test",
      "CSeq: " + (method === "BYE" ? 2 : 1) + " " + method,
      "Content-Type: application/sdp",
      "Content-Length: " + body.length,
      "",
      body,
    ].join("\r\n");
    sip.send(msg, server.sipPort, "127.0.0.1");
  }
  async function response() {
    const [data] = await once(sip, "message", { signal: AbortSignal.timeout(3000) });
    const text = data.toString();
    assert.match(text, /^SIP\/2\.0 200 /);
    return text;
  }
  send(
    "INVITE",
    "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=test\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio " +
      media.address().port +
      " RTP/AVP 0\r\n",
  );
  const answer = await response();
  const port = Number(/m=audio (\d+) RTP\/AVP 0/.exec(answer)?.[1]);
  assert.ok(port, answer);
  send("ACK");

  // A 440 Hz sine produces about 17–18 sign changes per 20 ms of PCMU.
  let seq = 0,
    received = 0;
  media.on("message", (p) => {
    let flips = 0;
    for (let i = 13; i < p.length; i++) if ((p[i] ^ p[i - 1]) & 128) flips++;
    if (flips >= 15 && flips <= 20) received++;
  });
  // Inject a 1 kHz square wave from the simulated phone.
  timer = setInterval(() => {
    const p = Buffer.alloc(172);
    p[0] = 128;
    if (seq === 12) seq += 6; // A known gap to exercise quality history and alerts.
    p.writeUInt16BE(seq, 2);
    p.writeUInt32BE(seq * 160, 4);
    p.writeUInt32BE(42, 8);
    for (let i = 12; i < p.length; i++) p[i] = i & 4 ? 0x90 : 0x10;
    seq++;
    media.send(p, port, "127.0.0.1");
  }, 20);
  return {
    hearBrowser: () => until("440 Hz at the phone", () => received >= 5),
    hangup: async () => {
      clearInterval(timer);
      send("BYE");
      assert.match(await response(), /CSeq: 2 BYE/);
    },
  };
}

try {
  hook.listen(0, "127.0.0.1");
  await once(hook, "listening");
  const certs = issueCertificates(certDir);
  primary = await startMedia({ ...certs.engine, MEDIA_RECORD_TOKEN: "test-record-credential" });
  standby = await startMedia({ ...certs.engine, MEDIA_RECORD_TOKEN: "test-record-credential" });
  // Room 123 starts on the second address.
  const engines = {
    ...certs.gateway,
    MEDIA_RECORD_TOKEN: "test-record-credential",
    RTP_RECORDING_DIR: recordingDir,
    MEDIA_ADDR: [standby.address, primary.address].join(","),
  };
  server = await startBridge(token, {
    ...engines,
    // A rolling upgrade must preserve stereo, failover and recording
    // when the second gateway still uses default RTM3.
    MEDIA_PROTOCOL: "rtm4",
    RTC_WORKERS: "2",
    RTP_LOG_DIR: logDir,
    RTP_LOG_MAX_BYTES: "700",
    RTP_ALERT_WEBHOOK: "http://127.0.0.1:" + hook.address().port,
  });
  remote = await startBridge(token, engines);
  browser = await launchFirefox();
  const page = await join(440);
  const other = await join(780, token, remote);
  await Promise.all([hear(page, 780), hear(other, 440)]);
  const codec = await page.evaluate(async () => {
    const stats = await peer.getStats();
    const inbound = [...stats.values()].find((s) => s.type === "inbound-rtp");
    return stats.get(inbound.codecId).mimeType.toLowerCase();
  });
  assert.equal(codec, "audio/opus");
  // A 7 kHz tone must survive two real Opus endpoints and both gateways.
  await other.evaluate(() => {
    tone.frequency.value = 7000;
  });
  await hear(page, 7000);
  await other.evaluate(() => {
    tone.disconnect();
    tone.frequency.value = 1500;
    tone.connect(merge, 0, 0);
    window.right = audio.createOscillator();
    right.frequency.value = 2500;
    right.connect(merge, 0, 1);
    right.start();
  });
  await until("separate stereo channels at Firefox", () =>
    page.evaluate(() => {
      const [left, right] = sides.map((monitor) => {
        const bins = new Float32Array(monitor.frequencyBinCount);
        monitor.getFloatFrequencyData(bins);
        return [1500, 2500].map(
          (hz) => bins[Math.round((hz * monitor.fftSize) / audio.sampleRate)],
        );
      });
      return left[0] > -35 && right[1] > -35 && left[0] > right[0] + 14 && right[1] > left[1] + 14;
    }),
  );
  console.log("PASS: Firefox left 1500 Hz and right 2500 Hz separated by >14 dB");
  await other.evaluate(() => {
    right.stop();
    tone.connect(merge, 0, 1);
    tone.frequency.value = 780;
  });
  await hear(page, 780);
  console.log("PASS: 7 kHz through Firefox and the full-band mixer");
  await until("second tab in roster", () =>
    page.evaluate(() => document.querySelector("#members").textContent.includes("Tone 780")),
  );
  const memberIds = async () =>
    (await admin("rooms/123/participants")).participants.map((p) => p.id).sort();
  const before = await memberIds();
  assert.equal(before.length, 2);
  // A third gateway owns only the recording. The other two race for its
  // shared files while both media endpoints keep sending new audio.
  const writer = await startBridge(token, engines);
  let interrupted;
  try {
    interrupted = await admin("recordings", "POST", { roomId: 123 }, writer);
    await delay(700);
    // Simulate a live process which lost its DB heartbeat but still owns
    // the file lock. Both peers must decline the stale recording.
    assert.ok(writer.suspend());
    await delay(2300);
    const paused = (await admin("recordings")).find(r => r.id === interrupted.id);
    assert.equal(paused.state, "running");
    assert.equal(paused.recoveries, 0);
    console.log("PASS: neither standby stole a stalled writer's live recording lock");
  } finally {
    await writer.stop("SIGKILL");
  }
  await page.evaluate(() => { window.tone.frequency.value = 620; });
  await until("exclusive recording takeover", async () => {
    const row = (await admin("recordings")).find((r) => r.id === interrupted.id);
    return row.state === "running" && row.recoveries === 1;
  });
  await delay(650);
  await admin("recordings/" + interrupted.id + "/stop", "POST");
  let recovered;
  await until("recovered WAV manifest", async () => {
    recovered = (await admin("recordings")).find((r) => r.id === interrupted.id);
    return recovered.state === "ready";
  });
  assert.equal(recovered.recoveries, 1);
  assert.equal(recovered.files.length, 3);
  assert.equal(new Set(recovered.files.map((f) => f.durationMs)).size, 1);
  assert.ok(recovered.droppedFrames > 0);
  for (const file of recovered.files) {
    const response = await fetch(remote.url + "/api/recordings/" + interrupted.id + "/" + file.name, {
      headers: { authorization: "Bearer " + token },
    });
    assert.equal(response.status, 200);
    const bytes = Buffer.from(await response.arrayBuffer());
    assert.equal(bytes.length, file.bytes);
    assert.equal(bytes.readUInt32LE(40), bytes.length - 44);
    const frames = (bytes.length - 44) / 4;
    const gap = bytes.subarray(44 + 4 * 48000, 44 + 4 * 52800);
    assert.equal(gap.length, 19200);
    assert.ok(gap.every((byte) => byte === 0), "interruption must be silent on every track");
    if (file.name === "mix.wav") {
      assert.ok(magnitude(bytes, 960, 440) > 150, "old recording was overwritten");
      assert.ok(magnitude(bytes, frames - 9600, 620) > 150, "new audio missing");
    }
  }
  assert.deepEqual(await memberIds(), before);
  await page.evaluate(() => { window.tone.frequency.value = 440; });
  await hear(other, 440);
  console.log("PASS: a killed recording gateway is replaced once, with both tones and aligned WAVs");
  // A manual stop during the crash window seals only committed audio.
  const stoppingWriter = await startBridge(token, engines);
  let stopping;
  try {
    stopping = await admin("recordings", "POST", { roomId: 123 }, stoppingWriter);
    await delay(450);
  } finally {
    await stoppingWriter.stop("SIGKILL");
  }
  const cursor = JSON.parse(await readFile(pathJoin(recordingDir, stopping.id, ".cursor"), "utf8"));
  await admin("recordings/" + stopping.id + "/stop", "POST");
  await until("seal stopped checkpoint", async () => {
    const row = (await admin("recordings")).find((r) => r.id === stopping.id);
    if (row.state !== "ready") return false;
    assert.equal(row.files.length, 3);
    assert.ok(row.files.every((file) => file.durationMs === cursor.ticks * 20));
    return true;
  });
  console.log("PASS: stop after a recording gateway crash never adds new audio");
  const live = await admin("recordings", "POST", { roomId: 123 });
  await delay(450);
  await primary.stop("SIGKILL");
  // New frequencies rule out stale audio in either browser buffer.
  await page.evaluate(() => {
    window.tone.frequency.value = 520;
  });
  await other.evaluate(() => {
    window.tone.frequency.value = 920;
  });
  await Promise.all([hear(page, 920), hear(other, 520)]);
  assert.deepEqual(await memberIds(), before);
  await delay(650);
  await admin("recordings/" + live.id + "/stop", "POST");
  let completed;
  await until("recording across media failover", async () => {
    completed = (await admin("recordings")).find((r) => r.id === live.id);
    return completed.state === "ready";
  });
  assert.equal(completed.files.length, 3);
  const mix = await fetch(server.url + "/api/recordings/" + live.id + "/mix.wav", {
    headers: { authorization: "Bearer " + token },
  });
  assert.equal(mix.status, 200);
  const audioBytes = Buffer.from(await mix.arrayBuffer());
  const frames = (audioBytes.length - 44) / 4;
  assert.ok(frames > 48000 * 0.8);
  function magnitude(audioBytes, start, hz) {
    let x = 0,
      y = 0;
    for (let i = 0; i < 9600; i++) {
      const sample = audioBytes.readInt16LE(44 + 4 * (start + i));
      const t = (i * 2 * Math.PI * hz) / 48000;
      x += sample * Math.cos(t);
      y += sample * Math.sin(t);
    }
    return Math.hypot(x, y) / 9600;
  }
  for (const hz of [440, 780]) assert.ok(magnitude(audioBytes, 960, hz) > 150, "original tone " + hz);
  for (const hz of [520, 920]) assert.ok(magnitude(audioBytes, frames - 9600, hz) > 150, "new tone " + hz);
  console.log("PASS: one recording contains old and new tones across a mixer crash");
  await page.evaluate(() => {
    window.tone.frequency.value = 440;
  });
  console.log(
    "PASS: media process killed, both WebRTC streams resumed on standby with the same members",
  );
  await other.click("#mute");
  await until("mute in roster", () =>
    page.evaluate(() => document.querySelector("#members").textContent.includes("已静音")),
  );
  const old = (await admin("rooms/123/participants")).participants.find(
    (p) => p.display === "Tone 780",
  );
  assert.ok(old.audioMuted);
  await until("only the unmuted browser is the active speaker", async () => {
    const { activeSpeakerId, participants } = await admin("rooms/123/participants");
    const muted = participants.find((p) => p.id === old.id);
    const live = participants.find((p) => p.id !== old.id);
    return (
      activeSpeakerId === live.id &&
      live.speaking &&
      live.audioLevel > 0 &&
      !muted.speaking &&
      muted.audioLevel === 0
    );
  });
  console.log("PASS: active speaker across gateways excludes muted audio");
  assert.ok(!Object.keys(old).some((key) => key.toLowerCase().includes("resume")));
  await other.evaluate(() => {
    window.previousEvents = roomEvents;
    window.previousPeer = peer;
    window.previousProof = proof;
  });
  const port = new URL(remote.url).port;
  await remote.stop("SIGKILL");
  remote = await startBridge(token, { ...engines, HTTP_PORT: port });
  await until(
    "fresh gateway connection",
    () =>
      other.evaluate(
        () =>
          peer !== previousPeer &&
          peer.connectionState === "connected" &&
          previousEvents !== roomEvents &&
          roomEvents.readyState === WebSocket.OPEN &&
          document.querySelector("audio").srcObject?.active &&
          document.querySelector("#mute").disabled === false,
      ),
    9500,
  );
  const roster = (await admin("rooms/123/participants")).participants;
  assert.equal(roster.length, 2);
  const replacement = roster.find((p) => p.display === old.display);
  assert.notEqual(replacement.id, old.id);
  assert.equal(replacement.userId, old.userId);
  assert.equal(replacement.audioMuted, true);
  assert.equal(await other.evaluate(() => peer.getSenders()[0].track.enabled), false);
  assert.equal(
    await other.evaluate(async () => {
      const result = await fetch("/api/rooms/123/webrtc", {
        method: "POST",
        headers: {
          authorization: "Bearer " + document.querySelector("#token").value,
          "content-type": "application/json",
          "x-rtp-resume": previousProof,
        },
        body: JSON.stringify(peer.localDescription),
      });
      return result.status;
    }),
    404,
  );
  await attachMeter(other);
  await other.click("#mute");
  await other.evaluate(() => {
    window.tone.frequency.value = 660;
  });
  await Promise.all([hear(other, 440), hear(page, 660)]);
  console.log(
    "PASS: killed gateway replaced, same participant and mute, old proof rejected, bidirectional audio restored",
  );
  await other.click("#leave");
  await participants(1);
  await other.close();
  console.log("PASS: Firefox tabs 440 Hz ↔ 780 Hz, Opus, mute and leave");

  const account = {
    username: "guest",
    password: "browser-test-guest",
    email: "guest@example.org",
  };
  const user = await admin("users", "POST", account);
  const login = await admin("login", "POST", account);
  const guest = await join(550, login.token, remote);
  await participants(2);
  // Test duplicate delivery to separate gateways using the same live claim.
  const claim = await guest.evaluate(() => ({
    proof: window.proof,
    sdp: JSON.stringify(peer.localDescription),
  }));
  const resumeGuest = async (target, credential) => {
    const response = await fetch(target.url + "/api/rooms/123/webrtc", {
      method: "POST",
      headers: {
        authorization: "Bearer " + credential,
        "content-type": "application/json",
        "x-rtp-resume": claim.proof,
      },
      body: claim.sdp,
      signal: AbortSignal.timeout(3000),
    });
    await response.arrayBuffer();
    return response.status;
  };
  assert.equal(await resumeGuest(server, token), 404);
  const statuses = await Promise.all(
    [server, remote].map((gateway) => resumeGuest(gateway, login.token)),
  );
  assert.deepEqual(statuses.sort(), [200, 404]);
  await participants(2);
  console.log("PASS: owner checked, only one gateway can redeem a live proof");
  await admin("users/" + user.id, "DELETE");
  await participants(1);
  await guest.close();
  console.log("PASS: revoking a user removes their media endpoint");

  const call = await phone();
  await participants(2);
  const rec = await admin("recordings", "POST", { roomId: 123 });
  assert.match(rec.id, /^[0-9a-f]{32}$/);
  assert.equal(
    (
      await fetch(server.url + "/api/recordings", {
        headers: { authorization: "Bearer " + login.token },
      })
    ).status,
    401,
  );
  const current = await admin("rooms/123/participants");
  assert.equal(current.recording, true);
  assert.equal(current.count, 2);
  await Promise.all([hear(page, 1000), call.hearBrowser()]);
  await until("SIP loss alarm", () =>
    notices.some(
      (n) => n.callId === "cross-test" && n.issues.some((issue) => issue.type === "packet_loss"),
    ),
  );
  await until(
    "persisted loss alarm",
    async () => (await admin("monitoring/alerts?callId=cross-test")).length > 0,
  );
  const alerts = await admin("monitoring/alerts?callId=cross-test");
  assert.ok(alerts[0].quality.packetLoss > 5);
  assert.ok(alerts[0].quality.mos > 0);
  await admin("monitoring/alerts/" + alerts[0].id + "/ack", "POST");
  assert.ok(
    (await admin("monitoring/alerts?callId=cross-test")).find((row) => row.id === alerts[0].id)
      .acknowledgedAt,
  );
  assert.ok((await admin("monitoring/logs")).some((file) => file.name.endsWith(".gz")));
  console.log("PASS: induced SIP loss, MOS history, local webhook and gzip rotation");
  await delay(450);
  const stopResponse = await fetch(remote.url + "/api/recordings/" + rec.id + "/stop", {
    method: "POST",
    headers: { authorization: "Bearer " + token },
  });
  assert.ok(stopResponse.ok);
  let files;
  await until("final WAV manifest", async () => {
    const item = (await admin("recordings")).find((row) => row.id === rec.id);
    files = item.files;
    return item.state === "ready";
  });
  assert.equal(files.length, 3);
  const duration = [];
  for (const { name } of files) {
    const url = remote.url + "/api/recordings/" + rec.id + "/" + name;
    assert.equal((await fetch(url)).status, 401);
    const res = await fetch(url, { headers: { authorization: "Bearer " + token } });
    assert.equal(res.status, 200);
    const wav = Buffer.from(await res.arrayBuffer());
    assert.equal(wav.toString("ascii", 0, 4), "RIFF");
    assert.equal(wav.toString("ascii", 8, 12), "WAVE");
    assert.equal(wav.readUInt32LE(40), wav.length - 44);
    const seat = current.participants.find((p) => p.id + ".wav" === name);
    if (!seat) assert.equal(name, "mix.wav");
    const sip = seat?.kind === "sip";
    const rate = wav.readUInt32LE(24);
    const channels = wav.readUInt16LE(22);
    assert.equal(rate, sip ? 8000 : 48000);
    assert.equal(channels, sip ? 1 : 2);
    duration.push((wav.length - 44) / (rate * channels * 2));
    const energy = (hz) => {
      let a = 0,
        b = 0;
      for (let i = 0; i < rate * 0.2; i++) {
        const sample = wav.readInt16LE(wav.length - (i + 1) * channels * 2);
        const t = (i * 2 * Math.PI * hz) / rate;
        a += sample * Math.cos(t);
        b += sample * Math.sin(t);
      }
      return Math.hypot(a, b) / (rate * 0.2);
    };
    for (const hz of [440, 1000]) {
      const present = !seat || (sip ? hz === 1000 : hz === 440);
      assert.ok(
        present ? energy(hz) > 150 : energy(hz) < 120,
        name + " " + hz + " Hz, amplitude " + energy(hz),
      );
    }
  }
  assert.ok(duration.every((d) => d >= 0.3 && d === duration[0]));
  console.log("PASS: start/stop across gateways, mix and isolated synchronized WAV tracks");
  await page.click("#leave");
  await participants(1);
  await call.hangup();
  await until("empty directory", async () => (await admin("rooms")).length === 0);
  await until("call report", async () => (await admin("monitoring/report")).totalCalls >= 4);
  const calls = await admin("monitoring/calls");
  const history = await admin("monitoring/calls/" + calls[0].sessionId);
  assert.ok(history.history.length > 0);
  console.log("PASS: Firefox → SIP 440 Hz, SIP → Firefox 1 kHz, room teardown");
} finally {
  clearInterval(timer);
  sip.close();
  media.close();
  await Promise.all([server?.stop(), remote?.stop(), browser?.close()]);
  await Promise.all([primary?.stop(), standby?.stop()]);
  hook.close();
  await rm(certDir, { recursive: true, force: true });
  await rm(recordingDir, { recursive: true, force: true });
  await rm(logDir, { recursive: true, force: true });
}
