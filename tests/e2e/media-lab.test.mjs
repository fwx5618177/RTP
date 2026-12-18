import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer, connect } from "node:net";
import test from "node:test";
import { databaseTarget, link } from "./media-lab.mjs";

test("a mixer seat mismatch identifies the phase before any planned fault", async () => {
  const { assertSeats } = await import("./media-lab.mjs");
  const log = [];
  const verify = (actual) => assertSeats({
    phase: "preflight", mixer: "backup", fault: "up", expected: 1000, actual, atMs: 1340,
  }, (line) => log.push(JSON.parse(line)));
  verify(1000);
  assert.equal(log.length, 0);
  assert.throws(() => verify(999), /preflight.*backup/);
  assert.deepEqual(log, [{
    seatMismatch: "preflight", mixer: "backup", fault: "up", expected: 1000, actual: 999, atMs: 1340,
  }]);
});

test("database partitions cover local TCP and Unix sockets without redirecting external hosts", () => {
  const target = (host) => databaseTarget(new URL("postgresql://" + host));
  assert.equal(target("127.0.0.1/test"), "127.0.0.1:5432");
  assert.equal(target("127.0.0.1:5433/test"), "127.0.0.1:5433");
  assert.equal(target("localhost/test?host=%2Ftmp%2Fdb&port=5434"), "/tmp/db/.s.PGSQL.5434");
  for (const host of [
    "external.invalid/test", "localhost/test", "127.0.0.1/test?host=external.invalid",
    "127.0.0.1/test?hostaddr=192.0.2.1", "localhost/test?host=/tmp&host=/tmp/other",
    "127.0.0.1/test?port=5432&port=5433", "localhost/test?host=/tmp&port=../dir",
  ]) assert.equal(target(host), null, host);
});

test(
  "inventory close drains before a partition, without losing the media byte counters",
  { timeout: 3000 },
  async (t) => {
    const server = createServer((peer) => peer.pipe(peer));
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    t.after(() => server.close());
    const proxy = await link("127.0.0.1:" + server.address().port);
    t.after(() => proxy.stop());
    async function open(message) {
      const peer = connect(Number(proxy.address.split(":")[1]), "127.0.0.1");
      t.after(() => peer.destroy());
      peer.write(message);
      const [reply] = await once(peer, "data");
      assert.equal(reply.toString(), message);
      return peer;
    }
    await open("media");
    const probe = await open("probe");
    assert.deepEqual(proxy.traffic(), { up: 10, down: 10 });
    assert.throws(() => proxy.partitionAll("up", 1), /flow count/);
    const drained = proxy.drainProbes(1);
    probe.end();
    await drained;
    assert.deepEqual(proxy.traffic(), { up: 10, down: 10 });
    proxy.partitionAll("up", 1);
    proxy.heal();
    await assert.rejects(proxy.drainProbes(2), /flow count/);
  },
);

test("resetting a standby listener leaves established links intact and heals", {
  timeout: 3000,
}, async (t) => {
  const server = createServer((peer) => peer.pipe(peer));
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  t.after(() => server.close());
  const proxy = await link("127.0.0.1:" + server.address().port);
  t.after(() => proxy.stop());
  function open() {
    const client = connect(Number(proxy.address.split(":")[1]), "127.0.0.1");
    t.after(() => client.destroy());
    return client;
  }
  async function echo(client, data) {
    client.write(data);
    assert.equal((await once(client, "data"))[0].toString(), data);
  }
  const live = open();
  await echo(live, "warm");
  proxy.blockNewConnections(1, "reset");
  const [error] = await once(open(), "error", { signal: AbortSignal.timeout(1000) });
  assert.equal(error.code, "ECONNRESET");
  await echo(live, "live");
  proxy.heal();
  await echo(open(), "new");
});

test("a pause follows the original media socket while inventory sockets come and go", {
  timeout: 4000,
}, async (t) => {
  const server = createServer((peer) => peer.pipe(peer));
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  t.after(() => server.close());
  const proxy = await link("127.0.0.1:" + server.address().port);
  t.after(() => proxy.stop());
  async function open() {
    const client = connect(Number(proxy.address.split(":")[1]), "127.0.0.1");
    t.after(() => client.destroy());
    client.resume();
    await once(client, "connect");
    return client;
  }
  let media = await open();
  const pulse = setInterval(() => media.write(Buffer.alloc(320)), 15);
  t.after(() => clearInterval(pulse));
  await once(media, "data");
  const watched = await proxy.watchStreams(1);
  const probe = await open();
  probe.write("hello");
  await once(probe, "data");
  watched.hold("up", true);
  probe.end();
  watched.hold("up", false);
  await watched.verify();
  media.destroy();
  media = await open();
  await once(media, "data");
  await assert.rejects(watched.verify(), /media connection replaced/);
});

test("native loopback link cuts only the selected direction including new connections", {
  skip: !process.env.RTP_LOAD_NATIVE_BIN, timeout: 8000,
}, async (t) => {
  const { nativeLink } = await import("./native-link.mjs");
  const server = createServer().listen(0, "127.0.0.1");
  await once(server, "listening");
  t.after(() => server.close());
  const target = "127.0.0.1:" + server.address().port;
  await assert.rejects(nativeLink("192.0.2.1:1234"), /loopback/);
  const proxy = await nativeLink(target);
  t.after(() => proxy.stop());
  const until = async (name, count) => {
    const end = performance.now() + 1500;
    while ((await proxy.traffic())[name] !== count) {
      assert.ok(performance.now() < end, "missing bytes " + name);
      await new Promise(resolve => setTimeout(resolve, 5));
    }
  };
  const open = async () => {
    const accepted = once(server, "connection");
    const client = connect(Number(proxy.address.split(":")[1]), "127.0.0.1");
    const [peer] = await accepted;
    t.after(() => { client.destroy(); peer.destroy(); });
    return { client, peer };
  };
  const { client, peer } = await open();
  const probe = await open();
  await assert.rejects(proxy.partitionAll("up", 1), /flow count/);
  probe.client.end();
  await proxy.drainProbes(1);
  await proxy.partitionAll("up", 1);
  client.write("gone");
  const other = await open();
  other.client.write("lost");
  await until("up", 8);
  peer.write("one");
  assert.equal((await once(client, "data"))[0].toString(), "one");
  await proxy.heal();
  client.write("sent");
  other.client.write("also");
  assert.equal((await once(peer, "data"))[0].toString(), "sent");
  assert.equal((await once(other.peer, "data"))[0].toString(), "also");
  await proxy.partitionAll("down", 2);
  peer.write("muted");
  await until("down", 8);
  client.write("live");
  assert.equal((await once(peer, "data"))[0].toString(), "live");
  await proxy.heal();
  peer.write("back");
  assert.equal((await once(client, "data"))[0].toString(), "back");
  assert.deepEqual(await proxy.traffic(), { up: 20, down: 12 });

  await assert.rejects(proxy.blockNewConnections(1), /flow count/);
  await proxy.blockNewConnections(2);
  const before = await proxy.total();
  const blocked = await open();
  blocked.peer.resume();
  blocked.client.write("lost");
  const existing = once(peer, "data");
  client.write("safe");
  await until("up", 28);
  assert.equal((await existing)[0].toString(), "safe");
  await proxy.heal();
  const fresh = await open();
  fresh.client.write("live");
  assert.equal((await once(fresh.peer, "data"))[0].toString(), "live");
  assert.equal(blocked.peer.bytesRead, 0);
  assert.equal(await proxy.total(), before + 2);
});
