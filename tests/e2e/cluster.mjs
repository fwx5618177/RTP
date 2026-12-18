import assert from "node:assert/strict";
import { once } from "node:events";
import { createSocket } from "node:dgram";
import { mkdtemp, writeFile, rename, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { startBridge, startMedia } from "./bridge.mjs";
import { issueCertificates } from "./media-tls.mjs";
import { capacity } from "./media-lab.mjs";

const dir = await mkdtemp(join(tmpdir(), "rtc-registry-"));
const certs = issueCertificates(dir);
const registry = join(dir, "nodes.json");
const resources = [];
const sockets = [];
async function launch(task) {
  const proc = await task;
  resources.push(proc);
  return proc;
}
async function publish(nodes) {
  await writeFile(registry + ".next", JSON.stringify(nodes));
  await rename(registry + ".next", registry);
}
async function api(node, path, body, status = 200) {
  const res = await fetch(node.url + "/api/" + path, {
    method: body ? "POST" : "GET",
    headers: { authorization: "Bearer admin", "content-type": "application/json" },
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(3500),
  });
  const text = await res.text();
  assert.equal(res.status, status, path + " " + text);
  return text ? JSON.parse(text) : null;
}
async function waitFor(label, condition) {
  const end = Date.now() + 7000;
  do {
    if (await condition()) return;
    await delay(100);
  } while (Date.now() < end);
  throw Error(label);
}
async function call(gateway, room) {
  const [sip, audio] = await Promise.all(
    [0, 1].map(async () => {
      const sock = createSocket("udp4");
      sockets.push(sock);
      sock.bind(0, "127.0.0.1");
      await once(sock, "listening");
      return sock;
    }),
  );
  const sdp =
    "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=test\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio " +
    audio.address().port +
    " RTP/AVP 0\r\n";
  const send = (method, to, body = "") =>
    sip.send(
      [
        method + " sip:9" + room + "@localhost SIP/2.0",
        "Via: SIP/2.0/UDP 127.0.0.1:" + sip.address().port + ";branch=z9hG4bKlab",
        "From: <sip:66@localhost>;tag=local",
        "To: " + to,
        "Call-ID: cluster-" + sip.address().port,
        "CSeq: 1 " + method,
        "Content-Type: application/sdp",
        "Content-Length: " + body.length,
        "",
        body,
      ].join("\r\n"),
      gateway.sipPort,
      "127.0.0.1",
    );
  send("INVITE", "<sip:9" + room + "@localhost>", sdp);
  const [data] = await once(sip, "message", { signal: AbortSignal.timeout(4000) });
  assert.match(data.toString(), /^SIP\/2.0 200 /);
  send("ACK", /^To: (.+)$/m.exec(data.toString())[1]);
}
try {
  const first = await launch(startMedia(certs.engine));
  const second = await launch(startMedia(certs.engine));
  const west = { address: first.address, region: "west" };
  const east = { address: second.address, region: "east" };
  await publish([west]);
  const opts = {
    ...certs.gateway,
    MEDIA_ADDR: first.address,
    MEDIA_NODES_FILE: registry,
    RTP_REGION: "west",
  };
  const a = await launch(startBridge("admin", opts));
  const b = await launch(startBridge("admin", opts));
  const view = (node) => api(node, "cluster");
  assert.equal((await view(a)).media.length, 1);
  await call(a, 9221);
  await publish([east, west]);
  await waitFor(
    "discovery on both gateways",
    async () => (await view(a)).media.length === 2 && (await view(b)).media.length === 2,
  );
  await call(b, 9222);
  const stats = async (node) => (await capacity(node, certs.gateway))[0];
  assert.equal(await stats(first), 2, "prefer local region even when remote has more free slots");
  const metrics = await fetch(a.url + "/api/monitoring/metrics", {
    headers: { authorization: "Bearer admin" },
  });
  assert.equal(metrics.status, 200);
  assert.match(metrics.headers.get("content-type"), /text\/plain/);
  const values = await metrics.text();
  assert.match(values, /rtp_gateway_members 1\n/);
  assert.ok(
    values.includes('rtp_media_occupied{address="' + first.address + '",region="west"} 2\n'),
  );
  assert.ok(
    !values.includes("cluster-") && !values.includes("admin"),
    "no call identifiers or credentials in metrics",
  );
  await api(a, "cluster/drain", { address: "unconfigured", draining: true }, 404);
  await api(a, "cluster/drain", { address: first.address, draining: true }, 202);
  await waitFor(
    "all active rooms moved",
    async () => (await stats(first)) === 0 && (await stats(second)) === 2,
  );
  await api(b, "cluster/drain", { address: second.address, draining: true }, 409);
  await call(a, 9223);
  assert.equal(await stats(second), 3);
  await api(b, "cluster/drain", { address: first.address, draining: false }, 202);
  await waitFor("both nodes available", async () =>
    (await view(a)).media.every((n) => n.healthy && !n.draining),
  );
  await publish([east]);
  await waitFor("remove drained node", async () => (await view(a)).media.length === 1);
  // A same-region engine can be healthy but unable to take a whole room.
  // Draining must still find a larger destination in another region.
  const small = await launch(startMedia({ ...certs.engine, MEDIA_MAX_CONNECTIONS: "1" }));
  const local = { address: small.address, region: "east" };
  for (const id of [9221, 9222, 9223]) await call(a, id);
  await publish([east, local, west]);
  await waitFor(
    "both new destinations discovered",
    async () => (await view(a)).media.length === 3 && (await view(b)).media.length === 3,
  );
  await api(a, "cluster/drain", { address: second.address, draining: true }, 202);
  await waitFor(
    "preserve whole room on remote fallback",
    async () => (await stats(second)) === 0 && (await stats(first)) >= 2,
  );
  assert.equal((await stats(first)) + (await stats(small)), 6);
  await api(a, "cluster/drain", { address: second.address, draining: false }, 202);
  await publish([]);
  await delay(1200);
  assert.equal((await view(a)).media.length, 3, "bad update retains last working registry");
  console.log(
    "PASS: two gateways discover a region, move live rooms on drain and reject unsafe removal",
  );
} finally {
  for (const proc of resources.reverse()) await proc.stop();
  for (const sock of sockets) sock.close();
  await rm(dir, { recursive: true, force: true });
}
