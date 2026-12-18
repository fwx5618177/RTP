// Two disposable physical PostgreSQL instances with Unix sockets only.
// No service, database or replication slot outside the private directory is used.
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { execFile } from "node:child_process";
import { mkdtemp, mkdir, rm } from "node:fs/promises";
import { join, resolve } from "node:path";
import { promisify } from "node:util";
import { setTimeout as delay } from "node:timers/promises";

const exec = promisify(execFile);
const root = await mkdtemp("/tmp/rtp-pg-");
const env = { PATH: process.env.PATH, LC_ALL: "C" };
const pg = async (cmd, ...args) =>
  (await exec(cmd, args, { env, timeout: 30000 })).stdout.trim();
const a = join(root, "a"), b = join(root, "b");
const url = dir => "postgresql://rtptest@localhost/postgres?port=5432&host=" +
  encodeURIComponent(dir);
const ctl = (dir, ...args) => pg("pg_ctl", "-D", dir + ".data", "-w", "-t", "15", ...args);
const sql = (dir, statement) => pg("psql", "-XAtq", "-U", "rtptest", "-h", dir,
  "-p", "5432", "-d", "postgres", "-v", "ON_ERROR_STOP=1", "-c", statement);
const active = new Set();
async function boot(dir) {
  active.add(dir);
  await ctl(dir, "start", "-l", dir + ".log", "-o",
    "-c listen_addresses='' -c unix_socket_directories=" + dir + " -p 5432");
}
async function stop(dir) {
  await ctl(dir, "stop", "-m", "fast");
  active.delete(dir);
}
// Only the fixture owns both data directories. Network reachability alone
// can never prove the former primary is fenced.
async function promote(lsn) {
  assert.match(lsn, /^[0-9A-F]+\/[0-9A-F]+$/);
  const status = await ctl(a, "status").then(() => 0, e => e.code);
  assert.equal(status, 3, "primary not fenced");
  assert.equal(await sql(b, "SELECT pg_is_in_recovery() AND pg_last_wal_replay_lsn() >= '" +
    lsn + "'::pg_lsn"), "t", "standby behind the write barrier");
  await ctl(b, "promote");
}
let media, gateway, recovering;
const token = "private-pg-test";
async function rooms(id, create, server = gateway) {
  const response = await fetch(server.url + "/api/rooms" + (create ? "" : "/" + id), {
    method: create ? "POST" : "GET",
    headers: { authorization: "Bearer " + token, "content-type": "application/json" },
    body: create ? JSON.stringify({ roomId: String(id), roomName: "ha-" + id, userId: "admin" }) : undefined,
    signal: AbortSignal.timeout(4000),
  });
  assert.equal(response.status, create ? 201 : 200, await response.text());
}
try {
  process.env.RTP_TEST_DATABASE_URL = url(a);
  process.env.MEDIA_TOKEN ||= randomBytes(24).toString("hex");
  const { binary, startBridge, startMedia } = await import("./bridge.mjs");
  await Promise.all([mkdir(a), mkdir(b)]);
  await pg("initdb", "-U", "rtptest", "--no-locale", "-E", "UTF8",
    "--auth-local=trust", "--auth-host=reject", "-D", a + ".data");
  await boot(a);
  await exec(binary, ["migrate"], {
    env: { ...env, DATABASE_URL: url(a), RTP_MIGRATIONS_DIR: resolve("database/migrations") },
    timeout: 20000,
  });
  media = await startMedia();
  const options = {
    MEDIA_ADDR: media.address,
    DATABASE_URL: url(a),
    RTP_DATABASE_CANDIDATES: JSON.stringify([url(b)]),
  };
  async function rejected(overrides) {
    await assert.rejects(async () => {
      gateway = await startBridge(token, { ...options, ...overrides });
    }, /Bridge failed to start/);
  }
  await rejected({}); // Never silently enable failover without an identity pin.
  await rejected({ RTP_DATABASE_AUTO_RESTART: "1" });
  options.RTP_DATABASE_CLUSTER_ID = await sql(a, "SELECT id FROM rtp_cluster_identity");
  const auto = { ...options, RTP_DATABASE_AUTO_RESTART: "1" };
  await rejected({ ...auto, RTP_DATABASE_CANDIDATES: "[]" });
  await rejected({ ...auto, RTP_DATABASE_AUTO_RESTART: "yes" });
  await rejected({ RTP_DATABASE_CLUSTER_ID: "00000000-0000-0000-0000-000000000000" });
  await pg("pg_basebackup", "-h", a, "-p", "5432", "-U", "rtptest", "-D", b + ".data",
    "-R", "-X", "stream", "-c", "fast");
  await boot(b);
  assert.equal(await sql(b, "SELECT pg_is_in_recovery()"), "t");
  const reservation = await startBridge(token, options);
  const port = new URL(reservation.url).port;
  await reservation.stop();
  recovering = await startBridge(token, { ...auto, HTTP_PORT: port });
  let exited = false;
  recovering.closed.then(() => { exited = true; });
  // This private cluster has just one live gateway. Sever only its
  // dedicated lease, leaving the notification session and writer healthy.
  const lease = () => sql(a, "SELECT pid FROM pg_locks WHERE locktype='advisory' AND granted");
  const previous = await lease();
  assert.match(previous, /^\d+$/);
  const disconnected = performance.now();
  assert.equal(await sql(a, "SELECT pg_terminate_backend(" + previous + ")"), "t");
  for (;;) {
    const next = await lease();
    if (next && next !== previous) break;
    assert.ok(!exited && performance.now() - disconnected < 5000, "no fresh lease session");
    await delay(40);
  }
  const leaseRestartMs = Math.round(performance.now() - disconnected);
  // The first address is read-only. Writes must reach the sole primary.
  gateway = await startBridge(token, { ...options, DATABASE_URL: url(b),
    RTP_DATABASE_CANDIDATES: JSON.stringify([url(a)]) });
  await rooms(871, true);
  await rooms(871, false, recovering);
  const lsn = await sql(a, "SELECT pg_current_wal_flush_lsn()");
  assert.match(lsn, /^[0-9A-F]+\/[0-9A-F]+$/);
  for (let tries = 0; ; tries++) {
    if (await sql(b, "SELECT pg_last_wal_replay_lsn() >= '" + lsn + "'::pg_lsn") === "t") break;
    assert.ok(tries < 100, "standby replay timed out");
    await delay(50);
  }
  await assert.rejects(promote(lsn), /primary not fenced/);
  const cut = performance.now();
  await stop(a);
  const code = await Promise.race([gateway.closed, delay(4800, null, { ref: false })]);
  assert.ok(typeof code === "number" && code !== 0, "old lease was not fenced");
  const fencedMs = Math.round(performance.now() - cut);
  await rejected({}); // No writer until the test supervisor promotes the standby.
  for (;;) {
    try {
      await fetch(recovering.url, { headers: { connection: "close" }, signal: AbortSignal.timeout(200) });
    } catch (e) {
      if (e.cause?.code === "ECONNREFUSED") break;
    }
    assert.ok(performance.now() - cut < 5000, "old listener still open");
    await delay(40);
  }
  await assert.rejects(promote("FFFFFFFF/FFFFFFFF"), /standby behind/);
  await delay(300);
  assert.equal(exited, false, "gateway did not wait for a new writer");
  const promotion = performance.now();
  await promote(lsn);
  for (;;) {
    assert.equal(exited, false, "gateway exited during promotion");
    try { await rooms(871, false, recovering); break; }
    catch (e) {
      if (e.cause?.code !== "ECONNREFUSED" || performance.now() - promotion > 6000) throw e;
      await delay(40);
    }
  }
  await rooms(872, true, recovering);
  const writableMs = Math.round(performance.now() - cut);
  const resumeMs = Math.round(performance.now() - promotion);
  gateway = await startBridge(token, options);
  await rooms(872, false);
  // Return the old writer while the gateway still owns a healthy lease
  // on the promoted writer. Waiting for the next restart is too late.
  await boot(a);
  const returned = performance.now();
  async function expectFenced(reason, server = gateway) {
    const exit = await Promise.race([server.closed, delay(6000, null, { ref: false })]);
    assert.ok(typeof exit === "number" && exit !== 0, reason);
  }
  await expectFenced("running gateway missed a second writer");
  await expectFenced("recovered gateway missed a second writer", recovering);
  const dualWriterMs = Math.round(performance.now() - returned);
  await rejected(auto);
  // A writable peer with the correct identity cannot mask another
  // reachable database, even if that foreign database is read-only.
  await sql(a, "UPDATE rtp_cluster_identity SET id=gen_random_uuid()");
  await sql(a, "ALTER DATABASE postgres SET default_transaction_read_only=on");
  assert.equal(await sql(a, "SHOW transaction_read_only"), "on");
  await rejected(auto);
  await stop(a);
  gateway = await startBridge(token, auto);
  await rooms(872, false);
  await sql(b, "UPDATE rtp_cluster_identity SET id=gen_random_uuid()");
  await expectFenced("running gateway kept a lease under a foreign identity");
  console.log(JSON.stringify({ postgresPromotion: true, autoRestart: true, leaseRestartMs, fencedMs, writableMs, resumeMs, dualWriterMs }));
  console.log("PASS: replicated room survived promotion, missing identity, wrong cluster, no writer and two writers rejected");
} finally {
  await recovering?.stop();
  await gateway?.stop();
  await media?.stop();
  for (const dir of active) {
    try { await stop(dir); }
    catch (error) {
      const status = await ctl(dir, "status").catch(e => e.code);
      if (status !== 3 && status !== 4) throw error;
    }
  }
  await rm(root, { recursive: true, force: true });
}
