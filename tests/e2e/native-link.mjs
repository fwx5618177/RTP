// The local Rust helper relays the same opaque TLS stream as media-lab's
// Node link. Control stays on stdin/stdout. No tokens or SDP are forwarded.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";

export async function nativeLink(address) {
  const port = /^127\.0\.0\.1:(\d+)$/.exec(address)?.[1];
  assert.ok(port && Number(port) > 0 && Number(port) <= 65535, "expected a loopback mixer");
  const child = spawn(process.env.RTP_LOAD_NATIVE_BIN, [], {
    env: { PATH: process.env.PATH, TOKIO_WORKER_THREADS: "2", RTP_TEST_LINK_PORT: port },
    stdio: ["pipe", "pipe", "inherit"],
  });
  const closed = once(child, "close").catch(() => [-1]);
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  child.stdin.on("error", () => child.kill());
  async function read() {
    const timeout = setTimeout(() => child.kill(), 5000);
    try {
      const { value, done } = await lines.next();
      if (done) throw Error("loopback link stopped early");
      return value;
    } finally {
      clearTimeout(timeout);
    }
  }
  async function request(command) {
    child.stdin.write(command + "\n");
    return JSON.parse(await read());
  }
  async function stop() {
    child.stdin.end();
    const timeout = setTimeout(() => child.kill(), 2000);
    const [code] = await closed;
    clearTimeout(timeout);
    assert.equal(code, 0, "loopback link exited abnormally");
  }
  try {
    const local = await read();
    assert.match(local, /^127\.0\.0\.1:\d+$/);
    return {
      address: local,
      total: async () => (await request("stats")).total,
      async blockNewConnections(count) {
        const { accepted } = await request("new " + count);
        assert.ok(accepted, "unexpected live TLS flow count");
      },
      async drainProbes(expected) {
        const deadline = performance.now() + 200;
        let { live } = await request("stats");
        while (live > expected && performance.now() < deadline) {
          await delay(5);
          ({ live } = await request("stats"));
        }
        assert.equal(live, expected, "unexpected live TLS flow count after inventory");
      },
      async traffic() {
        const { up, down } = await request("stats");
        return { up, down };
      },
      async partitionAll(direction, count) {
        assert.ok(direction === "up" || direction === "down");
        const { accepted } = await request(direction + " " + count);
        assert.ok(accepted, "unexpected live TLS flow count");
      },
      heal: () => request("heal"),
      stop,
    };
  } catch (error) {
    child.kill();
    await closed;
    throw error;
  }
}
