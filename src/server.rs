use crate::cores::{diagnostics, fetch_url, http_get_json, http_request, CoreManager};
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
    /// Shared metrics snapshot: every WS client used to hit the
    /// controller each second and share traffic_prev, so multiple
    /// tabs distorted each other's rates.
    metrics_cache: Mutex<Option<(Instant, Value)>>,
    metrics_compute: Mutex<()>,
    anti_loop_missing: Mutex<Vec<String>>,
}
impl App {
    pub fn new(store: Store) -> Arc<Self> {
        let dir = store.dir.clone();
        Arc::new(Self { store, cores: Mutex::new(CoreManager::new(dir)),
            sessions: Mutex::new(HashMap::new()), login_fails: Mutex::new(HashMap::new()),
            traffic_prev: Mutex::new(None),
            metrics_cache: Mutex::new(None), metrics_compute: Mutex::new(()),
            anti_loop_missing: Mutex::new(Vec::new()) })
    }
    fn token_of(req: &Request) -> Option<String> {
        req.bearer.clone()
            .or_else(|| req.cookie("tsurouter_session"))
            .or_else(|| req.query_get("token"))
    }
    fn session_role(&self, token: &str) -> Option<String> {
        let mut sessions = self.sessions.lock().unwrap();
        match sessions.get(token) {
            Some((role, exp)) if *exp > Instant::now() => Some(role.clone()),
            _ => { sessions.remove(token); None }
        }
    }
    fn role(&self, req: &Request) -> Option<String> {
        self.session_role(&Self::token_of(req)?)
    }
    fn metrics(&self) -> Value {
        if let Some((at, v)) = &*self.metrics_cache.lock().unwrap() {
            if at.elapsed() < Duration::from_millis(900) { return v.clone(); }
        }
        // Single-flight compute; waiters then read the fresh cache.
        let _compute = self.metrics_compute.lock().unwrap();
        if let Some((at, v)) = &*self.metrics_cache.lock().unwrap() {
            if at.elapsed() < Duration::from_millis(900) { return v.clone(); }
        }
        let v = self.metrics_uncached();
        *self.metrics_cache.lock().unwrap() = Some((Instant::now(), v.clone()));
        v
    }
    fn metrics_uncached(&self) -> Value {
        let state = self.store.snapshot();
        let (ctrl, secret) = effective_controller(&state);
        let fetched = http_get_json(&ctrl, "/connections", secret.as_deref());
        let (mut up_rate, mut down_rate) = (0u64, 0u64);
        let (up_total, down_total, conns) = match fetched {
            Ok(conns) => {
                let up_total = conns.get("uploadTotal").and_then(|v| v.as_u64()).unwrap_or(0);
                let down_total = conns.get("downloadTotal").and_then(|v| v.as_u64()).unwrap_or(0);
                let mut prev = self.traffic_prev.lock().unwrap();
                if let Some((pu, pd, t)) = *prev {
                    let secs = t.elapsed().as_secs_f64().max(0.001);
                    up_rate = ((up_total.saturating_sub(pu)) as f64 / secs) as u64;
                    down_rate = ((down_total.saturating_sub(pd)) as f64 / secs) as u64;
                }
                *prev = Some((up_total, down_total, Instant::now()));
                (up_total, down_total, conns)
            }
            Err(_) => {
                // Controller unreachable: do NOT record 0 totals as the
                // new baseline, or the next successful sample computes
                // a huge fake rate spike from the full cumulative total.
                // Report last known totals with zero rate instead.
                let prev = self.traffic_prev.lock().unwrap();
                let (pu, pd) = prev.map(|(u, d, _)| (u, d)).unwrap_or((0, 0));
                (pu, pd, Value::Null)
            }
        };
        let conn_list = conns.get("connections").cloned().unwrap_or(json!([]));
        let core_status = self.cores.lock().unwrap().status_json(&state);
        json!({
            "ts": now_unix(), "uploadRate": up_rate, "downloadRate": down_rate,
            "uploadTotal": up_total, "downloadTotal": down_total,
            "connectionCount": conn_list.as_array().map(|a| a.len()).unwrap_or(0),
            "connections": conn_list, "cores": core_status,
            "antiLoopMissing": self.anti_loop_missing.lock().unwrap().clone(),
        })
    }
    fn reload_cores(&self) -> Result<Value, String> {
        // Snapshot inside the cores lock: two concurrent reloads
        // must not let the older snapshot land last and roll the
        // running config back.
        let mut cores = self.cores.lock().unwrap();
        let state = self.store.snapshot();
        cores.reload(&state)
    }
}

/// Anti-loop reload bookkeeping. `pending_reload` is explicit: it
/// is set by the first observation (desired-running cores get one
/// unconditional reload, since the startup render may have missed
/// DNS) and by any rule-set change, and cleared only by a
/// successful reload — a failure therefore retries next cycle even
/// when the rules have stopped changing.
#[derive(Default)]
struct AntiLoopTracker {
    last: Option<Vec<String>>,
    pending_reload: bool,
}
impl AntiLoopTracker {
    /// Record the current rule set; returns whether a reload is owed.
    fn observe(&mut self, rules: &[String]) -> bool {
        if self.last.as_deref() != Some(rules) {
            self.pending_reload = true;
            self.last = Some(rules.to_vec());
        }
        self.pending_reload
    }
    fn reload_done(&mut self, success: bool) {
        if success { self.pending_reload = false; }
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
                {
                    let mut cores = app.cores.lock().unwrap();
                    // Desired-running: explicit stop stays stopped;
                    // crashed or failed-to-start cores retry with
                    // backoff (start_retry_due), regardless of
                    // auto_start (that only gates the first start).
                    if cores.start_retry_due() && !cores.concord.running() {
                        if let Err(e) = cores.start_all(&state) {
                            eprintln!("[watchdog] core start failed, will retry: {e}");
                        }
                    }
                }
                // Adaptive paths every 10s from the wake listeners'
                // local byte counters: no Concord /connections fetch
                // (connection count no longer decides tiers).
                if tick % 2 == 0 && !app.cores.lock().unwrap().is_stopped()
                    && state.tsubasa_nodes.iter().any(|n| n.enabled) {
                    let mut cores = app.cores.lock().unwrap();
                    let state = app.store.snapshot();
                    cores.adaptive_tick(&state);
                }
            }
        });
    }
    // Anti-loop refresh: DNS failure at first render (or a server
    // IP change) used to leave missing direct rules forever; the
    // negative cache expiring triggered nothing. Re-resolve every
    // 30s (cache makes this cheap) and reload when the rule set
    // changes. pending_reload is explicit state, not encoded by
    // resetting `last`: a failed reload retries next cycle even if
    // the rules stop changing, and the first cycle with cores
    // desired-running reloads unconditionally (the initial render
    // may have raced DNS before this thread ever ran).
    {
        let app = app.clone();
        std::thread::spawn(move || {
            let mut tracker = AntiLoopTracker::default();
            loop {
                std::thread::sleep(Duration::from_secs(30));
                let state = app.store.snapshot();
                let stopped = app.cores.lock().unwrap().is_stopped();
                if !state.tsubasa_nodes.iter().any(|n| n.enabled) {
                    *app.anti_loop_missing.lock().unwrap() = Vec::new();
                    // No enabled node => rule set is empty without
                    // resolving anything; a transition from non-empty
                    // still owes a reload to drop the stale rules.
                    if tracker.observe(&[]) && !stopped {
                        tracker.reload_done(app.reload_cores().is_ok());
                    }
                    continue;
                }
                if stopped {
                    // Explicit stop: do not burn DNS queries (or
                    // report missing rules) for cores that are not
                    // running. pending/last are preserved, so the
                    // first desired-running cycle still reloads.
                    *app.anti_loop_missing.lock().unwrap() = Vec::new();
                    continue;
                }
                let (rules, missing) =
                    crate::concord::anti_loop_status(&state);
                *app.anti_loop_missing.lock().unwrap() = missing;
                if tracker.observe(&rules) {
                    eprintln!("[anti-loop] reloading cores (server addresses changed or pending)");
                    match app.reload_cores() {
                        Ok(_) => tracker.reload_done(true),
                        Err(e) => {
                            eprintln!("[anti-loop] reload failed, will retry: {e}");
                            tracker.reload_done(false);
                        }
                    }
                }
            }
        });
    }
    // Cap concurrent connection threads: slow/stalled clients must not
    // exhaust threads/memory. 64 is far above real panel use (a few
    // browsers, each holding one WS + occasional API calls).
    let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for stream in listener.incoming() {
        match stream {
            Ok(mut s) => {
                let Some(guard) = ConnGuard::try_acquire(&active, 64) else {
                    // Over capacity: answer 503 instead of silently
                    // dropping, so clients/proxies can back off.
                    s.set_write_timeout(Some(Duration::from_secs(2))).ok();
                    let _ = s.write_all(b"HTTP/1.1 503 Service Unavailable\r\n\
                        Content-Length: 0\r\nRetry-After: 5\r\nConnection: close\r\n\r\n");
                    continue;
                };
                let app = app.clone();
                std::thread::spawn(move || {
                    // RAII: the slot is released on drop, including
                    // when handle() panics and unwinds this thread.
                    let _guard = guard;
                    handle(app, s);
                });
            }
            Err(e) => eprintln!("accept error: {e}"),
        }
    }
    Ok(())
}

/// One in-flight connection slot; dropping releases it.
struct ConnGuard(Arc<std::sync::atomic::AtomicUsize>);
impl ConnGuard {
    fn try_acquire(active: &Arc<std::sync::atomic::AtomicUsize>, limit: usize)
        -> Option<Self>
    {
        if active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= limit {
            active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            None
        } else {
            Some(Self(active.clone()))
        }
    }
}
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn handle(app: Arc<App>, mut stream: TcpStream) {
    // Normalize at the entry point: an IPv4-mapped IPv6 peer
    // (::ffff:127.0.0.1, common on dual-stack sockets) must compare
    // equal to its IPv4 form everywhere downstream (private-peer,
    // loopback-proxy trust, login rate-limit key).
    let peer = stream.peer_addr()
        .map(|a| normalize_ip(a.ip()).to_string()).unwrap_or_default();
    let Some(req) = read_request(&mut stream, peer) else { return };
    if req.path == "/api/v1/ws" && req.headers.contains_key("sec-websocket-key") {
        // Bare-core mode must close the WS too, not just HTTP routes.
        if !app.store.snapshot().settings.panel_enabled {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            return;
        }
        handle_ws(&app, &req, &mut stream);
        return;
    }
    let resp = route(&app, &req);
    let reason = match resp.status { 200 => "OK", 201 => "Created", 400 => "Bad Request",
        401 => "Unauthorized", 403 => "Forbidden", 404 => "Not Found", 409 => "Conflict",
        429 => "Too Many Requests", 500 => "Internal Server Error", 502 => "Bad Gateway",
        503 => "Service Unavailable",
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
    // Overall deadline, not just per-read: a client dripping one byte
    // every 14s must not hold a connection thread indefinitely.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        if let Some(pos) = find(&buf, b"\r\n\r\n") { break pos + 4; }
        if buf.len() > 64 * 1024 || Instant::now() > deadline { return None; }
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
    let mut rest = buf[header_end..].to_vec();
    let body = if headers.get("transfer-encoding")
        .map(|v| v.to_lowercase().contains("chunked")).unwrap_or(false) {
        // Minimal chunked decoder (some HTTP clients/proxies send
        // bodies this way; ignoring it would silently drop the body).
        let mut out: Vec<u8> = Vec::new();
        loop {
            let line_end = loop {
                if let Some(p) = find(&rest, b"\r\n") { break p; }
                if rest.len() > 8192 || Instant::now() > deadline { return None; }
                match stream.read(&mut chunk) {
                    Ok(0) => return None,
                    Ok(n) => rest.extend_from_slice(&chunk[..n]),
                    Err(_) => return None,
                }
            };
            let size_str = String::from_utf8_lossy(&rest[..line_end]).to_string();
            let size = usize::from_str_radix(
                size_str.split(';').next().unwrap_or("").trim(), 16).ok()?;
            rest.drain(..line_end + 2);
            if size == 0 { break; }
            if out.len() + size > 8 * 1024 * 1024 { return None; }
            while rest.len() < size + 2 {
                if Instant::now() > deadline { return None; }
                match stream.read(&mut chunk) {
                    Ok(0) => return None,
                    Ok(n) => rest.extend_from_slice(&chunk[..n]),
                    Err(_) => return None,
                }
            }
            out.extend_from_slice(&rest[..size]);
            rest.drain(..size + 2); // chunk + trailing CRLF
        }
        out
    } else {
        let content_len: usize = headers.get("content-length")
            .and_then(|v| v.parse().ok()).unwrap_or(0);
        if content_len > 8 * 1024 * 1024 { return None; }
        let mut body = rest;
        while body.len() < content_len {
            if Instant::now() > deadline { return None; }
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
        }
        body.truncate(content_len);
        body
    };
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(),
            url::form_urlencoded::parse(q.as_bytes())
                .map(|(k, v)| (k.into_owned(), v.into_owned())).collect()),
        None => (target, Vec::new()),
    };
    let bearer = headers.get("authorization")
        .and_then(|v| v.strip_prefix("Bearer ").map(|s| s.trim().to_string()));
    // Path stays percent-encoded here; api() splits on '/' first and
    // decodes each segment, so an encoded slash (%2F) inside a node /
    // group name does not split it into two segments.
    Some(Request { method, path, query, headers, body, bearer, peer })
}
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}
fn percent_decode(s: &str) -> String {
    // Byte-wise only: slicing &str at i+1..i+3 panics when the escape
    // straddles a multi-byte UTF-8 char boundary (e.g. "/%aé").
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = s.as_bytes(); let mut out = Vec::new(); let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(hi * 16 + lo); i += 3; continue;
            }
        }
        out.push(bytes[i]); i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
/// Split a raw request path on '/' first, then percent-decode each
/// segment: a node/group name containing '/' arrives as %2F and must
/// stay one segment ("HK/A"), while literal '/' separates segments.
fn decode_path_segments(path: &str) -> Vec<String> {
    path.trim_start_matches("/api/v1/")
        .split('/').map(percent_decode).collect()
}

/// Canonical IP form: IPv4-mapped IPv6 (::ffff:a.b.c.d) folds to the
/// IPv4 address, so the same client cannot appear under two keys
/// (rate limit) or dodge loopback/private checks.
fn normalize_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => std::net::IpAddr::V4(v4),
            None => ip,
        },
        v4 => v4,
    }
}
fn parse_normalized_ip(s: &str) -> Option<std::net::IpAddr> {
    s.trim().parse::<std::net::IpAddr>().ok().map(normalize_ip)
}

/// Loopback / RFC1918 / link-local / CGNAT (Tailscale) / IPv6 ULA+LL.
fn is_private_peer(peer: &str) -> bool {
    use std::net::IpAddr;
    match parse_normalized_ip(peer) {
        Some(IpAddr::V4(v4)) => v4.is_loopback() || v4.is_private()
            || v4.is_link_local()
            || (v4.octets()[0] == 100 && (64..128).contains(&v4.octets()[1])),
        Some(IpAddr::V6(v6)) => v6.is_loopback()
            || (v6.segments()[0] & 0xfe00) == 0xfc00   // fc00::/7 ULA
            || (v6.segments()[0] & 0xffc0) == 0xfe80, // fe80::/10 LL
        None => false,
    }
}
fn peer_is_loopback(peer: &str) -> bool {
    parse_normalized_ip(peer).map(|ip| ip.is_loopback()).unwrap_or(false)
}
/// Rate-limit identity. Behind a same-host reverse proxy every client
/// shares peer=127.0.0.1 and one attacker's failures would lock out
/// the admin; trust X-Forwarded-For only from a loopback peer (a LAN
/// client cannot spoof it that way). Take the LAST entry: it is the
/// address the trusted proxy itself appended (the client it saw);
/// earlier entries are whatever the client claimed and are spoofable
/// for evading the limit or framing another address.
fn client_key(req: &Request) -> String {
    if peer_is_loopback(&req.peer) {
        if let Some(xff) = req.headers.get("x-forwarded-for") {
            if let Some(last) = xff.split(',').last() {
                if let Some(ip) = parse_normalized_ip(last) {
                    return ip.to_string();
                }
            }
        }
    }
    parse_normalized_ip(&req.peer)
        .map(|ip| ip.to_string()).unwrap_or_else(|| req.peer.clone())
}
/// Bound the login-failure table: drop expired windows, then evict
/// the oldest entries (closest to expiry) down to the cap. Clearing
/// the whole table at the cap would reset every attacker's counter
/// at once — exactly what a flood of distinct source keys wants.
fn prune_login_fails(fails: &mut HashMap<String, (u32, Instant)>) {
    const CAP: usize = 4096;
    fails.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(300));
    if fails.len() > CAP {
        let mut by_age: Vec<(Instant, String)> = fails.iter()
            .map(|(k, (_, t))| (*t, k.clone())).collect();
        by_age.sort();
        for (_, k) in by_age.into_iter().take(fails.len() - CAP) {
            fails.remove(&k);
        }
    }
}
/// Secure cookie only when the request actually arrived over HTTPS
/// (per a same-host TLS-terminating proxy): the panel's normal
/// deployment is plain HTTP on the LAN, where Secure would make the
/// browser drop the cookie and break login entirely.
fn cookie_secure(req: &Request) -> bool {
    peer_is_loopback(&req.peer) && req.headers.get("x-forwarded-proto")
        .map(|v| v.trim().eq_ignore_ascii_case("https")).unwrap_or(false)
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
        // First-run setup is unauthenticated by necessity; restrict it
        // to LAN/loopback peers so a panel exposed to the internet
        // before setup cannot be claimed by the first scanner.
        if !is_private_peer(&req.peer) {
            return Response::err(403,
                "首次设置管理员密码请在局域网内访问面板（公网来源已拒绝）");
        }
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
        // Parse first: a malformed body is not a password guess and
        // must not consume the caller's rate-limit quota (a broken
        // client/proxy mangling bodies would otherwise lock the
        // admin out without a single guess being checked).
        let Ok(body) = req.json() else { return Response::err(400, "JSON 错误") };
        let key = client_key(req);
        {
            // Reserve the attempt BEFORE the (slow) PBKDF2 verify:
            // counting only completed failures lets N parallel guesses
            // all pass the <10 check before any of them is recorded.
            // Window is 5 minutes from the first attempt in it; a
            // successful login clears the entry.
            let mut fails = app.login_fails.lock().unwrap();
            prune_login_fails(&mut fails);
            let e = fails.entry(key.clone()).or_insert((0, Instant::now()));
            if e.0 >= 10 {
                return Response::err(429, "登录失败次数过多，请 5 分钟后重试");
            }
            e.0 += 1;
        }
        let pw = body["password"].as_str().unwrap_or("");
        let role = if crate::auth::verify_password(pw, &state.admin_password_hash) { Some("admin") }
            else if !state.viewer_password_hash.is_empty()
                && crate::auth::verify_password(pw, &state.viewer_password_hash) { Some("viewer") }
            else { None };
        return match role {
            Some(role) => {
                app.login_fails.lock().unwrap().remove(&key);
                let token = crate::auth::random_token();
                app.sessions.lock().unwrap().insert(token.clone(),
                    (role.into(), Instant::now() + Duration::from_secs(12 * 3600)));
                let mut r = Response::ok(json!({"ok": true, "role": role, "token": token}));
                r.headers.push(("Set-Cookie".into(), format!(
                    "tsurouter_session={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age=43200{}",
                    if cookie_secure(req) { "; Secure" } else { "" })));
                r
            }
            None => Response::err(401, "密码错误"),
        };
    }
    let Some(role) = app.role(req) else { return Response::err(401, "未登录或会话已过期") };
    if path == "/api/v1/auth/logout" && method == "POST" {
        // Invalidate every credential presented, not just the first:
        // bearer + cookie may be two different live sessions.
        let mut sessions = app.sessions.lock().unwrap();
        for t in [req.bearer.clone(), req.cookie("tsurouter_session"),
                  req.query_get("token")].into_iter().flatten() {
            sessions.remove(&t);
        }
        drop(sessions);
        let mut r = Response::ok(json!({"ok": true}));
        r.headers.push(("Set-Cookie".into(), format!(
            "tsurouter_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{}",
            if cookie_secure(req) { "; Secure" } else { "" })));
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

    match api(app, req, &state, &role) {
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

/// Replace a rule's outbound target segment (depth-aware, keeps
/// no-resolve/src params). Returns None when target != old.
fn rename_rule_target(rule: &str, old: &str, new: &str) -> Option<String> {
    let mut fields: Vec<&str> = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, c) in rule.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => { fields.push(&rule[start..i]); start = i + 1; }
            _ => {}
        }
    }
    fields.push(&rule[start..]);
    if fields.len() < 2 { return None; }
    let mut idx = fields.len() - 1;
    while idx > 1 && ["no-resolve", "src"].contains(&fields[idx].trim()) {
        idx -= 1;
    }
    if fields[idx].trim() != old { return None; }
    let mut out: Vec<String> = fields.iter().map(|f| f.to_string()).collect();
    out[idx] = new.to_string();
    Some(out.join(","))
}
fn rule_targets(rule: &str, name: &str) -> bool {
    rename_rule_target(rule, name, name).is_some()
}
/// How many outbounds (tsubasa + proxy + groups) carry `name`.
/// Manual mode enforces uniqueness, but profile mode exempts the
/// dormant manual section, so duplicates can exist there and a
/// name reference is then ambiguous.
fn outbound_name_count(s: &AppState, name: &str) -> usize {
    s.tsubasa_nodes.iter().filter(|n| n.name == name).count()
        + s.proxy_nodes.iter().filter(|n| n.name == name).count()
        + s.groups.iter().filter(|g| g.name == name).count()
}
/// Sync name references after an entity was renamed old -> new.
/// Uniqueness check first: if another outbound still carries `old`
/// (profile-mode duplicate), the references may belong to it and
/// must not be stolen; if `new` collides with another outbound,
/// moving references there would be equally ambiguous.
fn rename_member(s: &mut AppState, old: &str, new: &str) {
    if old == new { return; }
    if outbound_name_count(s, old) > 0 || outbound_name_count(s, new) > 1 {
        return;
    }
    for g in &mut s.groups {
        for m in &mut g.members { if m == old { *m = new.to_string(); } }
        if g.selected.as_deref() == Some(old) { g.selected = Some(new.to_string()); }
    }
    // Rule targets are name references too; leaving them dangling
    // made the whole rename fail validation (or silently dangle
    // while a profile/provider exempted the check).
    for r in &mut s.rules {
        if let Some(nr) = rename_rule_target(r, old, new) { *r = nr; }
    }
}
fn remove_member_refs(s: &mut AppState, name: &str) {
    for g in &mut s.groups {
        g.members.retain(|m| m != name);
        if g.selected.as_deref() == Some(name) { g.selected = None; }
    }
    // Explicit delete cascades to rules targeting the deleted
    // outbound; otherwise validation rejects the delete outright.
    s.rules.retain(|r| !rule_targets(r, name));
}
/// Remove references to a name whose entity is about to be deleted
/// (call before deleting it, so the count includes it). With a
/// profile-mode duplicate still carrying the name, references stay
/// for the survivor instead of being deleted with this entity.
fn remove_member(s: &mut AppState, name: &str) {
    if outbound_name_count(s, name) > 1 { return; }
    remove_member_refs(s, name);
}
/// Remove references for a batch of vanishing entities (one entry
/// per entity, duplicates included), transferring references to a
/// same-named incoming entity: when a subscription node is
/// replaced by a new node with the same display name (server
/// changed), group membership / selected / rule targets must
/// follow the name to the replacement, not be deleted. References
/// are removed only when the name leaves the namespace entirely —
/// no remaining outbound and no incoming entity carries it.
fn remove_vanished_members(s: &mut AppState, vanished: &[String],
                           incoming_names: &std::collections::HashSet<String>)
{
    let mut done = std::collections::HashSet::new();
    for name in vanished {
        if !done.insert(name.clone()) { continue; }
        if incoming_names.contains(name) { continue; } // transfer
        let vanishing = vanished.iter().filter(|n| *n == name).count();
        if outbound_name_count(s, name) > vanishing { continue; }
        remove_member_refs(s, name);
    }
}
/// Tsubasa subscription refresh, in place: surviving nodes keep
/// id/name/enabled/inject_groups/advanced; vanished nodes are
/// removed, with same-named replacements inheriting references.
fn refresh_subscription_nodes(s: &mut AppState, sub_id: &str,
                              nodes: Vec<TsubasaNode>) {
    let incoming_keys: std::collections::HashSet<String> =
        nodes.iter().map(|n| n.dedupe_key()).collect();
    let incoming_names: std::collections::HashSet<String> =
        nodes.iter().map(|n| n.name.clone()).collect();
    let saved: std::collections::HashMap<String,
        (String, String, bool, Vec<String>, TsubasaAdvanced)> =
        s.tsubasa_nodes.iter().filter(|n| n.source == sub_id)
            .map(|n| (n.dedupe_key(), (n.id.clone(), n.name.clone(),
                n.enabled, n.inject_groups.clone(), n.advanced.clone())))
            .collect();
    let vanished: Vec<String> = s.tsubasa_nodes.iter()
        .filter(|n| n.source == sub_id
            && !incoming_keys.contains(&n.dedupe_key()))
        .map(|n| n.name.clone()).collect();
    // Before retaining: counts still include the vanishing nodes.
    remove_vanished_members(s, &vanished, &incoming_names);
    s.tsubasa_nodes.retain(|n| n.source != sub_id
        || incoming_keys.contains(&n.dedupe_key()));
    import_tsubasa_nodes(s, nodes, sub_id);
    for n in s.tsubasa_nodes.iter_mut().filter(|n| n.source == sub_id) {
        if let Some((id, name, enabled, inject, adv)) =
            saved.get(&n.dedupe_key()) {
            n.id = id.clone(); n.name = name.clone();
            n.enabled = *enabled;
            n.inject_groups = inject.clone();
            n.advanced = adv.clone();
        }
    }
    if let Some(slot) = s.subscriptions.iter_mut().find(|x| x.id == sub_id) {
        slot.last_updated_unix = Some(now_unix()); slot.last_error = None;
    }
}

type ApiResult = Result<Value, (u16, String)>;
fn bad(msg: impl Into<String>) -> (u16, String) { (400, msg.into()) }
fn not_found(msg: impl Into<String>) -> (u16, String) { (404, msg.into()) }
fn forbidden(msg: impl Into<String>) -> (u16, String) { (403, msg.into()) }

/// Reload cores after a saved change. The save already succeeded, so
/// a reload failure is reported as `reloadError` on the success
/// response (frontend toasts it) instead of an HTTP error — an error
/// status would invite a retry that duplicates creates. It must
/// never be silently swallowed: the running core would keep serving
/// the old config while the panel claims the change applied.
/// http_request returns Ok on any HTTP response; a controller
/// rejection (unknown provider/group/member, bad secret) arrives as
/// status >= 400 and must not be reported as success.
fn http_status_error(result: Result<(u16, String), String>) -> Option<String> {
    match result {
        Ok((status, body)) if status >= 400 => {
            let body = body.trim();
            Some(if body.is_empty() { format!("HTTP {status}") }
                 else { format!("HTTP {status}: {body}") })
        }
        Ok(_) => None,
        Err(e) => Some(e),
    }
}

fn with_reload(app: &Arc<App>, mut v: Value) -> Value {
    if let Err(e) = app.reload_cores() {
        if let Some(o) = v.as_object_mut() {
            o.insert("reloadError".into(), json!(e));
        }
    }
    v
}

fn api(app: &Arc<App>, req: &Request, state: &AppState, role: &str) -> ApiResult {
    let is_admin = role == "admin";
    // Split first, decode per segment: %2F in a node/group name is
    // data, not a separator.
    let seg_owned = decode_path_segments(&req.path);
    let seg: Vec<&str> = seg_owned.iter().map(|s| s.as_str()).collect();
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
                                crate::profile::profile_summary_with_state(&content, state)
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
                o.insert("role".into(), json!(role));
                if !is_admin {
                    // Viewer is for monitoring, not credential export:
                    // proxy node configs carry passwords/UUIDs verbatim,
                    // subscription/profile URLs carry tokens, raw TOML
                    // and via may embed secrets. Keep only what the
                    // read-only UI displays (name/type/server/port).
                    if let Some(nodes) = o.get_mut("proxyNodes")
                        .and_then(|x| x.as_array_mut()) {
                        for n in nodes.iter_mut() {
                            if let Some(no) = n.as_object_mut() {
                                let cfg = no.get("config").cloned().unwrap_or(json!({}));
                                let mut kept = serde_json::Map::new();
                                for k in ["name", "type", "server", "port"] {
                                    if let Some(val) = cfg.get(k) {
                                        kept.insert(k.into(), val.clone());
                                    }
                                }
                                no.insert("config".into(), Value::Object(kept));
                            }
                        }
                    }
                    if let Some(subs) = o.get_mut("subscriptions")
                        .and_then(|x| x.as_array_mut()) {
                        for s in subs.iter_mut() {
                            if let Some(so) = s.as_object_mut() {
                                so.insert("url".into(),
                                    json!("••••••••（只读账号已隐藏）"));
                            }
                        }
                    }
                    if let Some(profiles) = o.get_mut("profiles")
                        .and_then(|x| x.as_array_mut()) {
                        for p in profiles.iter_mut() {
                            if let Some(po) = p.as_object_mut() {
                                po.insert("url".into(), json!(""));
                            }
                        }
                    }
                    if let Some(nodes) = o.get_mut("tsubasaNodes")
                        .and_then(|x| x.as_array_mut()) {
                        for n in nodes.iter_mut() {
                            if let Some(no) = n.as_object_mut() {
                                if no.get("via").and_then(|x| x.as_str())
                                    .map(|x| !x.is_empty()).unwrap_or(false) {
                                    no.insert("via".into(), json!("••••••••"));
                                }
                                if let Some(adv) = no.get_mut("advanced")
                                    .and_then(|x| x.as_object_mut()) {
                                    if adv.get("rawToml")
                                        .map(|x| !x.is_null()).unwrap_or(false) {
                                        adv.insert("rawToml".into(),
                                            json!("••••••••（只读账号已隐藏）"));
                                    }
                                    adv.insert("extra".into(), json!({}));
                                }
                            }
                        }
                    }
                }
            }
            Ok(v)
        }
        ("GET", ["metrics"]) => Ok(app.metrics()),
        ("GET", ["cores", "status"]) => Ok(app.cores.lock().unwrap().status_json(state)),
        ("GET", ["cores", "check"]) => {
            // Hits GitHub; viewer has no update action, don't let a
            // read-only account trigger outbound checks.
            if !is_admin { return Err(forbidden("只读账号不能检查内核更新")); }
            Ok(crate::core_update::check_cores(
                &state.settings.concord_bin, &state.settings.yamabiko_bin))
        }
        ("POST", ["cores", "update", id]) => {
            let id = *id;
            if crate::core_update::core_spec(id).is_none() {
                return Err(not_found("unknown core"));
            }
            // Transaction lock across download + switch + restart +
            // rollback; a second update cannot interleave and then
            // be overwritten by this one's stale rollback.
            let _update_guard = crate::core_update::try_acquire_update()
                .map_err(|e| (409, e))?;
            // Fresh snapshot inside the lock: the request's state may
            // predate another writer's bin switch.
            let fresh = app.store.snapshot();
            let old_bin = if id == "concord" { fresh.settings.concord_bin.clone() }
                else { fresh.settings.yamabiko_bin.clone() };
            let data_dir = app.cores.lock().unwrap().dir.clone();
            // Download/verify without holding the cores lock (minutes on a
            // slow line); the running core is untouched until the switch.
            let downloaded = crate::core_update::download_core_locked(
                id, &old_bin, &data_dir).map_err(|e| (502, e))?;
            let (tag, new_bin) = match downloaded {
                crate::core_update::Downloaded::AlreadyCurrent(tag) =>
                    return Ok(json!({"ok": true, "core": id, "version": tag,
                                     "alreadyCurrent": true})),
                crate::core_update::Downloaded::Installed { tag, bin } =>
                    (tag, bin.to_string_lossy().into_owned()),
            };
            let new_state = app.store.update(|s| {
                if id == "concord" { s.settings.concord_bin = new_bin.clone(); }
                else { s.settings.yamabiko_bin = new_bin.clone(); }
                Ok(())
            }).map_err(bad)?;
            // Restart the updated core; on failure roll the bin setting
            // back and restart with the old binary.
            let restart = {
                let mut cores = app.cores.lock().unwrap();
                cores.clear_version_cache();
                if cores.is_stopped() { Ok(()) }
                else if id == "concord" {
                    cores.restart_concord(&new_state).map(|_| ())
                } else {
                    // Running nodes restart on the new binary; sleeping
                    // nodes stay asleep and wake onto it.
                    cores.restart_running_yamabiko(&new_state, false)
                }
            };
            match restart {
                Ok(()) => Ok(json!({"ok": true, "core": id, "version": tag,
                                    "bin": new_bin})),
                Err(e) => {
                    // Report rollback truthfully: setting write-back,
                    // old-core restart, and the resulting effective
                    // bin are each checked; any failure is named
                    // instead of a blanket "已回滚旧版".
                    let rolled = app.store.update(|s| {
                        if id == "concord" { s.settings.concord_bin = old_bin.clone(); }
                        else { s.settings.yamabiko_bin = old_bin.clone(); }
                        Ok(())
                    });
                    let (rolled_state, setting_err) = match rolled {
                        Ok(st) => (st, None),
                        Err(se) => (app.store.snapshot(), Some(se)),
                    };
                    let restart_err = {
                        let mut cores = app.cores.lock().unwrap();
                        cores.clear_version_cache();
                        if cores.is_stopped() { None }
                        else if id == "concord" {
                            cores.restart_concord(&rolled_state).err()
                        } else {
                            cores.restart_running_yamabiko(&rolled_state, true).err()
                        }
                    };
                    let effective = if id == "concord" {
                        rolled_state.settings.concord_bin.clone()
                    } else { rolled_state.settings.yamabiko_bin.clone() };
                    if setting_err.is_none() && restart_err.is_none()
                        && effective == old_bin {
                        Err((502, format!("新内核重启失败，已回滚旧版: {e}")))
                    } else {
                        Err((502, format!(
                            "新内核重启失败且回滚未完全成功: {e}；设置回滚: {}；旧版重启: {}；当前生效 bin: {effective}",
                            setting_err.as_deref().unwrap_or("成功"),
                            restart_err.as_deref().unwrap_or("成功"))))
                    }
                }
            }
        }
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
        // Core logs can carry node server addresses / connection
        // metadata and diagnostics exposes host paths/versions:
        // admin only, like backup/export. (The viewer UI still shows
        // the logs/system tabs; it will toast this 403 on entry until
        // the frontend hides them for viewers.)
        ("GET", ["logs"]) => {
            if !is_admin { return Err(forbidden("只读账号不能查看核心日志")); }
            Ok(json!({"logs": app.cores.lock().unwrap().logs(300)}))
        }
        ("GET", ["system", "diagnostics"]) => {
            if !is_admin { return Err(forbidden("只读账号不能查看系统诊断")); }
            Ok(diagnostics(state))
        }
        ("GET", ["system", "transparent-plan"]) =>
            Ok(json!(crate::concord::transparent_plan(state))),
        ("GET", ["connections"]) =>
            http_get_json(&ctrl, "/connections", secret_opt.as_deref()).map_err(|e| (502, e)),
        ("DELETE", ["connections", id]) => {
            // http_request is Ok on any HTTP response; a controller
            // rejection (bad secret, unknown id) must not read as ok.
            match http_status_error(http_request(&ctrl, "DELETE",
                &format!("/connections/{id}"), secret_opt.as_deref(), None)) {
                Some(e) => Err((502, format!("断开连接失败: {e}"))),
                None => Ok(json!({"ok": true})),
            }
        }
        ("GET", ["proxies"]) =>
            http_get_json(&ctrl, "/proxies", secret_opt.as_deref()).map_err(|e| (502, e)),
        ("GET", ["nodes", name, "delay"]) => {
            // The URL is fetched by Concord through the selected node;
            // an arbitrary caller-supplied URL is an SSRF oracle
            // (internal services reachable via DIRECT/LAN nodes).
            // The panel only ever uses the default, so whitelist the
            // well-known generate_204 endpoints.
            const DELAY_URLS: [&str; 6] = [
                "https://www.gstatic.com/generate_204",
                "http://www.gstatic.com/generate_204",
                "https://cp.cloudflare.com/generate_204",
                "http://cp.cloudflare.com/generate_204",
                "https://www.google.com/generate_204",
                "http://www.google.com/generate_204",
            ];
            let url = req.query_get("url")
                .unwrap_or_else(|| DELAY_URLS[0].into());
            if !DELAY_URLS.contains(&url.as_str()) {
                return Err(bad("测速 URL 不在白名单内"));
            }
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
            Ok(with_reload(app, json!({"added": result.0, "updated": result.1, "proxyAdded": proxy_added, "errors": errs})))
        }
        // Export links embed node passwords: admin only.
        ("GET", ["tsubasa", "export"]) => {
            if !is_admin { return Err(forbidden("只读账号不能导出节点链接")); }
            Ok(json!({
                "links": state.tsubasa_nodes.iter().map(tsubasa_uri).collect::<Vec<_>>() }))
        }
        ("POST", ["tsubasa", "nodes"]) => {
            let mut node: TsubasaNode = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            normalize_groups(&mut node.inject_groups);
            crate::tsubasa::normalize_sni(&mut node.sni);
            if node.id.is_empty() { node.id = new_id("tsu"); }
            // Validate by round-tripping through the link parser when possible.
            if !node.server.is_empty() {
                let parsed = parse_tsubasa_uri(&tsubasa_uri(&node)).map_err(bad)?;
                node.transport = parsed.transport; node.look = parsed.look;
            }
            let id = node.id.clone();
            app.store.update(|s| { s.tsubasa_nodes.push(node); Ok(()) }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true, "id": id})))
        }
        ("PUT", ["tsubasa", "nodes", id]) => {
            let mut node: TsubasaNode = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            normalize_groups(&mut node.inject_groups);
            crate::tsubasa::normalize_sni(&mut node.sni);
            app.store.update(|s| {
                let slot = s.tsubasa_nodes.iter_mut().find(|n| n.id == *id)
                    .ok_or_else(|| "节点不存在".to_string())?;
                // Empty password = keep existing (edit form / toggle
                // send ""); any non-empty value is literal, so a real
                // password that happens to equal the display mask
                // "••••••••" remains settable.
                if node.password.is_empty() { node.password = slot.password.clone(); }
                // Same combination validation as POST/link parse;
                // PUT previously saved look-without-sni etc. and
                // only failed at yamabiko spawn.
                if !node.server.is_empty() {
                    crate::tsubasa::validate_tsubasa_node(&node)?;
                }
                let old_name = slot.name.clone();
                node.id = id.to_string(); *slot = node;
                rename_member(s, &old_name, &s.tsubasa_nodes.iter()
                    .find(|n| n.id == *id).unwrap().name.clone());
                Ok(())
            }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true})))
        }
        ("DELETE", ["tsubasa", "nodes", id]) => {
            app.store.update(|s| {
                if let Some(n) = s.tsubasa_nodes.iter().find(|n| n.id == *id) {
                    let name = n.name.clone(); remove_member(s, &name);
                }
                s.tsubasa_nodes.retain(|n| n.id != *id); Ok(())
            }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true})))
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
            Ok(with_reload(app, json!({"ok": true, "id": id})))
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
            Ok(with_reload(app, json!({"ok": true})))
        }
        ("DELETE", ["proxy", "nodes", id]) => {
            app.store.update(|s| {
                if let Some(n) = s.proxy_nodes.iter().find(|n| n.id == *id) {
                    let name = n.name.clone(); remove_member(s, &name);
                }
                s.proxy_nodes.retain(|n| n.id != *id); Ok(())
            }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true})))
        }
        // ---- subscriptions / groups / rules / dns / settings ----
        ("POST", ["subscriptions"]) => {
            let mut sub: Subscription = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            if sub.id.is_empty() { sub.id = new_id("sub"); }
            // Scheme is case-insensitive (deserialize already
            // lowercases it; check the normalized form regardless).
            let normalized = normalize_url_scheme(&sub.url);
            if !(normalized.starts_with("https://")
                || normalized.starts_with("http://")) {
                return Err(bad("订阅地址必须是 http(s)://"));
            }
            let id = sub.id.clone();
            app.store.update(|s| { s.subscriptions.push(sub); Ok(()) }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true, "id": id})))
        }
        ("PUT", ["subscriptions", id]) => {
            let mut sub: Subscription = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            app.store.update(|s| {
                let slot = s.subscriptions.iter_mut().find(|n| n.id == *id)
                    .ok_or_else(|| "订阅不存在".to_string())?;
                let old_name = slot.name.clone();
                sub.id = id.to_string(); *slot = sub;
                let new_name = s.subscriptions.iter()
                    .find(|n| n.id == *id).unwrap().name.clone();
                // Provider references are name-keyed: sync only when
                // the old name was unique (no other subscription
                // still carries it) and the new name is unambiguous.
                // Profile mode can hold duplicate dormant names.
                if old_name != new_name
                    && s.subscriptions.iter().filter(|x| x.name == old_name).count() == 0
                    && s.subscriptions.iter().filter(|x| x.name == new_name).count() == 1 {
                    for g in &mut s.groups {
                        for m in &mut g.members {
                            if *m == format!("provider:{old_name}") {
                                *m = format!("provider:{new_name}");
                            }
                        }
                    }
                }
                Ok(())
            }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true})))
        }
        ("DELETE", ["subscriptions", id]) => {
            app.store.update(|s| {
                if let Some(sub) = s.subscriptions.iter().find(|n| n.id == *id) {
                    // A same-named duplicate subscription (profile
                    // mode) keeps the provider references.
                    if s.subscriptions.iter().filter(|x| x.name == sub.name).count() == 1 {
                        let provider = format!("provider:{}", sub.name);
                        for g in &mut s.groups {
                            g.members.retain(|m| m != &provider);
                        }
                    }
                }
                let removed: Vec<String> = s.tsubasa_nodes.iter()
                    .filter(|n| n.source == *id).map(|n| n.name.clone()).collect();
                // Before retaining, so duplicate-name accounting
                // still includes the vanishing nodes.
                remove_vanished_members(s, &removed,
                    &std::collections::HashSet::new());
                s.subscriptions.retain(|n| n.id != *id);
                s.tsubasa_nodes.retain(|n| n.source != *id);
                Ok(())
            }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true})))
        }
        ("POST", ["subscriptions", id, "refresh"]) => {
            let sub = state.subscriptions.iter().find(|s| s.id == *id)
                .ok_or_else(|| not_found("订阅不存在"))?.clone();
            if sub.kind == "tsubasa" {
                let text = fetch_url(&normalize_url_scheme(&sub.url)).map_err(|e| (502, e))?;
                let nodes = parse_tsubasa_subscription(&text).map_err(bad)?;
                let count = nodes.len();
                app.store.update(|s| {
                    refresh_subscription_nodes(s, &sub.id, nodes);
                    Ok(())
                }).map_err(bad)?;
                Ok(with_reload(app, json!({"ok": true, "nodes": count})))
            } else {
                // Concord provider refresh via its controller, then reload.
                let refresh_err = http_status_error(http_request(&ctrl, "PUT",
                    &format!("/providers/proxies/{}", urlencoding(&sub.name)),
                    secret_opt.as_deref(), None));
                let mut v = with_reload(app, json!({"ok": true, "provider": sub.name}));
                if let Some(e) = refresh_err {
                    if v.get("reloadError").is_none() {
                        v["reloadError"] = json!(format!("provider 更新失败: {e}"));
                    }
                }
                Ok(v)
            }
        }
        // ---- mihomo/Concord YAML profile files ----
        ("GET", ["profiles"]) => Ok(json!({
            "activeProfileId": state.active_profile_id,
            "profiles": state.profiles.iter().map(|p| json!({
                "id": p.id, "name": p.name, "filename": p.filename, "source": p.source,
                // Subscription URLs carry tokens; viewer gets none.
                "url": if is_admin { p.url.clone() } else { String::new() },
                "intervalSecs": p.interval_secs,
                "injectGroups": p.inject_groups,
                "lastUpdatedUnix": p.last_updated_unix, "lastError": p.last_error,
                "summary": crate::profile::profile_summary_with_state(&p.content, state)
                    .unwrap_or_else(|e| json!({"error": e})),
            })).collect::<Vec<_>>() })),
        ("POST", ["profiles", "validate"]) => {
            let content = body["content"].as_str().ok_or_else(|| bad("缺少 content"))?;
            crate::profile::profile_summary_with_state(content, state).map_err(bad)
        }
        ("POST", ["profiles"]) => {
            let mut profile: ProfileFile = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            normalize_groups(&mut profile.inject_groups);
            if profile.url.is_empty() && profile.content.is_empty() {
                return Err(bad("请上传 YAML 内容或提供订阅 URL"));
            }
            if profile.content.is_empty() && !profile.url.is_empty() {
                profile.content = fetch_url(&normalize_url_scheme(&profile.url)).map_err(|e| (502, e))?;
                profile.source = "url".into();
                profile.last_updated_unix = Some(now_unix());
            }
            let summary = crate::profile::profile_summary_with_state(&profile.content, state).map_err(bad)?;
            if profile.id.is_empty() { profile.id = new_id("prof"); }
            if profile.name.is_empty() { profile.name = profile.filename.clone(); }
            let activate = body["activate"].as_bool().unwrap_or(false);
            let id = profile.id.clone();
            app.store.update(|s| {
                s.profiles.push(profile);
                if activate { s.active_profile_id = Some(id.clone()); }
                Ok(())
            }).map_err(bad)?;
            let v = json!({"ok": true, "id": id, "summary": summary});
            Ok(if activate { with_reload(app, v) } else { v })
        }
        // Full profile YAML contains subscription URLs/node passwords.
        ("GET", ["profiles", id]) => {
            if !is_admin { return Err(forbidden("只读账号不能查看 YAML 全文")); }
            let p = state.profiles.iter().find(|p| p.id == *id)
                .ok_or_else(|| not_found("YAML 配置文件不存在"))?;
            Ok(json!({"id": p.id, "name": p.name, "filename": p.filename,
                "source": p.source, "url": p.url, "injectGroups": p.inject_groups,
                "intervalSecs": p.interval_secs,
                "lastUpdatedUnix": p.last_updated_unix, "lastError": p.last_error,
                "content": p.content,
                "summary": crate::profile::profile_summary_with_state(&p.content, state)
                    .unwrap_or_else(|e| json!({"error": e}))}))
        }
        ("PUT", ["profiles", id]) => {
            let mut profile: ProfileFile = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            normalize_groups(&mut profile.inject_groups);
            if !profile.content.is_empty() {
                crate::profile::profile_summary_with_state(&profile.content, state).map_err(bad)?;
            }
            app.store.update(|s| {
                let slot = s.profiles.iter_mut().find(|p| p.id == *id)
                    .ok_or_else(|| "YAML 配置文件不存在".to_string())?;
                if profile.content.is_empty() { profile.content = slot.content.clone(); }
                profile.id = id.to_string(); *slot = profile; Ok(())
            }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true})))
        }
        ("DELETE", ["profiles", id]) => {
            app.store.update(|s| {
                s.profiles.retain(|p| p.id != *id);
                if s.active_profile_id.as_deref() == Some(id) { s.active_profile_id = None; }
                Ok(())
            }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true})))
        }
        ("POST", ["profiles", id, "activate"]) => {
            if !state.profiles.iter().any(|p| p.id == *id) {
                return Err(not_found("YAML 配置文件不存在"));
            }
            app.store.update(|s| { s.active_profile_id = Some(id.to_string()); Ok(()) })
                .map_err(bad)?;
            // Activation is already saved: a reload failure is a
            // reloadError on the success response (with_reload), not
            // an HTTP error claiming activation did not happen.
            Ok(with_reload(app, json!({"ok": true, "activeProfileId": id})))
        }
        ("POST", ["profiles", "deactivate"]) => {
            app.store.update(|s| { s.active_profile_id = None; Ok(()) }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true, "activeProfileId": Value::Null})))
        }
        ("POST", ["profiles", id, "refresh"]) => {
            let profile = state.profiles.iter().find(|p| p.id == *id)
                .ok_or_else(|| not_found("YAML 配置文件不存在"))?.clone();
            if profile.url.is_empty() {
                return Err(bad("该文件不是 URL 订阅，无法在线更新；请重新上传"));
            }
            let content = fetch_url(&normalize_url_scheme(&profile.url)).map_err(|e| (502, e))?;
            let summary = crate::profile::profile_summary_with_state(&content, state).map_err(bad)?;
            app.store.update(|s| {
                if let Some(slot) = s.profiles.iter_mut().find(|p| p.id == *id) {
                    slot.content = content;
                    slot.last_updated_unix = Some(now_unix());
                    slot.last_error = None;
                }
                Ok(())
            }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true, "summary": summary})))
        }
        ("POST", ["groups"]) => {
            let mut g: PolicyGroup = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            if g.id.is_empty() { g.id = new_id("g"); }
            app.store.update(|s| { s.groups.push(g); Ok(()) }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true})))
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
                // Same uniqueness guard as rename_member: inject
                // targets are name references too.
                let sync_refs = old_name != new_name
                    && outbound_name_count(s, &old_name) == 0
                    && outbound_name_count(s, &new_name) == 1;
                rename_member(s, &old_name, &new_name);
                if sync_refs {
                    for n in &mut s.tsubasa_nodes {
                        for x in &mut n.inject_groups {
                            if *x == old_name { *x = new_name.clone(); }
                        }
                    }
                }
                Ok(())
            }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true})))
        }
        ("DELETE", ["groups", id]) => {
            app.store.update(|s| {
                if let Some(g) = s.groups.iter().find(|n| n.id == *id) {
                    let name = g.name.clone();
                    // Before retaining (count includes this group);
                    // a same-named duplicate keeps its references
                    // and inject targets.
                    let unique = outbound_name_count(s, &name) == 1;
                    remove_member(s, &name);
                    s.groups.retain(|n| n.id != *id);
                    if unique {
                        for n in &mut s.tsubasa_nodes {
                            n.inject_groups.retain(|x| x != &name);
                        }
                    }
                }
                Ok(())
            }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true})))
        }
        ("PUT", ["groups", name, "select"]) => {
            let member = body["member"].as_str().ok_or_else(|| bad("缺少 member"))?.to_string();
            // Switch in Concord first and check the HTTP status: an
            // unknown group/member is a 4xx, not a success. Only then
            // persist the selection (manual groups only; a live
            // profile group has no manual record to update, and
            // running store validation for it could fail the request
            // over unrelated manual-mode state).
            let payload = json!({"name": member}).to_string();
            if let Some(e) = http_status_error(http_request(&ctrl, "PUT",
                &format!("/proxies/{}", urlencoding(name)),
                secret_opt.as_deref(), Some(&payload))) {
                return Err((502, format!("切换策略组失败: {e}")));
            }
            if state.groups.iter().any(|g| g.name == *name) {
                app.store.update(|s| {
                    if let Some(g) = s.groups.iter_mut().find(|g| g.name == *name) {
                        g.selected = Some(member.clone());
                    }
                    Ok(())
                }).map_err(|e| bad(format!(
                    "已在核心切换，但保存选择失败: {e}")))?;
            }
            Ok(json!({"ok": true, "group": name, "member": member}))
        }
        ("PUT", ["rules"]) => {
            let rules: Vec<String> = serde_json::from_value(body["rules"].clone())
                .map_err(|e| bad(e.to_string()))?;
            app.store.update(|s| { s.rules = rules; Ok(()) }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true, "effective": crate::concord::effective_rules(&app.store.snapshot())})))
        }
        ("PUT", ["dns"]) => {
            let dns: DnsConfig = serde_json::from_value(body.clone()).map_err(|e| bad(e.to_string()))?;
            app.store.update(|s| { s.dns = dns; Ok(()) }).map_err(bad)?;
            Ok(with_reload(app, json!({"ok": true})))
        }
        ("PUT", ["settings"]) => {
            let mut settings: RouterSettings = serde_json::from_value(body.clone())
                .map_err(|e| bad(e.to_string()))?;
            // Old clients don't send yamabikoThreads; serde would fill
            // the default (2) and clobber a saved 0/4. Keep current.
            if body.get("yamabikoThreads").is_none() {
                settings.yamabiko_threads = state.settings.yamabiko_threads;
            }
            // Per-tier thresholds: a new page sends all seven; an
            // old cached page sends only the 2-path unit, which
            // under the old semantics scaled every tier, so derive
            // the rest at the original ratios (unchanged unit =
            // keep the saved per-tier values). Neither field =
            // keep current, never reset to defaults. An empty
            // array means the same as missing (pre-tier state
            // shape): accepting it literally persisted [] with
            // the serde-default 512 unit and wiped custom tiers.
            let tiers_missing = match body.get("adaptivePathTiersKbps") {
                None => true,
                Some(v) => v.as_array().map(|a| a.is_empty())
                    .unwrap_or(false),
            };
            if tiers_missing {
                if body.get("adaptivePathKbps").is_none()
                    || settings.adaptive_path_kbps
                        == state.settings.adaptive_path_kbps {
                    // Effective tiers, not the raw list: a state
                    // that somehow skipped sanitize (empty/invalid
                    // list) must not persist that shape back.
                    settings.adaptive_path_tiers_kbps =
                        state.settings.adaptive_tiers_kbps();
                } else if settings.adaptive_path_kbps == 0
                    || settings.adaptive_path_kbps > 1_000_000 {
                    // derive() clamps for legacy-state repair; a
                    // live save must reject instead (pre-tier
                    // behaviour): unit 0 silently became tiers
                    // 1/4/10... KiB/s and paths pinned at the cap.
                    return Err(bad(
                        "升 2 条带宽阈值须在 1-1000000 KiB/s"));
                } else {
                    settings.adaptive_path_tiers_kbps =
                        crate::model::derive_adaptive_path_tiers_kbps(
                            settings.adaptive_path_kbps);
                }
            }
            if let Some(first) = settings.adaptive_path_tiers_kbps.first() {
                settings.adaptive_path_kbps = (*first).min(1_000_000);
            }
            // Core bin paths are managed by the core updater, never by
            // the settings form: a page loaded before a core update
            // would otherwise write the old bin path back on save and
            // silently downgrade the core on next restart. They are
            // preserved from the fresh state inside the update
            // closure below (this request's snapshot may itself
            // predate a core update that landed after it was taken).
            let threads_changed =
                state.settings.yamabiko_threads != settings.yamabiko_threads;
            // With a profile active the effective controller is the
            // YAML's own; the panel setting is dormant and changing
            // it must not restart Concord.
            let controller_changed = state.active_profile_id.is_none()
                && state.settings.concord_controller != settings.concord_controller;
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
            normalized.adaptive_path_kbps = state.settings.adaptive_path_kbps;
            normalized.adaptive_path_tiers_kbps =
                state.settings.adaptive_path_tiers_kbps.clone();
            normalized.adaptive_cooldown_secs = state.settings.adaptive_cooldown_secs;
            normalized.yamabiko_idle_sleep_mins = state.settings.yamabiko_idle_sleep_mins;
            normalized.yamabiko_threads = state.settings.yamabiko_threads;
            normalized.concord_bin = state.settings.concord_bin.clone();
            normalized.yamabiko_bin = state.settings.yamabiko_bin.clone();
            let adaptive_only = normalized == state.settings;
            app.store.update(|s| {
                settings.concord_bin = s.settings.concord_bin.clone();
                settings.yamabiko_bin = s.settings.yamabiko_bin.clone();
                s.settings = settings;
                Ok(())
            }).map_err(bad)?;
            // Settings are saved; apply failures surface as reloadError
            // (see with_reload) instead of being swallowed.
            let mut apply_err: Option<String> = None;
            if adaptive_only {
                // take effect on next adaptive tick, nothing to restart
            } else if controller_changed {
                // Controller bind changes need a Concord restart to take effect.
                let fresh = app.store.snapshot();
                if let Err(e) = app.cores.lock().unwrap().restart_concord(&fresh) {
                    apply_err = Some(e);
                }
            } else if let Err(e) = app.reload_cores() {
                apply_err = Some(e);
            }
            if threads_changed {
                // GOMAXPROCS is read at process start: restart running
                // yamabiko now; sleeping nodes get it on next wake.
                let fresh = app.store.snapshot();
                if let Err(e) = app.cores.lock().unwrap()
                    .restart_running_yamabiko(&fresh, false) {
                    apply_err = apply_err.or(Some(e));
                }
            }
            let mut v = json!({"ok": true});
            if let Some(e) = apply_err { v["reloadError"] = json!(e); }
            Ok(v)
        }
        ("POST", ["auth", "password"]) => {
            let pw = body["password"].as_str().unwrap_or("");
            if pw.len() < 10 { return Err(bad("密码至少 10 位")); }
            let hash = crate::auth::hash_password(pw);
            // Only the two known roles: anything else must not fall
            // through to overwriting the admin hash.
            let which = body["which"].as_str().unwrap_or("admin").to_string();
            if which != "admin" && which != "viewer" {
                return Err(bad("which 必须是 admin 或 viewer"));
            }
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
        // Backup contains every credential + password hashes; the
        // rendered config embeds node passwords and the controller
        // secret. Admin only (viewer GETs are otherwise allowed).
        ("GET", ["backup"]) => {
            if !is_admin { return Err(forbidden("只读账号不能导出备份")); }
            Ok(json!({"backup": app.store.backup_json().map_err(bad)?}))
        }
        ("POST", ["backup", "restore"]) => {
            let text = body["backup"].as_str().ok_or_else(|| bad("缺少 backup"))?;
            app.store.restore_json(text).map_err(bad)?;
            // Restore may replace password hashes: every existing
            // session (including this one) must re-login.
            app.sessions.lock().unwrap().clear();
            Ok(with_reload(app, json!({"ok": true, "relogin": true})))
        }
        ("GET", ["config", "concord.yaml"]) => {
            if !is_admin { return Err(forbidden("只读账号不能查看完整配置")); }
            Ok(json!({ "yaml": crate::concord::render_concord_yaml(state).map_err(bad)? }))
        }
        _ => Err(not_found(format!("未知接口: {method} {}", req.path))),
    }
}

fn urlencoding(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>().replace('+', "%20")
}

// ---------- WebSocket (RFC 6455, server->client text frames) ----------
fn handle_ws(app: &Arc<App>, req: &Request, stream: &mut TcpStream) {
    let Some(token) = App::token_of(req) else {
        let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
        return;
    };
    if app.session_role(&token).is_none() {
        let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
        return;
    }
    let key = req.headers.get("sec-websocket-key").cloned().unwrap_or_default();
    let accept = STANDARD.encode(Sha1::digest(
        format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes()));
    // Write timeout as well as read: a client that stops reading
    // (dead Wi-Fi, suspended tab) must not pin this connection
    // thread — and one of the 64 connection slots — forever on a
    // metrics push. 10s is far above a LAN push of this size.
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let head = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
        Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
    if stream.write_all(head.as_bytes()).is_err() { return; }
    stream.set_read_timeout(Some(Duration::from_millis(200))).ok();
    let mut buf = [0u8; 2048];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        // Re-validate every push: an expired/logged-out/password-
        // changed session must stop receiving metrics, and closing
        // the panel (bare-core) ends the stream too.
        if app.session_role(&token).is_none()
            || !app.store.snapshot().settings.panel_enabled {
            let _ = stream.write_all(&[0x88, 0x00]); // close frame
            return;
        }
        let payload = serde_json::to_string(&app.metrics()).unwrap_or_else(|_| "{}".into());
        if ws_send_text(stream, &payload).is_err() { return; }
        // Drain client frames (ping/close) for ~1s between pushes.
        for _ in 0..5 {
            match stream.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    if pending.len() > 64 * 1024 { return; }
                    // Parse complete frames; a read may carry several
                    // frames or half of one. Client frames must be
                    // masked (RFC 6455 §5.3); pong echoes ping payload.
                    loop {
                        if pending.len() < 2 { break; }
                        let opcode = pending[0] & 0x0f;
                        let masked = pending[1] & 0x80 != 0;
                        let mut len = (pending[1] & 0x7f) as usize;
                        let mut hdr = 2usize;
                        if len == 126 {
                            if pending.len() < hdr + 2 { break; }
                            len = u16::from_be_bytes(
                                [pending[hdr], pending[hdr + 1]]) as usize;
                            hdr += 2;
                        } else if len == 127 {
                            if pending.len() < hdr + 8 { break; }
                            len = u64::from_be_bytes(pending[hdr..hdr + 8]
                                .try_into().unwrap()) as usize;
                            hdr += 8;
                        }
                        if len > 64 * 1024 { return; }
                        let mask_at = hdr;
                        if masked { hdr += 4; }
                        if pending.len() < hdr + len { break; }
                        let mut payload: Vec<u8> = pending[hdr..hdr + len].to_vec();
                        if masked {
                            for (i, b) in payload.iter_mut().enumerate() {
                                *b ^= pending[mask_at + (i % 4)];
                            }
                        }
                        pending.drain(..hdr + len);
                        if !masked { return; } // protocol error
                        match opcode {
                            8 => return, // close
                            9 => { // ping -> pong with same payload
                                if payload.len() > 125 { return; }
                                let mut frame = vec![0x8a, payload.len() as u8];
                                frame.extend_from_slice(&payload);
                                if stream.write_all(&frame).is_err() { return; }
                            }
                            _ => {} // pong/text/binary: nothing to do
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

#[cfg(test)]
mod tests {
    use super::*;

    fn req(method: &str, path: &str, peer: &str) -> Request {
        Request { method: method.into(), path: path.into(), query: Vec::new(),
            headers: HashMap::new(), body: Vec::new(), bearer: None,
            peer: peer.into() }
    }
    fn test_app(name: &str) -> (Arc<App>, std::path::PathBuf) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tsurouter-server-test-{name}-{}-{}",
            std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        (App::new(store), dir)
    }
    fn login_as(app: &App, token: &str, role: &str) {
        app.sessions.lock().unwrap().insert(token.into(),
            (role.into(), Instant::now() + Duration::from_secs(3600)));
    }
    /// One-shot fake Concord controller: captures the request, replies
    /// with the given status.
    fn fake_controller(status: u16) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                s.set_read_timeout(Some(Duration::from_secs(5))).ok();
                let mut buf = [0u8; 8192];
                let n = s.read(&mut buf).unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                let body = "{\"message\":\"nope\"}";
                let _ = s.write_all(format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()).as_bytes());
            }
        });
        (addr, rx)
    }

    #[test]
    fn xff_last_entry_and_v4_mapped_normalized() {
        let mut r = req("POST", "/api/v1/auth/login", "127.0.0.1");
        r.headers.insert("x-forwarded-for".into(), "1.2.3.4, 5.6.7.8".into());
        assert_eq!(client_key(&r), "5.6.7.8");
        // Mapped form in XFF folds to IPv4.
        r.headers.insert("x-forwarded-for".into(),
            "1.2.3.4, ::ffff:5.6.7.8".into());
        assert_eq!(client_key(&r), "5.6.7.8");
        // Mapped loopback peer is still a trusted same-host proxy.
        r.peer = "::ffff:127.0.0.1".into();
        assert_eq!(client_key(&r), "5.6.7.8");
        assert!(is_private_peer("::ffff:192.168.1.5"));
        assert!(is_private_peer("::ffff:127.0.0.1"));
        r.headers.insert("x-forwarded-proto".into(), "https".into());
        assert!(cookie_secure(&r));
        // Non-loopback peer: XFF is spoofable, ignored; mapped peer
        // itself is normalized to one key.
        r.peer = "::ffff:8.8.8.8".into();
        assert_eq!(client_key(&r), "8.8.8.8");
        assert!(!is_private_peer("::ffff:8.8.8.8"));
        // Garbage last entry falls back to the peer.
        r.peer = "127.0.0.1".into();
        r.headers.insert("x-forwarded-for".into(), "5.6.7.8, garbage".into());
        assert_eq!(client_key(&r), "127.0.0.1");
    }

    #[test]
    fn login_fails_evict_oldest_not_clear_all() {
        let now = Instant::now();
        let mut fails: HashMap<String, (u32, Instant)> = (0..5000)
            .map(|i| (format!("10.0.0.{i}"),
                      (3, now - Duration::from_millis(i as u64))))
            .collect();
        prune_login_fails(&mut fails);
        assert_eq!(fails.len(), 4096);
        // Newest survive with their counters; oldest are evicted.
        assert_eq!(fails["10.0.0.0"].0, 3);
        assert!(fails.contains_key("10.0.0.4095"));
        assert!(!fails.contains_key("10.0.0.4999"));
        // Expired windows are dropped regardless of count.
        fails.insert("old".into(), (9, now - Duration::from_secs(301)));
        prune_login_fails(&mut fails);
        assert!(!fails.contains_key("old"));
    }

    #[test]
    fn path_segments_decode_after_split() {
        assert_eq!(decode_path_segments("/api/v1/nodes/HK%2FA/delay"),
                   vec!["nodes", "HK/A", "delay"]);
        assert_eq!(decode_path_segments("/api/v1/groups/A%2FB/select"),
                   vec!["groups", "A/B", "select"]);
        // Double-encoded slash stays literal text in the name.
        assert_eq!(decode_path_segments("/api/v1/nodes/HK%252FA/delay")[1],
                   "HK%2FA");
        assert_eq!(decode_path_segments("/api/v1/state"), vec!["state"]);
    }

    #[test]
    fn conn_guard_releases_on_drop_and_panic() {
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let g1 = ConnGuard::try_acquire(&active, 2).unwrap();
        let g2 = ConnGuard::try_acquire(&active, 2).unwrap();
        assert!(ConnGuard::try_acquire(&active, 2).is_none());
        drop(g1);
        let g3 = ConnGuard::try_acquire(&active, 2).unwrap();
        drop(g2); drop(g3);
        assert_eq!(active.load(std::sync::atomic::Ordering::SeqCst), 0);
        // Panic in the connection thread must not leak the slot.
        let guard = ConnGuard::try_acquire(&active, 2).unwrap();
        let joined = std::thread::spawn(move || {
            let _guard = guard;
            panic!("boom");
        }).join();
        assert!(joined.is_err());
        assert_eq!(active.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn rename_and_remove_sync_rule_targets() {
        let mut st = AppState::default();
        st.rules = vec![
            "DOMAIN,example.com,OldName,no-resolve".into(),
            "AND,((NETWORK,UDP),(DST-PORT,443)),OldName".into(),
            "MATCH,PROXY".into()];
        rename_member(&mut st, "OldName", "NewName");
        assert_eq!(st.rules[0], "DOMAIN,example.com,NewName,no-resolve");
        assert_eq!(st.rules[1], "AND,((NETWORK,UDP),(DST-PORT,443)),NewName");
        assert_eq!(st.rules[2], "MATCH,PROXY");
        remove_member(&mut st, "NewName");
        assert_eq!(st.rules, vec!["MATCH,PROXY".to_string()]);
    }

    #[test]
    fn anti_loop_tracker_pending_reload_retries() {
        let mut t = AntiLoopTracker::default();
        let rules = vec!["IP-CIDR,203.0.113.7/32,DIRECT,no-resolve".to_string()];
        // First desired-running cycle reloads unconditionally.
        assert!(t.observe(&rules));
        // Failure keeps pending: same rules next cycle retry.
        t.reload_done(false);
        assert!(t.observe(&rules));
        t.reload_done(true);
        assert!(!t.observe(&rules));
        // Change re-arms; success clears.
        assert!(t.observe(&[]));
        t.reload_done(true);
        assert!(!t.observe(&[]));
    }

    #[test]
    fn subscription_refresh_same_name_transfers_references() {
        let mut st = AppState::default();
        st.subscriptions.push(Subscription { id: "sub1".into(),
            name: "airport".into(), kind: "tsubasa".into(),
            url: "https://example.com/sub".into(), ..Default::default() });
        for (id, name, server) in [("old", "HK", "old.example:15300"),
                                   ("gone", "Gone", "gone.example:15300")] {
            st.tsubasa_nodes.push(TsubasaNode { id: id.into(),
                name: name.into(), server: server.into(),
                password: "pw".into(), source: "sub1".into(),
                ..Default::default() });
        }
        st.groups[0].members = vec!["HK".into(), "Gone".into(), "DIRECT".into()];
        st.groups[0].selected = Some("HK".into());
        st.rules = vec!["DOMAIN,example.com,HK".into(),
                        "DOMAIN,example.org,Gone".into(), "MATCH,PROXY".into()];
        // HK's server changed (new dedupe key, same display name);
        // Gone vanished with no replacement.
        let incoming = vec![TsubasaNode { id: "new".into(), name: "HK".into(),
            server: "new.example:15300".into(), password: "pw2".into(),
            ..Default::default() }];
        refresh_subscription_nodes(&mut st, "sub1", incoming);
        assert_eq!(st.tsubasa_nodes.len(), 1);
        assert_eq!(st.tsubasa_nodes[0].server, "new.example:15300");
        // References transferred to the same-named replacement...
        assert_eq!(st.groups[0].members, vec!["HK".to_string(), "DIRECT".into()]);
        assert_eq!(st.groups[0].selected.as_deref(), Some("HK"));
        // ...while the truly vanished node's references are removed.
        assert_eq!(st.rules, vec!["DOMAIN,example.com,HK".to_string(),
                                  "MATCH,PROXY".into()]);
        assert!(st.validate().is_ok(), "{:?}", st.validate());
    }

    #[test]
    fn duplicate_name_references_not_synced() {
        // Profile mode can hold duplicate dormant names; renaming or
        // deleting one must not steal/delete the other's references.
        let mut st = AppState::default();
        for id in ["a", "b"] {
            st.tsubasa_nodes.push(TsubasaNode { id: id.into(),
                name: "Dup".into(), server: "h.example:15300".into(),
                password: "pw".into(), ..Default::default() });
        }
        st.groups[0].members = vec!["Dup".into()];
        st.rules = vec!["MATCH,Dup".into()];
        remove_member(&mut st, "Dup"); // one duplicate is being deleted
        assert_eq!(st.groups[0].members, vec!["Dup".to_string()]);
        assert_eq!(st.rules, vec!["MATCH,Dup".to_string()]);
        // Rename one Dup -> New (entity already renamed, as handlers do).
        st.tsubasa_nodes[0].name = "New".into();
        rename_member(&mut st, "Dup", "New");
        assert_eq!(st.groups[0].members, vec!["Dup".to_string()]);
        assert_eq!(st.rules, vec!["MATCH,Dup".to_string()]);
    }

    #[test]
    fn settings_put_preserves_fresh_bins() {
        let (app, dir) = test_app("settings-bins");
        login_as(&app, "admin-tok", "admin");
        app.store.update(|s| {
            s.settings.concord_bin = "/new/concord".into();
            s.settings.yamabiko_bin = "/new/yamabiko".into();
            Ok(())
        }).unwrap();
        // A stale page submits the pre-update bin paths.
        let mut body = serde_json::to_value(&app.store.snapshot().settings).unwrap();
        body["concordBin"] = json!("/old/concord");
        body["yamabikoBin"] = json!("/old/yamabiko");
        let mut r = req("PUT", "/api/v1/settings", "192.168.1.9");
        r.bearer = Some("admin-tok".into());
        r.body = serde_json::to_vec(&body).unwrap();
        assert_eq!(route(&app, &r).status, 200);
        let st = app.store.snapshot();
        assert_eq!(st.settings.concord_bin, "/new/concord");
        assert_eq!(st.settings.yamabiko_bin, "/new/yamabiko");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_status_error_checks_status() {
        assert!(http_status_error(Ok((200, "ok".into()))).is_none());
        assert!(http_status_error(Ok((204, String::new()))).is_none());
        assert_eq!(http_status_error(Ok((400, "bad member".into()))).unwrap(),
                   "HTTP 400: bad member");
        assert_eq!(http_status_error(Ok((500, String::new()))).unwrap(),
                   "HTTP 500");
        assert_eq!(http_status_error(Err("conn refused".into())).unwrap(),
                   "conn refused");
    }

    #[test]
    fn login_malformed_json_does_not_consume_quota() {
        let (app, dir) = test_app("login-json");
        for _ in 0..12 {
            let mut r = req("POST", "/api/v1/auth/login", "192.168.1.9");
            r.body = b"{not json".to_vec();
            assert_eq!(route(&app, &r).status, 400);
        }
        assert!(app.login_fails.lock().unwrap().is_empty());
        // A real (wrong) guess still counts once.
        let mut r = req("POST", "/api/v1/auth/login", "192.168.1.9");
        r.body = br#"{"password":"wrong"}"#.to_vec();
        assert_eq!(route(&app, &r).status, 401);
        let fails = app.login_fails.lock().unwrap();
        assert_eq!(fails["192.168.1.9"].0, 1);
        drop(fails);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn viewer_cannot_read_logs_or_diagnostics() {
        let (app, dir) = test_app("viewer-logs");
        login_as(&app, "viewer-tok", "viewer");
        login_as(&app, "admin-tok", "admin");
        for path in ["/api/v1/logs", "/api/v1/system/diagnostics"] {
            let mut r = req("GET", path, "192.168.1.9");
            r.bearer = Some("viewer-tok".into());
            assert_eq!(route(&app, &r).status, 403, "{path}");
            r.bearer = Some("admin-tok".into());
            assert_eq!(route(&app, &r).status, 200, "{path}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_activate_reload_failure_is_reload_error() {
        let (app, dir) = test_app("activate");
        login_as(&app, "admin-tok", "admin");
        app.store.update(|s| {
            s.profiles.push(ProfileFile { id: "p1".into(), name: "bad".into(),
                content: "proxies:\n  - {name: A, type: direct}\n  - {name: A, type: direct}\nproxy-groups:\n  - {name: G, type: select, proxies: [A]}\nrules: ['MATCH,G']\n".into(),
                ..Default::default() });
            Ok(())
        }).unwrap();
        let mut r = req("POST", "/api/v1/profiles/p1/activate", "192.168.1.9");
        r.bearer = Some("admin-tok".into());
        r.body = b"{}".to_vec();
        let resp = route(&app, &r);
        // Saved activation + reloadError, not an HTTP error.
        assert_eq!(resp.status, 200);
        let v: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(v["activeProfileId"], "p1");
        assert!(v["reloadError"].as_str().unwrap().contains("重名"), "{v}");
        assert_eq!(app.store.snapshot().active_profile_id.as_deref(), Some("p1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn group_select_checks_status_and_slash_name() {
        let (app, dir) = test_app("group-select");
        login_as(&app, "admin-tok", "admin");
        app.store.update(|s| {
            s.groups.push(PolicyGroup { id: "g-slash".into(), name: "A/B".into(),
                kind: "select".into(), members: vec!["DIRECT".into()],
                ..Default::default() });
            Ok(())
        }).unwrap();
        // Controller rejects (400): 502, selection not persisted, and
        // the slash name reached Concord as one encoded segment.
        let (addr, captured) = fake_controller(400);
        app.store.update(|s| { s.settings.concord_controller = addr; Ok(()) })
            .unwrap();
        let mut r = req("PUT", "/api/v1/groups/A%2FB/select", "192.168.1.9");
        r.bearer = Some("admin-tok".into());
        r.body = br#"{"member":"DIRECT"}"#.to_vec();
        assert_eq!(route(&app, &r).status, 502);
        assert!(captured.recv().unwrap().contains("PUT /proxies/A%2FB "),
            "slash name must stay one segment");
        let st = app.store.snapshot();
        assert_eq!(st.groups.iter().find(|g| g.name == "A/B").unwrap()
            .selected, None);
        // Controller accepts (204): selection persisted.
        let (addr, _captured) = fake_controller(204);
        app.store.update(|s| { s.settings.concord_controller = addr; Ok(()) })
            .unwrap();
        assert_eq!(route(&app, &r).status, 200);
        let st = app.store.snapshot();
        assert_eq!(st.groups.iter().find(|g| g.name == "A/B").unwrap()
            .selected.as_deref(), Some("DIRECT"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_refresh_checks_status() {
        let (app, dir) = test_app("provider-refresh");
        login_as(&app, "admin-tok", "admin");
        let (addr, captured) = fake_controller(500);
        app.store.update(|s| {
            s.settings.concord_controller = addr;
            s.subscriptions.push(Subscription { id: "sub1".into(),
                name: "airport".into(), url: "https://example.com/sub".into(),
                ..Default::default() });
            Ok(())
        }).unwrap();
        let mut r = req("POST", "/api/v1/subscriptions/sub1/refresh",
                        "192.168.1.9");
        r.bearer = Some("admin-tok".into());
        r.body = b"{}".to_vec();
        let resp = route(&app, &r);
        assert_eq!(resp.status, 200);
        let v: Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(v["reloadError"].as_str().unwrap().contains("HTTP 500"), "{v}");
        assert!(captured.recv().unwrap()
            .contains("PUT /providers/proxies/airport "));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
