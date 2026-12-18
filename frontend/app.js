const $ = (id) => document.getElementById(id);
$("identity").onsubmit = (event) => event.preventDefault();
const room = $("room"),
  remote = document.querySelector("audio");
let pc, mic, endpoint, timeout, poll, callId, events, resume, retryEvents;
room.oninput = () => ($("number").textContent = "9" + room.value);

function api(path, options = {}) {
  const headers = { ...options.headers };
  if ($("token").value) headers.Authorization = "Bearer " + $("token").value;
  if (options.body) headers["Content-Type"] = "application/json";
  return fetch(path, { ...options, headers });
}
function stopMonitor() {
  clearTimeout(timeout);
  clearInterval(poll);
  poll = null;
  clearTimeout(retryEvents);
  if (events) {
    events.onclose = null;
    events.close();
  }
  events = null;
}
function leave(message = "已离开房间") {
  stopMonitor();
  resume = null;
  if (endpoint) api(endpoint, { method: "DELETE", keepalive: true }).catch(() => {});
  if (callId)
    api("/api/pbx/call/" + callId, {
      method: "DELETE",
      keepalive: true,
    }).catch(() => {});
  endpoint = callId = null;
  $("dial").textContent = "呼叫";
  pc?.close();
  pc = null;
  mic?.getTracks().forEach((t) => t.stop());
  remote.srcObject = null;
  room.disabled =
    $("display").disabled =
    $("token").disabled =
    $("join").disabled =
    $("join").hidden =
      false;
  $("mute").hidden = $("leave").hidden = $("dial").disabled = true;
  $("mute").textContent = "静音";
  $("state").textContent = message;
  $("result").textContent = "";
  $("members").replaceChildren();
}

async function refresh(peer, path) {
  const res = await api(path + "/participants").catch(() => null);
  if (pc !== peer) return;
  if (res?.status === 401) return leave("登录已过期，请重新加入");
  if (!res?.ok) return;
  const { count, participants, activeSpeakerId, recording } = await res.json();
  if (pc !== peer) return;
  $("state").textContent = "已连接 · " + count + " 个端点" + (recording ? " · 正在录音" : "");
  $("members").replaceChildren(
    ...participants.map((p) => {
      const li = document.createElement("li");
      const name = p.display || (p.kind === "webrtc" ? "浏览器 " + p.id.slice(-4) : p.userId);
      li.textContent =
        name +
        " · " +
        p.kind.toUpperCase() +
        (p.audioMuted ? " · 已静音" : p.speaking ? " · 发言中" : "");
      if (p.id === activeSpeakerId) li.classList.add("speaker");
      return li;
    }),
  );
}
async function subscribe(peer, path) {
  function retry() {
    if (pc === peer) retryEvents = setTimeout(() => subscribe(peer, path), 1500);
  }
  const data = await api("/api/ws/connect")
    .then((res) => (res.ok ? res.json() : null))
    .catch(() => null);
  if (!data) return retry();
  const { ticket } = data;
  if (pc !== peer) return;
  events = new WebSocket(
    (location.protocol === "https:" ? "wss://" : "ws://") + location.host + "/ws?ticket=" + ticket,
  );
  events.onclose = retry;
  events.onmessage = (e) => {
    const msg = JSON.parse(e.data);
    if (msg.roomId === String(Number(room.value)) || msg.type === "refresh") refresh(peer, path);
  };
}
async function checkCall() {
  if (!callId) return;
  const id = callId;
  const res = await api("/api/pbx/call/" + id).catch(() => null);
  const state = res?.ok ? (await res.json()).state : null;
  if (id !== callId) return;
  if (res?.status === 404 || state === "cancelling") {
    callId = null;
    $("dial").textContent = "呼叫";
    $("result").textContent = "呼叫已结束";
  } else if (state === "answered") {
    $("result").textContent = "分机已接听";
    $("dial").textContent = "挂断";
  } else if (state === "ringing") $("result").textContent = "分机振铃中…";
}
$("leave").onclick = () => leave();
window.addEventListener("pagehide", () => leave());
$("mute").onclick = async () => {
  const [track] = mic.getAudioTracks();
  const muted = track.enabled;
  track.enabled = !muted;
  $("mute").textContent = muted ? "取消静音" : "静音";
  const res = await api(endpoint, {
    method: "PATCH",
    body: JSON.stringify({ muted }),
  }).catch(() => null);
  if (!res?.ok) $("result").textContent = "静音状态同步失败";
};
// Each successful offer rotates the in-memory credential. Only a fresh SDP
// exchange can replace a browser's media transport on another gateway.
async function negotiate(path, config, previous) {
  if (previous && pc !== previous) return;
  stopMonitor();
  $("state").textContent = previous ? "正在恢复连接…" : "正在连接…";
  $("mute").disabled = $("dial").disabled = true;
  const peer = (pc = new RTCPeerConnection(config));
  const [track] = mic.getAudioTracks();
  try {
    peer.ontrack = (e) => {
      if (pc === peer) remote.srcObject = new MediaStream([e.track]);
    };
    peer.addTrack(track, mic);
    await peer.setLocalDescription(await peer.createOffer());
    let res;
    const deadline = Date.now() + (previous ? 5500 : 10000);
    do {
      if (pc !== peer) return;
      res = await api(path + "/webrtc?display=" + encodeURIComponent($("display").value), {
        method: "POST",
        headers: previous ? { "X-RTP-Resume": resume } : {},
        body: JSON.stringify(peer.localDescription),
        signal: AbortSignal.timeout(previous ? 2500 : 10000),
      }).catch(() => null);
      if (!previous || (res && res.status < 500)) break;
      await new Promise((done) => setTimeout(done, 350));
    } while (Date.now() < deadline);
    if (!res?.ok) {
      if (res?.status === 401) throw Error("登录已过期，请重新加入");
      if (previous) throw Error("无法恢复连接，请重新加入");
      if (res?.status === 409) throw Error("房间已满或账号已加入");
      throw Error("音频协商失败，请检查网络");
    }
    const answer = await res.json();
    const next = path + "/webrtc/" + answer.id;
    if (pc !== peer) {
      await api(next, { method: "DELETE", keepalive: true }).catch(() => {});
      return;
    }
    endpoint = next;
    resume = answer.resume;
    if (answer.muted) track.enabled = false;
    $("mute").textContent = track.enabled ? "静音" : "取消静音";
    timeout = setTimeout(() => {
      if (pc === peer) leave("连接超时，请检查网络和媒体端口");
    }, 12000);
    peer.onconnectionstatechange = () => {
      if (pc !== peer || peer.connectionState !== "connected" || poll) return;
      clearTimeout(timeout);
      $("state").textContent = "已连接";
      $("mute").disabled = $("dial").disabled = false;
      refresh(peer, path);
      subscribe(peer, path);
      monitor(peer, path, config);
    };
    await peer.setRemoteDescription({ type: "answer", sdp: answer.sdp });
    if (pc !== peer) return;
    $("join").hidden = true;
    $("mute").hidden = $("leave").hidden = false;
  } catch (error) {
    if (pc === peer) leave(error.message);
  } finally {
    previous?.close();
  }
}

function monitor(peer, path, config) {
  // The mixer sends frames even during silence. A stopped packet counter
  // detects a dead gateway before the browser's ICE timeout expires.
  let packets = 0,
    last = performance.now(),
    tick = 0;
  poll = setInterval(async () => {
    if (pc !== peer) return;
    if (++tick % 2 === 0) {
      refresh(peer, path);
      checkCall();
    }
    const stats = await peer.getStats().catch(() => null);
    if (pc !== peer) return;
    const inbound = stats && [...stats.values()].find((s) => s.type === "inbound-rtp");
    if (inbound && inbound.packetsReceived !== packets) {
      packets = inbound.packetsReceived;
      last = performance.now();
    }
    if (peer.connectionState === "failed" || performance.now() - last >= 3000) {
      negotiate(path, config, peer);
    }
  }, 1000);
}

$("join").onclick = async () => {
  if (!room.reportValidity()) return;
  const path = "/api/rooms/" + Number(room.value);
  room.disabled = $("token").disabled = $("display").disabled = $("join").disabled = true;
  $("state").textContent = "正在连接…";
  try {
    const auth = await api("/api/ice");
    if (auth.status === 401) throw Error("请填写有效的访问令牌");
    if (!auth.ok) throw Error("无法读取网络配置");
    const config = await auth.json();
    mic = await navigator.mediaDevices.getUserMedia({ audio: true });
    await negotiate(path, config);
  } catch (e) {
    leave(e.message);
  }
};
$("dial").onclick = async () => {
  const peer = pc;
  $("dial").disabled = true;
  try {
    if (callId) {
      const res = await api("/api/pbx/call/" + callId, {
        method: "DELETE",
      });
      if (pc !== peer) return;
      if (!res.ok && res.status !== 404) throw Error("请在分机端挂断");
      callId = null;
      $("dial").textContent = "呼叫";
      $("result").textContent = "呼叫已结束";
      return;
    }
    const res = await api("/api/pbx/call", {
      method: "POST",
      body: JSON.stringify({
        extension: $("extension").value,
        roomId: room.value,
      }),
    });
    if (!res.ok)
      throw Error(
        res.status === 404
          ? "分机尚未注册"
          : res.status === 403
            ? "外呼需要管理员权限"
            : "呼叫失败",
      );
    const { callId: id } = await res.json();
    if (pc !== peer) {
      await api("/api/pbx/call/" + id, {
        method: "DELETE",
        keepalive: true,
      });
      return;
    }
    callId = id;
    $("dial").textContent = "取消";
    $("result").textContent = "已发出邀请，等待分机接听…";
  } catch (e) {
    $("result").textContent = e.message;
  } finally {
    if (peer === pc) $("dial").disabled = false;
  }
};

// Keep login credentials in this page only, including during ICE recovery.
$("account-mode").onclick = () => {
  if (pc) return;
  $("login").hidden = !$("login").hidden;
  $("identity").hidden = !$("login").hidden;
  $("account-mode").textContent = $("login").hidden ? "账号登录" : "使用访问令牌";
  $("join").disabled = !$("login").hidden;
};
$("login").onsubmit = async (event) => {
  event.preventDefault();
  $("sign-in").disabled = true;
  try {
    const res = await fetch("/api/login", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ username: $("username").value, password: $("password").value }),
    });
    if (!res.ok) throw Error("登录失败，请检查用户名和密码");
    $("token").value = (await res.json()).token;
    $("token").hidden = true;
    $("display").value = $("username").value;
    $("login").hidden = $("account-mode").hidden = true;
    $("identity").hidden = $("sign-out").hidden = $("join").disabled = false;
    $("state").textContent = "已登录";
  } catch (e) {
    $("state").textContent = e.message;
  } finally {
    $("password").value = "";
    $("sign-in").disabled = false;
  }
};
$("sign-out").onclick = async () => {
  leave();
  const reply = await api("/api/logout", { method: "POST" }).catch(() => null);
  $("token").value = $("display").value = "";
  $("identity").hidden = $("sign-out").hidden = $("join").disabled = true;
  $("login").hidden = $("account-mode").hidden = $("token").hidden = false;
  $("state").textContent =
    reply?.ok || reply?.status === 401 ? "已退出登录" : "已从本页退出，服务器未确认会话撤销";
};
