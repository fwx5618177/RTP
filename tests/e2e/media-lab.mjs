// Private loopback endpoints for the tests that own their mixers.
import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer, connect } from "node:net";
import { connect as tls } from "node:tls";
import { readFileSync } from "node:fs";
import { setTimeout as delay } from "node:timers/promises";

export function mirrorCounts(origins, token) {
  return Promise.all(
    origins.map(async (origin) => {
      const res = await fetch(origin + "/api/monitoring/metrics", {
        headers: { authorization: "Bearer " + token },
        signal: AbortSignal.timeout(2000),
      });
      assert.ok(res.ok, "mirror scrape failed");
      const count = /^rtp_gateway_mirrored_members (\d+)$/m.exec(await res.text());
      assert.ok(count, "missing ready mirror count");
      return Number(count[1]);
    }),
  );
}

// Only proxy a single local test database. Leave remote hosts and
// hostname-verified TCP endpoints alone.
export function databaseTarget(db) {
  const hosts = db.searchParams.getAll("host");
  const ports = db.searchParams.getAll("port");
  if (hosts.length > 1 || ports.length > 1 || db.searchParams.has("hostaddr")) return null;
  const port = ports[0] ?? (db.port || "5432");
  if (!/^\d+$/.test(port) || +port < 1 || +port > 65535) return null;
  if (hosts[0]?.startsWith("/") && ["127.0.0.1", "localhost"].includes(db.hostname)) {
    return hosts[0] + "/.s.PGSQL." + port;
  }
  return db.hostname === "127.0.0.1" && !hosts.length ? "127.0.0.1:" + port : null;
}

// Count TCP handshakes without decrypting RTM traffic.
export async function link(address) {
  let accepted = 0,
    offline = false,
    listenerFault = null,
    blocked = null;
  const flows = new Set();
  async function mediaFlows(count) {
    const starts = [...flows].map(f => [f, f.client.bytesRead, f.upstream.bytesRead]);
    await delay(120);
    const streaming = starts.filter(([f, sent, received]) =>
      flows.has(f) && f.client.bytesRead - sent >= 3 * 320 &&
      f.upstream.bytesRead - received >= 3 * 320);
    assert.equal(streaming.length, count, "unexpected active audio flow count");
    return streaming.map(([flow]) => flow);
  }
  let closedUp = 0, closedDown = 0;
  const server = createServer((client) => {
    accepted++;
    if (listenerFault === "reset") {
      client.resetAndDestroy();
      return;
    }
    const unix = address.startsWith("/");
    const upstream = unix ? connect(address) : connect(Number(address.split(":")[1]), "127.0.0.1");
    // The gateways and mixers also disable Nagle for 20 ms media.
    client.setNoDelay(true);
    if (!unix) upstream.setNoDelay(true);
    client.on("error", () => upstream.destroy());
    upstream.on("error", () => client.destroy());
    const flow = { client, upstream, direction: listenerFault === "drop" ? "up" : null };
    flows.add(flow);
    client.on("close", () => {
      closedUp += client.bytesRead;
      closedDown += upstream.bytesRead;
      flows.delete(flow);
      upstream.destroy();
    });
    upstream.on("close", () => client.destroy());
    client.on("data", (bytes) => {
      if (!offline && blocked !== "up" && flow.direction !== "up") upstream.write(bytes);
    });
    upstream.on("data", (bytes) => {
      if (!offline && blocked !== "down" && flow.direction !== "down") client.write(bytes);
    });
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return {
    address: "127.0.0.1:" + server.address().port,
    total: () => accepted,
    async drainProbes(expected) {
      const deadline = performance.now() + 200;
      while (flows.size > expected && performance.now() < deadline) await delay(5);
      assert.equal(flows.size, expected, "unexpected live TLS flow count after inventory");
    },
    traffic() {
      let up = closedUp, down = closedDown;
      for (const { client, upstream } of flows) {
        up += client.bytesRead;
        down += upstream.bytesRead;
      }
      return { up, down };
    },
    // Follow the actual audio sockets. A short-lived capacity probe can
    // arrive between the two pauses, and a replacement can keep counts equal.
    async watchStreams(count) {
      const original = await mediaFlows(count);
      return {
        hold(direction, hold) {
          assert.ok(direction === "up" || direction === "down");
          for (const flow of original) {
            assert.ok(flows.has(flow), "media connection replaced during pause");
            const stream = direction === "up" ? flow.client : flow.upstream;
            if (hold) stream.pause();
            else stream.resume();
          }
        },
        downBytes: () => original.map((flow) => flow.upstream.bytesRead),
        async verify() {
          const current = await mediaFlows(count);
          assert.ok(original.every((flow) => current.includes(flow)), "media connection replaced");
        },
      };
    },
    async stop() {
      const closed = once(server, "close");
      server.close();
      for (const flow of flows) flow.client.destroy();
      await closed;
    },
    // Keep the TCP sockets open. Block retries in the same direction too.
    // A promoted node can also have idle reservation connections. Count
    // streams carrying PCM on both legs, then isolate the entire link.
    async partitionStreaming(direction, count) {
      assert.ok(direction === "up" || direction === "down");
      await mediaFlows(count);
      blocked = direction;
    },
    partitionAll(direction, count) {
      assert.ok(direction === "up" || direction === "down");
      assert.equal(flows.size, count, "unexpected live TLS flow count");
      blocked = direction;
    },
    // Keep the existing TLS connections bidirectional. Fail only new
    // handshakes, as when the mixer's accept queue is no longer reachable.
    blockNewConnections(count, mode = "drop") {
      assert.ok(mode === "drop" || mode === "reset");
      assert.equal(flows.size, count, "unexpected number of established connections");
      listenerFault = mode;
    },
    heal() {
      blocked = null;
      listenerFault = null;
    },
    disconnect() {
      offline = true;
    },
    partition(direction) {
      assert.equal(flows.size, 2, "expected one live TLS flow per gateway");
      // Interrupt just one gateway. New probes and the other flow still work.
      flows.values().next().value.direction = direction;
    },
  };
}

// The same seat count can fail before injection, while cut, or after healing.
export function assertSeats({ phase, mixer, fault, expected, actual, atMs }, log = console.log) {
  if (actual === expected) return;
  log(JSON.stringify({ seatMismatch: phase, mixer, fault, expected, actual, atMs }));
  assert.equal(actual, expected, `${phase} ${mixer} mixer seat count`);
}

export async function capacity(server, profile, room = 0, seats = 0) {
  const stream = tls({
    host: "127.0.0.1",
    port: Number(server.address.split(":")[1]),
    ca: readFileSync(profile.MEDIA_TLS_CA),
    cert: readFileSync(profile.MEDIA_TLS_CERT),
    key: readFileSync(profile.MEDIA_TLS_KEY),
    servername: profile.MEDIA_TLS_NAME,
  });
  stream.setTimeout(1500, () => stream.destroy(Error("capacity timeout")));
  try {
    await once(stream, "secureConnect");
    const token = Buffer.from(process.env.MEDIA_TOKEN);
    const request = Buffer.alloc(15);
    request.write(room ? "RTMR" : "RTMS");
    request.writeUInt16BE(room, 4);
    request.writeBigUInt64BE(BigInt(seats), 6);
    request[14] = token.length;
    stream.write(Buffer.concat([request, token]));
    const chunks = [];
    for await (const bytes of stream) {
      chunks.push(bytes);
      const record = Buffer.concat(chunks);
      if (room) return record[0];
      if (record.length >= 5) {
        assert.equal(record[0], 0);
        return [record.readUInt16BE(1), record.readUInt16BE(3)];
      }
    }
    throw Error("incomplete capacity record");
  } finally {
    stream.destroy();
  }
}
