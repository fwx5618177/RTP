import { createHmac } from "node:crypto";
import assert from "node:assert/strict";
import { binary, startBridge, testEnv } from "./bridge.mjs";
import { spawnSync } from "node:child_process";
import { once } from "node:events";
import { setTimeout as pause } from "node:timers/promises";


const token = "admin-test-bridge-access";
let server, remote, url;
async function start() {
  server = await startBridge(token);
  url = server.url;
}
async function stop() {
  await server.stop();
  server = null;
}
async function api(method, path, body, status = 200, key = token, base = url) {
  const r = await fetch(base + "/api/" + path, {
    method,
    headers: {
      "content-type": "application/json",
      authorization: "Bearer " + key,
    },
    body: JSON.stringify(body),
  });
  const text = await r.text();
  assert.equal(r.status, status, method + " " + path + " " + text);
  return text ? JSON.parse(text) : null;
}
const get = (path, ...args) => api("GET", path, undefined, ...args);
const post = (path, ...args) => api("POST", path, ...args);
const del = (path, ...args) => api("DELETE", path, undefined, ...args);
const timeout = setTimeout(() => {
  server?.stop();
  remote?.stop();
  process.exit(1);
}, 30000);
try {
  await start();
  for (const [path, mime] of [["/", "text/html"], ["/styles.css", "text/css"], ["/app.js", "text/javascript"]]) {
    const asset = await fetch(url + path);
    assert.equal(asset.status, 200);
    assert.equal(asset.headers.get("content-type").split(";")[0], mime);
    assert.ok((await asset.text()).length > 0);
  }
  assert.notEqual((await fetch(url + "/database/queries/check.sql")).status, 200);
  await get("users", 401, "invalid");
  assert.equal((await get("test")).status, "running");
  await get("ice", 401, "");
  assert.deepEqual((await get("ice")).iceServers, []);
  const user = {
    username: "alice",
    password: "test-user-1234",
    email: "alice@example.org",
  };
  await post("users", { ...user, email: "bad" }, 400);
  const created = await post("users", user, 201);
  assert.ok(created.id);
  assert.match(created.uuid, /^[0-9a-f-]{36}$/);
  assert.equal(created.isActive, true);
  const page = await get("users?page=1&limit=1");
  assert.equal(page.users[0].uuid, created.uuid);
  assert.equal(page.total, 1);
  assert.deepEqual((await get("users?page=2&limit=1")).users, []);
  await get("users?page=0", 400);
  for (const profile of [created, page.users[0], await get("users/" + created.id)]) {
    assert.ok(!("password" in profile || "passwordHash" in profile || "password_hash" in profile));
  }
  await post("users", user, 409);
  assert.equal((await get("users")).length, 1);
  const updated = await api("PUT", "users/" + created.id, {
    firstName: "Alice",
    phone: "6001",
    isActive: false,
  });
  assert.equal(updated.fullName, "Alice");
  assert.equal(updated.phone, "6001");
  await post("login", user, 401, "");
  await api("PUT", "users/" + created.id, { isActive: true });
  await post("login", { ...user, password: "incorrect" }, 401, "");
  const login = await post("login", user, 200, "");
  assert.ok(login.token);
  await get("users", 403, login.token);
  assert.ok((await get("users/" + created.id)).lastLoginAt);
  await post(
    "rooms",
    {
      roomId: "321",
      roomName: "Lab",
      userId: "alice",
      config: { maxParticipants: 1, audioConfig: {sampleRate: 16000,channels: 1} },
    },
    201,
  );
  await post(
    "rooms",
    { userId: "alice", roomName: "oops", config: { maxParticipants: 101 } },
    400,
  );
  await post("rooms", { userId: "alice", roomName: "Invalid", config: { audioConfig: {sampleRate: 7999} } }, 400);
  assert.equal((await get("rooms/321")).config.audioConfig.sampleRate, 16000);
  // A duplicate name must not leave a pending room occupying the new number.
  const secondRoom = { roomId: "322", roomName: "lab", userId: "alice" };
  await post("rooms", secondRoom, 409);
  await get("rooms/322", 404);
  await post("rooms", { ...secondRoom, roomName: "Alice's room" }, 201);
  await del("rooms/322", 204);
  const entry = { roomId: "321", userId: "alice", display: "Alice" };
  await post("rooms/join", entry);
  await post("rooms/join", entry);
  await post("rooms/join", { ...entry, userId: "bob" }, 409);
  await post("rooms/321/configure", { ...entry, audio: { muted: true } });
  const members = await get("rooms/321/participants");
  assert.equal(members.count, 1);
  assert.equal(members.participants[0].audioMuted, true);
  await del("rooms/321", 409);
  await post("rooms/leave", entry, 204);
  assert.equal((await get("rooms/321")).participants, 0);
  await post("redis/set", { key: "sample", value: { n: 42 }, ttl: 1 });
  assert.deepEqual((await get("redis/get/sample")).value, { n: 42 });
  await pause(1100);
  assert.equal((await get("redis/exists/sample")).exists, false);
  await get("redis/get/sample", 404);
  const saved = { label: "Alice's room", values: [1, null, true] };
  await post("redis/set", { key: "saved", value: "old" });
  await post("redis/set", { key: "saved", value: saved });
  await stop();
  await start();
  assert.deepEqual((await get("redis/get/saved")).value, saved);
  await del("redis/delete/saved", 204);
  assert.equal((await get("redis/exists/saved")).exists, false);
  assert.equal((await get("rooms/321")).roomName, "Lab");
  assert.equal((await get("users/" + created.id)).firstName, "Alice");
  await get("rooms", 200, login.token);
  remote = await startBridge(token, {TURN_URL:"turn:turn.example.org",TURN_SECRET:"test-turn-key"});
  const ice = await api("GET", "ice", undefined, 200, login.token, remote.url);
  const turn = ice.iceServers[0];
  assert.equal(turn.urls, "turn:turn.example.org");
  assert.equal(turn.credential, createHmac("sha1","test-turn-key").update(turn.username).digest("base64"));
  await api("GET", "rooms", undefined, 200, login.token, remote.url);
  await get("monitoring/report", 403, login.token);
  await get("monitoring/metrics", 403, login.token);
  const replacement = await api("POST", "login", user, 200, "", remote.url);
  await get("rooms", 401, login.token);
  await get("rooms", 200, replacement.token);
  const compete = (base, name) => fetch(base + "/api/rooms/join", {
    method: "POST", headers: {"content-type":"application/json",authorization:"Bearer " + token},
    body: JSON.stringify({...entry,userId:name}),
  });
  const results = await Promise.all([compete(url,"a"), compete(remote.url,"b")]);
  assert.deepEqual(results.map(r=>r.status).sort(), [200,409]);
  const winner = (await results.find(r=>r.ok).json()).userId;
  await api("POST", "rooms/leave", {...entry,userId:winner}, 204, token, remote.url);
  console.log("PASS: shared login, revocation and concurrent admission across two gateways");
  await del("rooms/321", 204);
  await get("rooms/321", 404);
  await del("users/" + created.id, 204);
  await get("users/" + created.id, 404);
  await api("PUT", "users/" + created.id, { phone: "6002" }, 404);
  await del("users/" + created.id, 404);
  console.log(
    "PASS: user authentication, permissions, persistence, room limits, TTL and cleanup",
  );
  async function connect(target = url) {
    const { ticket } = await get("ws/connect");
    const client = new WebSocket(
      target.replace("http:", "ws:") + "/ws?ticket=" + ticket,
    );
    const hello = once(client, "message");
    const { id } = JSON.parse((await hello)[0].data);
    assert.ok(id);
    return { client, id, ticket };
  }
  const a = await connect(),
    b = await connect(remote.url);
  const reused = new WebSocket(
    url.replace("http:", "ws:") + "/ws?ticket=" + a.ticket,
  );
  await new Promise((resolve, reject) => {
    reused.onopen = () =>
      reject(new Error("one-use ticket was accepted twice"));
    reused.onerror = resolve;
  });
  const message = async (target, action) => {
    const msg = once(target.client, "message");
    await action();
    return JSON.parse((await msg)[0].data);
  };
  const send = (payload) => () => a.client.send(JSON.stringify(payload));
  assert.equal((await message(a, send({ type: "ping" }))).type, "pong");
  assert.equal(
    (await message(b, send({ type: "private", to: b.id, data: "hi" }))).data,
    "hi",
  );
  assert.equal(
    (await message(b, send({ type: "broadcast", data: "hello" }))).data,
    "hello",
  );
  const joined = await message(b, () => post("rooms/join", entry));
  assert.equal(joined.type, "joined");
  assert.equal(joined.roomId, "321");
  a.client.close();
  b.client.close();
  await post("rooms/leave", entry, 204);
  await remote.stop();
  remote = null;
  console.log(
    "PASS: WebSocket heartbeat, unicast, broadcast and membership event",
  );
  await stop();
  const snapshot = {
    users: [
      {
        id: 23,
        username: "imported",
        email: "imported@example.org",
        first_name: "Imported",
        is_active: 1,
        phone: "6002",
      },
    ],
    rooms: [
      {
        room_id: "123",
        room_name: "Imported",
        creator_id: "23",
        max_participants: 100,
        config: {audioEnabled: false},
        uuid: "e88c80b6-580d-4db5-9434-c971e9c0e586",
      },
      {
        room_id: "old-room",
        room_name: "Team",
        creator_id: "23",
        max_participants: 6,
      },
      {
        room_id: "100",
        room_name: "Meeting",
        creator_id: "23",
        max_participants: 8,
      },
      {
        room_id: "101",
        room_name: "Retired",
        creator_id: "23",
        max_participants: 8,
        deleted_at: "2023-12-08",
      },
    ],
  };
  const importData = (value) =>
    spawnSync(binary, ["import"], {
      input: JSON.stringify(value),
      timeout: 3000,
      env: testEnv,
      encoding: "utf8",
    });
  assert.equal(
    importData({ ...snapshot, rooms: [...snapshot.rooms, ...snapshot.rooms] })
      .status,
    1,
  );
  const imported = importData(snapshot);
  assert.equal(imported.status, 0, imported.stderr);
  assert.deepEqual(JSON.parse(imported.stdout), {
    users: 1,
    roomIds: { 123: "123", 100: "100", "old-room": "101" },
  });
  assert.equal(importData(snapshot).status, 1);
  await start();
  const room = await get("rooms/123");
  assert.equal(room.maxParticipants, 100);
  assert.equal(room.config.audioEnabled, false);
  assert.equal(room.uuid, snapshot.rooms[0].uuid);
  assert.equal((await get("users/23")).firstName, "Imported");
  await post("login", { username: "imported", password: "password" }, 401, "");
  await api("PUT", "users/23", { password: "new-user-password" });
  assert.ok(
    (
      await post(
        "login",
        { username: "imported", password: "new-user-password" },
        200,
        "",
      )
    ).token,
  );
  await del("users/23", 204);
  for (const id of [100,101,123]) await del("rooms/" + id, 204);
  console.log(
    "PASS: transactional account and room import, duplicate protection and password reset",
  );
} finally {
  clearTimeout(timeout);
  if (server) await stop();
  if (remote) await remote.stop();
}
