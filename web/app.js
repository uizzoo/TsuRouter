"use strict";
const $ = s => document.querySelector(s);
const $$ = s => [...document.querySelectorAll(s)];
let state = null, metrics = null, setupRequired = false;
const history = { down: [], up: [] };

function toast(msg) {
  const t = $("#toast"); t.textContent = msg; t.classList.remove("hidden");
  setTimeout(() => t.classList.add("hidden"), 3200);
}
async function api(path, opts = {}) {
  const res = await fetch(path, {
    method: opts.method || "GET",
    headers: { "Content-Type": "application/json", "X-TsuRouter": "1" },
    body: opts.body ? JSON.stringify(opts.body) : undefined,
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.error || `HTTP ${res.status}`);
  return data;
}
const esc = s => String(s ?? "").replace(/[&<>"']/g,
  c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
function fmtRate(n) {
  if (!n) return "0 B/s";
  const u = ["B/s", "KB/s", "MB/s", "GB/s"]; let i = 0;
  while (n >= 1024 && i < 3) { n /= 1024; i++; }
  return n.toFixed(i ? 1 : 0) + " " + u[i];
}
const fmtBytes = n => fmtRate(n).replace("/s", "");

// ---- Dashboard card layout (order / width / hidden, localStorage) ----
const DASH_KEY = "tsurouter.dashboardLayout.v1";
const DASH_DEFAULT = { order: ["traffic", "core", "tsubasa", "paths", "import"],
  widths: { traffic: 2, paths: 2 }, hidden: [] };
let dashLayout = loadDashLayout();
let dashEditing = false;
function loadDashLayout() {
  try {
    const v = JSON.parse(localStorage.getItem(DASH_KEY) || "null");
    if (v && Array.isArray(v.order)) return { order: v.order,
      widths: v.widths || {}, hidden: Array.isArray(v.hidden) ? v.hidden : [] };
  } catch {}
  return JSON.parse(JSON.stringify(DASH_DEFAULT));
}
function saveDashLayout() {
  const grid = $("#dashboard-grid"); if (!grid) return;
  dashLayout.order = [...grid.querySelectorAll("[data-card]")].map(c => c.dataset.card);
  try { localStorage.setItem(DASH_KEY, JSON.stringify(dashLayout)); } catch {}
}
function applyDashLayout() {
  const grid = $("#dashboard-grid"); if (!grid) return;
  const cards = [...grid.querySelectorAll("[data-card]")];
  const byId = Object.fromEntries(cards.map(c => [c.dataset.card, c]));
  const ordered = [...dashLayout.order.filter(id => byId[id]),
    ...cards.map(c => c.dataset.card).filter(id => !dashLayout.order.includes(id))];
  ordered.forEach(id => grid.appendChild(byId[id]));
  cards.forEach(c => {
    const w = Math.min(3, Math.max(1, Number(dashLayout.widths[c.dataset.card]) || 1));
    c.classList.remove("w1", "w2", "w3"); c.classList.add("w" + w);
    c.classList.toggle("card-hidden", dashLayout.hidden.includes(c.dataset.card));
    const sel = c.querySelector(".dash-width"); if (sel) sel.value = String(w);
    const hideBtn = c.querySelector(".dash-hide");
    if (hideBtn) hideBtn.textContent = dashLayout.hidden.includes(c.dataset.card) ? "显示" : "隐藏";
  });
}
function moveCard(card, dir) {
  const sib = dir < 0 ? card.previousElementSibling : card.nextElementSibling;
  if (!sib || !sib.dataset.card) return;
  dir < 0 ? card.parentNode.insertBefore(card, sib)
          : card.parentNode.insertBefore(sib, card);
  saveDashLayout();
}
function initDashboardLayout() {
  const grid = $("#dashboard-grid"); if (!grid) return;
  grid.querySelectorAll("[data-card]").forEach(card => {
    const bar = document.createElement("div");
    bar.className = "dash-card-bar";
    bar.innerHTML = `<span class="dash-handle" draggable="true" title="拖动排序">⠿</span>
      <span class="dash-card-name">${esc(card.dataset.title || card.dataset.card)}</span>
      <button class="dash-up" title="上移">↑</button>
      <button class="dash-down" title="下移">↓</button>
      <select class="dash-width" title="宽度">
        <option value="1">S</option><option value="2">M</option><option value="3">L</option>
      </select>
      <button class="dash-hide">隐藏</button>`;
    card.prepend(bar);
    bar.querySelector(".dash-up").onclick = () => moveCard(card, -1);
    bar.querySelector(".dash-down").onclick = () => moveCard(card, 1);
    bar.querySelector(".dash-width").onchange = e => {
      dashLayout.widths[card.dataset.card] = Number(e.target.value);
      applyDashLayout(); saveDashLayout();
    };
    bar.querySelector(".dash-hide").onclick = () => {
      const id = card.dataset.card;
      dashLayout.hidden = dashLayout.hidden.includes(id)
        ? dashLayout.hidden.filter(x => x !== id) : [...dashLayout.hidden, id];
      applyDashLayout(); saveDashLayout();
    };
    const handle = bar.querySelector(".dash-handle");
    handle.addEventListener("dragstart", e => {
      card.classList.add("dragging");
      e.dataTransfer.effectAllowed = "move";
      e.dataTransfer.setData("text/plain", card.dataset.card);
    });
    handle.addEventListener("dragend", () => {
      card.classList.remove("dragging"); saveDashLayout();
    });
    card.addEventListener("dragover", e => {
      if (!dashEditing) return;
      const drag = grid.querySelector(".dragging");
      if (!drag || drag === card) return;
      e.preventDefault();
      const r = card.getBoundingClientRect();
      const after = (e.clientY - r.top) > r.height / 2;
      grid.insertBefore(drag, after ? card.nextSibling : card);
    });
  });
  applyDashLayout();
  $("#dash-edit").onclick = () => {
    dashEditing = !dashEditing;
    grid.classList.toggle("editing", dashEditing);
    $("#dash-edit").textContent = dashEditing ? "完成编辑" : "编辑布局";
    $("#dash-reset").classList.toggle("hidden", !dashEditing);
    $("#dash-edit-hint").classList.toggle("hidden", !dashEditing);
    if (!dashEditing) saveDashLayout();
  };
  $("#dash-reset").onclick = () => {
    dashLayout = JSON.parse(JSON.stringify(DASH_DEFAULT));
    try { localStorage.removeItem(DASH_KEY); } catch {}
    applyDashLayout(); saveDashLayout(); toast("已恢复默认布局");
  };
}


async function boot() {
  const health = await api("/api/v1/health");
  setupRequired = health.setupRequired;
  try {
    await api("/api/v1/auth/me");
    showApp();
  } catch {
    $("#login").classList.remove("hidden");
    if (setupRequired) {
      $("#login-hint").textContent = "首次使用：设置管理员密码";
      $("#login-btn").textContent = "设置并登录";
    }
  }
}
$("#login-form").addEventListener("submit", async e => {
  e.preventDefault();
  const password = $("#login-password").value;
  try {
    if (setupRequired) await api("/api/v1/auth/setup", { method: "POST", body: { password } });
    await api("/api/v1/auth/login", { method: "POST", body: { password } });
    $("#login").classList.add("hidden");
    showApp();
  } catch (err) { $("#login-error").textContent = err.message; }
});
$("#logout").onclick = async () => {
  await api("/api/v1/auth/logout", { method: "POST", body: {} }).catch(() => {});
  location.reload();
};

async function showApp() {
  $("#app").classList.remove("hidden");
  await refreshState();
  connectWs();
  setInterval(() => { if (!metrics) refreshMetrics(); }, 3000);
}
async function refreshState() {
  state = await api("/api/v1/state");
  renderAll();
}
async function refreshMetrics() {
  try { onMetrics(await api("/api/v1/metrics")); } catch {}
}
function connectWs() {
  const proto = location.protocol === "https:" ? "wss" : "ws";
  const ws = new WebSocket(`${proto}://${location.host}/api/v1/ws`);
  ws.onmessage = e => { try { onMetrics(JSON.parse(e.data)); } catch {} };
  ws.onclose = () => setTimeout(connectWs, 3000);
}
function onMetrics(m) {
  metrics = m;
  $("#speed-down").textContent = fmtRate(m.downloadRate);
  $("#speed-up").textContent = fmtRate(m.uploadRate);
  $("#conn-count").textContent = `${m.connectionCount} 连接`;
  $("#traffic-total").textContent =
    `累计 ↓ ${fmtBytes(m.downloadTotal)} · ↑ ${fmtBytes(m.uploadTotal)}`;
  history.down.push(m.downloadRate); history.up.push(m.uploadRate);
  if (history.down.length > 60) { history.down.shift(); history.up.shift(); }
  drawChart(); renderCores(); renderConnections();
}
function drawChart() {
  const c = $("#chart"); if (!c) return;
  const ctx = c.getContext("2d"), W = c.width, H = c.height;
  ctx.clearRect(0, 0, W, H);
  const max = Math.max(1024, ...history.down, ...history.up);
  const line = (data, color) => {
    ctx.beginPath(); ctx.strokeStyle = color; ctx.lineWidth = 2;
    data.forEach((v, i) => {
      const x = i / 59 * W, y = H - 8 - (v / max) * (H - 24);
      i ? ctx.lineTo(x, y) : ctx.moveTo(x, y);
    });
    ctx.stroke();
  };
  line(history.down, "#5eead4"); line(history.up, "#818cf8");
  ctx.fillStyle = "#93a0c2"; ctx.font = "13px system-ui";
  ctx.fillText(`↓ ${fmtRate(history.down.at(-1) || 0)}   ↑ ${fmtRate(history.up.at(-1) || 0)}`, 10, 18);
}
function renderCores() {
  if (!metrics) return;
  const cores = metrics.cores || {};
  const conc = cores.concord || {};
  $("#core-status").textContent =
    `Concord ${conc.running ? "运行中" : "未运行"}${cores.concordVersion ? " · " + cores.concordVersion : ""}`;
  $("#core-detail").innerHTML = `
    <p>Concord：<span class="badge">${conc.running ? "running" : "stopped"}</span>
    ${conc.pid ? `PID ${conc.pid}` : ""} ${conc.lastError ? `<span class="error">${esc(conc.lastError)}</span>` : ""}</p>
    <p class="muted">yamabiko：${esc(cores.yamabikoVersion || "未检测到二进制")}</p>`;
  const rows = (cores.tsubasa || []).map(n => {
    const m = n.metrics || {};
    return `<tr><td><span class="badge tsu">tsubasa</span> ${esc(n.name)}</td>
      <td>${n.sleeping ? "睡眠中（有流量自动唤醒）" : n.process?.running ? "运行中" : "未运行"}</td>
      <td>${m.rtt_ms != null ? Number(m.rtt_ms).toFixed(0) + " ms" : "—"}</td>
      <td>${m.loss_pct != null ? Number(m.loss_pct).toFixed(3) + "%" : "—"}</td>
      <td>${m.recovered ?? "—"}</td>
      <td>${m.btlbw_mbps != null ? Number(m.btlbw_mbps).toFixed(1) + " Mbps" : "—"}</td>
      <td>${n.adaptivePaths ? `${n.adaptivePaths.currentPaths}/${n.adaptivePaths.configuredPaths}` +
        (n.adaptivePaths.reason
          ? ` <span class="muted">${esc(n.adaptivePaths.reason)}</span>` : "") : "—"}</td></tr>`;
  }).join("");
  $("#tsubasa-detail").innerHTML = rows
    ? `<table><tr><th>节点</th><th>状态</th><th>RTT</th><th>残余丢包</th><th>FEC 补回</th><th>带宽估计</th><th>paths 当前/配置</th></tr>${rows}</table>`
    : `<p class="muted">还没有 tsubasa 节点，导入一条 tsubasa:// 链接试试。</p>`;
  const pct = v => v == null ? "—" : (Number(v) * 100).toFixed(2) + "%";
  const lossCls = v => v == null ? "" : v >= 0.05 ? "bad" : v >= 0.01 ? "warn" : "good";
  const es = cores.effectiveSettings || state?.settings || {};
  const chips = [
    `自适应 ${es.adaptivePaths === false ? "关" : "开"}`,
    `空闲 ${es.adaptiveIdlePaths ?? 1} 条 · ${es.adaptiveIdleMins ?? 5} 分钟降`,
    `忙时 ${es.adaptiveBusyPaths ? es.adaptiveBusyPaths + " 条" : "节点配置"} · ≥${es.adaptiveBusyKbps ?? 256} KiB/s 或 ≥${es.adaptiveBusyConns ?? 4} 连接 · ${es.adaptiveBusySecs ?? 30} 秒升`,
    `冷却 ${es.adaptiveCooldownSecs ?? 120} 秒`,
    `回收 ${es.yamabikoIdleSleepMins ? es.yamabikoIdleSleepMins + " 分钟" : "关"}`,
  ].map(t => `<span class="chip">${esc(t)}</span>`).join("");
  const fmtNum = v => v == null ? "—" : Number(v).toLocaleString("en-US");
  const nodeBlocks = (cores.tsubasa || []).map(n => {
    const ap = n.adaptivePaths || {};
    const running = !n.sleeping && n.process?.running;
    const count = (n.pathsDetail || []).length || ap.currentPaths || "—";
    const head = `<div class="path-node-head">
      <span class="dot ${n.sleeping ? "sleep" : running ? "on" : "off"}"></span>
      <span class="path-node-name">${esc(n.name)}</span>
      ${running ? `<span class="path-count">${count} / ${ap.configuredPaths ?? "—"} 条</span>` : ""}
      <span class="path-node-sub">${n.sleeping ? "睡眠中 · 有流量自动唤醒" : running
        ? esc(ap.reason || "") : "未运行"}</span></div>`;
    if (!running) return `<section class="path-node">${head}</section>`;
    const list = n.pathsDetail || [];
    if (!list.length) return `<section class="path-node">${head}<p class="muted path-empty">等待 paths 数据…</p></section>`;
    const rows = list.map((p, i) => {
      const st = p.dead ? ["已失效", "dead"] : p.active ? ["使用中", "active"] : ["备用探测", "standby"];
      return `<div class="path-row ${st[1]}">
        <span class="path-id">#${esc(p.id ?? i)}</span>
        <span class="path-state"><span class="pill ${st[1]}">${st[0]}</span>${p.activeIn ? `<span class="pill inbound">回程</span>` : ""}</span>
        <span class="path-num">${p.rttMs != null ? Number(p.rttMs).toFixed(0) + " ms" : "—"}</span>
        <span class="path-num path-loss ${lossCls(Math.max(p.loss ?? 0, p.lossIn ?? 0))}">↓ ${pct(p.lossIn)}&ensp;↑ ${pct(p.loss)}</span>
        <span class="path-num path-pkts">${fmtNum(p.sent)} / ${fmtNum(p.received)}</span>
      </div>`;
    }).join("");
    return `<section class="path-node">${head}
      <div class="path-table">
        <div class="path-row path-colhead"><span>Path</span><span>状态</span>
          <span class="path-num">RTT</span><span class="path-num">丢包 ↓/↑</span>
          <span class="path-num">包 发/收</span></div>
        ${rows}
      </div></section>`;
  }).join("");
  $("#paths-detail").innerHTML =
    `<div class="paths-settings"><span class="paths-settings-label">生效设置</span><div class="chips">${chips}</div></div>` +
    (nodeBlocks || `<p class="muted">还没有 tsubasa 节点。</p>`);
}
function renderConnections() {
  if (!metrics) return;
  const list = metrics.connections || [];
  $("#connections").innerHTML = list.length ? `<table>
    <tr><th>目标</th><th>链路</th><th>规则</th><th>↓/↑</th><th></th></tr>
    ${list.slice(0, 200).map(c => `<tr>
      <td>${esc(c.metadata?.host || c.metadata?.destinationIP || "")}:${esc(c.metadata?.destinationPort || "")}</td>
      <td>${esc((c.chains || []).join(" → "))}</td><td>${esc(c.rule || "")}</td>
      <td>${fmtBytes(c.download || 0)} / ${fmtBytes(c.upload || 0)}</td>
      <td><button data-close-conn="${esc(c.id)}">断开</button></td></tr>`).join("")}</table>`
    : `<p class="muted">暂无连接（Concord 未运行或无流量）。</p>`;
  $$("[data-close-conn]").forEach(b => b.onclick = async () => {
    await api(`/api/v1/connections/${b.dataset.closeConn}`, { method: "DELETE" });
    toast("已断开");
  });
}

function renderAll() {
  if (!state) return;
  renderNodes(); renderGroups(); renderSubs(); renderProfiles();
  $("#rules-text").value = (state.rules || []).join("\n");
  $("#dns-mode").value = state.dns.enhancedMode;
  $("#dns-ns").value = (state.dns.nameserver || []).join("\n");
  $("#dns-fallback").value = (state.dns.fallback || []).join("\n");
  $("#dns-respect").checked = state.dns.respectRules;
  $("#dns-ipv6").checked = state.dns.ipv6;
  $("#set-tun").checked = state.settings.tunEnable;
  $("#set-gateway").checked = state.settings.lanGateway;
  $("#set-cn").checked = state.settings.chinaDirect;
  $("#set-quic").checked = state.settings.blockQuicUdp443;
  $("#set-mode").value = state.settings.mode;
  $("#set-adaptive-paths").checked = state.settings.adaptivePaths !== false;
  $("#set-adaptive-idle-paths").value = state.settings.adaptiveIdlePaths ?? 1;
  $("#set-adaptive-busy-paths").value = state.settings.adaptiveBusyPaths ?? 0;
  $("#set-adaptive-idle-mins").value = state.settings.adaptiveIdleMins ?? 5;
  $("#set-adaptive-busy-secs").value = state.settings.adaptiveBusySecs ?? 30;
  $("#set-adaptive-busy-kbps").value = state.settings.adaptiveBusyKbps ?? 256;
  $("#set-adaptive-busy-conns").value = state.settings.adaptiveBusyConns ?? 4;
  $("#set-adaptive-cooldown").value = state.settings.adaptiveCooldownSecs ?? 120;
  $("#set-idle-sleep").value = state.settings.yamabikoIdleSleepMins ?? 10;
  $("#set-panel").checked = state.settings.panelEnabled !== false;
  $("#set-controller").value = state.settings.concordController || "0.0.0.0:19090";
}
function nodeTable(nodes, kind) {
  const filter = ($("#node-filter").value || "").toLowerCase();
  const rows = nodes.filter(n => n.name.toLowerCase().includes(filter)).map(n => `
    <tr><td><span class="badge ${kind === "tsubasa" ? "tsu" : ""}">${kind}</span> <b>${esc(n.name)}</b></td>
    <td>${esc(n.server || n.config?.server || "")}${n.config?.port ? ":" + n.config.port : ""}</td>
    <td>${esc(n.transport || n.kind || "")}${n.look ? " · look=" + esc(n.look) : ""}${n.obfs ? " · obfs" : ""}</td>
    <td>${n.enabled ? "启用" : "禁用"}${kind === "tsubasa"
      ? `<br><span class="muted">注入: ${(n.injectGroups || []).length
          ? esc(n.injectGroups.join("、")) : "自动"}</span>` : ""}</td>
    <td><button data-delay="${esc(n.name)}">测延迟</button>
        <button data-toggle-${kind}="${esc(n.id)}">${n.enabled ? "禁用" : "启用"}</button>
        <button data-edit-${kind}="${esc(n.id)}">编辑</button>
        <button data-del-${kind}="${esc(n.id)}">删除</button></td></tr>`).join("");
  return rows ? `<table><tr><th>名称</th><th>服务器</th><th>协议</th><th>状态</th><th></th></tr>${rows}</table>`
    : `<p class="muted">暂无节点。</p>`;
}
function renderNodes() {
  const warns = state.injectWarnings || [];
  $("#tsubasa-nodes").innerHTML =
    (warns.length ? `<p class="error">⚠ ${warns.map(esc).join("<br>⚠ ")}</p>` : "") +
    nodeTable(state.tsubasaNodes, "tsubasa");
  $("#proxy-nodes").innerHTML = nodeTable(state.proxyNodes, "proxy");
  $$("[data-delay]").forEach(b => b.onclick = async () => {
    b.textContent = "测试中…";
    try {
      const r = await api(`/api/v1/nodes/${encodeURIComponent(b.dataset.delay)}/delay`);
      b.textContent = `${r.delay ?? "?"} ms`;
    } catch (e) { b.textContent = "失败"; toast(e.message); }
  });
  $$("[data-del-tsubasa]").forEach(b => b.onclick = () => del(`/api/v1/tsubasa/nodes/${b.dataset.delTsubasa}`));
  $$("[data-del-proxy]").forEach(b => b.onclick = () => del(`/api/v1/proxy/nodes/${b.dataset.delProxy}`));
  $$("[data-toggle-tsubasa]").forEach(b => b.onclick = () => toggleNode("tsubasa", b.dataset.toggleTsubasa));
  $$("[data-toggle-proxy]").forEach(b => b.onclick = () => toggleNode("proxy", b.dataset.toggleProxy));
  $$("[data-edit-tsubasa]").forEach(b => b.onclick = () => editTsubasa(b.dataset.editTsubasa));
  $$("[data-edit-proxy]").forEach(b => b.onclick = () => editProxy(b.dataset.editProxy));
}
function toggleNode(kind, id) {
  const list = kind === "tsubasa" ? state.tsubasaNodes : state.proxyNodes;
  const n = list.find(x => x.id === id); if (!n) return;
  api(`/api/v1/${kind}/nodes/${id}`, { method: "PUT", body: { ...n, enabled: !n.enabled } })
    .then(() => { toast(n.enabled ? "已禁用" : "已启用"); refreshState(); })
    .catch(e => toast(e.message));
}
async function del(path) {
  if (!confirm("确定删除？")) return;
  await api(path, { method: "DELETE" }); toast("已删除"); refreshState();
}

// Group checkbox picker. Only groups that can actually receive the
// injection are offered: active YAML groups when a profile is active,
// manual groups otherwise; extraGroups (editing a profile) is exclusive.
// Resolves to selected names ([] = auto), or null on cancel.
function availableGroups() {
  const active = (state.profiles || []).find(p => p.id === state.activeProfileId);
  if (active) return (active.summary?.groups || []).map(name => ({ name, src: "YAML" }));
  return (state.groups || []).map(g => ({ name: g.name, src: "手动组" }));
}
function pickGroups(title, selected, extraGroups) {
  return new Promise(resolve => {
    const sel = new Set(selected || []);
    const groups = extraGroups
      ? extraGroups.map(name => ({ name, src: "YAML" }))
      : availableGroups();
    // Keep previously-selected groups that no longer exist visible (unchecked
    // removal is explicit; warning is shown elsewhere).
    for (const g of sel) if (!groups.some(x => x.name === g)) groups.push({ name: g, src: "不存在" });
    const overlay = document.createElement("div");
    overlay.className = "picker-overlay";
    overlay.innerHTML = `<div class="picker card">
      <h3>${esc(title)}</h3>
      <p class="muted">勾选要注入的策略组；全部不勾 = 自动（主选择组）。</p>
      <input type="search" placeholder="搜索策略组…" class="picker-search">
      <div class="picker-list"></div>
      <div class="row"><button class="primary picker-ok">确定</button>
      <button class="picker-auto">自动（清空）</button>
      <button class="picker-cancel">取消</button></div></div>`;
    document.body.appendChild(overlay);
    const list = overlay.querySelector(".picker-list");
    const paint = q => {
      const items = groups.filter(g => g.name.toLowerCase().includes(q.toLowerCase()));
      list.innerHTML = items.length ? items.map(g =>
        `<label class="check"><input type="checkbox" value="${esc(g.name)}"
          ${sel.has(g.name) ? "checked" : ""}> ${esc(g.name)}
          <span class="muted">${esc(g.src)}</span></label>`).join("")
        : `<p class="muted">没有匹配的策略组（先激活 YAML 或建手动组）。</p>`;
      list.querySelectorAll("input").forEach(cb => cb.onchange = () =>
        cb.checked ? sel.add(cb.value) : sel.delete(cb.value));
    };
    paint("");
    overlay.querySelector(".picker-search").oninput = e => paint(e.target.value);
    const done = v => { overlay.remove(); resolve(v); };
    overlay.querySelector(".picker-ok").onclick = () => done([...sel]);
    overlay.querySelector(".picker-auto").onclick = () => done([]);
    overlay.querySelector(".picker-cancel").onclick = () => done(null);
  });
}

async function editTsubasa(id) {
  const n = state.tsubasaNodes.find(x => x.id === id); if (!n) return;
  const name = prompt("名称", n.name); if (name == null) return;
  const server = prompt("服务器 host:port", n.server); if (server == null) return;
  const transport = prompt("transport: udp/tcp/faketcp/faketcp-auto/auto", n.transport); if (transport == null) return;
  const look = prompt("look: 空/quic/tls", n.look); if (look == null) return;
  const sni = prompt("sni 伪装域名", n.sni); if (sni == null) return;
  const paths = prompt("paths 多路径 1-8", n.advanced?.paths ?? 4); if (paths == null) return;
  const fecOn = prompt("FEC 启用? y/n", n.advanced?.fecEnabled === false ? "n" : "y"); if (fecOn == null) return;
  const fecMin = prompt("fec.min 最少修复包 (空或0=自适应, 无丢包不发)", n.advanced?.fecMin ?? "");
  if (fecMin == null) return;
  const fec = prompt("FEC 残余丢包目标 fec.target", n.advanced?.fecTarget ?? 0.001); if (fec == null) return;
  const fecGen = prompt("fec.gen 分组大小", n.advanced?.fecGen ?? 16); if (fecGen == null) return;
  const harq = prompt("FEC HARQ? y/n", n.advanced?.fecHarq === false ? "n" : "y"); if (harq == null) return;
  const ip = prompt("内层 IP (tun-addr, 空=默认 10.9.0.2/24)", n.ip ?? ""); if (ip == null) return;
  const hop = prompt("hop 间隔 (如 10m, 空=关)", n.advanced?.hop ?? ""); if (hop == null) return;
  const keepalive = prompt("keepalive 服务器探活间隔 (如 15s/30s/1m, 1s-10m)", n.advanced?.keepalive ?? "15s");
  if (keepalive == null) return;
  if (!/^\d+[sm]$/.test(keepalive.trim())) { toast("keepalive 格式应为如 15s、1m"); return; }
  const nums = [paths, fec, fecGen, fecMin.trim() === "" ? "0" : fecMin];
  if (nums.some(v => String(v).trim() === "" || !Number.isFinite(Number(v)))) {
    toast("paths/FEC 必须是数字（fec.target 不能留空）"); return;
  }
  if (!Number.isInteger(Number(paths)) || !Number.isInteger(Number(fecGen))
      || !Number.isInteger(Number(fecMin.trim() === "" ? "0" : fecMin))) {
    toast("paths/fec.gen/fec.min 必须是整数"); return;
  }
  if (n.advanced?.rawToml) toast("注意：该节点有 raw TOML，paths/FEC/keepalive 面板值不生效");
  const adv = { ...n.advanced, paths: Number(paths), fecTarget: Number(fec),
    fecEnabled: fecOn.trim().toLowerCase() !== "n",
    fecMin: fecMin.trim() === "" || Number(fecMin) === 0 ? null : Number(fecMin),
    fecGen: Number(fecGen), fecHarq: harq.trim().toLowerCase() !== "n",
    hop: hop.trim() ? hop.trim() : null, keepalive: keepalive.trim() };
  const injectGroups = await pickGroups(`节点 ${name} 注入哪些策略组？`, n.injectGroups);
  if (injectGroups == null) return;
  api(`/api/v1/tsubasa/nodes/${id}`, { method: "PUT",
    body: { ...n, name, server, transport, look, sni, ip: ip.trim(), advanced: adv, injectGroups } })
    .then(() => { toast("已保存"); refreshState(); }).catch(e => toast(e.message));
}
function editProxy(id) {
  const n = state.proxyNodes.find(x => x.id === id); if (!n) return;
  const text = prompt("Concord 节点 JSON（config 字段）", JSON.stringify(n.config, null, 2));
  if (text == null) return;
  try {
    const config = JSON.parse(text);
    api(`/api/v1/proxy/nodes/${id}`, { method: "PUT", body: { ...n, config } })
      .then(() => { toast("已保存"); refreshState(); }).catch(e => toast(e.message));
  } catch { toast("JSON 格式错误"); }
}
function allMembers() {
  return [...state.tsubasaNodes.map(n => n.name), ...state.proxyNodes.map(n => n.name),
    ...state.groups.map(g => g.name), "DIRECT", "REJECT",
    ...state.subscriptions.filter(s => s.kind === "concord").map(s => "provider:" + s.name)];
}
// Policy-group collapse state, persisted across rerenders/reloads.
// Map of "live:<name>" / "manual:<name>" -> true(collapsed)/false(expanded).
// Groups the user never toggled default to collapsed when there are many
// groups (>8) or the group has many members (>20).
const GROUP_COLLAPSE_KEY = "tsurouter.groupCollapsed.v1";
let groupCollapse = {};
try { groupCollapse = JSON.parse(localStorage.getItem(GROUP_COLLAPSE_KEY) || "{}") || {}; } catch { groupCollapse = {}; }
let lastLiveGroups = null; // cached for search / expand-all without refetch
function saveGroupCollapse() {
  try { localStorage.setItem(GROUP_COLLAPSE_KEY, JSON.stringify(groupCollapse)); } catch {}
}
function groupCollapsed(key, memberCount, totalGroups, searching) {
  if (searching) return false; // search matches auto-expand
  if (key in groupCollapse) return !!groupCollapse[key];
  return totalGroups > 8 || memberCount > 20;
}
function groupCard(key, titleHtml, bodyHtml, collapsed) {
  return `<div class="card group-card ${collapsed ? "collapsed" : ""}" data-group-key="${esc(key)}">
    <h3 class="group-head" data-toggle-group="${esc(key)}" role="button" tabindex="0"
      aria-expanded="${collapsed ? "false" : "true"}" title="点击折叠/展开">
      <span class="chev">${collapsed ? "▸" : "▾"}</span>${titleHtml}</h3>
    <div class="group-body">${bodyHtml}</div></div>`;
}
function setGroupCollapsedDom(card, collapsed) {
  card.classList.toggle("collapsed", collapsed);
  const head = card.querySelector("[data-toggle-group]");
  if (head) {
    head.setAttribute("aria-expanded", collapsed ? "false" : "true");
    const chev = head.querySelector(".chev");
    if (chev) chev.textContent = collapsed ? "▸" : "▾";
  }
}
async function renderGroups() {
  // Live groups from Concord controller (includes YAML profile groups and
  // subscription provider nodes), then manually defined groups.
  try {
    const r = await api("/api/v1/proxies");
    const proxies = r.proxies || {};
    lastLiveGroups = Object.values(proxies).filter(p => Array.isArray(p.all));
  } catch (e) {
    lastLiveGroups = { error: e.message };
  }
  paintGroups();
}
function paintGroups() {
  const query = ($("#group-filter")?.value || "").trim().toLowerCase();
  const searching = !!query;
  const match = (name, members) => !searching ||
    name.toLowerCase().includes(query) ||
    members.some(m => String(m).toLowerCase().includes(query));
  const liveGroups = Array.isArray(lastLiveGroups) ? lastLiveGroups : [];
  const total = liveGroups.length + state.groups.length;
  let live = "";
  if (lastLiveGroups && lastLiveGroups.error) {
    live = `<div class="card muted">读取 Concord 策略组失败：${esc(lastLiveGroups.error)}（核心未启动？）</div>`;
  } else {
    live = liveGroups.filter(g => match(g.name, g.all)).map(g => {
      const key = "live:" + g.name;
      return groupCard(key,
        `${esc(g.name)} <span class="badge">${esc(g.type)}</span>
         <span class="muted">${g.all.length} 成员 · 当前: ${esc(g.now || "—")}</span>`,
        `<div>${g.all.map(m =>
          `<span class="member ${g.now === m ? "selected" : ""}"
            ${g.type === "Selector" ? `data-select-group="${esc(g.name)}" data-member="${esc(m)}"` : ""}>${esc(m)}</span>`).join("")}
        </div>`,
        groupCollapsed(key, g.all.length, total, searching));
    }).join("");
    if (!liveGroups.length) live = `<div class="card muted">Concord 未运行或暂无策略组，启动核心后刷新。</div>`;
  }
  const manual = state.groups.filter(g =>
    match(g.name, g.members.length ? g.members : allMembers())).map(g => {
    const members = g.members.length ? g.members : allMembers();
    const key = "manual:" + g.name;
    return groupCard(key,
      `${esc(g.name)} <span class="badge">${esc(g.kind)}</span>
       <span class="muted">${members.length} 成员 · 当前: ${esc(g.selected || "—")}</span>`,
      `<div>${members.map(m =>
        `<span class="member ${g.selected === m ? "selected" : ""}"
          data-select-group="${esc(g.name)}" data-member="${esc(m)}">${esc(m)}</span>`).join("")}
      </div>
      <div class="row" style="margin-top:.6rem">
        <button data-edit-group="${esc(g.id)}">编辑成员/类型</button>
        <button data-del-group="${esc(g.id)}">删除</button>
      </div>`,
      groupCollapsed(key, members.length, total, searching));
  }).join("");
  $("#groups").innerHTML = (live + manual) ||
    `<div class="card muted">没有匹配「${esc(query)}」的策略组。</div>`;
  $$("[data-toggle-group]").forEach(head => {
    const toggle = () => {
      const card = head.closest(".group-card");
      const collapsed = !card.classList.contains("collapsed");
      groupCollapse[head.dataset.toggleGroup] = collapsed;
      saveGroupCollapse();
      setGroupCollapsedDom(card, collapsed);
    };
    head.onclick = toggle;
    head.onkeydown = e => {
      if (e.key === "Enter" || e.key === " ") { e.preventDefault(); toggle(); }
    };
  });
  $$("[data-select-group]").forEach(el => el.onclick = async () => {
    try {
      await api(`/api/v1/groups/${encodeURIComponent(el.dataset.selectGroup)}/select`,
        { method: "PUT", body: { member: el.dataset.member } });
      toast(`已切换 ${el.dataset.selectGroup} → ${el.dataset.member}`);
      refreshState();
    } catch (e) { toast(e.message); }
  });
  $$("[data-del-group]").forEach(b => b.onclick = () => del(`/api/v1/groups/${b.dataset.delGroup}`));
  $$("[data-edit-group]").forEach(b => b.onclick = () => {
    const g = state.groups.find(x => x.id === b.dataset.editGroup); if (!g) return;
    const kind = prompt("类型 select/url-test/fallback/load-balance/smart", g.kind); if (kind == null) return;
    const members = prompt(`成员（逗号分隔，可选: ${allMembers().join(", ")}）`, g.members.join(","));
    if (members == null) return;
    api(`/api/v1/groups/${g.id}`, { method: "PUT", body: { ...g, kind,
      members: members.split(",").map(s => s.trim()).filter(Boolean) } })
      .then(() => { toast("已保存"); refreshState(); }).catch(e => toast(e.message));
  });
}
function renderSubs() {
  $("#subscriptions").innerHTML = state.subscriptions.length ? `<table>
    <tr><th>名称</th><th>类型</th><th>地址</th><th>更新</th><th></th></tr>
    ${state.subscriptions.map(s => `<tr><td>${esc(s.name)}</td><td>${esc(s.kind)}</td>
      <td class="muted">${esc(s.url)}</td>
      <td>${s.lastUpdatedUnix ? new Date(s.lastUpdatedUnix * 1000).toLocaleString() : "—"}</td>
      <td><button data-refresh-sub="${esc(s.id)}">更新</button>
          <button data-del-sub="${esc(s.id)}">删除</button></td></tr>`).join("")}</table>`
    : `<p class="muted">暂无订阅。</p>`;
  $$("[data-del-sub]").forEach(b => b.onclick = () => del(`/api/v1/subscriptions/${b.dataset.delSub}`));
  $$("[data-refresh-sub]").forEach(b => b.onclick = async () => {
    b.textContent = "更新中…";
    try { await api(`/api/v1/subscriptions/${b.dataset.refreshSub}/refresh`, { method: "POST", body: {} });
      toast("订阅已更新"); refreshState();
    } catch (e) { toast(e.message); b.textContent = "更新"; }
  });
}

function renderProfiles() {
  const el = $("#profiles"); if (!el || !state) return;
  const list = state.profiles || [];
  el.innerHTML = list.length ? `<table>
    <tr><th>文件</th><th>内容</th><th>状态</th><th></th></tr>
    ${list.map(p => {
      const s = p.summary || {};
      const active = state.activeProfileId === p.id;
      return `<tr><td><b>${esc(p.name)}</b><br><span class="muted">${esc(p.filename)} · ${esc(p.source)}</span></td>
        <td>${s.proxyCount ?? "?"} 节点 · ${(s.groups || []).length} 策略组 ·
            ${(s.providers || []).length} 订阅 provider · ${s.ruleCount ?? "?"} 规则
            ${(s.warnings || []).map(w => `<br><span class="muted">⚠ ${esc(w)}</span>`).join("")}</td>
        <td>${active ? '<span class="badge tsu">已激活</span>' : "未激活"}</td>
        <td>${active
          ? `<button data-deactivate-profile>停用</button>`
          : `<button data-activate-profile="${esc(p.id)}">激活</button>`}
          ${p.url ? `<button data-refresh-profile="${esc(p.id)}">更新</button>` : ""}
          <button data-edit-profile="${esc(p.id)}">编辑注入组</button>
          <button data-del-profile="${esc(p.id)}">删除</button></td></tr>`;
    }).join("")}</table>`
    : `<p class="muted">还没有 YAML 配置文件。上传你的 mihomo/Concord YAML 后激活即可。</p>`;
  $$("[data-activate-profile]").forEach(b => b.onclick = async () => {
    try { await api(`/api/v1/profiles/${b.dataset.activateProfile}/activate`,
        { method: "POST", body: {} });
      toast("YAML 配置已激活，tsubasa 节点已注入策略组"); refreshState(); }
    catch (e) { toast(e.message); }
  });
  $$("[data-deactivate-profile]").forEach(b => b.onclick = async () => {
    await api("/api/v1/profiles/deactivate", { method: "POST", body: {} });
    toast("已停用 YAML 配置，回到面板自建规则"); refreshState();
  });
  $$("[data-refresh-profile]").forEach(b => b.onclick = async () => {
    b.textContent = "更新中…";
    try { await api(`/api/v1/profiles/${b.dataset.refreshProfile}/refresh`,
        { method: "POST", body: {} });
      toast("YAML 订阅已更新"); refreshState(); }
    catch (e) { toast(e.message); b.textContent = "更新"; }
  });
  $$("[data-del-profile]").forEach(b => b.onclick = () =>
    del(`/api/v1/profiles/${b.dataset.delProfile}`));
  $$("[data-edit-profile]").forEach(b => b.onclick = async () => {
    const p = (state.profiles || []).find(x => x.id === b.dataset.editProfile);
    if (!p) return;
    const injectGroups = await pickGroups(
      `配置文件 ${p.name}：tsubasa 节点默认注入哪些组？（节点单独设置优先）`, p.injectGroups, p.summary?.groups);
    if (injectGroups == null) return;
    try {
      const full = await api(`/api/v1/profiles/${p.id}`);
      await api(`/api/v1/profiles/${p.id}`, { method: "PUT", body: { ...full, injectGroups } });
      toast("已保存"); refreshState();
    } catch (e) { toast(e.message); }
  });
}
async function importProfile(body) {
  const r = await api("/api/v1/profiles", { method: "POST", body: { ...body, activate: true } });
  const s = r.summary || {};
  toast(`YAML 已激活：${s.proxyCount ?? "?"} 节点 · ${(s.groups || []).length} 策略组 · ${s.ruleCount ?? "?"} 规则`);
  refreshState();
}
$("#upload-profile").onclick = async () => {
  const file = $("#profile-file").files[0];
  if (!file) { toast("先选择 YAML 文件"); return; }
  try {
    const content = await file.text();
    await importProfile({ name: file.name.replace(/\.(ya?ml|txt)$/i, ""),
      filename: file.name, content, source: "upload" });
  } catch (e) { toast(e.message); }
};
$("#import-profile-url").onclick = async () => {
  const url = $("#profile-url").value.trim();
  if (!url) { toast("先填写 YAML 订阅 URL"); return; }
  try { await importProfile({ name: "YAML 订阅", filename: "subscription.yaml", url, source: "url" }); }
  catch (e) { toast(e.message); }
};
$("#paste-profile").onclick = async () => {
  const content = $("#profile-paste").value.trim();
  if (!content) { toast("先粘贴 YAML 内容"); return; }
  try { await importProfile({ name: "粘贴的 YAML", filename: "pasted.yaml", content, source: "upload" }); }
  catch (e) { toast(e.message); }
};

// navigation
$$("#nav button").forEach(b => b.onclick = () => {
  $$("#nav button").forEach(x => x.classList.toggle("active", x === b));
  $$(".view").forEach(v => v.classList.toggle("hidden", v.id !== "view-" + b.dataset.view));
  $("#view-title").textContent = b.textContent;
  if (b.dataset.view === "logs") loadLogs();
  if (b.dataset.view === "system") loadDiag();
});
async function loadLogs() {
  const r = await api("/api/v1/logs");
  $("#logs").textContent = (r.logs || []).join("\n") || "暂无日志";
}
async function loadDiag() {
  $("#diagnostics").textContent = JSON.stringify(await api("/api/v1/system/diagnostics"), null, 2);
}
$("#refresh-logs").onclick = loadLogs;
$("#refresh-diag").onclick = loadDiag;
$("#node-filter").oninput = renderNodes;
$("#group-filter").oninput = () => { if (state) paintGroups(); };
function setAllGroupsCollapsed(collapsed) {
  $$("#groups .group-card").forEach(card => {
    groupCollapse[card.dataset.groupKey] = collapsed;
    setGroupCollapsedDom(card, collapsed);
  });
  saveGroupCollapse();
}
$("#groups-expand-all").onclick = () => setAllGroupsCollapsed(false);
$("#groups-collapse-all").onclick = () => setAllGroupsCollapsed(true);

$("#import-btn").onclick = async () => {
  try {
    const r = await api("/api/v1/tsubasa/import",
      { method: "POST", body: { text: $("#import-text").value } });
    toast(`导入完成：tsubasa +${r.added}/~${r.updated}，普通节点 +${r.proxyAdded}` +
      (r.errors?.length ? `，${r.errors.length} 条失败` : ""));
    refreshState();
  } catch (e) { toast(e.message); }
};
$("#add-tsubasa").onclick = async () => {
  const link = prompt("粘贴 tsubasa:// 链接，或留空手动填写");
  if (link) {
    try { await api("/api/v1/tsubasa/import", { method: "POST", body: { text: link } });
      toast("已导入"); refreshState(); } catch (e) { toast(e.message); }
    return;
  }
  const name = prompt("名称"); if (!name) return;
  const server = prompt("服务器 host:port"); if (!server) return;
  const password = prompt("密码"); if (password == null) return;
  try {
    await api("/api/v1/tsubasa/nodes", { method: "POST",
      body: { name, server, password, transport: "udp", look: "quic", sni: "www.bing.com" } });
    toast("已添加"); refreshState();
  } catch (e) { toast(e.message); }
};
$("#add-proxy").onclick = async () => {
  const link = prompt("粘贴 vless:// / trojan:// / ss:// / vmess:// 链接"); if (!link) return;
  try { await api("/api/v1/tsubasa/import", { method: "POST", body: { text: link } });
    toast("已导入"); refreshState(); } catch (e) { toast(e.message); }
};
$("#export-tsubasa").onclick = async () => {
  const r = await api("/api/v1/tsubasa/export");
  await navigator.clipboard.writeText((r.links || []).join("\n")).catch(() => {});
  toast("tsubasa 链接已复制到剪贴板（含密码，勿分享）");
};
$("#add-group").onclick = async () => {
  const name = prompt("策略组名称"); if (!name) return;
  const kind = prompt("类型 select/url-test/fallback/load-balance/smart", "select"); if (!kind) return;
  try { await api("/api/v1/groups", { method: "POST", body: { name, kind, members: [] } });
    toast("已创建（成员为空时自动包含全部节点）"); refreshState(); }
  catch (e) { toast(e.message); }
};
$("#add-sub").onclick = async () => {
  const name = prompt("订阅名称"); if (!name) return;
  const url = prompt("订阅 URL"); if (!url) return;
  const kind = prompt("类型 concord（Clash 订阅）/ tsubasa（tsubasa:// 列表）", "concord"); if (!kind) return;
  try { await api("/api/v1/subscriptions", { method: "POST", body: { name, url, kind } });
    toast("已添加"); refreshState(); } catch (e) { toast(e.message); }
};
$("#save-rules").onclick = async () => {
  const rules = $("#rules-text").value.split("\n").map(s => s.trim()).filter(Boolean);
  try { await api("/api/v1/rules", { method: "PUT", body: { rules } });
    toast("规则已保存并重载"); } catch (e) { toast(e.message); }
};
$("#save-dns").onclick = async () => {
  const dns = { ...state.dns, enhancedMode: $("#dns-mode").value,
    nameserver: $("#dns-ns").value.split("\n").map(s => s.trim()).filter(Boolean),
    fallback: $("#dns-fallback").value.split("\n").map(s => s.trim()).filter(Boolean),
    respectRules: $("#dns-respect").checked, ipv6: $("#dns-ipv6").checked };
  try { await api("/api/v1/dns", { method: "PUT", body: dns }); toast("DNS 已保存"); refreshState(); }
  catch (e) { toast(e.message); }
};
const saveSettings = async () => {
  const numIds = ["#set-adaptive-idle-paths", "#set-adaptive-busy-paths",
    "#set-adaptive-idle-mins", "#set-adaptive-busy-secs", "#set-adaptive-busy-kbps",
    "#set-adaptive-busy-conns", "#set-adaptive-cooldown", "#set-idle-sleep"];
  if (numIds.some(id => $(id).value.trim() === ""
      || !Number.isInteger(Number($(id).value)))) {
    toast("自适应 paths / 空闲回收参数必须是整数，不能留空"); return;
  }
  const settings = { ...state.settings, tunEnable: $("#set-tun").checked,
    lanGateway: $("#set-gateway").checked, chinaDirect: $("#set-cn").checked,
    blockQuicUdp443: $("#set-quic").checked, mode: $("#set-mode").value,
    adaptivePaths: $("#set-adaptive-paths").checked,
    adaptiveIdlePaths: Number($("#set-adaptive-idle-paths").value),
    adaptiveBusyPaths: Number($("#set-adaptive-busy-paths").value),
    adaptiveIdleMins: Number($("#set-adaptive-idle-mins").value),
    adaptiveBusySecs: Number($("#set-adaptive-busy-secs").value),
    adaptiveBusyKbps: Number($("#set-adaptive-busy-kbps").value),
    adaptiveBusyConns: Number($("#set-adaptive-busy-conns").value),
    adaptiveCooldownSecs: Number($("#set-adaptive-cooldown").value),
    yamabikoIdleSleepMins: Number($("#set-idle-sleep").value) };
  try { await api("/api/v1/settings", { method: "PUT", body: settings });
    toast("设置已保存"); await refreshState(); refreshMetrics(); } catch (e) { toast(e.message); }
};
$("#save-settings").onclick = saveSettings;
$("#save-tsubasa-settings").onclick = saveSettings;
$("#save-panel").onclick = async () => {
  const panelEnabled = $("#set-panel").checked;
  if (!panelEnabled && !confirm("关闭 Web 面板后将裸核运行：日常管理用 zashboard，导入节点/重新打开面板需 SSH 输入 tr。确定关闭？")) return;
  const settings = { ...state.settings, panelEnabled,
    concordController: $("#set-controller").value.trim() };
  try { await api("/api/v1/settings", { method: "PUT", body: settings });
    if (!panelEnabled) { toast("面板已关闭，正在切换到裸核状态页…");
      setTimeout(() => location.reload(), 800); }
    else { toast("面板 / controller 设置已保存"); refreshState(); } }
  catch (e) { toast(e.message); }
};
$("#show-plan").onclick = async () => {
  const plan = await api("/api/v1/system/transparent-plan");
  const el = $("#plan"); el.classList.remove("hidden");
  el.textContent = Object.entries(plan).map(([k, v]) => `## ${k}\n${v}`).join("\n");
};
for (const [id, action] of [["#core-start", "start"], ["#core-stop", "stop"], ["#core-reload", "reload"]]) {
  $(id).onclick = async () => {
    try { await api(`/api/v1/cores/${action}`, { method: "POST", body: {} });
      toast("核心操作完成"); refreshMetrics(); }
    catch (e) { toast(e.message); }
  };
}
$("#backup-btn").onclick = async () => {
  const r = await api("/api/v1/backup");
  const blob = new Blob([r.backup], { type: "application/json" });
  const a = document.createElement("a");
  a.href = URL.createObjectURL(blob); a.download = "tsurouter-backup.json"; a.click();
};
$("#restore-btn").onclick = async () => {
  try { await api("/api/v1/backup/restore",
      { method: "POST", body: { backup: $("#restore-text").value } });
    toast("备份已恢复"); refreshState(); } catch (e) { toast(e.message); }
};
$("#change-password").onclick = async () => {
  try { await api("/api/v1/auth/password",
      { method: "POST", body: { password: $("#new-password").value, which: "admin" } });
    toast("管理员密码已修改"); } catch (e) { toast(e.message); }
};
$("#set-viewer").onclick = async () => {
  try { await api("/api/v1/auth/password",
      { method: "POST", body: { password: $("#viewer-password").value, which: "viewer" } });
    toast("只读密码已设置"); } catch (e) { toast(e.message); }
};
$("#show-yaml").onclick = async () => {
  const r = await api("/api/v1/config/concord.yaml");
  const el = $("#yaml"); el.classList.remove("hidden"); el.textContent = r.yaml;
};
initDashboardLayout();
boot().catch(e => { $("#login").classList.remove("hidden"); $("#login-error").textContent = e.message; });
