use crate::cores::{diagnostics, fetch_url, http_get_json, http_request, CoreManager, NodeSample};
use crate::model::*;
use crate::store::Store;
use crate::tsubasa::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub struct App {
    pub store: Store,
    pub cores: Mutex<CoreManager>,
    sessions: Mutex<HashMap<String, (String, Instant)>>, // token -> (role, expiry)
    login_fails: Mutex<HashMap<String, (u32, Instant)>>,
    traffic_prev: Mutex<Option<(u64, u64, Instant)>>,
}
impl App {
    pub fn new(store: Store) -> Arc<Self> {
        let dir = store.dir.clone();
        Arc::new(Self { store, cores: Mutex::new(CoreManager::new(dir)),
            sessions: Mutex::new(HashMap::new()), login_fails: Mutex::new(HashMap::new()),
            traffic_prev: Mutex::new(None) })
    }
    fn role(&self, req: &Request) -> Option<String> {
        let token = req.bearer.clone()
            .or_else(|| req.cookie("tsurouter_session"))
            .or_else(|| req.query_get("token"))?;
        let mut sessions = self.sessions.lock().unwrap();
        match sessions.get(&token) {
            Some((role, exp)) if *exp > Instant::now() => Some(role.clone()),
            _ => { sessions.remove(&token); None }
        }
    }
    fn metrics(&self) -> Value {
        let state = self.store.snapshot();
        let (ctrl, secret) = effective_controller(&state);
        let conns = http_get_json(&ctrl, "/connections", secret.as_deref())
            .unwrap_or(Value::Null);
        let up_total = conns.get("uploadTotal").and_then(|v| v.as_u64()).unwrap_or(0);
        let down_total = conns.get("downloadTotal").and_then(|v| v.as_u64()).unwrap_or(0);
        let (mut up_rate, mut down_rate) = (0u64, 0u64);
        {
            let mut prev = self.traffic_prev.lock().unwrap();
            if let Some((pu, pd, t)) = *prev {
                let secs = t.elapsed().as_secs_f64().max(0.001);
                up_rate = ((up_total.saturating_sub(pu)) as f64 / secs) as u64;
                down_rate = ((down_total.saturating_sub(pd)) as f64 / secs) as u64;
            }
            *prev = Some((up_total, down_total, Instant::now()));
        }
        let conn_list = conns.get("connections").cloned().unwrap_or(json!([]));
        let core_status = self.cores.lock().unwrap().status_json(&state);
        json!({
            "ts": now_unix(), "uploadRate": up_rate, "downloadRate": down_rate,
            "uploadTotal": up_total, "downloadTotal": down_total,
            "connectionCount": conn_list.as_array().map(|a| a.len()).unwrap_or(0),
            "connections": conn_list, "cores": core_status,
        })
    }
    fn reload_cores(&self) -> Result<Value, String> {
        let state = self.store.snapshot();
        self.cores.lock().unwrap().reload(&state)
    }
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub struct Request {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub bearer: Option<String>,
    pub peer: String,
}
impl Request {
    fn query_get(&self, key: &str) -> Option<String> {
        self.query.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }
    fn cookie(&self, name: &str) -> Option<String> {
        self.headers.get("cookie")?.split(';').find_map(|part| {
            let (k, v) = part.trim().split_once('=')?;
            if k == name { Some(v.to_string()) } else { None }
        })
    }
    fn json(&self) -> Result<Value, String> {
        if self.body.is_empty() { return Ok(json!({})); }
        serde_json::from_slice(&self.body).map_err(|e| format!("JSON 解析失败: {e}"))
    }
}

struct Response { status: u16, content_type: String, body: Vec<u8>, headers: Vec<(String, String)> }
impl Response {
    fn json(status: u16, v: Value) -> Self {
        Self { status, content_type: "application/json; charset=utf-8".into(),
            body: serde_json::to_vec(&v).unwrap_or_default(), headers: Vec::new() }
    }
    fn ok(v: Value) -> Self { Self::json(200, v) }
    fn err(status: u16, msg: &str) -> Self { Self::json(status, json!({"error": msg})) }
    fn text(status: u16, ct: &str, body: &str) -> Self {
        Self { status, content_type: ct.into(), body: body.as_bytes().to_vec(), headers: Vec::new() }
    }
}

pub fn serve(app: Arc<App>, addr: &str) -> Result<(), String> {
    let listener = TcpListener::bind(addr).map_err(|e| format!("监听 {addr} 失败: {e}"))?;
    eprintln!("TsuRouter panel listening on http://{addr}");
    // Wake channel: wake listeners ask this thread to start yamabiko.
    {
        type WakeReq = (String, Instant, std::sync::mpsc::Sender<Result<(), String>>);
        let (tx, rx) = std::sync::mpsc::sync_channel::<WakeReq>(64);
        let cb: crate::cores::WakeCallback = std::sync::Arc::new(move |node_id: &str| {
            let (rtx, rrx) = std::sync::mpsc::channel();
            tx.try_send((node_id.to_string(), Instant::now(), rtx))
                .map_err(|_| "唤醒队列已满".to_string())?;
            rrx.recv_timeout(Duration::from_secs(20))
                .map_err(|_| "唤醒超时".to_string())?
        });
        *app.cores.lock().unwrap().wake_cb.lock().unwrap() = Some(cb);
        let app2 = app.clone();
        std::thread::spawn(move || {
            while let Ok(first) = rx.recv() {
                // Coalesce queued requests per node: one bad node must
                // not make every queued connection retry spawn+wait,
                // and requests the client already gave up on (>20s)
                // are dropped instead of waking nodes later.
                let mut batch = vec![first];
                while let Ok(req) = rx.try_recv() { batch.push(req); }
                let mut by_node: HashMap<String, Vec<std::sync::mpsc::Sender<Result<(), String>>>> =
                    HashMap::new();
                for (node_id, at, reply) in batch {
                    if at.elapsed() > Duration::from_secs(20) {
                        let _ = reply.send(Err("唤醒请求已过期".into()));
                    } else { by_node.entry(node_id).or_default().push(reply); }
                }
                for (node_id, replies) in by_node {
                    // Snapshot under the cores lock so a concurrent
                    // panel reload cannot be rolled back by stale state.
                    let mut cores = app2.cores.lock().unwrap();
                    let state = app2.store.snapshot();
                    let r = cores.ensure_yamabiko(&state, &node_id);
                    drop(cores);
                    for reply in replies { let _ = reply.send(r.clone()); }
                }
            }
        });
    }
    // Core watchdog: restart crashed cores (backoff is the 5s tick itself).
    {
        let app = app.clone();
        std::thread::spawn(move || {
            let mut tick: u64 = 0;
            loop {
                std::thread::sleep(Duration::from_secs(5));
                tick += 1;
                let state = app.store.snapshot();
                if state.settings.auto_start_cores {
                    let mut cores = app.cores.lock().unwrap();
                    // An explicit panel stop must stay stopped; only
                    // crashed cores are resurrected.
                    if !cores.is_stopped() && !cores.concord.running() {
                        let _ = cores.start_all(&state);
                    }
                }
                // Adaptive paths every 10s: per-node connections/bytes
                // from Concord /connections (chains carry the node name).
                if tick % 2 == 0 && !app.cores.lock().unwrap().is_stopped()
                    && state.tsubasa_nodes.iter().any(|n| n.enabled) {
                    let (ctrl, secret) = effective_controller(&state);
                    let conns = http_get_json(&ctrl, "/connections", secret.as_deref())
                        .unwrap_or(Value::Null);
                    let mut samples: HashMap<String, NodeSample> = HashMap::new();
                    if let Some(list) = conns.get("connections").and_then(|v| v.as_array()) {
                        for c in list {
                            let bytes = c.get("upload").and_then(|v| v.as_u64()).unwrap_or(0)
                                + c.get("download").and_then(|v| v.as_u64()).unwrap_or(0);
                            if let Some(chains) = c.get("chains").and_then(|v| v.as_array()) {
                                let mut seen = std::collections::HashSet::new();
                                for name in chains.iter().filter_map(|v| v.as_str())
                                    .filter(|n| seen.insert(*n)) {
                                    if let Some(node) = state.tsubasa_nodes.iter()
                                        .find(|n| n.name == name) {
                                        let e = samples.entry(node.id.clone()).or_default();
                                        e.connections += 1;
                                        e.total_bytes += bytes;
                                    }
                                }
                            }
                        }
                    }
                    let mut cores = app.cores.lock().unwrap();
                    let state = app.store.snapshot();
                    cores.adaptive_tick(&state, &samples);
                }
            }
        });
    }
    for stream in listener.incoming() {
        match stream {
            Ok(s) => { let app = app.clone(); std::thread::spawn(move || handle(app, s)); }
            Err(e) => eprintln!("accept error: {e}"),
        }
    }
    Ok(())
}

fn handle(app: Arc<App>, mut stream: TcpStream) {
    let peer = stream.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default();
    let Some(req) = read_request(&mut stream, peer) else { return };
    if req.path == "/api/v1/ws" && req.headers.contains_key("sec-websocket-key") {
        handle_ws(&app, &req, &mut stream);
        return;
    }
    let resp = route(&app, &req);
    let reason = match resp.status { 200 => "OK", 201 => "Created", 400 => "Bad Request",
        401 => "Unauthorized", 403 => "Forbidden", 404 => "Not Found", 409 => "Conflict",
        429 => "Too Many Requests", 500 => "Internal Server Error", 502 => "Bad Gateway",
        _ => "OK" };
    let mut head = format!("HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
        X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\n\
        Content-Security-Policy: default-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self'\r\n\
        Cache-Control: no-store\r\nConnection: close\r\n",
        resp.status, reason, resp.content_type, resp.body.len());
    for (k, v) in &resp.headers { head.push_str(&format!("{k}: {v}\r\n")); }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&resp.body);
}

fn read_request(stream: &mut TcpStream, peer: String) -> Option<Request> {
    stream.set_read_timeout(Some(Duration::from_secs(15))).ok();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        if let Some(pos) = find(&buf, b"\r\n\r\n") { break pos + 4; }
        if buf.len() > 64 * 1024 { return None; }
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return None,
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    let content_len: usize = headers.get("content-length")
        .and_then(|v| v.parse().ok()).unwrap_or(0);
    if content_len > 8 * 1024 * 1024 { return None; }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    body.truncate(content_len);
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(),
            url::form_urlencoded::parse(q.as_bytes())
                .map(|(k, v)| (k.into_owned(), v.into_owned())).collect()),
        None => (target, Vec::new()),
    };
    let bearer = headers.get("authorization")
        .and_then(|v| v.strip_prefix("Bearer ").map(|s| s.trim().to_string()));
    Some(Request { method, path: percent_decode(&path), query, headers, body, bearer, peer })
}
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes(); let mut out = Vec::new(); let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v); i += 3; continue;
            }
        }
        out.push(bytes[i]); i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn route(app: &Arc<App>, req: &Request) -> Response {
    let path = req.path.as_str();
    let method = req.method.as_str();
    // Bare-core mode: panel off, only a minimal status page + health.
    // Cores keep running; manage via zashboard (controller) and SSH menu.
    if !app.store.snapshot().settings.panel_enabled {
        if path == "/api/v1/health" {
            return Response::ok(json!({"ok": true, "version": env!("CARGO_PKG_VERSION"),
                "panel": false}));
        }
        if method == "GET" && (path == "/" || path == "/status") {
            // Static page only: no unauthenticated status/metrics leak.
            let html = "<!doctype html><meta charset=utf-8><title>TsuRouter 裸核模式</title><body style='font-family:sans-serif;background:#0b1020;color:#e8ecf8;padding:2rem'><h2>TsuRouter 裸核模式</h2><p>Web 面板已关闭，核心继续运行。</p><p>日常选节点、看连接、测延迟请用 zashboard（后端为本机 Concord controller，带 secret）。</p><p>导入 tsubasa 节点、查看状态、重新打开面板：SSH 里输入 <code>tr</code>。</p></body>";
            return Response::text(200, "text/html; charset=utf-8", html);
        }
        return Response::err(404, "panel disabled (bare-core mode)");
    }
    // Static panel (login screen is part of the SPA; data APIs enforce auth).
    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") =>
            return Response::text(200, "text/html; charset=utf-8", include_str!("../web/index.html")),
        ("GET", "/app.js") =>
            return Response::text(200, "text/javascript; charset=utf-8", include_str!("../web/app.js")),
        ("GET", "/app.css") =>
            return Response::text(200, "text/css; charset=utf-8", include_str!("../web/app.css")),
        ("GET", "/api/v1/health") => {
            let st = app.store.snapshot();
            return Response::ok(json!({"ok": true, "version": env!("CARGO_PKG_VERSION"),
                "setupRequired": st.admin_password_hash.is_empty()}));
        }
        _ => {}
    }
    if !path.starts_with("/api/v1/") { return Response::err(404, "not found"); }
    let state = app.store.snapshot();

    // --- auth ---
    if path == "/api/v1/auth/setup" && method == "POST" {
        if !state.admin_password_hash.is_empty() { return Response::err(409, "已完成初始化"); }
        let Ok(body) = req.json() else { return Response::err(400, "JSON 错误") };
        let pw = body["password"].as_str().unwrap_or("");
        if pw.len() < 10 { return Response::err(400, "管理员密码至少 10 位"); }
        let hash = crate::auth::hash_password(pw);
        // Recheck inside the write lock: two concurrent setups must not
        // both succeed (second would silently replace the password).
        return match app.store.update(|s| {
            if !s.admin_password_hash.is_empty() {
                return Err("已完成初始化".into());
            }
            s.admin_password_hash = hash; Ok(())
        }) {
            Ok(_) => Response::ok(json!({"ok": true})),
            Err(e) if e == "已完成初始化" => Response::err(409, &e),
            Err(e) => Response::err(500, &e),
        };
    }
    if path == "/api/v1/auth/login" && method == "POST" {
        {
            let fails = app.login_fails.lock().unwrap();
            if let Some((n, t)) = fails.get(&req.peer) {
                if *n >= 10 && t.elapsed() < Duration::from_secs(300) {
                    return Response::err(429, "登录失败次数过多，请 5 分钟后重试");
                }
            }
        }
        let Ok(body) = req.json() else { return Response::err(400, "JSON 错误") };
        let pw = body["password"].as_str().unwrap_or("");
        let role = if crate::auth::verify_password(pw, &state.admin_password_hash) { Some("admin") }
            else if !state.viewer_password_hash.is_empty()
                && crate::auth::verify_password(pw, &state.viewer_password_hash) { Some("viewer") }
            else { None };
        return match role {
            Some(role) => {
                app.login_fails.lock().unwrap().remove(&req.peer);
                let token = crate::auth::random_token();
                app.sessions.lock().unwrap().insert(token.clone(),
                    (role.into(), Instant::now() + Duration::from_secs(12 * 3600)));
                let mut r = Response::ok(json!({"ok": true, "role": role, "token": token}));
                r.headers.push(("Set-Cookie".into(), format!(
                    "tsurouter_session={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age=43200")));
                r
            }
            None => {
                let mut fails = app.login_fails.lock().unwrap();
                let e = fails.entry(req.peer.clone()).or_insert((0, Instant::now()));
                e.0 += 1; e.1 = Instant::now();
                Response::err(401, "密码错误")
            }
        };
    }
    let Some(role) = app.role(req) else { return Response::err(401, "未登录或会话已过期") };
    if path == "/api/v1/auth/logout" && method == "POST" {
        if let Some(t) = req.bearer.clone().or_else(|| req.cookie("tsurouter_session")) {
            app.sessions.lock().unwrap().remove(&t);
        }
        let mut r = Response::ok(json!({"ok": true}));
        r.headers.push(("Set-Cookie".into(),
            "tsurouter_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0".into()));
        return r;
    }
    if path == "/api/v1/auth/me" && method == "GET" {
        return Response::ok(json!({"role": role}));
    }
    // Viewer is read-only; cookie-authenticated mutations need the CSRF header.
    if method != "GET" {
        if role != "admin" { return Response::err(403, "只读账号不能修改配置"); }
        if req.bearer.is_none() && req.headers.get("x-tsurouter").map(|v| v.as_str()) != Some("1") {
            return Response::err(403, "缺少 X-TsuRouter 请求头（CSRF 防护）");
        }
    }

    match api(app, req, &state) {
        Ok(v) => Response::ok(v),
        Err((status, msg)) => Response::err(status, &msg),
    }
}

/// Controller to dial + secret: the active YAML profile's own
/// external-controller/secret when a profile is active (never rewritten),
/// else the panel settings used by the generated config.
fn effective_controller(state: &AppState) -> (String, Option<String>) {
    if state.active_profile_id.is_some() {
        return match crate::profile::profile_controller(state) {
            Some((bind, secret)) => (
                crate::profile::controller_dial_addr(&bind),
                if secret.is_empty() { None } else { Some(secret) },
            ),
            None => (String::new(), None),
        };
    }
    (state.settings.controller_dial_addr(), Some(state.concord_secret.clone()))
}

fn normalize_groups(groups: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    groups.retain(|g| {
        let g = g.trim().to_string();
        !g.is_empty() && seen.insert(g)
    });
    for g in groups.iter_mut() { *g = g.trim().to_string(); }
    groups.truncate(64);
}

fn rename_member(s: &mut AppState, old: &str, new: &str) {
    if old == new { return; }
    for g in &mut s.groups {
        for m in &mut g.members { if m == old { *m = new.to_string(); } }
        if g.selected.as_deref() == Some(old) { g.selected = Some(new.to_string()); }
    }
}
fn remove_member(s: &mut AppState, name: &str) {
    for g in &mut s.groups {
        g.members.retain(|m| m != name);
        if g.selected.as_deref() == Some(name) { g.selected = None; }
    }
}

type ApiResult = Result<Value, (u16, String)>;
fn bad(msg: impl Into<String>) -> (u16, String) { (400, msg.into()) }
fn not_found(msg: impl Into<String>) -> (u16, String) { (404, msg.into()) }

fn api(app: &Arc<App>, req: &Request, state: &AppState) -> ApiResult {
    let seg: Vec<&str> = req.path.trim_start_matches("/api/v1/").split('/').collect();
    let method = req.method.as_str();
    let body = if method == "GET" { json!({}) } else { req.json().map_err(bad)? };
    let (ctrl, secret_opt) = effective_controller(state);

    match (method, seg.as_slice()) {
        ("GET", ["state"]) => {
            let mut v = serde_json::to_value(state).map_err(|e| bad(e.to_string()))?;
            // Never leak password hashes / core secret to the browser.
            if let Some(o) = v.as_object_mut() {
                o.remove("adminPasswordHash"); o.remove("viewerPasswordHash");
                o.remove("concordSecret");
                o.insert("injectWarnings".into(),
                    json!(crate::profile::inject_warnings(state)));
                // Profile YAML can contain subscription URLs/node passwords:
                // /state carries summaries only; content via GET /profiles/:id.
                if let Some(profiles) = o.get_mut("profiles").and_then(|x| x.as_array_mut()) {
                    for p in profiles.iter_mut() {
                        if let Some(po) = p.as_object_mut() {
                            let content = po.remove("content")
                                .and_then(|c| c.as_str().map(|s| s.to_string()))
                                .unwrap_or_default();
                            po.insert("summary".into(),
                                crate::profile::profile_summary(&content)
                                    .unwrap_or_else(|e| json!({"error": e})));
                        }
                    }
                }
                for n in o.get_mut("tsubasaNodes").and_then(|x| x.as_array_mut())
                    .map(|a| a.iter_mut().collect::<Vec<_>>()).unwrap_or_default() {
                    if let Some(no) = n.as_object_mut() {
                        let has = no.get("password").and_then(|p| p.as_str())
                            .map(|p| !p.is_empty()).unwrap_or(false);
                        no.insert("password".into(), json!(if has { "••••••••" } else { "" }));
                    }
                }
            }
            Ok(v)
        }
        ("GET", ["metrics"]) => Ok(app.metrics()),
        ("GET", ["cores", "status"]) => Ok(app.cores.lock().unwrap().status_json(state)),
        ("POST", ["cores", action]) => {
            let mut cores = app.cores.lock().unwrap();
            match *action {
                "start" => cores.start_all(state).map_err(bad),
                "stop" => { cores.stop_all(); Ok(json!({"ok": true})) }
                "restart" => { cores.stop_all(); cores.start_all(state).map_err(bad) }
                "reload" => cores.reload(state).map_err(bad),
                "render" => cores.render_all(state).map_err(bad),
                _ => Err(not_found("unknown core action")),
            }
        }
        ("GET", ["logs"]) => Ok(json!({"logs": app.cores.lock().unwrap().logs(300)})),
        ("GET", ["system", "diagnostics"]) => Ok(diagnostics(state)),
        ("GET", ["system", "transparent-plan"]) =>
            Ok(json!(crate::concord::transparent_plan(state))),
        ("GET", ["connections"]) =>
            http_get_json(&ctrl, "/connections", secret_opt.as_deref()).map_err(|e| (502, e)),
        ("DELETE", ["connections", id]) => {
            http_request(&ctrl, "DELETE", &format!("/connections/{id}"), secret_opt.as_deref(), None)
                .map(|_| json!({"ok": true})).map_err(|e| (502, e))
        }
        ("GET", ["proxies"]) =>
            http_get_json(&ctrl, "/proxies", secret_opt.as_deref()).map_err(|e| (502, e)),
        ("GET", ["nodes", name, "delay"]) => {
            let url = req.query_get("url")
                .unwrap_or_else(|| "https://www.gstatic.com/generate_204".into());
            let path = format!("/proxies/{}/delay?timeout=5000&url={}",
                urlencoding(name), urlencoding(&url));
            http_get_json(&ctrl, &path, secret_opt.as_deref()).map_err(|e| (502, e))
        }
        // ---- tsubasa nodes ----
        ("POST", ["tsubasa", "import"]) => {
            let text = body["text"].as_str().ok_or_else(|| bad("缺少 text"))?;
            let (nodes, proxies, errs) = parse_mixed_subscription(text);
            let mut result = (0, 0); let mut proxy_added = 0;
            app.store.update(|s| {
                result = import_tsubasa_nodes(s, nodes, "manual");
                for p in proxies {
                    if !s.proxy_nodes.iter().any(|x| x.name == p.name) {
                        s.proxy_nodes.push(p); proxy_added += 1;
                    }
                }
                Ok(())
            }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"added": result.0, "updated": result.1, "proxyAdded": proxy_added, "errors": errs}))
        }
        ("GET", ["tsubasa", "export"]) => Ok(json!({
            "links": state.tsubasa_nodes.iter().map(tsubasa_uri).collect::<Vec<_>>() })),
        ("POST", ["tsubasa", "nodes"]) => {
            let mut node: TsubasaNode = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            normalize_groups(&mut node.inject_groups);
            if node.id.is_empty() { node.id = new_id("tsu"); }
            // Validate by round-tripping through the link parser when possible.
            if !node.server.is_empty() {
                let parsed = parse_tsubasa_uri(&tsubasa_uri(&node)).map_err(bad)?;
                node.transport = parsed.transport; node.look = parsed.look;
            }
            let id = node.id.clone();
            app.store.update(|s| { s.tsubasa_nodes.push(node); Ok(()) }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true, "id": id}))
        }
        ("PUT", ["tsubasa", "nodes", id]) => {
            let mut node: TsubasaNode = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            normalize_groups(&mut node.inject_groups);
            app.store.update(|s| {
                let slot = s.tsubasa_nodes.iter_mut().find(|n| n.id == *id)
                    .ok_or_else(|| "节点不存在".to_string())?;
                if node.password == "••••••••" { node.password = slot.password.clone(); }
                let old_name = slot.name.clone();
                node.id = id.to_string(); *slot = node;
                rename_member(s, &old_name, &s.tsubasa_nodes.iter()
                    .find(|n| n.id == *id).unwrap().name.clone());
                Ok(())
            }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true}))
        }
        ("DELETE", ["tsubasa", "nodes", id]) => {
            app.store.update(|s| {
                if let Some(n) = s.tsubasa_nodes.iter().find(|n| n.id == *id) {
                    let name = n.name.clone(); remove_member(s, &name);
                }
                s.tsubasa_nodes.retain(|n| n.id != *id); Ok(())
            }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true}))
        }
        // ---- concord proxy nodes ----
        ("POST", ["proxy", "nodes"]) => {
            let mut node: ProxyNode = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            if node.id.is_empty() { node.id = new_id("px"); }
            if node.config.is_empty() {
                if let Some(link) = body["link"].as_str() {
                    node = parse_proxy_uri(link).map_err(bad)?;
                }
            }
            let id = node.id.clone();
            app.store.update(|s| { s.proxy_nodes.push(node); Ok(()) }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true, "id": id}))
        }
        ("PUT", ["proxy", "nodes", id]) => {
            let mut node: ProxyNode = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            app.store.update(|s| {
                let slot = s.proxy_nodes.iter_mut().find(|n| n.id == *id)
                    .ok_or_else(|| "节点不存在".to_string())?;
                let old_name = slot.name.clone();
                node.id = id.to_string(); *slot = node;
                rename_member(s, &old_name, &s.proxy_nodes.iter()
                    .find(|n| n.id == *id).unwrap().name.clone());
                Ok(())
            }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true}))
        }
        ("DELETE", ["proxy", "nodes", id]) => {
            app.store.update(|s| {
                if let Some(n) = s.proxy_nodes.iter().find(|n| n.id == *id) {
                    let name = n.name.clone(); remove_member(s, &name);
                }
                s.proxy_nodes.retain(|n| n.id != *id); Ok(())
            }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true}))
        }
        // ---- subscriptions / groups / rules / dns / settings ----
        ("POST", ["subscriptions"]) => {
            let mut sub: Subscription = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            if sub.id.is_empty() { sub.id = new_id("sub"); }
            if !(sub.url.starts_with("https://") || sub.url.starts_with("http://")) {
                return Err(bad("订阅地址必须是 http(s)://"));
            }
            let id = sub.id.clone();
            app.store.update(|s| { s.subscriptions.push(sub); Ok(()) }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true, "id": id}))
        }
        ("PUT", ["subscriptions", id]) => {
            let mut sub: Subscription = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            app.store.update(|s| {
                let slot = s.subscriptions.iter_mut().find(|n| n.id == *id)
                    .ok_or_else(|| "订阅不存在".to_string())?;
                sub.id = id.to_string(); *slot = sub; Ok(())
            }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true}))
        }
        ("DELETE", ["subscriptions", id]) => {
            app.store.update(|s| {
                s.subscriptions.retain(|n| n.id != *id);
                s.tsubasa_nodes.retain(|n| n.source != *id);
                Ok(())
            }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true}))
        }
        ("POST", ["subscriptions", id, "refresh"]) => {
            let sub = state.subscriptions.iter().find(|s| s.id == *id)
                .ok_or_else(|| not_found("订阅不存在"))?.clone();
            if sub.kind == "tsubasa" {
                let text = fetch_url(&sub.url).map_err(|e| (502, e))?;
                let nodes = parse_tsubasa_subscription(&text).map_err(bad)?;
                let count = nodes.len();
                app.store.update(|s| {
                    // Refresh in place: nodes that survive keep id, name,
                    // enabled, inject_groups and panel-edited advanced
                    // (import dedupes by server/password/...); only
                    // vanished subscription nodes are removed.
                    let incoming_keys: std::collections::HashSet<String> =
                        nodes.iter().map(|n| n.dedupe_key()).collect();
                    let saved: std::collections::HashMap<String,
                        (String, String, bool, Vec<String>, TsubasaAdvanced)> =
                        s.tsubasa_nodes.iter().filter(|n| n.source == sub.id)
                            .map(|n| (n.dedupe_key(), (n.id.clone(), n.name.clone(),
                                n.enabled, n.inject_groups.clone(), n.advanced.clone())))
                            .collect();
                    s.tsubasa_nodes.retain(|n| n.source != sub.id
                        || incoming_keys.contains(&n.dedupe_key()));
                    import_tsubasa_nodes(s, nodes, &sub.id);
                    for n in s.tsubasa_nodes.iter_mut().filter(|n| n.source == sub.id) {
                        if let Some((id, name, enabled, inject, adv)) =
                            saved.get(&n.dedupe_key()) {
                            n.id = id.clone(); n.name = name.clone();
                            n.enabled = *enabled;
                            n.inject_groups = inject.clone();
                            n.advanced = adv.clone();
                        }
                    }
                    if let Some(slot) = s.subscriptions.iter_mut().find(|x| x.id == sub.id) {
                        slot.last_updated_unix = Some(now_unix()); slot.last_error = None;
                    }
                    Ok(())
                }).map_err(bad)?;
                let _ = app.reload_cores();
                Ok(json!({"ok": true, "nodes": count}))
            } else {
                // Concord provider refresh via its controller, then reload.
                let _ = http_request(&ctrl, "PUT",
                    &format!("/providers/proxies/{}", urlencoding(&sub.name)),
                    secret_opt.as_deref(), None);
                let _ = app.reload_cores();
                Ok(json!({"ok": true, "provider": sub.name}))
            }
        }
        // ---- mihomo/Concord YAML profile files ----
        ("GET", ["profiles"]) => Ok(json!({
            "activeProfileId": state.active_profile_id,
            "profiles": state.profiles.iter().map(|p| json!({
                "id": p.id, "name": p.name, "filename": p.filename, "source": p.source,
                "url": p.url, "intervalSecs": p.interval_secs,
                "injectGroups": p.inject_groups,
                "lastUpdatedUnix": p.last_updated_unix, "lastError": p.last_error,
                "summary": crate::profile::profile_summary(&p.content)
                    .unwrap_or_else(|e| json!({"error": e})),
            })).collect::<Vec<_>>() })),
        ("POST", ["profiles", "validate"]) => {
            let content = body["content"].as_str().ok_or_else(|| bad("缺少 content"))?;
            crate::profile::profile_summary(content).map_err(bad)
        }
        ("POST", ["profiles"]) => {
            let mut profile: ProfileFile = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            normalize_groups(&mut profile.inject_groups);
            if profile.url.is_empty() && profile.content.is_empty() {
                return Err(bad("请上传 YAML 内容或提供订阅 URL"));
            }
            if profile.content.is_empty() && !profile.url.is_empty() {
                profile.content = fetch_url(&profile.url).map_err(|e| (502, e))?;
                profile.source = "url".into();
                profile.last_updated_unix = Some(now_unix());
            }
            let summary = crate::profile::profile_summary(&profile.content).map_err(bad)?;
            if profile.id.is_empty() { profile.id = new_id("prof"); }
            if profile.name.is_empty() { profile.name = profile.filename.clone(); }
            let activate = body["activate"].as_bool().unwrap_or(false);
            let id = profile.id.clone();
            app.store.update(|s| {
                s.profiles.push(profile);
                if activate { s.active_profile_id = Some(id.clone()); }
                Ok(())
            }).map_err(bad)?;
            if activate { let _ = app.reload_cores(); }
            Ok(json!({"ok": true, "id": id, "summary": summary}))
        }
        ("GET", ["profiles", id]) => {
            let p = state.profiles.iter().find(|p| p.id == *id)
                .ok_or_else(|| not_found("YAML 配置文件不存在"))?;
            Ok(json!({"id": p.id, "name": p.name, "filename": p.filename,
                "source": p.source, "url": p.url, "injectGroups": p.inject_groups,
                "intervalSecs": p.interval_secs,
                "lastUpdatedUnix": p.last_updated_unix, "lastError": p.last_error,
                "content": p.content,
                "summary": crate::profile::profile_summary(&p.content)
                    .unwrap_or_else(|e| json!({"error": e}))}))
        }
        ("PUT", ["profiles", id]) => {
            let mut profile: ProfileFile = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            normalize_groups(&mut profile.inject_groups);
            if !profile.content.is_empty() {
                crate::profile::profile_summary(&profile.content).map_err(bad)?;
            }
            app.store.update(|s| {
                let slot = s.profiles.iter_mut().find(|p| p.id == *id)
                    .ok_or_else(|| "YAML 配置文件不存在".to_string())?;
                if profile.content.is_empty() { profile.content = slot.content.clone(); }
                profile.id = id.to_string(); *slot = profile; Ok(())
            }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true}))
        }
        ("DELETE", ["profiles", id]) => {
            app.store.update(|s| {
                s.profiles.retain(|p| p.id != *id);
                if s.active_profile_id.as_deref() == Some(id) { s.active_profile_id = None; }
                Ok(())
            }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true}))
        }
        ("POST", ["profiles", id, "activate"]) => {
            if !state.profiles.iter().any(|p| p.id == *id) {
                return Err(not_found("YAML 配置文件不存在"));
            }
            app.store.update(|s| { s.active_profile_id = Some(id.to_string()); Ok(()) })
                .map_err(bad)?;
            let validation = app.reload_cores().map_err(bad)?;
            Ok(json!({"ok": true, "activeProfileId": id, "validation": validation}))
        }
        ("POST", ["profiles", "deactivate"]) => {
            app.store.update(|s| { s.active_profile_id = None; Ok(()) }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true, "activeProfileId": Value::Null}))
        }
        ("POST", ["profiles", id, "refresh"]) => {
            let profile = state.profiles.iter().find(|p| p.id == *id)
                .ok_or_else(|| not_found("YAML 配置文件不存在"))?.clone();
            if profile.url.is_empty() {
                return Err(bad("该文件不是 URL 订阅，无法在线更新；请重新上传"));
            }
            let content = fetch_url(&profile.url).map_err(|e| (502, e))?;
            let summary = crate::profile::profile_summary(&content).map_err(bad)?;
            app.store.update(|s| {
                if let Some(slot) = s.profiles.iter_mut().find(|p| p.id == *id) {
                    slot.content = content;
                    slot.last_updated_unix = Some(now_unix());
                    slot.last_error = None;
                }
                Ok(())
            }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true, "summary": summary}))
        }
        ("POST", ["groups"]) => {
            let mut g: PolicyGroup = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            if g.id.is_empty() { g.id = new_id("g"); }
            app.store.update(|s| { s.groups.push(g); Ok(()) }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true}))
        }
        ("PUT", ["groups", id]) => {
            let mut g: PolicyGroup = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            app.store.update(|s| {
                let slot = s.groups.iter_mut().find(|n| n.id == *id)
                    .ok_or_else(|| "策略组不存在".to_string())?;
                let old_name = slot.name.clone();
                g.id = id.to_string(); *slot = g;
                let new_name = s.groups.iter().find(|n| n.id == *id)
                    .unwrap().name.clone();
                rename_member(s, &old_name, &new_name);
                if old_name != new_name {
                    for n in &mut s.tsubasa_nodes {
                        for x in &mut n.inject_groups {
                            if *x == old_name { *x = new_name.clone(); }
                        }
                    }
                }
                Ok(())
            }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true}))
        }
        ("DELETE", ["groups", id]) => {
            app.store.update(|s| {
                if let Some(g) = s.groups.iter().find(|n| n.id == *id) {
                    let name = g.name.clone();
                    s.groups.retain(|n| n.id != *id);
                    remove_member(s, &name);
                    for n in &mut s.tsubasa_nodes {
                        n.inject_groups.retain(|x| x != &name);
                    }
                }
                Ok(())
            }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true}))
        }
        ("PUT", ["groups", name, "select"]) => {
            let member = body["member"].as_str().ok_or_else(|| bad("缺少 member"))?.to_string();
            app.store.update(|s| {
                if let Some(g) = s.groups.iter_mut().find(|g| g.name == *name) {
                    g.selected = Some(member.clone());
                }
                Ok(())
            }).map_err(bad)?;
            let payload = json!({"name": member}).to_string();
            http_request(&ctrl, "PUT", &format!("/proxies/{}", urlencoding(name)),
                secret_opt.as_deref(), Some(&payload)).map_err(|e| (502, e))?;
            Ok(json!({"ok": true, "group": name, "member": member}))
        }
        ("PUT", ["rules"]) => {
            let rules: Vec<String> = serde_json::from_value(body["rules"].clone())
                .map_err(|e| bad(e.to_string()))?;
            app.store.update(|s| { s.rules = rules; Ok(()) }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true, "effective": crate::concord::effective_rules(&app.store.snapshot())}))
        }
        ("PUT", ["dns"]) => {
            let dns: DnsConfig = serde_json::from_value(body.clone()).map_err(|e| bad(e.to_string()))?;
            app.store.update(|s| { s.dns = dns; Ok(()) }).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true}))
        }
        ("PUT", ["settings"]) => {
            let mut settings: RouterSettings = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            // Old clients don't send yamabikoThreads; serde would fill
            // the default (2) and clobber a saved 0/4. Keep current.
            if body.get("yamabikoThreads").is_none() {
                settings.yamabiko_threads = state.settings.yamabiko_threads;
            }
            let threads_changed =
                state.settings.yamabiko_threads != settings.yamabiko_threads;
            let controller_changed =
                state.settings.concord_controller != settings.concord_controller;
            // Adaptive-paths-only changes apply live (next watchdog tick);
            // no core restart except an actual paths switch itself.
            let mut normalized = settings.clone();
            normalized.adaptive_paths = state.settings.adaptive_paths;
            normalized.adaptive_idle_paths = state.settings.adaptive_idle_paths;
            normalized.adaptive_busy_paths = state.settings.adaptive_busy_paths;
            normalized.adaptive_idle_mins = state.settings.adaptive_idle_mins;
            normalized.adaptive_busy_secs = state.settings.adaptive_busy_secs;
            normalized.adaptive_busy_kbps = state.settings.adaptive_busy_kbps;
            normalized.adaptive_busy_conns = state.settings.adaptive_busy_conns;
            normalized.adaptive_cooldown_secs = state.settings.adaptive_cooldown_secs;
            normalized.yamabiko_idle_sleep_mins = state.settings.yamabiko_idle_sleep_mins;
            normalized.yamabiko_threads = state.settings.yamabiko_threads;
            let adaptive_only = normalized == state.settings;
            app.store.update(|s| { s.settings = settings; Ok(()) }).map_err(bad)?;
            if adaptive_only {
                // take effect on next adaptive tick, nothing to restart
            } else if controller_changed {
                // Controller bind changes need a Concord restart to take effect.
                let fresh = app.store.snapshot();
                let _ = app.cores.lock().unwrap().restart_concord(&fresh);
            } else {
                let _ = app.reload_cores();
            }
            if threads_changed {
                // GOMAXPROCS is read at process start: restart running
                // yamabiko now; sleeping nodes get it on next wake.
                let fresh = app.store.snapshot();
                app.cores.lock().unwrap().restart_running_yamabiko(&fresh);
            }
            Ok(json!({"ok": true}))
        }
        ("POST", ["auth", "password"]) => {
            let pw = body["password"].as_str().unwrap_or("");
            if pw.len() < 10 { return Err(bad("密码至少 10 位")); }
            let hash = crate::auth::hash_password(pw);
            let which = body["which"].as_str().unwrap_or("admin").to_string();
            app.store.update(|s| {
                if which == "viewer" { s.viewer_password_hash = hash; }
                else { s.admin_password_hash = hash; }
                Ok(())
            }).map_err(bad)?;
            // Password change invalidates existing sessions of that role.
            app.sessions.lock().unwrap()
                .retain(|_, (role, _)| role != &which);
            Ok(json!({"ok": true}))
        }
        ("GET", ["backup"]) => Ok(json!({"backup": app.store.backup_json().map_err(bad)?})),
        ("POST", ["backup", "restore"]) => {
            let text = body["backup"].as_str().ok_or_else(|| bad("缺少 backup"))?;
            app.store.restore_json(text).map_err(bad)?;
            let _ = app.reload_cores();
            Ok(json!({"ok": true}))
        }
        ("GET", ["config", "concord.yaml"]) => Ok(json!({
            "yaml": crate::concord::render_concord_yaml(state).map_err(bad)? })),
        _ => Err(not_found(format!("未知接口: {method} {}", req.path))),
    }
}

fn urlencoding(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>().replace('+', "%20")
}

// ---------- WebSocket (RFC 6455, server->client text frames) ----------
fn handle_ws(app: &Arc<App>, req: &Request, stream: &mut TcpStream) {
    if app.role(req).is_none() {
        let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
        return;
    }
    let key = req.headers.get("sec-websocket-key").cloned().unwrap_or_default();
    let accept = STANDARD.encode(Sha1::digest(
        format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes()));
    let head = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
        Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
    if stream.write_all(head.as_bytes()).is_err() { return; }
    stream.set_read_timeout(Some(Duration::from_millis(200))).ok();
    let mut buf = [0u8; 2048];
    loop {
        let payload = serde_json::to_string(&app.metrics()).unwrap_or_else(|_| "{}".into());
        if ws_send_text(stream, &payload).is_err() { return; }
        // Drain client frames (ping/close) for ~1s between pushes.
        for _ in 0..5 {
            match stream.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    if n >= 2 {
                        let opcode = buf[0] & 0x0f;
                        if opcode == 8 { return; } // close
                        if opcode == 9 { // ping -> pong
                            let _ = stream.write_all(&[0x8a, 0x00]);
                        }
                    }
                }
                Err(_) => {}
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}
fn ws_send_text(stream: &mut TcpStream, text: &str) -> std::io::Result<()> {
    let data = text.as_bytes();
    let mut frame = vec![0x81u8];
    if data.len() < 126 { frame.push(data.len() as u8); }
    else if data.len() <= 0xffff {
        frame.push(126); frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
    } else {
        frame.push(127); frame.extend_from_slice(&(data.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(data);
    stream.write_all(&frame)
}
