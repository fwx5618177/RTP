// Firefox BiDi checks actual gateway pages, PostgreSQL state and SIP commands.
import assert from "node:assert/strict";
import { createSocket } from "node:dgram";
import { once } from "node:events";
import { launchFirefox } from "./firefox.mjs";
import { startBridge, startMedia } from "./bridge.mjs";
const admin = "console-test-only";
let media,
  gateway,
  browser,
  page,
  ownRoom = false,
  ownUser = false;
const phone = createSocket("udp4");
let rtp;
const errors = [];
const api = (path, token = admin) =>
  fetch(gateway.url + "/api/" + path, { headers: { authorization: "Bearer " + token } });
const wait = (selector, text) =>
  page.waitForFunction(
    (sel, value) => document.querySelector(sel)?.textContent.includes(value),
    {},
    selector,
    text,
  );
const fill = async (sel, value) =>
  page.evaluate(
    (sel, value) => {
      document.querySelector(sel).value = value;
    },
    sel,
    value,
  );

try {
  media = await startMedia();
  gateway = await startBridge(admin, { MEDIA_ADDR: media.address });
  assert.equal((await api("rooms/9301")).status, 404);
  assert.ok(!(await (await api("users")).json()).some((u) => u.username === "rtc-console-test"));
  browser = await launchFirefox();
  page = await browser.newPage();
  page.on("pageerror", (e) => errors.push(String(e)));
  page.setDefaultTimeout(7500);
  await page.setViewport({ width: 1350, height: 900 });
  const url = gateway.url;
  assert.equal((await page.goto(url + "/admin")).status(), 200);
  await fill("#admin-token", admin);
  await page.click("#enter");
  await wait("#workspace", "媒体节点");
  await page.click('[data-view="users"]');
  await page.waitForSelector("#create-user");
  await fill("#create-user [name=username]", "rtc-console-test");
  await fill("#create-user [name=email]", "rtc-console-test@example.org");
  await fill("#create-user [name=password]", "test-console-pass");
  await page.click("#create-user button");
  await wait("#rows", "rtc-console-test@example.org");
  const user = (await (await api("users")).json()).find((u) => u.username === "rtc-console-test");
  assert.ok(user?.isActive);
  ownUser = true;
  await page.click('[data-view="rooms"]');
  await page.waitForSelector("#create-room");
  await fill("#create-room [name=roomName]", "控制台测试 <b>");
  await fill("#create-room [name=roomId]", "9301");
  await page.click("#create-room button");
  await wait("#rows", "控制台测试 <b>");
  assert.equal((await api("rooms/9301")).status, 200);
  ownRoom = true;
  await page.click('[data-view="sip"]');
  phone.bind(0, "127.0.0.1");
  await once(phone, "listening");
  const message = [
    "REGISTER sip:localhost SIP/2.0",
    "Via: SIP/2.0/UDP 127.0.0.1:" + phone.address().port + ";branch=z9hG4bKsample",
    "From: <sip:777@localhost>;tag=sip",
    "To: <sip:777@localhost>",
    "Call-ID: console-registration",
    "CSeq: 1 REGISTER",
    "Expires: 600",
    "Content-Length: 0",
    "",
    "",
  ].join("\r\n");
  phone.send(message, gateway.sipPort, "127.0.0.1");
  const [reply] = await once(phone, "message", { signal: AbortSignal.timeout(2500) });
  assert.match(reply.toString(), /^SIP\/2.0 200/);
  await page.click("#reload");
  await wait("#rows", "777");
  await page.click('[data-action="unregister"]');
  await page.click("#confirm-yes");
  await wait("#rows", "暂无注册分机");
  assert.equal((await (await api("cluster")).json()).extensions.length, 0);
  rtp = createSocket("udp4");
  rtp.bind(0, "127.0.0.1");
  await once(rtp, "listening");
  const tone = Promise.withResolvers();
  rtp.on("message", (packet) => {
    if ((packet[1] & 127) === 107 && packet[13] & 128) tone.resolve(packet[12]);
  });
  const sdp =
    "v=0\r\nc=IN IP4 127.0.0.1\r\nm=audio " +
    rtp.address().port +
    " RTP/AVP 0 107\r\na=rtpmap:107 telephone-event/8000\r\n";
  const signal = (method, seq, to, body = "") =>
    phone.send(
      [
        method + " sip:99301@localhost SIP/2.0",
        "Via: SIP/2.0/UDP 127.0.0.1:" + phone.address().port + ";branch=z9hG4bKcall" + seq,
        "From: <sip:777@localhost>;tag=caller",
        "To: " + to,
        "Call-ID: console-tone",
        "CSeq: " + seq + " " + method,
        "Content-Type: application/sdp",
        "Content-Length: " + body.length,
        "",
        body,
      ].join("\r\n"),
      gateway.sipPort,
      "127.0.0.1",
    );
  signal("INVITE", 1, "<sip:99301@localhost>", sdp);
  const [answer] = await once(phone, "message", { signal: AbortSignal.timeout(2500) });
  assert.match(answer.toString(), /^SIP\/2.0 200/);
  const dest = /^To: (.*)$/m.exec(answer.toString())[1];
  signal("ACK", 1, dest);
  await page.waitForFunction(
    async (token) =>
      (
        await (
          await fetch("/api/pbx/call/console-tone", {
            headers: { Authorization: "Bearer " + token },
          })
        ).json()
      ).state === "answered",
    {},
    admin,
  );
  await page.click("#reload");
  await page.waitForSelector('[data-action="dtmf"]');
  await page.click('[data-action="dtmf"]');
  await fill("#fields [name=digit]", "#");
  await page.click("#confirm-yes");
  assert.equal(
    await Promise.race([tone.promise, new Promise((resolve) => setTimeout(resolve, 2000, null))]),
    11,
  );
  signal("BYE", 2, dest);
  const [hungup] = await once(phone, "message", { signal: AbortSignal.timeout(2500) });
  assert.match(hungup.toString(), /^SIP\/2.0 200/);
  for (const view of ["calls", "quality", "alarms", "recordings", "cluster"]) {
    await page.click('[data-view="' + view + '"]');
    await page.waitForFunction(
      (view) => document.querySelector("#rows")?.dataset.loaded === view,
      {},
      view,
    );
  }
  await wait("#rows", media.address);
  if (process.env.RTP_UI_SHOTS)
    await page.screenshot({ path: process.env.RTP_UI_SHOTS + "/console.png" });
  await page.setViewport({ width: 390, height: 844 });
  assert.equal(
    await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth),
    true,
  );
  if (process.env.RTP_UI_SHOTS)
    await page.screenshot({ path: process.env.RTP_UI_SHOTS + "/mobile.png" });
  await page.click("#logout");
  await page.waitForSelector("#gate", { visible: true });
  assert.equal(await page.evaluate(() => localStorage.length + sessionStorage.length), 0);
  await page.goto(url);
  await page.click("#account-mode");
  await fill("#username", "rtc-console-test");
  await fill("#password", "test-console-pass");
  await page.click("#sign-in");
  await page.waitForSelector("#sign-out", { visible: true });
  const session = await page.evaluate(() => document.querySelector("#token").value);
  assert.equal((await api("cluster", session)).status, 403);
  assert.equal((await api("recordings", session)).status, 403);
  assert.equal((await api("rooms", session)).status, 200);
  await page.click("#sign-out");
  await page.waitForSelector("#sign-in", { visible: true });
  assert.equal((await api("rooms", session)).status, 401);
  assert.deepEqual(errors, []);
  console.log(
    "PASS: admin pages, accounts, rooms, SIP unregister and DTMF, narrow viewport and user logout",
  );
} finally {
  if (gateway) {
    const users = await (await api("users")).json();
    const user = users.find((u) => u.username === "rtc-console-test");
    for (const path of [
      ...(ownRoom ? ["rooms/9301"] : []),
      ...(user && ownUser ? ["users/" + user.id] : []),
    ])
      await fetch(gateway.url + "/api/" + path, {
        method: "DELETE",
        headers: { authorization: "Bearer " + admin },
      });
  }
  phone.close();
  rtp?.close();
  await browser?.close();
  await gateway?.stop();
  await media?.stop();
}
