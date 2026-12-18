// Verify RTM2 admission, placement and audio with real gateways and private mixers.
import assert from "node:assert/strict";
import { createSocket } from "node:dgram";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import { capacity, databaseTarget, link, mirrorCounts } from "./media-lab.mjs";
import { setTimeout as delay } from "node:timers/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { startBridge, startMedia, testEnv } from "./bridge.mjs";
import { issueCertificates, rejectAnonymous } from "./media-tls.mjs";

const dir = await mkdtemp(join(tmpdir(), "rtp-media-certs-"));
const services = [],
  sockets = [];
async function start(pending) {
  const service = await pending;
  services.push(service);
  return service;
}
async function stopScenario() {
  for (const timer of timers.splice(0)) clearInterval(timer);
  for (const service of services.splice(0).reverse()) await service.stop();
  for (const s of sockets.splice(0)) s.close();
}
async function socket() {
  const s = createSocket("udp4");
  sockets.push(s);
  s.bind(0, "127.0.0.1");
  await once(s, "listening");
  return s;
}

function meter(address) {
  return start(link(address));
}

async function invite(gateway, room, status) {
  const sip = await socket();
  const audio = await socket();
  const id = "media-" + sip.address().port;
  const sdp = [
    "v=0",
    "o=- 1 1 IN IP4 127.0.0.1",
    "s=test",
    "c=IN IP4 127.0.0.1",
    "t=0 0",
    "m=audio " + audio.address().port + " RTP/AVP 0",
    "a=ptime:20",
    "",
  ].join("\r\n");
  let to = "<sip:9" + room + "@localhost>";
  function send(method, body = "") {
    const message = [
      method + " sip:9" + room + "@localhost SIP/2.0",
      "Via: SIP/2.0/UDP 127.0.0.1:" + sip.address().port + ";branch=z9hG4bK" + id + method,
      "From: <sip:6001@localhost>;tag=" + id,
      "To: " + to,
      "Call-ID: " + id,
      "CSeq: 1 " + method,
      "Content-Type: application/sdp",
      "Content-Length: " + body.length,
      "",
      body,
    ].join("\r\n");
    sip.send(message, gateway.sipPort, "127.0.0.1");
  }
  const reply = once(sip, "message", { signal: AbortSignal.timeout(5000) });
  send("INVITE", sdp);
  const [data] = await reply;
  const response = data.toString();
  assert.equal(response.split(" ")[1], String(status), response.split("\r\n")[0]);
  if (status === 200) {
    to = /^To: (.+)$/m.exec(response)[1];
    send("ACK");
    const port = Number(/^m=audio (\d+) /m.exec(response)[1]);
    audio.connect(port, "127.0.0.1");
    await once(audio, "connect");
    return audio;
  }
}

// Only the expected decoded payload counts. A clocked run of silence
// during recovery must be included in the measured interruption.
function watchAudio([speaker, ...listeners], value = 0x90) {
  const packet = Buffer.alloc(172, value);
  packet[0] = 0x80;
  packet[1] = 0;
  const tracks = listeners.map((listener) => {
    const state = { last: 0, count: 0, max: 0 };
    const onPacket = (data) => {
      if (!data.subarray(12).equals(packet.subarray(12))) return;
      const now = performance.now();
      if (state.last) state.max = Math.max(state.max, now - state.last);
      state.last = now;
      state.count++;
    };
    listener.on("message", onPacket);
    return { state, off: () => listener.off("message", onPacket) };
  });
  let n = 0;
  const timer = setInterval(() => {
    packet.writeUInt16BE(++n, 2);
    packet.writeUInt32BE(n * 160, 4);
    speaker.send(packet);
  }, 20);
  timers.push(timer);
  return {
    async ready() {
      const deadline = performance.now() + 2000;
      while (tracks.some((t) => t.state.count < 6)) {
        assert.ok(performance.now() < deadline, "audio missing before disruption");
        await delay(20);
      }
    },
    finish() {
      clearInterval(timer);
      for (const { off } of tracks) off();
      return this.measure();
    },
    measure() {
      const now = performance.now();
      return Math.round(
        Math.max(
          ...tracks.map(({ state }) => {
            return Math.max(state.max, now - state.last);
          }),
        ),
      );
    },
  };
}
const timers = [];

async function partition(certs, room, direction, trained = false, wholeLink = false) {
  const source = await start(startMedia(certs.engine));
  const proxy = await meter(source.address);
  const target = await start(startMedia(certs.engine));
  const config = { ...certs.gateway, MEDIA_ADDR: [proxy.address, target.address].join(",") };
  const calls = [];
  for (let i = 0; i < 2; i++)
    calls.push(await invite(await start(startBridge("admin", config)), room, 200));
  const monitors = [watchAudio(calls), watchAudio([...calls].reverse(), 0xa0)];
  await Promise.all(monitors.map((monitor) => monitor.ready()));
  if (trained) await delay(800);
  // The warm-up outlives the cached load snapshot. Block new TLS
  // handshakes as well to catch any re-probe of the failed node.
  if (wholeLink) proxy.partitionAll(direction, 2);
  else proxy.partition(direction);
  const deadline = performance.now() + 1450;
  while (performance.now() < deadline && (await capacity(target, certs.gateway))[0] !== 2)
    await delay(50);
  await delay(400);
  const gapsMs = monitors.map((monitor) => monitor.finish());
  const maxGapMs = Math.max(...gapsMs);
  console.log(JSON.stringify({ direction, trained, wholeLink, gapsMs, maxGapMs }));
  assert.ok(maxGapMs < (trained ? 270 : 900), direction + " partition stalled the call");
  assert.equal((await capacity(target, certs.gateway))[0], 2);
  assert.equal((await capacity(source, certs.gateway))[0], 0);
  console.log("PASS: one-way " + direction + " partition moves both gateways");
}

// Observe both directions. An uplink partition can leave the affected
// gateway receiving healthy mixes while every other listener loses it.
async function hotStandby(certs, room, direction, members = 2) {
  const primary = await start(startMedia(certs.engine));
  const proxy = await meter(primary.address);
  const spare = await start(startMedia(certs.engine));
  const options = {
    ...certs.gateway,
    MEDIA_ADDR: [proxy.address, spare.address].join(","),
    MEDIA_HOT_STANDBY: "1",
  };
  const gateways = [
    await start(startBridge("admin", options)),
    await start(startBridge("admin", options)),
  ];
  const calls = [];
  for (let i = 0; i < members; i++) calls.push(await invite(gateways[i % 2], room, 200));
  const monitors = [watchAudio(calls)];
  if (members === 2) monitors.push(watchAudio([...calls].reverse(), 0xa0));
  await Promise.all(monitors.map((monitor) => monitor.ready()));
  await delay(150);
  assert.equal((await capacity(spare, certs.gateway))[0], members, "missing standby seats");
  if (direction === "kill") await primary.stop("SIGKILL");
  else proxy.partition(direction);
  await delay(450);
  const maxGapMs = monitors.map((monitor) =>
    direction === "up" ? monitor.measure() : monitor.finish(),
  );
  console.log(JSON.stringify({ hotStandby: direction, members, maxGapMs }));
  assert.ok(Math.max(...maxGapMs) < 100, "standby audio gap reached 100ms");
  assert.equal((await capacity(spare, certs.gateway))[0], members);
  if (direction !== "kill") assert.equal((await capacity(primary, certs.gateway))[0], 0);
  if (direction === "up") {
    // The former primary should be re-armed without any new SIP signaling.
    const deadline = performance.now() + 2800;
    while ((await capacity(primary, certs.gateway))[0] !== members) {
      assert.ok(performance.now() < deadline, "failed to restore standby seats");
      await delay(50);
    }
    await delay(180);
    await spare.stop("SIGKILL");
    await delay(400);
    const second = monitors.map((monitor) => monitor.finish());
    console.log(JSON.stringify({ hotStandby: "rearmed", members, maxGapMs: second }));
    assert.ok(Math.max(...second) < 100, "audio gap after re-arming");
  }
  console.log("PASS: mirrored RTM2 audio survives " + direction);
}

async function isolatedListener(certs, room, direction, mode = "drop") {
  const source = await start(startMedia(certs.engine));
  const primary = await meter(source.address);
  const target = await start(startMedia(certs.engine));
  const spare = await meter(target.address);
  const options = {
    ...certs.gateway,
    MEDIA_ADDR: [primary.address, spare.address].join(","),
    MEDIA_HOT_STANDBY: "1",
    MEDIA_WORKER_TIMING: "1",
  };
  const calls = [];
  const gateways = [];
  for (let i = 0; i < 2; i++) {
    const gateway = await start(startBridge("admin", options));
    gateways.push(gateway);
    calls.push(await invite(gateway, room, 200));
  }
  const monitors = [watchAudio(calls), watchAudio([...calls].reverse(), 0xa0)];
  await Promise.all(monitors.map((monitor) => monitor.ready()));
  await delay(150);
  await spare.drainProbes(2);
  const before = spare.total();
  spare.blockNewConnections(2, mode);
  await primary.partitionStreaming(direction, 2);
  const partitionAtMs = Date.now();
  await delay(450);
  const gapsMs = monitors.map((monitor) => monitor.finish());
  // Monitor 0 receives on gateway 1. Match each gap to that gateway's
  // recovery timing on shutdown, including when an assertion fails.
  const receiverPids = [gateways[1].pid, gateways[0].pid];
  console.log(JSON.stringify({ isolatedListener: direction, mode, partitionAtMs, receiverPids, gapsMs }));
  assert.ok(spare.total() > before, "no new control connection was blocked");
  assert.ok(Math.max(...gapsMs) < 100, "speech gap reached 100 ms during standby listener failure");
  assert.equal((await capacity(source, certs.gateway))[0], 0);
  assert.equal((await capacity(target, certs.gateway))[0], 2);
  console.log("PASS: mirrored speech survives a blocked standby listener during primary loss");
}

// A primed mirror must not replace an equally stale primary. Without
// a mirror, a delayed batch must not break an otherwise stable path.
async function sharedPause(certs, hot, direction = "down") {
  const paths = [];
  for (let i = 0; i < 2; i++)
    paths.push(await meter((await start(startMedia(certs.engine))).address));
  const options = {
    ...certs.gateway,
    MEDIA_ADDR: paths.map((p) => p.address).join(","),
    MEDIA_HOT_STANDBY: hot ? "1" : "0",
  };
  const calls = [];
  for (let i = 0; i < 2; i++)
    calls.push(await invite(await start(startBridge("admin", options)), 860, 200));
  const monitors = [watchAudio(calls), watchAudio([...calls].reverse(), 0xa0)];
  await Promise.all(monitors.map((monitor) => monitor.ready()));
  await delay(hot ? 150 : 800);
  const streams = await Promise.all(paths.map((p, i) => p.watchStreams(hot || i === 0 ? 2 : 0)));
  if (direction === "up") {
    // Room 860 starts on the first mixer. Stop the standby uplink first
    // so that its last verified echo goes stale despite regular mixes.
    streams[1].hold("up", true);
    const start = streams[1].downBytes();
    await delay(90);
    streams[0].hold("up", true);
    await delay(80);
    streams[0].hold("up", false);
    await delay(40);
    assert.ok(streams[1].downBytes().every((n, i) => n - start[i] >= 6 * 320), "standby mixes stopped");
    streams[1].hold("up", false);
  } else {
    for (const path of streams) path.hold("down", true);
    await delay(hot ? 70 : 20);
    for (const path of streams) path.hold("down", false);
  }
  await delay(450);
  await Promise.all(streams.map((path) => path.verify()));
  const maxGapMs = Math.max(...monitors.map((monitor) => monitor.finish()));
  assert.ok(maxGapMs < 160, "a temporary media delay stalled the call");
  console.log(JSON.stringify({ sharedPause: hot, direction, maxGapMs }));
}

// Cut each active mixer twice. Require full re-arming before the next
// disruption. Payload and socket identity must survive all four cuts.
async function repeatedPartitions(certs) {
  const engines = [], paths = [], calls = [], origins = [];
  for (let i = 0; i < 2; i++) {
    engines.push(await start(startMedia(certs.engine)));
    paths.push(await meter(engines[i].address));
  }
  for (let i = 0; i < 2; i++) {
    const gateway = await start(startBridge("repeat", {
      ...certs.gateway,
      MEDIA_ADDR: paths.map(p => p.address).join(","),
      MEDIA_HOT_STANDBY: "1",
    }));
    origins.push(gateway.url);
    calls.push(await invite(gateway, 862, 200));
  }
  const audio = [watchAudio(calls), watchAudio([...calls].reverse(), 0xa0)];
  await Promise.all(audio.map(m => m.ready()));
  async function rearm() {
    const deadline = performance.now() + 5000;
    for (;;) {
      const counts = await mirrorCounts(origins, "repeat");
      if (counts.every(n => n === 1)) break;
      assert.ok(performance.now() < deadline, "mirror did not re-arm");
      await delay(80);
    }
    for (const engine of engines) assert.equal((await capacity(engine, certs.gateway))[0], 2);
  }
  await rearm();
  const recoveryMs = [];
  for (const [i, direction] of ["up", "down", "down", "up"].entries()) {
    const source = i % 2;
    await paths[source].partitionStreaming(direction, 2);
    await delay(520);
    assert.equal((await capacity(engines[source], certs.gateway))[0], 0);
    assert.equal((await capacity(engines[1-source], certs.gateway))[0], 2);
    assert.deepEqual(await mirrorCounts(origins, "repeat"), [0, 0]);
    const start = performance.now();
    paths[source].heal();
    await rearm();
    recoveryMs.push(Math.round(performance.now() - start));
  }
  await delay(450);
  assert.deepEqual(await mirrorCounts(origins, "repeat"), [1, 1]);
  const maxGapMs = audio.map(m => m.finish());
  console.log(JSON.stringify({ repeatedPartitions: 4, maxGapMs, recoveryMs }));
  assert.ok(Math.max(...maxGapMs) < 100, "repeated partition stalled audio");
  console.log("PASS: four alternating mixer partitions with continuous bidirectional SIP audio");
}

async function fullStandby(certs) {
  const source = await start(startMedia(certs.engine));
  const spare = await start(startMedia({ ...certs.engine, MEDIA_MAX_CONNECTIONS: "1" }));
  const options = {
    ...certs.gateway,
    MEDIA_ADDR: [source.address, spare.address].join(","),
    MEDIA_HOT_STANDBY: "1",
  };
  const gateway = await start(startBridge("admin", options));
  await invite(gateway, 858, 200);
  await invite(gateway, 858, 486);
  await delay(180);
  for (const engine of [source, spare]) assert.equal((await capacity(engine, certs.gateway))[0], 1);
  console.log("PASS: a full standby rolls back the extra primary seat");
}

async function databasePartition(certs) {
  const db = new URL(testEnv.DATABASE_URL);
  const target = databaseTarget(db);
  if (!target) {
    console.log("SKIP: database partition requires a single local test database");
    return;
  }
  const proxy = await meter(target);
  // The isolated gateway must dial the proxy, even if the original
  // connection string overrode both the host and port in its query.
  db.searchParams.delete("host");
  db.searchParams.delete("port");
  db.hostname = "127.0.0.1";
  db.port = proxy.address.split(":")[1];
  const mixer = await start(startMedia(certs.engine));
  const profile = { ...certs.gateway, MEDIA_ADDR: mixer.address };
  const isolated = await start(startBridge("admin", { ...profile, DATABASE_URL: db.href }));
  const healthy = await start(startBridge("admin", profile));
  await invite(isolated, 850, 200);
  const audio = watchAudio([await invite(healthy, 851, 200), await invite(healthy, 851, 200)]);
  await audio.ready();
  const cut = performance.now();
  proxy.disconnect();
  const exit = await Promise.race([isolated.closed, delay(4800, null, { ref: false })]);
  assert.ok(
    typeof exit === "number" && exit !== 0,
    "isolated gateway kept serving through its owner lease",
  );
  const exitMs = Math.round(performance.now() - cut);
  const maxGapMs = audio.finish();
  console.log(JSON.stringify({ databasePartition: true, exitMs, maxGapMs }));
  assert.ok(maxGapMs < 160, "database partition affected the healthy gateway");
  await invite(healthy, 851, 200);
  console.log("PASS: isolated gateway stops before lease expiry while its peer continues");
}

async function incompleteMove(certs) {
  // One gateway has not received the standby address. Its missing vote
  // must keep every member on the live source, even after target admission.
  const src = await start(startMedia({ ...certs.engine, MEDIA_MAX_CONNECTIONS: "4" }));
  const dst = await start(startMedia({ ...certs.engine, MEDIA_MAX_CONNECTIONS: "4" }));
  const old = await start(startBridge("admin", { ...certs.gateway, MEDIA_ADDR: src.address }));
  const active = await start(
    startBridge("admin", {
      ...certs.gateway,
      MEDIA_ADDR: src.address + "," + dst.address,
      MEDIA_REBALANCE_SECS: "1",
    }),
  );
  const streams = [];
  for (const room of [852, 854])
    streams.push(watchAudio([await invite(old, room, 200), await invite(active, room, 200)]));
  await Promise.all(streams.map((s) => s.ready()));
  const until = Date.now() + 3500;
  while ((await capacity(dst, certs.gateway))[0] === 0) {
    assert.ok(Date.now() < until, "no reservation attempted");
    await delay(100);
  }
  await delay(1700);
  assert.deepEqual(await capacity(src, certs.gateway), [4, 4]);
  const maxGapMs = streams.map((stream) => stream.finish());
  console.log(JSON.stringify({ aborted: true, maxGapMs }));
  assert.ok(Math.max(...maxGapMs) < 160, "audio gap during aborted handoff");
  console.log("PASS: an incomplete handoff leaves calls on their source");
}

async function independentAdmission(certs) {
  const engine=await start(startMedia(certs.engine));
  const sink=await start(link(engine.address));
  const slow=await start(startBridge("admin",{...certs.gateway,MEDIA_ADDR:sink.address}));
  const healthy=await start(startBridge("admin",{...certs.gateway,MEDIA_ADDR:engine.address}));
  sink.partitionAll("up",0);
  const first=invite(slow,897,486).then(()=>"stalled");
  const deadline=Date.now()+2500;
  while(!sink.total()){
    assert.ok(Date.now()<deadline,"first media handshake never started");
    await delay(5);
  }
  const second=invite(healthy,898,200).then(()=>"healthy");
  const winner=await Promise.race([first,second]);
  await Promise.all([first,second]);
  assert.equal(winner,"healthy","a stalled handshake blocked an unrelated room");
  console.log("PASS: simultaneous room creation is isolated from stalled media handshakes");
}

try {
  const certs = issueCertificates(dir);
  await independentAdmission(certs);
  await stopScenario();
  for (const [i, direction] of ["up", "down", "kill"].entries()) {
    await hotStandby(certs, 850 + i * 2, direction);
    await stopScenario();
  }
  await hotStandby(certs, 856, "up", 64);
  await stopScenario();
  for (const [i, direction] of ["down", "up"].entries()) {
    await isolatedListener(certs, 878 + i * 2, direction);
    await stopScenario();
    await isolatedListener(certs, 882 + i * 2, direction, "reset");
    await stopScenario();
  }
  await sharedPause(certs, true, "up");
  await stopScenario();
  await sharedPause(certs, true);
  await stopScenario();
  await sharedPause(certs, false);
  await stopScenario();
  await repeatedPartitions(certs);
  await stopScenario();
  await fullStandby(certs);
  await stopScenario();
  await databasePartition(certs);
  await stopScenario();
  await incompleteMove(certs);
  await stopScenario();
  await partition(certs, 840, "up");
  await stopScenario();
  await partition(certs, 842, "down");
  await stopScenario();
  await partition(certs, 844, "up", true);
  await stopScenario();
  await partition(certs, 846, "down", true);
  await stopScenario();
  await partition(certs, 874, "up", true, true);
  await stopScenario();
  await partition(certs, 876, "down", true, true);
  await stopScenario();
  const primary = await start(startMedia({ ...certs.engine, MEDIA_MAX_CONNECTIONS: "1" }));
  const spare = await meter(
    (await start(startMedia({ ...certs.engine, MEDIA_MAX_CONNECTIONS: "3" }))).address,
  );
  await rejectAnonymous(primary.address, certs.gateway.MEDIA_TLS_CA);
  const options = { ...certs.gateway, MEDIA_ADDR: [primary.address, spare.address].join(",") };
  const wrong = await start(startBridge("admin", { ...options, MEDIA_TLS_NAME: "wrong.test" }));
  await invite(wrong, 802, 486);
  console.log("PASS: RTM2 rejects anonymous clients and mismatched server identities");

  const first = await start(startBridge("admin", options));
  const second = await start(startBridge("admin", options));
  // Both even room IDs initially hash to the one-slot primary.
  await invite(first, 802, 200);
  await invite(second, 802, 486);
  await invite(second, 804, 200);
  const before = spare.total();
  await invite(second, 804, 200);
  assert.equal(spare.total(), before, "same room opened a second media transport");
  await invite(first, 804, 200);
  await invite(second, 804, 486);
  console.log("PASS: same-room users share one transport and capacity is counted per member");
  await stopScenario();
  const nodes = [];
  for (const limit of ["4", "1", "4"]) {
    nodes.push(await start(startMedia({ ...certs.engine, MEDIA_MAX_CONNECTIONS: limit })));
  }
  const cluster = await start(
    startBridge("admin", { ...certs.gateway, MEDIA_ADDR: nodes.map((s) => s.address).join(",") }),
  );
  await invite(cluster, 810, 200);
  await invite(cluster, 810, 200);
  await invite(cluster, 813, 200);
  const usage = () => Promise.all(nodes.map((s) => capacity(s, certs.gateway)));
  // Both rooms hash to the first node. The scheduler should use an idle
  // node for the new room while the first node still has seats.
  const initial = await usage();
  assert.deepEqual(initial[0], [2, 4]);
  assert.equal(initial[1][0] + initial[2][0], 1);
  await nodes[0].stop("SIGKILL");
  const deadline = Date.now() + 5500;
  let remaining;
  do {
    remaining = await Promise.all(nodes.slice(1).map((s) => capacity(s, certs.gateway)));
    if (remaining[0][0] + remaining[1][0] === 3) break;
    await delay(60);
  } while (Date.now() < deadline);
  assert.deepEqual(remaining, [initial[1], [initial[2][0] + 2, 4]]);
  console.log("PASS: spare capacity balances new rooms and keeps a two-member failover together");

  await stopScenario();
  const pair = await Promise.all(
    [0, 1].map(() => start(startMedia({ ...certs.engine, MEDIA_MAX_CONNECTIONS: "32" }))),
  );
  const counts = () => Promise.all(pair.map((s) => capacity(s, certs.gateway)));
  const reserve = (room, seats) => capacity(pair[1], certs.gateway, room, seats);
  const race = await Promise.all([reserve(820, 32), reserve(821, 32)]);
  assert.deepEqual([...race].sort(), [0, 3], "competing holds oversubscribed the node");
  assert.equal(await reserve(820 + race.indexOf(0), 32), 0);
  assert.deepEqual(await counts(), [
    [0, 32],
    [32, 32],
  ]);
  const placement = {
    ...certs.gateway,
    MEDIA_ADDR: pair.map((s) => s.address).join(","),
    MEDIA_REBALANCE_SECS: "1",
  };
  const a = await start(startBridge("admin", placement));
  const b = await start(startBridge("admin", placement));
  const calls = [];
  for (const room of [822, 823]) {
    const group = [];
    for (let n = 0; n < 16; n++) group.push(await invite(n % 2 ? b : a, room, 200));
    calls.push(group);
  }
  const monitors = calls.map((group) => watchAudio(group));
  await Promise.all(monitors.map((audio) => audio.ready()));
  assert.deepEqual(await counts(), [
    [32, 32],
    [32, 32],
  ]);
  const settle = Date.now() + 8500;
  while (Date.now() < settle && (await counts())[0][0] === 32) await delay(120);
  await delay(1100);
  const maxGapMs = monitors.map((audio) => audio.finish());
  console.log(JSON.stringify({ migration: true, listeners: 30, maxGapMs }));
  assert.deepEqual(await counts(), [
    [16, 32],
    [16, 32],
  ]);
  assert.ok(Math.max(...maxGapMs) < 160, "active migration interrupted a listener");
  console.log(
    "PASS: competing room reservations, expiry and live rebalancing with cross-gateway audio",
  );

  await stopScenario();
  // A 100-member room snapshot spans multiple TLS records. Check actual
  // G.711 delivery from the first phone to every other phone through one socket.
  const large = await meter((await start(startMedia(certs.engine))).address);
  const bridge = await start(startBridge("admin", { ...certs.gateway, MEDIA_ADDR: large.address }));
  const phones = [];
  for (let i = 0; i < 100; ++i) phones.push(await invite(bridge, 819, 200));
  await invite(bridge, 819, 486);
  const heard = new Set();
  const payload = Buffer.alloc(160, 0x90);
  for (const phone of phones) {
    phone.on("message", (packet) => {
      if (packet.subarray(12).equals(payload)) heard.add(phone);
    });
  }
  for (let seq = 1; seq <= 100 && heard.size < 99; ++seq) {
    const packet = Buffer.alloc(172);
    packet[0] = 0x80;
    packet.writeUInt16BE(seq, 2);
    packet.writeUInt32BE(seq * 160, 4);
    packet.writeUInt32BE(1234, 8);
    payload.copy(packet, 12);
    phones[0].send(packet);
    await delay(20);
  }
  assert.equal(large.total(), 1);
  assert.equal(heard.has(phones[0]), false);
  assert.equal(heard.size, 99);
  console.log(
    "PASS: 100 SIP members share one TLS connection and all 99 listeners hear the speaker",
  );
} finally {
  await stopScenario();
  await rm(dir, { recursive: true, force: true });
}
