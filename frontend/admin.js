// Everything returned by a gateway, including room names, is untrusted text.
const $ = (id) => document.getElementById(id);
const views = {
  overview: "运行概览",
  users: "用户管理",
  rooms: "房间管理",
  sip: "SIP 分机",
  calls: "通话记录",
  quality: "实时音质",
  alarms: "告警中心",
  recordings: "录音管理",
  cluster: "集群节点",
};
const states = {
  completed: "已结束",
  failed: "失败",
  connected: "已连接",
  connecting: "连接中",
  inviting: "呼叫中",
  answered: "已接听",
  held: "保持中",
  ringing: "振铃中",
  running: "录音中",
  stopping: "正在停止",
  ready: "已保存",
};
let key = "",
  view = "overview",
  epoch = 0,
  page = 0,
  busy = false;
const size = 30;
const fmtDate = (v) => (v ? new Date(v).toLocaleString("zh-CN", { hour12: false }) : "—");
const fmt = (value, unit = "") => (Number.isFinite(value) ? Number(value.toFixed(2)) + unit : "—");
const esc = encodeURIComponent;
function tag(type, text, css) {
  const el = document.createElement(type);
  if (text != null) el.textContent = text;
  if (css) el.className = css;
  return el;
}
function append(el, children) {
  for (const item of children.flat(Infinity)) {
    if (item != null) el.append(item instanceof Node ? item : String(item));
  }
  return el;
}
function pill(text, good = true) {
  return tag("span", text, good ? "pill" : "pill off");
}
function state(text) {
  return pill(states[text] ?? text, text !== "failed");
}
function table(title, columns, rows, empty = "暂无数据") {
  const panel = tag("section", null, "panel");
  panel.append(tag("h2", title));
  if (!rows.length) return append(panel, [tag("div", empty, "empty")]);
  const grid = tag("table");
  const head = grid.createTHead().insertRow();
  for (const col of columns) head.append(tag("th", col));
  const body = grid.createTBody();
  for (const values of rows) {
    const tr = body.insertRow();
    values.forEach((item, i) => {
      const td = tr.insertCell();
      td.dataset.label = columns[i];
      append(td, [item ?? "—"]);
    });
  }
  return append(panel, [append(tag("div", null, "scroll"), [grid])]);
}
function summary(values) {
  return append(
    tag("div", null, "stats"),
    Object.entries(values).map(([name, value]) =>
      append(tag("div", null, "stat"), [tag("small", name), tag("b", value)]),
    ),
  );
}
function button(text, action, handler) {
  const el = tag("button", text);
  el.type = "button";
  el.dataset.action = action;
  el.onclick = async () => {
    el.disabled = true;
    try {
      await handler();
    } catch (e) {
      report(e);
    } finally {
      el.disabled = false;
    }
  };
  return el;
}
function report(e) {
  $(key ? "feedback" : "auth-error").textContent = e.message;
}
async function api(path, method = "GET", body, download = false) {
  const headers = { authorization: "Bearer " + key };
  if (body !== undefined) headers["content-type"] = "application/json";
  const response = await fetch("/api/" + path, {
    headers,
    method,
    body: JSON.stringify(body),
    cache: "no-store",
    signal: AbortSignal.timeout(12000),
  });
  if (!response.ok)
    throw Error(
      {
        400: "请检查输入内容",
        401: "令牌无效或已过期",
        403: "需要管理员权限",
        404: "记录不存在或已失效",
        409: "操作冲突，请检查名称、容量和在线状态",
        502: "媒体服务无法处理请求",
        503: "该服务尚未启用或暂不可用",
      }[response.status] ?? "请求失败 (" + response.status + ")",
    );
  if (download) return response;
  return response.status === 204 ||
    (response.status === 202 && !response.headers.get("content-type"))
    ? null
    : response.json();
}
function input([name, title, type = "text", value = "", optional = false]) {
  const label = tag("label", title);
  const control = tag("input");
  Object.assign(control, {
    name,
    type,
    value,
    required: !optional,
    autocomplete: type === "password" ? "new-password" : "off",
  });
  if (type === "password") control.minLength = 8;
  if (name === "digit") {
    control.maxLength = 1;
    control.pattern = "[0-9A-Da-d*#]";
  }
  if (type === "number") {
    control.min = 1;
    control.max = name === "maxParticipants" ? 100 : 65535;
  }
  label.append(control);
  return label;
}
function dialog(title, fields = []) {
  const dlg = $("confirm");
  $("confirm-title").textContent = title;
  $("fields").replaceChildren(...fields.map(input));
  dlg.returnValue = "";
  dlg.showModal();
  return new Promise((resolve) =>
    dlg.addEventListener(
      "close",
      () => {
        const result =
          dlg.returnValue === "yes"
            ? Object.fromEntries(new FormData(dlg.querySelector("form")))
            : null;
        $("fields").replaceChildren();
        resolve(result);
      },
      { once: true },
    ),
  );
}
function details(panel) {
  $("details").querySelector("div").replaceChildren(panel);
  if (!$("details").open) $("details").showModal();
}
function editor(id, fields, label, save) {
  const form = tag("form", null, "editor");
  form.id = id;
  const submit = tag("button", label);
  form.append(...fields.map(input), submit);
  form.onsubmit = async (e) => {
    e.preventDefault();
    submit.disabled = true;
    try {
      await save(Object.fromEntries(new FormData(form)));
      form.reset();
      page = 0;
      await refresh();
    } catch (e) {
      report(e);
    } finally {
      submit.disabled = false;
    }
  };
  return form;
}
function act(label, name, title, path, method, body) {
  return button(label, name, async () => {
    if (title && !(await dialog(title))) return;
    await api(path, method, body);
    await refresh();
  });
}
function pager(next) {
  const controls = tag("div", null, "pager");
  const move = (label, step) =>
    button(label, "page", async () => {
      page += step;
      await refresh();
    });
  if (page) controls.append(move("上一页", -1));
  if (page || next) controls.append(tag("small", "第 " + (page + 1) + " 页"));
  if (next) controls.append(move("下一页", 1));
  return controls;
}
function users(data) {
  return [
    table(
      "账号 · " + data.total,
      ["用户名", "邮箱", "状态", "上次登录", "操作"],
      data.users.map((u) => {
        const path = "users/" + u.id;
        return [
          u.username,
          u.email,
          pill(u.isActive ? "启用" : "停用", u.isActive),
          u.lastLoginAt || "—",
          [
            button("编辑", "edit", async () => {
              const change = await dialog("编辑 " + u.username, [
                ["email", "邮箱", "email", u.email],
                ["phone", "电话", "tel", u.phone || "", true],
                ["password", "重设密码（留空保留）", "password", "", true],
              ]);
              if (!change) return;
              if (!change.password) delete change.password;
              await api(path, "PUT", change);
              await refresh();
            }),
            act(
              u.isActive ? "停用" : "启用",
              "toggle",
              "变更 " + u.username + " 的账号状态？",
              path,
              "PUT",
              { isActive: !u.isActive },
            ),
            act("删除", "delete", "删除账号 " + u.username + " 及其会话？", path, "DELETE"),
          ],
        ];
      }),
    ),
    pager((page + 1) * size < data.total),
  ];
}
async function memberList(id) {
  const path = "rooms/" + id;
  const data = await api(path + "/participants");
  const change = async (url, body) => {
    await api(url, "POST", body);
    await memberList(id);
    await refresh();
  };
  details(
    table(
      "房间 " + id + (data.recording ? " · 正在录音" : ""),
      ["成员", "接入方式", "状态", "操作"],
      data.participants.map((p) => [
        p.display || p.userId,
        p.kind,
        p.audioMuted ? "已静音" : p.speaking ? "发言中" : "空闲",
        [
          button(p.audioMuted ? "取消静音" : "静音", "mute", () =>
            change(path + "/configure", { userId: p.userId, audio: { muted: !p.audioMuted } }),
          ),
          button("移出", "remove", async () => {
            if (await dialog("从房间移出 " + (p.display || p.userId) + "？"))
              await change("rooms/leave", { roomId: id, userId: p.userId });
          }),
        ],
      ]),
    ),
  );
}
function rooms(data) {
  return [
    table(
      "房间 · " + data.length,
      ["房号", "名称", "类型", "成员 / 上限", "操作"],
      data.map((r) => [
        r.roomId,
        r.roomName,
        r.persistent ? "持久" : "临时",
        r.participants + " / " + r.maxParticipants,
        [
          button("成员", "members", () => memberList(r.roomId)),
          r.participants
            ? act(
                "录音",
                "record",
                "已告知所有参会者并获得同意，开始录制 " + r.roomName + " 的混音和分轨？",
                "recordings",
                "POST",
                { roomId: Number(r.roomId) },
              )
            : act(
                "删除",
                "delete",
                "删除空房间 " + r.roomName + "？",
                "rooms/" + r.roomId,
                "DELETE",
              ),
        ],
      ]),
    ),
  ];
}
function sip([cluster, calls]) {
  return [
    table(
      "注册分机",
      ["分机", "所属网关", "到期时间", "操作"],
      cluster.extensions.map((e) => [
        e.extension,
        e.node,
        fmtDate(e.expiresAt),
        [
          button("邀请入会", "dial", async () => {
            const req = await dialog("呼叫分机 " + e.extension, [["roomId", "房间号", "number"]]);
            if (req) {
              await api("pbx/call", "POST", { ...req, extension: e.extension });
              await refresh();
            }
          }),
          act(
            "注销",
            "unregister",
            "注销分机 " + e.extension + " 当前注册？终端可以重新注册。",
            "pbx/extensions/" + esc(e.extension),
            "DELETE",
          ),
        ],
      ]),
      "暂无注册分机",
    ),
    table(
      "通话通道",
      ["通话标识", "分机", "房号", "状态", "操作"],
      calls.map((c) => [
        c.callId,
        c.extension,
        c.roomId,
        [state(c.state), c.selfMuted ? pill("话机自静音", false) : null],
        [
          c.telephoneEvent &&
          ["sendrecv", "sendonly"].includes(c.mediaDirection) &&
          ["answered", "held"].includes(c.state)
            ? button("发送按键", "dtmf", async () => {
                const req = await dialog("向 " + c.extension + " 发送按键", [
                  ["digit", "单个按键 0–9、*、# 或 A–D", "text"],
                ]);
                if (req)
                  await api("pbx/call/" + esc(c.callId) + "/dtmf", "POST", {
                    digit: req.digit.toUpperCase(),
                  });
              })
            : null,
          act("挂断", "hangup", "结束这次通话？", "pbx/call/" + esc(c.callId), "DELETE"),
        ],
      ]),
    ),
  ];
}
const metrics = (q) => [
  fmt(q?.packetLoss, "%"),
  fmt(q?.jitter, " ms"),
  fmt(q?.rtt, " ms"),
  fmt(q?.mos),
];
async function history(id) {
  const item = await api("monitoring/calls/" + esc(id));
  details(
    table(
      "通话 " + item.callId,
      ["时间", "事件", "丢包", "抖动", "往返", "MOS"],
      item.history.map((h) => [fmtDate(h.timestamp), h.event, ...metrics(h.quality)]),
    ),
  );
}
function calls(data, live) {
  const headings = live ? ["丢包", "抖动", "往返", "MOS"] : ["状态", "开始时间", "时长"];
  return [
    table(
      live ? "在线通话 · 每 5 秒刷新" : "通话记录",
      ["房号", "协议", "通话标识", ...headings, "操作"],
      data
        .slice(0, size)
        .map((c) => [
          c.roomId,
          c.protocol.toUpperCase(),
          c.callId,
          ...(live
            ? metrics(c.quality)
            : [state(c.state), fmtDate(c.startedAt), fmt(c.durationMs / 1000, " s")]),
          button("详情", "history", () => history(c.sessionId)),
        ]),
    ),
    pager(data.length > size),
  ];
}
function alarms(data) {
  return [
    table(
      "质量告警",
      ["发生时间", "房号", "通话标识", "异常", "处理"],
      data
        .slice(0, size)
        .map((a) => [
          fmtDate(a.timestamp),
          a.roomId,
          button(a.callId, "history", () => history(a.sessionId)),
          a.issues
            .map(
              (i) =>
                (({ packet_loss: "丢包", jitter: "抖动", rtt: "往返时延", mos: "音质评分" })[
                  i.type
                ] || i.type) +
                " " +
                fmt(i.value),
            )
            .join(" · "),
          a.acknowledgedAt
            ? fmtDate(a.acknowledgedAt) + " 已确认"
            : act("确认告警", "ack", null, "monitoring/alerts/" + a.id + "/ack", "POST"),
        ]),
    ),
    pager(data.length > size),
  ];
}
async function download(id, name) {
  const response = await api("recordings/" + id + "/" + esc(name), "GET", undefined, true);
  if (window.showSaveFilePicker) {
    const handle = await window.showSaveFilePicker({ suggestedName: id + "-" + name });
    return response.body.pipeTo(await handle.createWritable());
  }
  const link = tag("a");
  link.download = id + "-" + name;
  link.href = URL.createObjectURL(await response.blob());
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href), 30000);
}
function recordings(data) {
  return [
    table(
      "录音文件",
      ["房号", "开始时间", "状态", "网关接管次数", "缺失帧", "操作"],
      data.slice(0, size).map((r) => [
        r.roomId,
        fmtDate(r.startedAt),
        state(r.state),
        r.recoveries ?? 0,
        r.droppedFrames,
        r.state === "running"
          ? act(
              "停止录音",
              "stop",
              "结束房间 " + r.roomId + " 的录音？",
              "recordings/" + r.id + "/stop",
              "POST",
            )
          : r.state === "ready"
            ? button("查看音轨", "tracks", () =>
                details(
                  table(
                    "房间 " + r.roomId,
                    ["文件", "时长", "大小", "操作"],
                    r.files.map((f) => [
                      f.name === "mix.wav" ? "房间混音" : f.name,
                      fmt(f.durationMs / 1000, " s"),
                      fmt(f.bytes / 1024 / 1024, " MB"),
                      button("下载", "download", () => download(r.id, f.name)),
                    ]),
                  ),
                ),
              )
            : "—",
      ]),
    ),
    pager(data.length > size),
  ];
}
function nodes(cluster) {
  return table(
    "媒体节点",
    ["地址", "地域", "状态", "席位占用", "操作"],
    cluster.media.map((n) => {
      const bar = tag("progress");
      if (n.healthy) {
        bar.max = n.capacity;
        bar.value = n.used;
      }
      return [
        n.address,
        n.region || "—",
        pill(!n.healthy ? "失联" : n.draining ? "排空中" : "在线", n.healthy && !n.draining),
        n.healthy ? [bar, n.used + " / " + n.capacity] : "—",
        cluster.canDrain
          ? act(
              n.draining ? "恢复接入" : "排空",
              "drain",
              (n.draining ? "恢复接入 " : "迁移房间并停止新分配 ") + n.address + "？",
              "cluster/drain",
              "POST",
              { address: n.address, draining: !n.draining },
            )
          : "—",
      ];
    }),
  );
}
function cluster(data) {
  return [
    nodes(data),
    table(
      "网关实例",
      ["实例", "在线成员", "SIP 通话", "租约到期"],
      data.gateways.map((n) => [n.node, n.members, n.calls, fmtDate(n.expiresAt)]),
    ),
  ];
}
function overview([stats, data]) {
  return [
    summary({
      在线通话: stats.activeCalls,
      累计通话: stats.totalCalls,
      注册分机: data.extensions.length,
      在线网关: data.gateways.length,
    }),
    nodes(data),
    table(
      "质量告警累计",
      ["丢包", "抖动", "往返时延", "MOS"],
      [
        [
          stats.qualityIssues.packetLoss,
          stats.qualityIssues.jitter,
          stats.qualityIssues.rtt,
          stats.qualityIssues.mos,
        ],
      ],
    ),
  ];
}
const screens = {
  overview: () => Promise.all([api("monitoring/report"), api("cluster")]).then(overview),
  users: () => api("users?limit=" + size + "&page=" + (page + 1)).then(users),
  rooms: () => api("rooms").then(rooms),
  sip: () => Promise.all([api("cluster"), api("pbx/channels")]).then(sip),
  calls: (q) => api("monitoring/calls?" + q).then((data) => calls(data, false)),
  quality: (q) => api("monitoring/calls?active=true&" + q).then((data) => calls(data, true)),
  alarms: (q) => api("monitoring/alerts?" + q).then(alarms),
  recordings: (q) => api("recordings?" + q).then(recordings),
  cluster: () => api("cluster").then(cluster),
};
async function refresh() {
  const id = ++epoch;
  busy = true;
  $("feedback").textContent = "";
  try {
    const components = await screens[view]("limit=" + (size + 1) + "&offset=" + page * size);
    if (epoch !== id) return;
    $("rows").replaceChildren(...components);
    $("rows").dataset.loaded = view;
    $("updated").textContent =
      "更新于 " + new Date().toLocaleTimeString("zh-CN", { hour12: false });
  } catch (e) {
    if (epoch === id) report(e);
  } finally {
    if (epoch === id) busy = false;
  }
}
function select(name) {
  view = name;
  page = 0;
  $("title").textContent = views[view];
  $("mobile-nav").value = view;
  for (const item of document.querySelectorAll("[data-view]"))
    item.toggleAttribute("aria-current", item.dataset.view === view);
  $("rows").replaceChildren();
  delete $("rows").dataset.loaded;
  const actions = $("actions");
  actions.replaceChildren();
  if (view === "users")
    actions.append(
      editor(
        "create-user",
        [
          ["username", "用户名"],
          ["email", "邮箱", "email"],
          ["password", "初始密码", "password"],
        ],
        "添加用户",
        (data) => api("users", "POST", data),
      ),
    );
  if (view === "rooms")
    actions.append(
      editor(
        "create-room",
        [
          ["roomName", "房间名称"],
          ["roomId", "房间号（可选）", "number", "", true],
          ["maxParticipants", "人数上限", "number", 10],
        ],
        "创建房间",
        (data) =>
          api("rooms", "POST", {
            roomName: data.roomName,
            roomId: data.roomId || undefined,
            userId: "admin",
            config: { maxParticipants: Number(data.maxParticipants) },
          }),
      ),
    );
  return refresh();
}
for (const [name, title] of Object.entries(views)) {
  const option = button(title, "navigate", () => select(name));
  option.dataset.view = name;
  document.querySelector("nav").append(option);
  $("mobile-nav").append(new Option(title, name));
}
$("mobile-nav").onchange = (e) => select(e.target.value);
$("gate").onsubmit = async (e) => {
  e.preventDefault();
  $("enter").disabled = true;
  $("auth-error").textContent = "";
  key = $("admin-token").value;
  try {
    await api("monitoring/report");
    $("gate").hidden = true;
    $("workspace").hidden = false;
    await select("overview");
  } catch (e) {
    key = "";
    report(e);
  } finally {
    $("admin-token").value = "";
    $("enter").disabled = false;
  }
};
$("reload").onclick = refresh;
$("logout").onclick = () => {
  key = "";
  epoch++;
  busy = false;
  $("workspace").hidden = true;
  $("gate").hidden = false;
  $("rows").replaceChildren();
  $("actions").replaceChildren();
  $("details").querySelector("div").replaceChildren();
};
setInterval(() => {
  if (
    key &&
    !busy &&
    !document.hidden &&
    !document.querySelector("dialog[open]") &&
    ["overview", "quality", "cluster", "recordings"].includes(view)
  )
    refresh();
}, 5000);
