"use strict";
const $ = s => document.querySelector(s);
const $$ = s => [...document.querySelectorAll(s)];
let state = null, metrics = null, setupRequired = false;
let role = null, appShown = false;
const isAdmin = () => role === "admin";
const history = { down: [], up: [] };

let toastTimer = null;
function toast(msg) {
  const t = $("#toast");
  // Append instead of overwriting when a message is still showing,
  // so e.g. a reloadError warning is not clobbered by the success
  // toast that immediately follows it.
  if (!t.classList.contains("hidden") && t.textContent
      && !t.textContent.includes(msg)
      && (t.textContent.includes("失败") || msg.includes("失败"))) {
    msg = t.textContent + "；" + msg;
  }
  t.textContent = msg; t.classList.remove("hidden");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => t.classList.add("hidden"), 4200);
}
async function api(path, opts = {}) {
  // Default timeout: a network black hole must not hang login/save
  // forever. Long operations (core update, subscription fetch)
  // pass an explicit larger timeoutMs.
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), opts.timeoutMs ?? 30000);
  try {
    const res = await fetch(path, {
      method: opts.method || "GET",
      headers: { "Content-Type": "application/json", "X-TsuRouter": "1" },
      body: opts.body ? JSON.stringify(opts.body) : undefined,
      signal: ctrl.signal,
    });
    const data = await res.json().catch(() => ({}));
    if (!res.ok) {
      const err = new Error(data.error || `HTTP ${res.status}`);
      err.status = res.status;
      // Session expired / password changed / restored elsewhere:
      // back to the login screen instead of a frozen half-live UI.
      if (res.status === 401 && appShown) location.reload();
      throw err;
    }
    // Saved-but-core-reload-failed is reported on the success body.
    if (data && data.reloadError) {
      toast("已保存，但核心重载失败：" + data.reloadError);
    }
    return data;
  } catch (e) {
    if (e.name === "AbortError") throw new Error("请求超时，请检查网络后重试");
    throw e;
  } finally {
    clearTimeout(timer);
  }
}
window.addEventListener("unhandledrejection", e => {
  if (e.reason?.message) toast(e.reason.message);
});
const esc = s => String(s ?? "").replace(/[&<>"']/g,
  c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
function fmtRate(n) {
  n = Number(n);
  if (!Number.isFinite(n) || n <= 0) return "0 B/s";
  const u = ["B/s", "KB/s", "MB/s", "GB/s"]; let i = 0;
  while (n >= 1024 && i < 3) { n /= 1024; i++; }
  return n.toFixed(i ? 1 : 0) + " " + u[i];
}
const fmtBytes = n => fmtRate(n).replace("/s", "");

// ---- Dashboard card layout (order / width / height / hidden) ----
// Width uses fixed S/M/L presets (1/2/3 grid units); height too,
// plus 0 = auto (card grows with its content, the paths card
// default so every path sub-card shows without inner scrolling).
// Preset heights span uniform grid rows so edges line up; overflow
// scrolls inside those cards.
const DASH_KEY = "tsurouter.dashboardLayout.v1";
const DASH_DEFAULT = { order: ["traffic", "core", "tsubasa", "paths", "import"],
  widths: { traffic: 2, paths: 2 },
  heights: { traffic: 1, core: 1, tsubasa: 1, paths: 0, import: 1 },
  hidden: [] };
let dashLayout = loadDashLayout();
let dashEditing = false;
function loadDashLayout() {
  try {
    const v = JSON.parse(localStorage.getItem(DASH_KEY) || "null");
    if (v && Array.isArray(v.order)) {
      const plain = o => o && typeof o === "object" && !Array.isArray(o) ? o : {};
      // Merge over defaults so layouts saved before heights existed
      // (or missing a card) get the default preset, e.g. paths = auto.
      const heights = { ...DASH_DEFAULT.heights, ...plain(v.heights) };
      // One-time migration: layouts saved before auto height existed
      // carry the old paths default M (2) even if never touched;
      // switch that to auto once. After the next save the marker is
      // set, so a height the user picks manually is respected.
      if (!v.autoHeightMigrated && Number(heights.paths) === 2) heights.paths = 0;
      return { order: v.order,
        widths: { ...DASH_DEFAULT.widths, ...plain(v.widths) },
        heights,
        hidden: Array.isArray(v.hidden) ? v.hidden : [],
        autoHeightMigrated: !!v.autoHeightMigrated };
    }
  } catch {}
  return JSON.parse(JSON.stringify(DASH_DEFAULT));
}
const dashSize = v => Math.min(3, Math.max(1, Number(v) || 1));
const dashHeight = v => Number(v) === 0 ? 0 : dashSize(v); // 0 = auto
function saveDashLayout() {
  const grid = $("#dashboard-grid"); if (!grid) return;
  dashLayout.order = [...grid.querySelectorAll("[data-card]")].map(c => c.dataset.card);
  dashLayout.autoHeightMigrated = true;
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
    const w = dashSize(dashLayout.widths[c.dataset.card]);
    const h = dashHeight(dashLayout.heights[c.dataset.card]);
    c.classList.remove("w1", "w2", "w3", "h1", "h2", "h3", "hauto");
    c.classList.add("w" + w, h ? "h" + h : "hauto");
    c.classList.toggle("card-hidden", dashLayout.hidden.includes(c.dataset.card));
    const sel = c.querySelector(".dash-width"); if (sel) sel.value = String(w);
    const hsel = c.querySelector(".dash-height"); if (hsel) hsel.value = String(h);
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
    // Wrap card content so it scrolls inside the fixed preset height
    // while the title/edit bar stay put.
    if (!card.querySelector(":scope > .dash-card-body")) {
      const body = document.createElement("div");
      body.className = "dash-card-body";
      [...card.childNodes].forEach(n => {
        if (!(n.nodeType === 1 && n.tagName === "H3")) body.appendChild(n);
      });
      card.appendChild(body);
    }
    const bar = document.createElement("div");
    bar.className = "dash-card-bar";
    bar.innerHTML = `<span class="dash-handle" draggable="true" title="拖动排序">⠿</span>
      <span class="dash-card-name">${esc(card.dataset.title || card.dataset.card)}</span>
      <button class="dash-up" title="上移">↑</button>
      <button class="dash-down" title="下移">↓</button>
      <label class="dash-size">宽<select class="dash-width" title="宽度">
        <option value="1">S</option><option value="2">M</option><option value="3">L</option>
      </select></label>
      <label class="dash-size">高<select class="dash-height" title="高度">
        <option value="0">自动</option>
        <option value="1">S</option><option value="2">M</option><option value="3">L</option>
      </select></label>
      <button class="dash-hide">隐藏</button>`;
    card.prepend(bar);
    bar.querySelector(".dash-up").onclick = () => moveCard(card, -1);
    bar.querySelector(".dash-down").onclick = () => moveCard(card, 1);
    bar.querySelector(".dash-width").onchange = e => {
      dashLayout.widths[card.dataset.card] = dashSize(e.target.value);
      applyDashLayout(); saveDashLayout();
    };
    bar.querySelector(".dash-height").onchange = e => {
      dashLayout.heights[card.dataset.card] = dashHeight(e.target.value);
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


function applyRole(r) {
  role = r;
  document.body.classList.toggle("viewer", r !== "admin");
  // Read-only account: disable editing inputs (filters stay usable).
  // Always write the flag both ways: a viewer -> admin role change
  // (refreshState re-applies the role) must re-enable the inputs.
  const checkBtn = $("#check-cores");
  if (checkBtn) checkBtn.classList.toggle("hidden", r !== "admin");
  $$("#view-rules input, #view-rules textarea, #view-rules select," +
     "#view-system input, #view-system textarea," +
     "#view-subscriptions input, #view-subscriptions textarea," +
     "#import-text").forEach(el => { el.disabled = r !== "admin"; });
}
async function boot() {
  const health = await api("/api/v1/health");
  setupRequired = health.setupRequired;
  try {
    const me = await api("/api/v1/auth/me");
    applyRole(me.role);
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
  const btn = $("#login-btn");
  if (btn.disabled) return; // double-click / double-submit guard
  btn.disabled = true;
  const password = $("#login-password").value;
  try {
    if (setupRequired) {
      try {
        await api("/api/v1/auth/setup", { method: "POST", body: { password } });
      } catch (e) {
        // 409 = already initialised (e.g. setup succeeded but the
        // login after it failed, or another tab won the race):
        // fall through to a plain login instead of retrying setup.
        if (e.status !== 409) throw e;
      }
      setupRequired = false;
      $("#login-hint").textContent = "一体化旁路由管理面板";
      $("#login-btn").textContent = "登录";
    }
    const r = await api("/api/v1/auth/login", { method: "POST", body: { password } });
    applyRole(r.role);
    $("#login").classList.add("hidden");
    showApp();
  } catch (err) {
    $("#login-error").textContent = err.message;
    btn.disabled = false;
  }
});
$("#logout").onclick = async () => {
  await api("/api/v1/auth/logout", { method: "POST", body: {} }).catch(() => {});
  location.reload();
};

let liveStarted = false;
async function showApp() {
  appShown = true;
  $("#app").classList.remove("hidden");
  try {
    await refreshState();
  } catch (e) {
    toast(e.message);
  } finally {
    // Even if the first state load failed, start the live feed:
    // WS frames / polling keep the top bar and cores current and
    // the user can retry from a live UI instead of a frozen one.
    if (!liveStarted) {
      liveStarted = true;
      connectWs();
      // Polling fallback keyed on the WS connection itself, NOT on
      // `metrics`: one successful HTTP poll fills `metrics`, which
      // used to stop polling and freeze the UI on that single frame
      // while the WS was still down.
      setInterval(() => { if (!wsConnected && !document.hidden) refreshMetrics(); }, 3000);
      if (!metrics) renderMetricsPlaceholder();
      refreshMetrics();
    }
  }
}
let stateSeq = 0;
async function refreshState() {
  const seq = ++stateSeq;
  const fresh = await api("/api/v1/state");
  if (seq !== stateSeq) return; // a newer refresh already landed
  state = fresh;
  if (fresh.role) applyRole(fresh.role);
  renderAll();
}
let metricsInFlight = false;
async function refreshMetrics() {
  if (metricsInFlight) return; // polls must not pile up / race each other
  metricsInFlight = true;
  try {
    const m = await api("/api/v1/metrics", { timeoutMs: 5000 });
    if (!validMetrics(m)) return;
    // If the WS reconnected while this poll was in flight, its frame
    // is newer; don't overwrite it with the stale HTTP snapshot.
    if (!wsConnected) onMetrics(m);
  } catch {} finally { metricsInFlight = false; }
}
// Top bar zeroed + dashboard/connections placeholders while there is
// no live metrics frame, instead of leaving the last frame frozen.
function renderMetricsPlaceholder() {
  $("#speed-down").textContent = "0 B/s";
  $("#speed-up").textContent = "0 B/s";
  $("#conn-count").textContent = "已断开";
  $("#traffic-total").textContent = "实时数据已断开，等待重连…";
  $("#core-status").textContent = "核心状态未知（实时连接已断开）";
  const chart = $("#chart");
  if (chart) chart.getContext("2d").clearRect(0, 0, chart.width, chart.height);
  renderCores();       // null-metrics branch paints the placeholders
  renderConnections(); // ditto
}
let lastBadFrameToast = 0;
function validMetrics(m) {
  if (!m || typeof m !== "object" || Array.isArray(m)) return false;
  for (const k of ["downloadRate", "uploadRate", "downloadTotal",
                   "uploadTotal", "connectionCount"]) {
    if (!Number.isFinite(Number(m[k]))) return false;
  }
  if (m.connections != null && !Array.isArray(m.connections)) return false;
  if (m.cores != null && (typeof m.cores !== "object" || Array.isArray(m.cores)))
    return false;
  return true;
}
let wsBackoffMs = 1000;
// Init from document.hidden: a page loaded in a background tab
// gets no visibilitychange, and with wsPaused=false the show
// handler never resumed the WS (permanent 3s polling).
let wsPaused = document.hidden; // tab hidden: no live feed
document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    wsPaused = true;
    clearTimeout(wsReconnectTimer); wsReconnectTimer = null;
    if (currentWs) { const ws = currentWs; currentWs = null; wsConnected = false; try { ws.close(); } catch {} }
  } else if (wsPaused) {
    wsPaused = false;
    // Before login there is no live feed to resume: connecting
    // here would 401-close and reconnect-loop behind the login
    // screen. showApp() starts the feed after login.
    if (appShown) { connectWs(); refreshMetrics(); }
  }
});
let wsConnected = false; // true only once frames actually arrive
let currentWs = null, wsReconnectTimer = null, wsStableTimer = null;
function connectWs() {
  if (wsPaused || document.hidden) return;
  if (currentWs && (currentWs.readyState === WebSocket.CONNECTING
      || currentWs.readyState === WebSocket.OPEN)) return;
  clearTimeout(wsReconnectTimer); wsReconnectTimer = null;
  const proto = location.protocol === "https:" ? "wss" : "ws";
  const ws = new WebSocket(`${proto}://${location.host}/api/v1/ws`);
  currentWs = ws;
  ws.onopen = () => {
    // Reset the backoff only after the connection has been stable
    // for 10s; resetting on open/first frame let a flapping server
    // reconnect at full rate forever.
    clearTimeout(wsStableTimer);
    wsStableTimer = setTimeout(() => {
      if (currentWs === ws && ws.readyState === WebSocket.OPEN) wsBackoffMs = 1000;
    }, 10000);
  };
  ws.onmessage = e => {
    if (currentWs !== ws) return;
    try {
      const m = JSON.parse(e.data);
      if (!validMetrics(m)) throw new Error("bad metrics frame");
      wsConnected = true;
      onMetrics(m);
    } catch {
      // A malformed frame must not mark the WS connected (that
      // disables polling takeover and freezes the UI on stale
      // data) nor pollute history with NaN. Fall back to polling
      // and surface it once.
      wsConnected = false;
      const now = Date.now();
      if (now - lastBadFrameToast > 30000) {
        lastBadFrameToast = now;
        toast("实时数据格式异常，已切换轮询");
      }
      refreshMetrics();
    }
  };
  ws.onerror = () => { try { ws.close(); } catch {} }; // onclose follows
  ws.onclose = () => {
    if (currentWs !== ws) return;
    currentWs = null;
    wsConnected = false;
    clearTimeout(wsStableTimer);
    metrics = null; // drop the frozen frame; placeholders + polling take over
    renderMetricsPlaceholder();
    refreshMetrics();
    // Schedule the reconnect FIRST, then probe: a hung probe must
    // never stall reconnection (the probe also has its own timeout).
    const delay = wsBackoffMs + Math.random() * 500;
    wsBackoffMs = Math.min(wsBackoffMs * 2, 30000);
    clearTimeout(wsReconnectTimer);
    wsReconnectTimer = setTimeout(connectWs, delay);
    probeWsDisconnect();
  };
}
// Browsers hide the handshake HTTP status (close code 1006), so probe
// explicitly: 401 = session gone -> login screen; 404 / panel:false =
// panel was switched off (bare-core mode) -> reload onto the bare-core
// status page. Network errors just let the scheduled reconnect run.
async function probeWsDisconnect() {
  const opts = { timeoutMs: 3000 };
  const [me, health] = await Promise.allSettled([
    api("/api/v1/auth/me", opts), api("/api/v1/health", opts)]);
  if (appShown && me.status === "rejected"
      && (me.reason?.status === 401 || me.reason?.status === 404)) {
    location.reload(); return;
  }
  if (health.status === "rejected" && health.reason?.status === 404) {
    location.reload(); return;
  }
  if (health.status === "fulfilled" && health.value?.panel === false) {
    location.reload();
  }
}
function onMetrics(m) {
  metrics = m;
  $("#speed-down").textContent = fmtRate(m.downloadRate);
  $("#speed-up").textContent = fmtRate(m.uploadRate);
  $("#conn-count").textContent = `${m.connectionCount} 连接`;
  $("#traffic-total").textContent =
    `累计 ↓ ${fmtBytes(m.downloadTotal)} · ↑ ${fmtBytes(m.uploadTotal)}`;
  history.down.push(Number(m.downloadRate) || 0);
  history.up.push(Number(m.uploadRate) || 0);
  if (history.down.length > 60) { history.down.shift(); history.up.shift(); }
  // Avoid rebuilding hidden views' DOM every second; they render on
  // navigation instead. Sidebar core status stays live (cheap text).
  const conc = m.cores?.concord || {};
  $("#core-status").textContent =
    `Concord ${conc.running ? "运行中" : "未运行"}${m.cores?.concordVersion ? " · " + m.cores.concordVersion : ""}`;
  if (document.hidden) return;
  if (!$("#view-dashboard").classList.contains("hidden")) {
    drawChart(); renderCores();
  }
  if (!$("#view-connections").classList.contains("hidden")) {
    renderConnections();
  }
}
function drawChart() {
  const c = $("#chart"); if (!c) return;
  // Match the bitmap to the displayed size (card preset height), so
  // the line/labels are not squashed by CSS scaling.
  const cw = c.clientWidth, ch = c.clientHeight;
  if (cw > 0 && ch > 0 && (Math.abs(c.width - cw) > 1 || Math.abs(c.height - ch) > 1)) {
    c.width = cw; c.height = ch;
  }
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
  if (!metrics) {
    const msg = `<p class="muted">实时数据已断开，等待重连…</p>`;
    $("#core-detail").innerHTML = msg;
    $("#tsubasa-detail").innerHTML = msg;
    $("#paths-detail").innerHTML = msg;
    return;
  }
  const cores = metrics.cores || {};
  const conc = cores.concord || {};
  $("#core-status").textContent =
    `Concord ${conc.running ? "运行中" : "未运行"}${cores.concordVersion ? " · " + cores.concordVersion : ""}`;
  $("#core-detail").innerHTML = `
    <p>Concord：<span class="badge">${conc.running ? "running" : "stopped"}</span>
    ${conc.pid ? `PID ${esc(conc.pid)}` : ""} ${conc.lastError ? `<span class="error">${esc(conc.lastError)}</span>` : ""}</p>
    <p class="muted">yamabiko：${esc(cores.yamabikoVersion || "未检测到二进制")}</p>
    ${cores.lastStartError ? `<p class="error">核心启动失败（自动重试中）：${esc(cores.lastStartError)}</p>` : ""}
    ${(metrics.antiLoopMissing || []).length
      ? `<p class="error">⚠ 防回环规则缺失（服务器域名解析失败）：${metrics.antiLoopMissing.map(esc).join("、")}，后台每 30 秒重试解析</p>` : ""}`;
  const rows = (cores.tsubasa || []).map(n => {
    const m = n.metrics || {};
    return `<tr><td><span class="badge tsu">tsubasa</span> ${esc(n.name)}</td>
      <td data-label="状态">${n.sleeping ? "睡眠中（有流量自动唤醒）" : n.process?.running ? "运行中" : "未运行"}</td>
      <td data-label="RTT">${m.rtt_ms != null ? Number(m.rtt_ms).toFixed(0) + " ms" : "—"}</td>
      <td data-label="残余丢包">${m.loss_pct != null ? Number(m.loss_pct).toFixed(3) + "%" : "—"}</td>
      <td data-label="FEC 补回">${esc(m.recovered ?? "—")}</td>
      <td data-label="带宽估计">${m.btlbw_mbps != null ? Number(m.btlbw_mbps).toFixed(1) + " Mbps" : "—"}</td>
      <td data-label="paths 当前/配置">${n.adaptivePaths ? `${esc(n.adaptivePaths.currentPaths)}/${esc(n.adaptivePaths.configuredPaths)}` +
        (n.adaptivePaths.reason
          ? ` <span class="muted">${esc(n.adaptivePaths.reason)}</span>` : "") : "—"}</td></tr>`;
  }).join("");
  $("#tsubasa-detail").innerHTML = rows
    ? `<div class="table-scroll"><table><thead><tr><th scope="col">节点</th><th scope="col">状态</th><th scope="col">RTT</th><th scope="col">残余丢包</th><th scope="col">FEC 补回</th><th scope="col">带宽估计</th><th scope="col">paths 当前/配置</th></tr></thead>${rows}</table></div>`
    : `<p class="muted">还没有 tsubasa 节点，导入一条 tsubasa:// 链接试试。</p>`;
  const pct = v => v == null ? "—" : (Number(v) * 100).toFixed(2) + "%";
  const lossCls = v => v == null ? "" : v >= 0.05 ? "bad" : v >= 0.01 ? "warn" : "good";
  const es = cores.effectiveSettings || state?.settings || {};
  const chips = [
    `自适应 ${es.adaptivePaths === false ? "关" : "开"}`,
    `空闲 ${es.adaptiveIdlePaths ?? 1} 条 · ${es.adaptiveIdleMins ?? 2} 分钟降`,
    `上限 ${es.adaptiveBusyPaths ? es.adaptiveBusyPaths + " 条" : "节点配置"} · 升档阈值 ${adaptiveTiersKbps(es).join("/")} KiB/s（2-8 条）· ${es.adaptiveBusySecs ?? 15} 秒升`,
    `冷却 ${es.adaptiveCooldownSecs ?? 30} 秒`,
    `回收 ${es.yamabikoIdleSleepMins ? es.yamabikoIdleSleepMins + " 分钟" : "关"}`,
  ].map(t => `<span class="chip">${esc(t)}</span>`).join("");
  const fmtNum = v => v == null ? "—" : Number(v).toLocaleString("en-US");
  const nodeBlocks = (cores.tsubasa || []).map(n => {
    const ap = n.adaptivePaths || {};
    const running = !n.sleeping && n.process?.running;
    const detail = n.pathsDetail || [];
    const detailCount = detail.length;
    const activeCount = detail.filter(p => p.active && !p.dead).length;
    const standbyCount = detail.filter(p => !p.active && !p.dead).length;
    const deadCount = detail.filter(p => p.dead).length;
    const synthetic = detail.some(p => p.synthetic);
    const count = ap.currentPaths ?? "—";
    const ago = ap.lastChangeSecsAgo == null ? "" :
      ap.lastChangeSecsAgo < 60 ? `${ap.lastChangeSecsAgo} 秒前` :
      ap.lastChangeSecsAgo < 3600 ? `${Math.floor(ap.lastChangeSecsAgo / 60)} 分钟前` :
      ap.lastChangeSecsAgo < 86400 ? `${Math.floor(ap.lastChangeSecsAgo / 3600)} 小时前` :
      `${Math.floor(ap.lastChangeSecsAgo / 86400)} 天前`;
    const lastChange = ap.lastChangeReason
      ? `最近变化${ago ? "（" + ago + "）" : ""}：${ap.lastChangeReason}` : "";
    const head = `<div class="path-node-head">
      <span class="dot ${n.sleeping ? "sleep" : running ? "on" : "off"}"></span>
      <span class="path-node-name">${esc(n.name)}</span>
      ${running ? `<span class="path-count">当前 ${esc(count)} / 上限 ${esc(ap.configuredPaths ?? "—")} 条 · 目标 ${esc(ap.targetPaths ?? count)} 条${detailCount ? ` · 明细 ${esc(detailCount)}（活跃 ${esc(activeCount)} · 备用 ${esc(standbyCount)}${deadCount ? ` · 失效 ${esc(deadCount)}` : ""}${synthetic ? " · 估算" : ""}）` : ""}</span>` : ""}
      <span class="path-node-sub">${n.sleeping ? "睡眠中 · 有流量自动唤醒" : running
        ? esc(ap.reason || "") : "未运行"}${lastChange ? `<br>${esc(lastChange)}` : ""}</span></div>`;
    if (!running) return `<section class="path-node">${head}</section>`;
    const list = n.pathsDetail || [];
    if (!list.length) return `<section class="path-node">${head}<p class="muted path-empty">等待 paths 数据…</p></section>`;
    const cards = list.map((p, i) => {
      const st = p.dead ? ["已失效", "dead"] : p.active ? ["使用中", "active"] : ["备用探测", "standby"];
      return `<div class="path-card ${st[1]}">
        <div class="path-card-top">
          <span class="path-id">#${esc(p.id ?? i)}</span>
          <span class="path-state"><span class="pill ${st[1]}">${st[0]}</span>${p.activeIn ? `<span class="pill inbound">回程</span>` : ""}</span>
          <span class="path-rtt">${p.rttMs != null ? Number(p.rttMs).toFixed(0) + " ms" : "—"}</span>
        </div>
        <div class="path-card-meta">
          <span class="path-loss ${lossCls(Math.max(p.loss ?? 0, p.lossIn ?? 0))}">丢包 ↓${pct(p.lossIn)} ↑${pct(p.loss)}</span>
          <span class="path-pkts">包 ${fmtNum(p.sent)}/${fmtNum(p.received)}</span>
        </div>
      </div>`;
    }).join("");
    return `<section class="path-node">${head}
      <div class="path-cards">${cards}</div></section>`;
  }).join("");
  $("#paths-detail").innerHTML =
    `<div class="paths-settings"><span class="paths-settings-label">生效设置</span><div class="chips">${chips}</div></div>` +
    (nodeBlocks || `<p class="muted">还没有 tsubasa 节点。</p>`);
}
function renderConnections() {
  if (!metrics) {
    $("#connections").innerHTML =
      `<p class="muted">实时数据已断开，等待重连…</p>`;
    return;
  }
  const list = metrics.connections || [];
  $("#connections").innerHTML = list.length ? `<div class="table-scroll"><table>
    <thead><tr><th scope="col">目标</th><th scope="col">链路</th><th scope="col">规则</th><th scope="col">↓/↑</th><th scope="col"></th></tr></thead>
    ${list.slice(0, 200).map(c => `<tr>
      <td>${esc(c.metadata?.host || c.metadata?.destinationIP || "")}:${esc(c.metadata?.destinationPort || "")}</td>
      <td data-label="链路">${esc((c.chains || []).join(" → "))}</td><td data-label="规则">${esc(c.rule || "")}</td>
      <td data-label="↓/↑">${fmtBytes(c.download || 0)} / ${fmtBytes(c.upload || 0)}</td>
      <td>${isAdmin() ? `<button data-close-conn="${esc(c.id)}">断开</button>` : ""}</td></tr>`).join("")}</table></div>`
    : `<p class="muted">暂无连接（Concord 未运行或无流量）。</p>`;
  $$("[data-close-conn]").forEach(b => b.onclick = async () => {
    try {
      await api(`/api/v1/connections/${encodeURIComponent(b.dataset.closeConn)}`,
        { method: "DELETE" });
      toast("已断开");
    } catch (e) { toast(e.message); }
  });
}

// Unsaved-edit protection: fields the user has touched (or is
// focused on) are not overwritten when renderAll refills the forms
// after some unrelated refresh. Saving a section clears its fields.
const FORM_FIELDS = ["rules-text", "dns-mode", "dns-ns", "dns-fallback",
  "dns-respect", "dns-ipv6", "set-tun", "set-gateway", "set-cn", "set-quic",
  "set-mode", "set-adaptive-paths", "set-adaptive-idle-paths",
  "set-adaptive-busy-paths", "set-adaptive-idle-mins",
  "set-adaptive-busy-secs", "set-adaptive-tier-2", "set-adaptive-tier-3",
  "set-adaptive-tier-4", "set-adaptive-tier-5", "set-adaptive-tier-6",
  "set-adaptive-tier-7", "set-adaptive-tier-8",
  "set-adaptive-cooldown", "set-idle-sleep",
  "set-yamabiko-threads", "set-panel", "set-controller"];
for (const evt of ["input", "change"]) {
  document.addEventListener(evt, e => {
    if (FORM_FIELDS.includes(e.target.id)) e.target.dataset.dirty = "1";
  });
}
function fillField(id, prop, value) {
  const el = $("#" + id);
  if (!el || el.dataset.dirty || document.activeElement === el) return;
  el[prop] = value;
}
// Snapshot field values at save time; afterwards clear dirty only for
// fields still holding the saved value, so an edit made while the
// save was in flight stays dirty and is not overwritten by the
// refreshState() refill that follows.
function snapshotFields(ids) {
  const snap = {};
  for (const id of ids) {
    const el = $("#" + id);
    if (el) snap[id] = el.type === "checkbox" ? el.checked : el.value;
  }
  return snap;
}
function clearDirtyIfUnchanged(ids, snap) {
  for (const id of ids) {
    const el = $("#" + id);
    if (!el) continue;
    const cur = el.type === "checkbox" ? el.checked : el.value;
    if (cur === snap[id]) delete el.dataset.dirty;
  }
}
// Per-tier thresholds (2..8 paths); pre-tier settings derive
// from the legacy 2-path value at the original ratios.
function adaptiveTiersKbps(settings) {
  const t = settings?.adaptivePathTiersKbps;
  if (Array.isArray(t) && t.length === 7) return t;
  const base = settings?.adaptivePathKbps ?? 512;
  return [1, 4, 10, 20, 32, 48, 64].map(r => base * r);
}
function renderAll() {
  if (!state) return;
  renderNodes(); renderGroups(); renderSubs(); renderProfiles();
  fillField("rules-text", "value", (state.rules || []).join("\n"));
  fillField("dns-mode", "value", state.dns.enhancedMode);
  fillField("dns-ns", "value", (state.dns.nameserver || []).join("\n"));
  fillField("dns-fallback", "value", (state.dns.fallback || []).join("\n"));
  fillField("dns-respect", "checked", state.dns.respectRules);
  fillField("dns-ipv6", "checked", state.dns.ipv6);
  fillField("set-tun", "checked", state.settings.tunEnable);
  fillField("set-gateway", "checked", state.settings.lanGateway);
  fillField("set-cn", "checked", state.settings.chinaDirect);
  fillField("set-quic", "checked", state.settings.blockQuicUdp443);
  fillField("set-mode", "value", state.settings.mode);
  fillField("set-adaptive-paths", "checked", state.settings.adaptivePaths !== false);
  fillField("set-adaptive-idle-paths", "value", state.settings.adaptiveIdlePaths ?? 1);
  fillField("set-adaptive-busy-paths", "value", state.settings.adaptiveBusyPaths ?? 0);
  fillField("set-adaptive-idle-mins", "value", state.settings.adaptiveIdleMins ?? 2);
  fillField("set-adaptive-busy-secs", "value", state.settings.adaptiveBusySecs ?? 15);
  const tiers = adaptiveTiersKbps(state.settings);
  for (let n = 2; n <= 8; n++)
    fillField(`set-adaptive-tier-${n}`, "value", tiers[n - 2]);
  fillField("set-adaptive-cooldown", "value", state.settings.adaptiveCooldownSecs ?? 30);
  fillField("set-idle-sleep", "value", state.settings.yamabikoIdleSleepMins ?? 10);
  fillField("set-yamabiko-threads", "value", state.settings.yamabikoThreads ?? 2);
  fillField("set-panel", "checked", state.settings.panelEnabled !== false);
  fillField("set-controller", "value", state.settings.concordController || "0.0.0.0:19090");
}
function nodeTable(nodes, kind) {
  const filter = ($("#node-filter").value || "").toLowerCase();
  const rows = nodes.filter(n => n.name.toLowerCase().includes(filter)).map(n => `
    <tr><td><span class="badge ${kind === "tsubasa" ? "tsu" : ""}">${kind}</span> <b>${esc(n.name)}</b></td>
    <td data-label="服务器">${esc(n.server || n.config?.server || "")}${n.config?.port ? ":" + esc(n.config.port) : ""}</td>
    <td data-label="协议">${esc(n.transport || n.kind || "")}${n.look ? " · look=" + esc(n.look) : ""}${n.obfs ? " · obfs" : ""}</td>
    <td data-label="状态">${n.enabled ? "启用" : "禁用"}${kind === "tsubasa"
      ? `<br><span class="muted">注入: ${(n.injectGroups || []).length
          ? esc(n.injectGroups.join("、")) : "自动"}</span>` : ""}</td>
    <td><button data-delay="${esc(n.name)}">测延迟</button>
        ${isAdmin() ? `<button data-toggle-${kind}="${esc(n.id)}">${n.enabled ? "禁用" : "启用"}</button>
        <button data-edit-${kind}="${esc(n.id)}">编辑</button>
        <button data-del-${kind}="${esc(n.id)}">删除</button>` : ""}</td></tr>`).join("");
  return rows ? `<div class="table-scroll"><table><thead><tr><th scope="col">名称</th><th scope="col">服务器</th><th scope="col">协议</th><th scope="col">状态</th><th scope="col"></th></tr></thead>${rows}</table></div>`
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
  $$("[data-del-tsubasa]").forEach(b => b.onclick = () => del(`/api/v1/tsubasa/nodes/${encodeURIComponent(b.dataset.delTsubasa)}`));
  $$("[data-del-proxy]").forEach(b => b.onclick = () => del(`/api/v1/proxy/nodes/${encodeURIComponent(b.dataset.delProxy)}`));
  $$("[data-toggle-tsubasa]").forEach(b => b.onclick = () => toggleNode("tsubasa", b.dataset.toggleTsubasa));
  $$("[data-toggle-proxy]").forEach(b => b.onclick = () => toggleNode("proxy", b.dataset.toggleProxy));
  $$("[data-edit-tsubasa]").forEach(b => b.onclick = () => editTsubasa(b.dataset.editTsubasa));
  $$("[data-edit-proxy]").forEach(b => b.onclick = () => editProxy(b.dataset.editProxy));
}
function toggleNode(kind, id) {
  const list = kind === "tsubasa" ? state.tsubasaNodes : state.proxyNodes;
  const n = list.find(x => x.id === id); if (!n) return;
  // tsubasa password in state is masked; "" means keep existing.
  const body = kind === "tsubasa"
    ? { ...n, password: "", enabled: !n.enabled }
    : { ...n, enabled: !n.enabled };
  api(`/api/v1/${kind}/nodes/${encodeURIComponent(id)}`, { method: "PUT", body })
    .then(() => { toast(n.enabled ? "已禁用" : "已启用"); refreshState(); })
    .catch(e => toast(e.message));
}
async function del(path) {
  if (!confirm("确定删除？")) return;
  try {
    await api(path, { method: "DELETE" }); toast("已删除"); refreshState();
  } catch (e) { toast(e.message); }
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
    overlay.innerHTML = `<div class="picker card" role="dialog" aria-modal="true" aria-label="${esc(title)}">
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
    const prevFocus = document.activeElement;
    const done = v => {
      document.removeEventListener("keydown", onKey, true);
      overlay.remove(); prevFocus?.focus?.(); resolve(v);
    };
    const onKey = e => {
      if (e.key === "Escape") { e.preventDefault(); done(null); }
      if (e.key === "Tab") trapTab(e, overlay);
    };
    document.addEventListener("keydown", onKey, true);
    overlay.querySelector(".picker-search")?.focus();
    overlay.querySelector(".picker-ok").onclick = () => done([...sel]);
    overlay.querySelector(".picker-auto").onclick = () => done([]);
    overlay.querySelector(".picker-cancel").onclick = () => done(null);
  });
}

function trapTab(e, root) {
  const els = [...root.querySelectorAll(
    "button, input, select, textarea, [tabindex]")]
    .filter(el => !el.disabled && el.offsetParent !== null);
  if (!els.length) return;
  const first = els[0], last = els[els.length - 1];
  if (e.shiftKey && document.activeElement === first) {
    e.preventDefault(); last.focus();
  } else if (!e.shiftKey && document.activeElement === last) {
    e.preventDefault(); first.focus();
  }
}
function editTsubasa(id) {
  const n = state.tsubasaNodes.find(x => x.id === id); if (!n) return;
  const a = n.advanced || {};
  const groups = availableGroups();
  for (const g of (n.injectGroups || []))
    if (!groups.some(x => x.name === g)) groups.push({ name: g, src: "不存在" });
  // Keep an unlisted current value (legacy/manual state) as its own
  // option; otherwise the browser silently selects the first option and
  // saving would rewrite the field without the user touching it.
  const sel = (name, val, opts) => {
    const cur = String(val ?? "");
    const all = opts.includes(cur) ? opts : [cur, ...opts];
    return `<select name="${name}">` + all.map(o =>
      `<option value="${esc(o)}" ${cur === o ? "selected" : ""}>${esc(o || "（空）")}</option>`).join("") + "</select>";
  };
  const fld = (label, inner) => `<label>${label}${inner}</label>`;
  const inp = (name, val, attrs = "") =>
    `<input name="${name}" value="${esc(val ?? "")}" ${attrs}>`;
  const chk = (name, val, label) =>
    `<label class="check"><input type="checkbox" name="${name}" ${val ? "checked" : ""}> ${label}</label>`;
  const overlay = document.createElement("div");
  overlay.className = "picker-overlay";
  overlay.innerHTML = `<div class="picker card node-edit" role="dialog" aria-modal="true">
    <h3>编辑 tsubasa 节点</h3>
    ${a.rawToml ? `<p class="muted">注意：该节点有 raw TOML，paths/FEC/keepalive 面板值不生效。</p>` : ""}
    <div class="node-edit-body">
      <h4>基本</h4><div class="form-grid">
      ${fld("名称", inp("name", n.name, "required"))}
      ${fld("服务器 host:port", inp("server", n.server, "required"))}
      ${fld("密码（留空=不改）", `<input name="password" type="password" placeholder="••••••••" autocomplete="new-password">`)}
      ${fld("transport", sel("transport", n.transport, ["udp", "tcp", "faketcp", "faketcp-auto", "auto"]))}
      ${fld("look", sel("look", n.look, ["", "quic", "tls"]))}
      ${fld("sni 伪装域名（空/auto=yamabiko 自选，需 313.33+）", inp("sni", n.sni, 'placeholder="auto"'))}
      ${fld("obfs 前缀", sel("obfsPrefix", n.obfsPrefix, ["", "tls", "none"]))}
      ${fld("via 中继", inp("via", n.via))}
      ${fld("内层 IP tun-addr（空=默认）", inp("ip", n.ip))}
      </div>
      <div class="check-row">${chk("enabled", n.enabled !== false, "启用")}${chk("obfs", n.obfs, "obfs")}</div>
      <h4>路径与探活</h4><div class="form-grid">
      ${fld("paths 多路径 1-8", inp("paths", a.paths ?? 4, 'type="number" min="1" max="8"'))}
      ${fld("keepalive 探活（如 15s/1m）", inp("keepalive", a.keepalive ?? "15s"))}
      ${fld("hop 间隔（空=关）", inp("hop", a.hop))}
      </div>
      <h4>FEC</h4><div class="form-grid">
      ${fld("fec.min（空/0=自适应）", inp("fecMin", a.fecMin ?? "", 'type="number" min="0"'))}
      ${fld("fec.target 残余丢包目标", inp("fecTarget", a.fecTarget ?? 0.001, 'type="number" step="any"'))}
      ${fld("fec.gen 分组大小", inp("fecGen", a.fecGen ?? 16, 'type="number" min="1"'))}
      </div>
      <div class="check-row">${chk("fecEnabled", a.fecEnabled !== false, "FEC 启用")}${chk("fecHarq", a.fecHarq !== false, "HARQ")}</div>
      <h4>注入策略组</h4>
      <p class="muted">勾选注入的策略组；全部不勾 = 自动（主选择组）。</p>
      <input type="search" class="picker-search" placeholder="搜索策略组…">
      <div class="picker-list node-edit-groups"></div>
      <h4>高级</h4><div class="form-grid">
      ${fld("mtu", inp("mtu", a.mtu, 'type="number"'))}
      ${fld("tun-mtu", inp("tunMtu", a.tunMtu, 'type="number"'))}
      ${fld("max-rate（如 30M）", inp("maxRate", a.maxRate))}
      ${fld("conn-window", inp("connWindow", a.connWindow))}
      ${fld("reorder-hold", inp("reorderHold", a.reorderHold))}
      ${fld("window", inp("window", a.window))}
      ${fld("policy", inp("policy", a.policy))}
      </div>
      <div class="check-row">
      ${chk("reorder", a.reorder !== false, "reorder")}${chk("calibrate", a.calibrate !== false, "calibrate")}
      ${chk("pmtu", a.pmtu !== false, "pmtu")}${chk("streamsTcp", a.streamsTcp !== false, "streams TCP")}
      ${chk("streamsUdp", a.streamsUdp, "streams UDP")}${chk("ccEnabled", a.ccEnabled, "CC")}
      </div>
      ${fld("extra（每行 key=value）", `<textarea name="extra" rows="2">${esc(Object.entries(a.extra || {}).map(([k, v]) => k + "=" + v).join("\n"))}</textarea>`)}
      ${fld("raw TOML（空=不用）", `<textarea name="rawToml" rows="4">${esc(a.rawToml || "")}</textarea>`)}
    </div>
    <p class="node-edit-error muted"></p>
    <div class="row"><button class="primary node-edit-save">保存</button>
    <button class="node-edit-cancel">取消</button></div></div>`;
  document.body.appendChild(overlay);
  const q = s => overlay.querySelector(`[name="${s}"]`);
  const checkedGroups = new Set(n.injectGroups || []);
  const list = overlay.querySelector(".node-edit-groups");
  const paintGroups = query => {
    const items = groups.filter(g => g.name.toLowerCase().includes(query.toLowerCase()));
    list.innerHTML = items.length ? items.map(g =>
      `<label class="check"><input type="checkbox" value="${esc(g.name)}"
        ${checkedGroups.has(g.name) ? "checked" : ""}> ${esc(g.name)}
        <span class="muted">${esc(g.src)}</span></label>`).join("")
      : `<p class="muted">没有匹配的策略组。</p>`;
    list.querySelectorAll("input").forEach(cb => cb.onchange = () =>
      cb.checked ? checkedGroups.add(cb.value) : checkedGroups.delete(cb.value));
  };
  paintGroups("");
  overlay.querySelector(".picker-search").oninput = e => paintGroups(e.target.value);
  const prevFocus = document.activeElement;
  const close = () => {
    document.removeEventListener("keydown", onKey, true);
    overlay.remove(); prevFocus?.focus?.();
  };
  const onKey = e => {
    if (e.key === "Escape") { e.preventDefault(); close(); }
    if (e.key === "Tab") trapTab(e, overlay);
  };
  document.addEventListener("keydown", onKey, true);
  overlay.querySelector("input")?.focus();
  overlay.querySelector(".node-edit-cancel").onclick = close;
  // No backdrop-click close: this is a long form (bottom sheet on
  // phones) and an accidental tap outside would discard every edit.
  const saveBtn = overlay.querySelector(".node-edit-save");
  saveBtn.onclick = async () => {
    if (saveBtn.disabled) return;
    const err = overlay.querySelector(".node-edit-error");
    const num = (name, required) => {
      const v = q(name).value.trim();
      if (v === "") return required ? NaN : null;
      return Number(v);
    };
    const paths = num("paths", true), fecTarget = num("fecTarget", true),
      fecGen = num("fecGen", true), fecMin = num("fecMin", false);
    const keepalive = q("keepalive").value.trim();
    const fail = m => { err.textContent = m; };
    if (!q("name").value.trim() || !q("server").value.trim()) return fail("名称和服务器不能为空");
    if (!/^\d+[sm]$/.test(keepalive)) return fail("keepalive 格式应为如 15s、1m");
    const keepSecs = Number(keepalive.slice(0, -1)) * (keepalive.endsWith("m") ? 60 : 1);
    if (!(keepSecs >= 1 && keepSecs <= 600)) return fail("keepalive 必须在 1s-10m");
    if (![paths, fecTarget, fecGen].every(Number.isFinite)
        || (fecMin !== null && !Number.isFinite(fecMin)))
      return fail("paths/FEC 必须是数字（fec.target 不能留空）");
    if (!Number.isInteger(paths) || paths < 1 || paths > 8) return fail("paths 必须是 1-8 整数");
    if (!(fecTarget > 0 && fecTarget < 1)) return fail("fec.target 必须在 (0,1)");
    if (!Number.isInteger(fecGen) || fecGen < 1 || fecGen > 256)
      return fail("fec.gen 必须是 1-256 整数");
    if (fecMin !== null && (!Number.isInteger(fecMin) || fecMin < 0 || fecMin > 64))
      return fail("fec.min 必须是 0-64 整数（空/0=自适应）");
    if (fecMin !== null && fecMin > fecGen) return fail("fec.min 不能大于 fec.gen");
    const mtu = num("mtu"), tunMtu = num("tunMtu");
    if ((mtu !== null && (!Number.isInteger(mtu) || mtu < 0))
        || (tunMtu !== null && (!Number.isInteger(tunMtu) || tunMtu < 0)))
      return fail("mtu/tun-mtu 必须是非负整数（空=默认）");
    // Mirror the link parser's compatibility rules: the PUT path does
    // not re-validate them, and yamabiko rejects these combinations.
    const transport = q("transport").value, look = q("look").value;
    // Empty/auto sni is fine: yamabiko 313.33+ chooses the look
    // site itself (older kernels need a site filled in).
    if (look === "quic" && !["udp", "faketcp-auto", "auto"].includes(transport))
      return fail(`look=quic 与 transport=${transport} 不兼容`);
    if (look === "tls" && !["tcp", "faketcp", "auto"].includes(transport))
      return fail(`look=tls 与 transport=${transport} 不兼容`);
    if (q("via").value.trim() && transport === "tcp")
      return fail("via 中继链承载数据报，不能与 transport=tcp 同时使用");
    const extra = {};
    for (const line of q("extra").value.split("\n")) {
      if (!line.trim()) continue;
      const i = line.indexOf("=");
      if (i < 1) return fail("extra 每行应为 key=value");
      extra[line.slice(0, i).trim()] = line.slice(i + 1).trim();
    }
    const adv = { ...a, paths, fecTarget, fecGen,
      fecEnabled: q("fecEnabled").checked, fecHarq: q("fecHarq").checked,
      fecMin: fecMin === 0 ? null : fecMin,
      keepalive, hop: q("hop").value.trim() || null,
      mtu, tunMtu,
      maxRate: q("maxRate").value.trim() || null,
      connWindow: q("connWindow").value.trim() || null,
      reorderHold: q("reorderHold").value.trim() || null,
      window: q("window").value.trim() || null,
      policy: q("policy").value.trim() || null,
      reorder: q("reorder").checked, calibrate: q("calibrate").checked,
      pmtu: q("pmtu").checked, streamsTcp: q("streamsTcp").checked,
      streamsUdp: q("streamsUdp").checked, ccEnabled: q("ccEnabled").checked,
      rawToml: q("rawToml").value.trim() || null, extra };
    const body = { ...n, name: q("name").value.trim(), server: q("server").value.trim(),
      password: q("password").value, // "" = keep existing (server-side)
      transport, look, sni: q("sni").value.trim().toLowerCase() === "auto" ? "" : q("sni").value.trim(),
      // look replaces obfs and prefix=none means obfs off (link-parser
      // semantics); normalise so render/export stay consistent.
      obfs: q("obfs").checked && !look && q("obfsPrefix").value !== "none",
      obfsPrefix: q("obfsPrefix").value, via: q("via").value.trim(),
      ip: q("ip").value.trim(), enabled: q("enabled").checked,
      advanced: adv, injectGroups: [...checkedGroups] };
    saveBtn.disabled = true;
    try {
      await api(`/api/v1/tsubasa/nodes/${encodeURIComponent(id)}`, { method: "PUT", body });
      close(); toast("已保存"); refreshState();
    } catch (e) { saveBtn.disabled = false; fail(e.message); }
  };
}
function editProxy(id) {
  const n = state.proxyNodes.find(x => x.id === id); if (!n) return;
  const text = prompt("Concord 节点 JSON（config 字段）", JSON.stringify(n.config, null, 2));
  if (text == null) return;
  try {
    const config = JSON.parse(text);
    api(`/api/v1/proxy/nodes/${encodeURIComponent(id)}`, { method: "PUT", body: { ...n, config } })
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
let groupsSeq = 0;
async function renderGroups() {
  if (!state) return;
  const seq = ++groupsSeq;
  // Live groups from Concord controller (includes YAML profile groups and
  // subscription provider nodes), then manually defined groups.
  try {
    const r = await api("/api/v1/proxies");
    if (seq !== groupsSeq) return; // stale response, newer fetch won
    const proxies = r.proxies || {};
    lastLiveGroups = Object.values(proxies).filter(p => Array.isArray(p.all));
  } catch (e) {
    if (seq !== groupsSeq) return;
    lastLiveGroups = { error: e.message };
  }
  paintGroups();
}
function paintGroups() {
  if (!state) return;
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
            ${g.type === "Selector" && isAdmin() ? `data-select-group="${esc(g.name)}" data-member="${esc(m)}"` : ""}>${esc(m)}</span>`).join("")}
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
          ${isAdmin() ? `data-select-group="${esc(g.name)}" data-member="${esc(m)}"` : ""}>${esc(m)}</span>`).join("")}
      </div>
      ${isAdmin() ? `<div class="row" style="margin-top:.6rem">
        <button data-edit-group="${esc(g.id)}">编辑成员/类型</button>
        <button data-del-group="${esc(g.id)}">删除</button>
      </div>` : ""}`,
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
  $$("[data-del-group]").forEach(b => b.onclick = () => del(`/api/v1/groups/${encodeURIComponent(b.dataset.delGroup)}`));
  $$("[data-edit-group]").forEach(b => b.onclick = () => {
    const g = state.groups.find(x => x.id === b.dataset.editGroup); if (!g) return;
    const kind = prompt("类型 select/url-test/fallback/load-balance/smart", g.kind); if (kind == null) return;
    const members = prompt(`成员（逗号分隔，可选: ${allMembers().join(", ")}）`, g.members.join(","));
    if (members == null) return;
    api(`/api/v1/groups/${encodeURIComponent(g.id)}`, { method: "PUT", body: { ...g, kind,
      members: members.split(",").map(s => s.trim()).filter(Boolean) } })
      .then(() => { toast("已保存"); refreshState(); }).catch(e => toast(e.message));
  });
}
function renderSubs() {
  $("#subscriptions").innerHTML = state.subscriptions.length ? `<div class="table-scroll"><table><thead><tr><th scope="col">名称</th><th scope="col">类型</th><th scope="col">地址</th><th scope="col">更新</th><th scope="col"></th></tr></thead>
    ${state.subscriptions.map(s => `<tr><td>${esc(s.name)}</td><td data-label="类型">${esc(s.kind)}</td>
      <td class="muted" data-label="地址">${esc(s.url)}</td>
      <td data-label="更新">${s.lastUpdatedUnix ? new Date(s.lastUpdatedUnix * 1000).toLocaleString() : "—"}</td>
      <td>${isAdmin() ? `<button data-refresh-sub="${esc(s.id)}">更新</button>
          <button data-del-sub="${esc(s.id)}">删除</button>` : ""}</td></tr>`).join("")}</table></div>`
    : `<p class="muted">暂无订阅。</p>`;
  $$("[data-del-sub]").forEach(b => b.onclick = () => del(`/api/v1/subscriptions/${encodeURIComponent(b.dataset.delSub)}`));
  $$("[data-refresh-sub]").forEach(b => b.onclick = async () => {
    b.textContent = "更新中…";
    try { await api(`/api/v1/subscriptions/${encodeURIComponent(b.dataset.refreshSub)}/refresh`, { method: "POST", body: {}, timeoutMs: 120000 });
      toast("订阅已更新"); refreshState();
    } catch (e) { toast(e.message); b.textContent = "更新"; }
  });
}

function renderProfiles() {
  const el = $("#profiles"); if (!el || !state) return;
  const list = state.profiles || [];
  el.innerHTML = list.length ? `<div class="table-scroll"><table><thead><tr><th scope="col">文件</th><th scope="col">内容</th><th scope="col">状态</th><th scope="col"></th></tr></thead>
    ${list.map(p => {
      const s = p.summary || {};
      const active = state.activeProfileId === p.id;
      return `<tr><td><b>${esc(p.name)}</b><br><span class="muted">${esc(p.filename)} · ${esc(p.source)}</span></td>
        <td data-label="内容">${esc(s.proxyCount ?? "?")} 节点 · ${(s.groups || []).length} 策略组 ·
            ${(s.providers || []).length} 订阅 provider · ${esc(s.ruleCount ?? "?")} 规则
            ${(s.warnings || []).map(w => `<br><span class="muted">⚠ ${esc(w)}</span>`).join("")}</td>
        <td data-label="状态">${active ? '<span class="badge tsu">已激活</span>' : "未激活"}</td>
        <td>${isAdmin() ? `${active
          ? `<button data-deactivate-profile>停用</button>`
          : `<button data-activate-profile="${esc(p.id)}">激活</button>`}
          ${p.url ? `<button data-refresh-profile="${esc(p.id)}">更新</button>` : ""}
          <button data-edit-profile="${esc(p.id)}">编辑注入组</button>
          <button data-del-profile="${esc(p.id)}">删除</button>` : ""}</td></tr>`;
    }).join("")}</table></div>`
    : `<p class="muted">还没有 YAML 配置文件。上传你的 mihomo/Concord YAML 后激活即可。</p>`;
  $$("[data-activate-profile]").forEach(b => b.onclick = async () => {
    try { await api(`/api/v1/profiles/${encodeURIComponent(b.dataset.activateProfile)}/activate`,
        { method: "POST", body: {} });
      toast("YAML 配置已激活，tsubasa 节点已注入策略组"); refreshState(); }
    catch (e) { toast(e.message); }
  });
  $$("[data-deactivate-profile]").forEach(b => b.onclick = async () => {
    try {
      await api("/api/v1/profiles/deactivate", { method: "POST", body: {} });
      toast("已停用 YAML 配置，回到面板自建规则"); refreshState();
    } catch (e) { toast(e.message); }
  });
  $$("[data-refresh-profile]").forEach(b => b.onclick = async () => {
    b.textContent = "更新中…";
    try { await api(`/api/v1/profiles/${encodeURIComponent(b.dataset.refreshProfile)}/refresh`,
        { method: "POST", body: {}, timeoutMs: 120000 });
      toast("YAML 订阅已更新"); refreshState(); }
    catch (e) { toast(e.message); b.textContent = "更新"; }
  });
  $$("[data-del-profile]").forEach(b => b.onclick = () =>
    del(`/api/v1/profiles/${encodeURIComponent(b.dataset.delProfile)}`));
  $$("[data-edit-profile]").forEach(b => b.onclick = async () => {
    const p = (state.profiles || []).find(x => x.id === b.dataset.editProfile);
    if (!p) return;
    const injectGroups = await pickGroups(
      `配置文件 ${p.name}：tsubasa 节点默认注入哪些组？（节点单独设置优先）`, p.injectGroups, p.summary?.groups);
    if (injectGroups == null) return;
    try {
      const full = await api(`/api/v1/profiles/${encodeURIComponent(p.id)}`);
      await api(`/api/v1/profiles/${encodeURIComponent(p.id)}`, { method: "PUT", body: { ...full, injectGroups } });
      toast("已保存"); refreshState();
    } catch (e) { toast(e.message); }
  });
}
async function importProfile(body) {
  const r = await api("/api/v1/profiles", { method: "POST", body: { ...body, activate: true }, timeoutMs: 120000 });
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
  if (b.dataset.view === "system") { loadDiag(); loadCores(); }
  // Live groups change outside state refreshes (selection, core
  // restart): refetch on entry instead of showing the stale paint.
  if (b.dataset.view === "groups") {
    if (state) renderGroups();
    else refreshState().catch(e => toast(e.message));
  }
  // Views not rebuilt while hidden: paint current metrics on entry,
  // or the disconnected placeholder when there is no live frame.
  if (b.dataset.view === "dashboard") {
    if (metrics) { drawChart(); renderCores(); } else renderMetricsPlaceholder();
  }
  if (b.dataset.view === "connections") {
    if (metrics) renderConnections(); else renderMetricsPlaceholder();
  }
});
async function loadLogs() {
  if (!isAdmin()) { $("#logs").textContent = "日志仅管理员可见"; return; }
  try {
    const r = await api("/api/v1/logs");
    $("#logs").textContent = (r.logs || []).join("\n") || "暂无日志";
  } catch (e) { toast(e.message); }
}
async function loadCores() {
  const box = $("#core-list");
  if (!isAdmin()) {
    box.innerHTML = '<p class="muted">内核更新检查仅管理员可用。</p>';
    return;
  }
  box.innerHTML = '<p class="muted">正在检查官方最新版…</p>';
  try {
    const r = await api("/api/v1/cores/check");
    box.innerHTML = (r.cores || []).map(c => `
      <div class="row" style="justify-content:space-between;align-items:center">
        <span><b>${esc(c.name)}</b><br>
        <span class="muted">当前 ${esc(c.installed || "未安装")}${c.latest ? ` · 最新 ${esc(c.latest)}` : ""}${c.error ? ` · ${esc(c.error)}` : ""}</span></span>
        ${c.updateAvailable && isAdmin()
          ? `<button class="primary" style="flex:0 0 auto" data-core-update="${esc(c.id)}">更新到 ${esc(c.latest)}</button>`
          : `<span class="muted">${c.updateAvailable ? "有新版（管理员可更新）"
              : c.latest ? "已是最新" : ""}</span>`}
      </div>`).join("");
    $$("[data-core-update]").forEach(b => b.onclick = async () => {
      b.disabled = true; b.textContent = "下载更新中…";
      try {
        const r = await api(`/api/v1/cores/update/${encodeURIComponent(b.dataset.coreUpdate)}`,
          { method: "POST", body: {}, timeoutMs: 600000 });
        toast(r.alreadyCurrent ? "已是最新版" : `已更新到 ${r.version} 并重启内核`);
        loadCores(); loadDiag(); refreshState();
      } catch (e) { toast(e.message); b.disabled = false; b.textContent = "重试更新"; }
    });
  } catch (e) { box.innerHTML = `<p class="muted">检查失败：${esc(e.message)}</p>`; }
}
$("#check-cores").onclick = loadCores;
async function loadDiag() {
  if (!isAdmin()) { $("#diagnostics").textContent = "诊断仅管理员可见"; return; }
  try {
    $("#diagnostics").textContent =
      JSON.stringify(await api("/api/v1/system/diagnostics"), null, 2);
  } catch (e) { toast(e.message); }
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
      body: { name, server, password, transport: "udp", look: "quic", sni: "" } });
    toast("已添加"); refreshState();
  } catch (e) { toast(e.message); }
};
$("#add-proxy").onclick = async () => {
  const link = prompt("粘贴 vless:// / trojan:// / ss:// / vmess:// 链接"); if (!link) return;
  try { await api("/api/v1/tsubasa/import", { method: "POST", body: { text: link } });
    toast("已导入"); refreshState(); } catch (e) { toast(e.message); }
};
$("#export-tsubasa").onclick = async () => {
  try {
    const r = await api("/api/v1/tsubasa/export");
    const text = (r.links || []).join("\n");
    if (!text.trim()) { toast("没有可导出的 tsubasa 链接"); return; }
    // navigator.clipboard needs a secure context; on plain-HTTP LAN
    // it is undefined, and even where present writeText can reject
    // (permission / focus). Both cases fall back to the prompt.
    let copied = false;
    if (navigator.clipboard?.writeText) {
      try { await navigator.clipboard.writeText(text); copied = true; } catch {}
    }
    if (copied) toast("tsubasa 链接已复制到剪贴板（含密码，勿分享）");
    else prompt("复制以下 tsubasa 链接（含密码，勿分享）", text);
  } catch (e) { toast(e.message); }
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
  const snap = snapshotFields(["rules-text"]);
  try { await api("/api/v1/rules", { method: "PUT", body: { rules } });
    clearDirtyIfUnchanged(["rules-text"], snap);
    toast("规则已保存并重载"); } catch (e) { toast(e.message); }
};
$("#save-dns").onclick = async () => {
  const dns = { ...state.dns, enhancedMode: $("#dns-mode").value,
    nameserver: $("#dns-ns").value.split("\n").map(s => s.trim()).filter(Boolean),
    fallback: $("#dns-fallback").value.split("\n").map(s => s.trim()).filter(Boolean),
    respectRules: $("#dns-respect").checked, ipv6: $("#dns-ipv6").checked };
  const dnsFields = ["dns-mode", "dns-ns", "dns-fallback", "dns-respect", "dns-ipv6"];
  const snap = snapshotFields(dnsFields);
  try { await api("/api/v1/dns", { method: "PUT", body: dns });
    clearDirtyIfUnchanged(dnsFields, snap);
    toast("DNS 已保存"); refreshState(); }
  catch (e) { toast(e.message); }
};
const saveSettings = async () => {
  const tierIds = [2, 3, 4, 5, 6, 7, 8].map(n => `#set-adaptive-tier-${n}`);
  const numIds = ["#set-adaptive-idle-paths", "#set-adaptive-busy-paths",
    "#set-adaptive-idle-mins", "#set-adaptive-busy-secs", ...tierIds,
    "#set-adaptive-cooldown", "#set-idle-sleep",
    "#set-yamabiko-threads"];
  // Tier fields live in a folded group: open it on a tier error
  // so the offending field is visible, not just the toast.
  const openTiers = () => { const f = $("#fold-tiers"); if (f) f.open = true; };
  if (numIds.some(id => $(id).value.trim() === ""
      || !Number.isInteger(Number($(id).value)))) {
    if (tierIds.some(id => $(id).value.trim() === ""
        || !Number.isInteger(Number($(id).value)))) openTiers();
    toast("自适应 paths / 空闲回收 / 线程数参数必须是整数，不能留空"); return;
  }
  const tiers = tierIds.map(id => Number($(id).value));
  if (tiers.some(v => v < 1 || v > 100000000)
      || tiers.some((v, i) => i > 0 && v <= tiers[i - 1])) {
    openTiers();
    toast("升档阈值每档须在 1-100000000 KiB/s 且严格递增（升 2 条 < 升 3 条 < … < 升 8 条）"); return;
  }
  const threads = Number($("#set-yamabiko-threads").value);
  if (threads < 0 || threads > 64) {
    toast("yamabiko 线程数必须在 0-64（0=不限制）"); return;
  }
  const settings = { ...state.settings, tunEnable: $("#set-tun").checked,
    lanGateway: $("#set-gateway").checked, chinaDirect: $("#set-cn").checked,
    blockQuicUdp443: $("#set-quic").checked, mode: $("#set-mode").value,
    adaptivePaths: $("#set-adaptive-paths").checked,
    adaptiveIdlePaths: Number($("#set-adaptive-idle-paths").value),
    adaptiveBusyPaths: Number($("#set-adaptive-busy-paths").value),
    adaptiveIdleMins: Number($("#set-adaptive-idle-mins").value),
    adaptiveBusySecs: Number($("#set-adaptive-busy-secs").value),
    adaptivePathKbps: tiers[0], adaptivePathTiersKbps: tiers,
    adaptiveCooldownSecs: Number($("#set-adaptive-cooldown").value),
    yamabikoIdleSleepMins: Number($("#set-idle-sleep").value),
    yamabikoThreads: threads };
  // Only the fields this save actually sends: clearing all
  // FORM_FIELDS also wiped unsaved rules/DNS/panel edits, which the
  // refreshState() below then overwrote with the server values.
  const settingsFields = ["set-tun", "set-gateway", "set-cn", "set-quic",
    "set-mode", "set-adaptive-paths", "set-adaptive-idle-paths",
    "set-adaptive-busy-paths", "set-adaptive-idle-mins",
    "set-adaptive-busy-secs", "set-adaptive-tier-2", "set-adaptive-tier-3",
  "set-adaptive-tier-4", "set-adaptive-tier-5", "set-adaptive-tier-6",
  "set-adaptive-tier-7", "set-adaptive-tier-8",
    "set-adaptive-cooldown", "set-idle-sleep",
    "set-yamabiko-threads"];
  const snap = snapshotFields(settingsFields);
  try { await api("/api/v1/settings", { method: "PUT", body: settings });
    clearDirtyIfUnchanged(settingsFields, snap);
    toast("设置已保存"); await refreshState(); refreshMetrics(); } catch (e) { toast(e.message); }
};
$("#save-settings").onclick = saveSettings;
$("#save-tsubasa-settings").onclick = saveSettings;
$("#save-panel").onclick = async () => {
  const panelEnabled = $("#set-panel").checked;
  if (!panelEnabled && !confirm("关闭 Web 面板后将裸核运行：日常管理用 zashboard，导入节点/重新打开面板需 SSH 输入 tr。确定关闭？")) return;
  const settings = { ...state.settings, panelEnabled,
    concordController: $("#set-controller").value.trim() };
  const panelFields = ["set-panel", "set-controller"];
  const snap = snapshotFields(panelFields);
  try { await api("/api/v1/settings", { method: "PUT", body: settings });
    if (!panelEnabled) { toast("面板已关闭，正在切换到裸核状态页…");
      setTimeout(() => location.reload(), 800); }
    else { clearDirtyIfUnchanged(panelFields, snap);
      toast("面板 / controller 设置已保存"); refreshState(); } }
  catch (e) { toast(e.message); }
};
$("#show-plan").onclick = async () => {
  try {
    const plan = await api("/api/v1/system/transparent-plan");
    const el = $("#plan"); el.classList.remove("hidden");
    el.textContent = Object.entries(plan).map(([k, v]) => `## ${k}\n${v}`).join("\n");
  } catch (e) { toast(e.message); }
};
for (const [id, action] of [["#core-start", "start"], ["#core-stop", "stop"], ["#core-reload", "reload"]]) {
  $(id).onclick = async () => {
    try { await api(`/api/v1/cores/${action}`, { method: "POST", body: {} });
      toast("核心操作完成"); refreshMetrics(); }
    catch (e) { toast(e.message); }
  };
}
$("#backup-btn").onclick = async () => {
  try {
    const r = await api("/api/v1/backup");
    const blob = new Blob([r.backup], { type: "application/json" });
    const a = document.createElement("a");
    a.href = URL.createObjectURL(blob); a.download = "tsurouter-backup.json";
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 1000);
  } catch (e) { toast(e.message); }
};
$("#restore-btn").onclick = async () => {
  try { await api("/api/v1/backup/restore",
      { method: "POST", body: { backup: $("#restore-text").value } });
    // Restore invalidates all sessions server-side; reload to login.
    toast("备份已恢复，请重新登录");
    setTimeout(() => location.reload(), 800);
  } catch (e) { toast(e.message); }
};
$("#change-password").onclick = async () => {
  try { await api("/api/v1/auth/password",
      { method: "POST", body: { password: $("#new-password").value, which: "admin" } });
    // Own session was invalidated with the password change.
    toast("管理员密码已修改，请重新登录");
    setTimeout(() => location.reload(), 800);
  } catch (e) { toast(e.message); }
};
$("#set-viewer").onclick = async () => {
  try { await api("/api/v1/auth/password",
      { method: "POST", body: { password: $("#viewer-password").value, which: "viewer" } });
    toast("只读密码已设置"); } catch (e) { toast(e.message); }
};
$("#show-yaml").onclick = async () => {
  try {
    const r = await api("/api/v1/config/concord.yaml");
    const el = $("#yaml"); el.classList.remove("hidden"); el.textContent = r.yaml;
  } catch (e) { toast(e.message); }
};
initDashboardLayout();
boot().catch(e => { $("#login").classList.remove("hidden"); $("#login-error").textContent = e.message; });
