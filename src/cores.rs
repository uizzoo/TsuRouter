use crate::concord::{render_concord_yaml, render_yamabiko_toml, tsubasa_endpoints};
use crate::model::AppState;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub struct LogRing(pub Arc<Mutex<VecDeque<String>>>);
impl LogRing {
    pub fn push(&self, line: String) {
        let mut g = self.0.lock().unwrap();
        if g.len() >= 1000 { g.pop_front(); }
        g.push_back(line);
    }
    pub fn tail(&self, n: usize) -> Vec<String> {
        let g = self.0.lock().unwrap();
        g.iter().rev().take(n).rev().cloned().collect()
    }
}

pub struct ManagedProcess {
    pub name: String,
    pub child: Option<Child>,
    pub started_at: Option<Instant>,
    pub restarts: u32,
    pub last_error: Option<String>,
    pub logs: LogRing,
}
impl ManagedProcess {
    fn new(name: &str) -> Self {
        Self { name: name.into(), child: None, started_at: None, restarts: 0,
            last_error: None, logs: LogRing::default() }
    }
    pub fn running(&mut self) -> bool {
        match &mut self.child {
            Some(c) => match c.try_wait() {
                Ok(None) => true,
                Ok(Some(status)) => {
                    self.last_error = Some(format!("进程退出: {status}"));
                    self.child = None; false
                }
                // try_wait error: assume alive so spawn() cannot
                // overwrite (orphan) the existing child handle.
                Err(e) => { self.last_error = Some(e.to_string()); true }
            },
            None => false,
        }
    }
    pub fn pid(&self) -> Option<u32> { self.child.as_ref().map(|c| c.id()) }
    fn spawn(&mut self, program: &str, args: &[String], envs: &[(&str, &str)]) -> Result<(), String> {
        if self.running() { return Ok(()); }
        let mut cmd = Command::new(program);
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        for (k, v) in envs { cmd.env(k, v); }
        let mut child = cmd.spawn().map_err(|e| format!("启动 {} ({program}) 失败: {e}", self.name))?;
        for stream in [child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>),
                       child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>)] {
            if let Some(s) = stream {
                let logs = self.logs.clone(); let name = self.name.clone();
                std::thread::spawn(move || {
                    // Lossy per-line: one invalid-UTF8 line must not end
                    // the drain thread (pipe would fill and block core).
                    let mut reader = BufReader::new(s);
                    let mut buf = Vec::new();
                    loop {
                        buf.clear();
                        match reader.read_until(b'\n', &mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => logs.push(format!("[{name}] {}",
                                String::from_utf8_lossy(&buf).trim_end())),
                        }
                    }
                });
            }
        }
        self.child = Some(child);
        self.last_error = None;
        self.started_at = Some(Instant::now());
        self.restarts += 1;
        Ok(())
    }
    fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            // SIGTERM first (cores remove routes/TUN cleanly), then kill.
            #[cfg(unix)]
            { let _ = Command::new("kill").args(["-TERM", &c.id().to_string()]).status(); }
            for _ in 0..30 {
                if matches!(c.try_wait(), Ok(Some(_))) { return; }
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = c.kill();
            for _ in 0..10 {
                if matches!(c.try_wait(), Ok(Some(_))) { return; }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    pub fn status_json(&mut self) -> Value {
        let running = self.running();
        json!({"name": self.name, "running": running, "pid": self.pid(),
            "uptimeSecs": self.started_at.map(|t| t.elapsed().as_secs()),
            "restarts": self.restarts, "lastError": self.last_error})
    }
}


/// Adaptive paths state machine (per tsubasa node). yamabiko paths is a
/// static config value, so switching means restarting that node's
/// yamabiko; hysteresis + cooldown keep that rare:
/// - downgrade to 1 only after 5 min of no connections and <32 KiB/s
/// - upgrade back to configured only after 30 s of >=256 KiB/s or >=4 conns
/// - at least 2 min between switches
#[derive(Debug, Clone)]
pub struct AdaptivePaths {
    pub configured: u8,
    pub current: u8,
    pub reason: String,
    low_since: Option<Instant>,
    high_since: Option<Instant>,
    defer_since: Option<Instant>,
    last_switch: Option<Instant>,
    pub rate_bps: u64,
    pub connections: usize,
}
pub const ADAPTIVE_LOW_BPS: u64 = 32 * 1024;
/// Panel-editable adaptive-paths parameters (persisted in settings).
#[derive(Debug, Clone, Copy)]
pub struct AdaptiveCfg {
    pub idle_paths: u8,
    pub busy_paths: u8, // resolved (0 in settings = node paths)
    pub idle_secs: u64,
    pub busy_secs: u64,
    pub busy_bps: u64,
    pub busy_conns: usize,
    pub cooldown_secs: u64,
}
impl Default for AdaptiveCfg {
    fn default() -> Self { Self { idle_paths: 1, busy_paths: 4, idle_secs: 300,
        busy_secs: 30, busy_bps: 256 * 1024, busy_conns: 4, cooldown_secs: 120 } }
}
/// Graduated path target by connection/rate tiers relative to the
/// busy thresholds. Fractions of configured paths: >=busy -> full,
/// >=2/3 busy -> ceil(2/3), >=1/3 busy -> ceil(1/3), below -> idle.
/// E.g. paths=6, busy_conns=15: 15+->6, 10-14->4, 5-9->2, <5->idle.
/// Connection tiers only count with meaningful rate (>=32 KiB/s):
/// persistent idle/probe conns alone target idle. Rate tiers use
/// fractions of busy_bps; any meaningful rate floors at the 1/3 tier.
pub fn desired_paths(cfg: &AdaptiveCfg, rate_bps: u64, connections: usize) -> u8 {
    if rate_bps < ADAPTIVE_LOW_BPS { return cfg.idle_paths; }
    let frac = |num: u32, den: u32| -> u8 {
        ((cfg.busy_paths as u32 * num).div_ceil(den) as u8).max(cfg.idle_paths)
    };
    let conn_tier = if connections >= cfg.busy_conns { cfg.busy_paths }
        else if connections * 3 >= cfg.busy_conns * 2 { frac(2, 3) }
        else if connections * 3 >= cfg.busy_conns { frac(1, 3) }
        else { cfg.idle_paths };
    let rate_tier = if rate_bps >= cfg.busy_bps { cfg.busy_paths }
        else if rate_bps * 3 >= cfg.busy_bps * 2 { frac(2, 3) }
        else { frac(1, 3) };
    conn_tier.max(rate_tier).min(cfg.busy_paths)
}
impl AdaptivePaths {
    pub fn new(configured: u8) -> Self {
        Self { configured, current: configured, reason: "配置值".into(),
            low_since: None, high_since: None, defer_since: None, last_switch: None,
            rate_bps: 0, connections: 0 }
    }
    /// Returns Some(new_paths) when a switch is due.
    pub fn tick(&mut self, now: Instant, rate_bps: u64, connections: usize,
                enabled: bool) -> Option<u8> {
        self.tick_cfg(now, rate_bps, connections, enabled,
            &AdaptiveCfg { busy_paths: self.configured, ..Default::default() }, false)
    }
    /// `protected`: a just-started connection is in its first seconds;
    /// defer the switch one tick rather than killing it before its
    /// bytes show up in the rate sample. Persistent *idle* connections
    /// do not protect: idle is judged by sustained byte rate, not by
    /// connection presence (url-test probes and long-lived idle conns
    /// otherwise block downgrade forever).
    pub fn tick_cfg(&mut self, now: Instant, rate_bps: u64, connections: usize,
                enabled: bool, cfg: &AdaptiveCfg, protected: bool) -> Option<u8> {
        self.rate_bps = rate_bps; self.connections = connections;
        self.configured = cfg.busy_paths;
        if cfg.busy_paths <= cfg.idle_paths {
            self.current = cfg.busy_paths; self.low_since = None; self.high_since = None;
            return None;
        }
        if !enabled {
            self.low_since = None; self.high_since = None;
            if self.current != self.configured {
                self.current = self.configured; self.low_since = None; self.high_since = None;
                self.reason = "自适应关闭，恢复配置值".into();
                self.last_switch = Some(now);
                return Some(self.current);
            }
            return None;
        }
        let cooled = self.last_switch
            .map(|t| now.duration_since(t).as_secs() >= cfg.cooldown_secs)
            .unwrap_or(true);
        let desired = desired_paths(cfg, rate_bps, connections);
        let sample = format!("采样 {} KiB/s · {} 连接 · 档位目标 {} 条",
            rate_bps / 1024, connections, desired);
        if desired > self.current {
            // Step up fast: busy_secs sustained, cooldown does not
            // block (slow step-down provides the hysteresis).
            self.low_since = None; self.defer_since = None;
            let since = *self.high_since.get_or_insert(now);
            let elapsed = now.duration_since(since).as_secs();
            self.reason = format!("{sample}，持续 {}/{} 秒后升档", elapsed, cfg.busy_secs);
            if elapsed >= cfg.busy_secs {
                self.current = desired; self.high_since = None;
                self.last_switch = Some(now);
                self.reason = format!("升档到 {} 条（{sample}）", desired);
                return Some(self.current);
            }
        } else if desired < self.current {
            // Step down slow: target below current sustained for
            // idle_secs + cooldown; fresh-conn guard defers <=60s.
            self.high_since = None;
            let since = *self.low_since.get_or_insert(now);
            let elapsed = now.duration_since(since).as_secs();
            self.reason = format!("{sample}，已低档 {}/{} 秒后降档", elapsed, cfg.idle_secs);
            let defer_expired = self.defer_since
                .map(|t| now.duration_since(t).as_secs() >= 60).unwrap_or(false);
            if cooled && elapsed >= cfg.idle_secs && protected && !defer_expired {
                self.defer_since.get_or_insert(now);
            }
            if cooled && elapsed >= cfg.idle_secs && (!protected || defer_expired) {
                self.current = desired; self.low_since = None; self.defer_since = None;
                self.last_switch = Some(now);
                self.reason = format!("降档到 {} 条（{sample}）", desired);
                return Some(self.current);
            }
        } else {
            self.low_since = None; self.high_since = None; self.defer_since = None;
            self.reason = format!("{sample}，保持 {} 条", self.current);
        }
        None
    }
    pub fn reset_timers(&mut self) {
        self.low_since = None; self.high_since = None; self.defer_since = None;
    }
    pub fn status_json(&self, enabled: bool) -> Value {
        json!({"enabled": enabled, "configuredPaths": self.configured,
            "currentPaths": self.current, "reason": self.reason,
            "rateBps": self.rate_bps, "connections": self.connections})
    }
}

/// Idle-reclaim due? Judged by sustained low byte rate since
/// `low_since`, like adaptive downgrade: probes and persistent idle
/// connections do not postpone sleep. `protected` (just-started
/// connection) defers one tick so fresh traffic can register.
pub fn sleep_due(low_since: Option<Instant>, now: Instant, sleep_secs: u64,
                 rate_bps: u64, protected: bool) -> bool {
    rate_bps < ADAPTIVE_LOW_BPS
        && low_since.map(|t| {
            let elapsed = now.duration_since(t).as_secs();
            elapsed >= sleep_secs && (!protected || elapsed >= sleep_secs + 60)
        }).unwrap_or(false)
}

/// One traffic sample for a node (from Concord /connections chains).
#[derive(Debug, Clone, Copy, Default)]
pub struct NodeSample { pub connections: usize, pub total_bytes: u64 }

/// Wake listener: lightweight SOCKS5 front-end on the port Concord
/// expects. yamabiko itself listens on an internal port and may be
/// stopped while idle; the first CONNECT / UDP ASSOCIATE (including
/// delay tests) wakes it, then traffic is relayed. Sleeping therefore
/// supersedes adaptive paths=1 (no process at all).
pub type WakeCallback = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;
/// Shared slot so listeners created before serve() installs the callback
/// (start_all runs first in main) still resolve it at connection time.
pub type WakeCallbackSlot = Arc<Mutex<Option<WakeCallback>>>;
pub struct WakeListener {
    pub port: u16,
    pub internal_port: u16,
    stop: Arc<AtomicBool>,
    pub last_activity: Arc<Mutex<Instant>>,
    pub active_conns: Arc<AtomicUsize>,
    pub total_bytes: Arc<AtomicU64>,
    /// Start instant of each live relayed connection (fresh-conn guard).
    pub conn_starts: Arc<Mutex<Vec<Instant>>>,
    handles: Vec<std::thread::JoinHandle<()>>,
}
const WAKE_MAX_CONNS: usize = 1024;
impl WakeListener {
    fn start(node_id: String, port: u16, internal_port: u16,
             wake: WakeCallbackSlot) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .map_err(|e| format!("唤醒监听 127.0.0.1:{port} 失败: {e}"))?;
        listener.set_nonblocking(true).ok();
        let stop = Arc::new(AtomicBool::new(false));
        let last_activity = Arc::new(Mutex::new(Instant::now()));
        let active_conns = Arc::new(AtomicUsize::new(0));
        let total_bytes = Arc::new(AtomicU64::new(0));
        let conn_starts: Arc<Mutex<Vec<Instant>>> = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        {
            let (stop, last, active, bytes, starts) = (stop.clone(), last_activity.clone(),
                active_conns.clone(), total_bytes.clone(), conn_starts.clone());
            let (node_id, wake) = (node_id.clone(), wake.clone());
            handles.push(std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if active.fetch_add(1, Ordering::Relaxed) >= WAKE_MAX_CONNS {
                                active.fetch_sub(1, Ordering::Relaxed);
                                drop(stream); continue;
                            }
                            let (node_id, wake, last, active, bytes, stop, starts) =
                                (node_id.clone(), wake.clone(), last.clone(),
                                 active.clone(), bytes.clone(), stop.clone(), starts.clone());
                            std::thread::spawn(move || {
                                *last.lock().unwrap() = Instant::now();
                                let started = Instant::now();
                                starts.lock().unwrap().push(started);
                                let _ = handle_wake_conn(stream, &node_id, internal_port,
                                                         &wake, &stop, &last, &bytes);
                                *last.lock().unwrap() = Instant::now();
                                // Remove own start, not pop(): connections
                                // finish out of order, pop would drop a
                                // fresher connection's guard entry.
                                let mut v = starts.lock().unwrap();
                                if let Some(i) = v.iter().position(|t| *t == started) {
                                    v.remove(i);
                                }
                                active.fetch_sub(1, Ordering::Relaxed);
                            });
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(200)),
                    }
                }
            }));
        }
        // Direct UDP datagrams to the SOCKS port only wake the node
        // (Concord uses UDP ASSOCIATE, handled in the TCP path).
        // Throttled: a datagram flood must not flood the wake channel.
        if let Ok(udp) = UdpSocket::bind(("127.0.0.1", port)) {
            udp.set_read_timeout(Some(Duration::from_millis(200))).ok();
            let (stop, last) = (stop.clone(), last_activity.clone());
            handles.push(std::thread::spawn(move || {
                let mut buf = [0u8; 2048];
                let mut last_wake: Option<Instant> = None;
                while !stop.load(Ordering::Relaxed) {
                    if udp.recv(&mut buf).is_ok() {
                        *last.lock().unwrap() = Instant::now();
                        if last_wake.map(|t| t.elapsed() >= Duration::from_secs(5))
                            .unwrap_or(true) {
                            last_wake = Some(Instant::now());
                            let cb = wake.lock().unwrap().clone();
                            if let Some(w) = cb {
                                // Detached: shutdown() joins this thread
                                // while holding the cores lock the wake
                                // callback needs; inline would stall 20s.
                                let node_id = node_id.clone();
                                std::thread::spawn(move || { let _ = w(&node_id); });
                            }
                        }
                    }
                }
            }));
        }
        Ok(Self { port, internal_port, stop, last_activity, active_conns, total_bytes, conn_starts, handles })
    }
    /// Stop and join so the port is actually free before a rebind
    /// (node disable/re-enable or port reshuffle on reload).
    fn shutdown(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for h in self.handles.drain(..) { let _ = h.join(); }
    }
}

fn read_exact(stream: &mut TcpStream, buf: &mut [u8]) -> Result<(), String> {
    use std::io::Read as _;
    stream.read_exact(buf).map_err(|e| e.to_string())
}
/// Parse one SOCKS5 greeting+request, wake yamabiko, replay to it and
/// relay. UDP ASSOCIATE gets a UDP relay socket whose address is
/// returned to the client instead of yamabiko's internal one.
fn handle_wake_conn(mut client: TcpStream, node_id: &str, internal_port: u16,
                    wake: &WakeCallbackSlot, stop: &Arc<AtomicBool>,
                    last: &Arc<Mutex<Instant>>,
                    bytes: &Arc<AtomicU64>) -> Result<(), String> {
    client.set_read_timeout(Some(Duration::from_secs(30))).ok();
    let mut head = [0u8; 2];
    read_exact(&mut client, &mut head)?;
    if head[0] != 5 { return Err("not socks5".into()); }
    let mut methods = vec![0u8; head[1] as usize];
    read_exact(&mut client, &mut methods)?;
    // Strict SOCKS clients wait for the method selection before sending
    // the request; reply now, not after reading the request.
    if !methods.contains(&0) {
        let _ = client.write_all(&[5, 0xff]);
        return Err("socks5 no-auth not offered".into());
    }
    client.write_all(&[5, 0]).map_err(|e| e.to_string())?;
    let mut req = [0u8; 4];
    read_exact(&mut client, &mut req)?;
    if req[0] != 5 { return Err("not socks5".into()); }
    let cmd = req[1];
    if cmd != 1 && cmd != 3 {
        let _ = client.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]);
        return Err("socks5 cmd not supported".into());
    }
    if req[3] == 3 {
        let mut l = [0u8; 1]; read_exact(&mut client, &mut l)?;
        let mut rest = vec![0u8; l[0] as usize + 2];
        read_exact(&mut client, &mut rest)?;
        return finish_wake(client, node_id, internal_port, wake, stop, last, bytes,
                           cmd, req, Some((l[0], rest)));
    }
    let addr_len = match req[3] { 1 => 4, 4 => 16, _ => return Err("bad atyp".into()) };
    let mut rest = vec![0u8; addr_len + 2];
    read_exact(&mut client, &mut rest)?;
    finish_wake(client, node_id, internal_port, wake, stop, last, bytes,
                cmd, req, Some((0, rest)))
}
#[allow(clippy::too_many_arguments)]
fn finish_wake(mut client: TcpStream, node_id: &str, internal_port: u16,
               wake: &WakeCallbackSlot, stop: &Arc<AtomicBool>,
               last: &Arc<Mutex<Instant>>,
               bytes: &Arc<AtomicU64>,
               cmd: u8, req: [u8; 4], addr: Option<(u8, Vec<u8>)>) -> Result<(), String> {
    // Fast path: yamabiko already listening -> no wake-channel round
    // trip (and no cores lock) per connection. active_conns was
    // incremented before we got here, so idle reclaim cannot stop
    // yamabiko between this check and the relay.
    // Connect + SOCKS greeting; on any failure wake yamabiko and
    // retry once (covers sleeping, spawn/bind window, and a stale
    // process squatting the internal port).
    let try_up = |port: u16| -> Result<TcpStream, String> {
        let mut s = TcpStream::connect(("127.0.0.1", port))
            .map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(10))).ok();
        s.write_all(&[5, 1, 0]).map_err(|e| e.to_string())?;
        let mut greet = [0u8; 2]; read_exact(&mut s, &mut greet)?;
        if greet != [5, 0] { return Err("yamabiko socks greeting rejected".into()); }
        Ok(s)
    };
    let mut up = match try_up(internal_port) {
        Ok(s) => s,
        Err(_) => {
            let cb = wake.lock().unwrap().clone();
            match cb {
                Some(w) => w(node_id)?,
                None => return Err("唤醒回调未就绪".into()),
            }
            try_up(internal_port)
                .map_err(|e| format!("连接 yamabiko 内部端口失败: {e}"))?
        }
    };
    up.set_read_timeout(Some(Duration::from_secs(30))).ok();
    let mut out_req = req.to_vec();
    if let Some((len_byte, rest)) = &addr {
        if req[3] == 3 { out_req.push(*len_byte); }
        out_req.extend_from_slice(rest);
    }
    up.write_all(&out_req).map_err(|e| e.to_string())?;
    // Read yamabiko reply: ver rep rsv atyp addr port (any atyp).
    let mut rep = [0u8; 4]; read_exact(&mut up, &mut rep)?;
    let (bind, target): (Vec<u8>, std::net::SocketAddr) = match rep[3] {
        1 => { let mut b = vec![0u8; 6]; read_exact(&mut up, &mut b)?;
               let ip = std::net::Ipv4Addr::new(b[0], b[1], b[2], b[3]);
               let ip = if ip.is_unspecified() { std::net::Ipv4Addr::LOCALHOST } else { ip };
               let port = u16::from_be_bytes([b[4], b[5]]);
               (b, (ip, port).into()) }
        4 => { let mut b = vec![0u8; 18]; read_exact(&mut up, &mut b)?;
               let mut oct = [0u8; 16]; oct.copy_from_slice(&b[..16]);
               let ip = std::net::Ipv6Addr::from(oct);
               let ip = if ip.is_unspecified() { std::net::Ipv6Addr::LOCALHOST } else { ip };
               let port = u16::from_be_bytes([b[16], b[17]]);
               (b, (ip, port).into()) }
        3 => { let mut l = [0u8; 1]; read_exact(&mut up, &mut l)?;
               let mut b = vec![0u8; l[0] as usize + 2];
               read_exact(&mut up, &mut b)?;
               let port = u16::from_be_bytes([b[b.len() - 2], b[b.len() - 1]]);
               let mut full = vec![l[0]]; full.extend_from_slice(&b);
               (full, (std::net::Ipv4Addr::LOCALHOST, port).into()) }
        _ => return Err("bad reply atyp".into()),
    };
    if cmd == 3 && rep[1] == 0 {
        // UDP ASSOCIATE: relay via our own UDP socket.
        let relay = if target.is_ipv6() {
            UdpSocket::bind(("::1", 0))
        } else { UdpSocket::bind(("127.0.0.1", 0)) }
            .map_err(|e| e.to_string())?;
        let local = relay.local_addr().map_err(|e| e.to_string())?;
        let mut reply = vec![5, 0, 0, 1, 127, 0, 0, 1];
        reply.extend_from_slice(&local.port().to_be_bytes());
        client.write_all(&reply).map_err(|e| e.to_string())?;
        relay.set_read_timeout(Some(Duration::from_millis(500))).ok();
        let relay = Arc::new(relay);
        let client_addr: Arc<Mutex<Option<std::net::SocketAddr>>> = Arc::new(Mutex::new(None));
        let alive = Arc::new(AtomicBool::new(true));
        {
            let (relay, client_addr, alive, last, bytes, stop) =
                (relay.clone(), client_addr.clone(), alive.clone(), last.clone(),
                 bytes.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 65536];
                while alive.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) {
                    match relay.recv_from(&mut buf) {
                        Ok((n, from)) => {
                            *last.lock().unwrap() = Instant::now();
                            if from == target {
                                bytes.fetch_add(n as u64, Ordering::Relaxed);
                                if let Some(c) = *client_addr.lock().unwrap() {
                                    let _ = relay.send_to(&buf[..n], c);
                                }
                            } else {
                                // First sender locks the association;
                                // other local senders cannot hijack it.
                                let mut slot = client_addr.lock().unwrap();
                                match *slot {
                                    None => *slot = Some(from),
                                    Some(c) if c != from => continue,
                                    _ => {}
                                }
                                drop(slot);
                                bytes.fetch_add(n as u64, Ordering::Relaxed);
                                let _ = relay.send_to(&buf[..n], target);
                            }
                        }
                        Err(_) => {}
                    }
                }
            });
        }
        // Hold association until client TCP closes.
        client.set_read_timeout(Some(Duration::from_millis(500))).ok();
        let mut buf = [0u8; 1024];
        use std::io::Read as _;
        while !stop.load(Ordering::Relaxed) {
            match client.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => { *last.lock().unwrap() = Instant::now(); }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(_) => break,
            }
        }
        alive.store(false, Ordering::Relaxed);
        return Ok(());
    }
    let mut full = rep.to_vec(); full.extend_from_slice(&bind);
    client.write_all(&full).map_err(|e| e.to_string())?;
    if rep[1] != 0 { return Ok(()); } // upstream refused: no splice
    splice(client, up, last, bytes, stop)
}
fn splice(client: TcpStream, up: TcpStream, last: &Arc<Mutex<Instant>>,
          bytes: &Arc<AtomicU64>, stop: &Arc<AtomicBool>) -> Result<(), String> {
    // 1s read timeout loop: listener shutdown (node disabled/stop)
    // terminates established relays instead of leaking threads/fds
    // and pinning the node awake forever.
    client.set_read_timeout(Some(Duration::from_secs(1))).ok();
    up.set_read_timeout(Some(Duration::from_secs(1))).ok();
    let (mut c1, mut u1) = (client.try_clone().map_err(|e| e.to_string())?,
                            up.try_clone().map_err(|e| e.to_string())?);
    let (last2, bytes2, stop2) = (last.clone(), bytes.clone(), stop.clone());
    let t = std::thread::spawn(move || {
        copy_touch(&mut c1, &mut u1, &last2, &bytes2, &stop2);
        let _ = u1.shutdown(std::net::Shutdown::Write);
    });
    let (mut c2, mut u2) = (client, up);
    copy_touch(&mut u2, &mut c2, last, bytes, stop);
    let _ = c2.shutdown(std::net::Shutdown::Write);
    let _ = t.join();
    Ok(())
}
fn copy_touch(from: &mut TcpStream, to: &mut TcpStream, last: &Arc<Mutex<Instant>>,
              bytes: &Arc<AtomicU64>, stop: &Arc<AtomicBool>) {
    use std::io::Read as _;
    let mut buf = vec![0u8; 32768];
    while !stop.load(Ordering::Relaxed) {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                *last.lock().unwrap() = Instant::now();
                // Both directions: download-heavy traffic must count
                // as activity (rate thresholds are total KiB/s).
                bytes.fetch_add(n as u64, Ordering::Relaxed);
                if to.write_all(&buf[..n]).is_err() { break; }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => break,
        }
    }
}

/// Environment for yamabiko (Go) processes: cap GOMAXPROCS to cut
/// scheduler/GC CPU on small hosts. 0 = unset (Go default).
pub fn yamabiko_envs(threads: u32) -> Vec<(String, String)> {
    if threads == 0 { Vec::new() }
    else { vec![("GOMAXPROCS".into(), threads.to_string())] }
}

pub struct CoreManager {
    pub dir: PathBuf,
    pub concord: ManagedProcess,
    pub yamabiko: Vec<ManagedProcess>, // parallel to enabled tsubasa nodes at last sync
    pub yamabiko_ids: Vec<String>,
    pub adaptive: HashMap<String, AdaptivePaths>,
    adaptive_prev: HashMap<String, (u64, Instant)>,
    pub wake_listeners: HashMap<String, WakeListener>,
    pub wake_cb: WakeCallbackSlot,
    /// paths value last rendered into each node's yamabiko.toml
    rendered_paths: HashMap<String, u8>,
    config_hashes: HashMap<String, u64>,
    spawned_hashes: HashMap<String, u64>,
    pub sleeping: HashSet<String>,
    idle_since: HashMap<String, Instant>,
    stopped: bool,
    version_cache: HashMap<String, (Instant, Option<String>)>,
}
impl CoreManager {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, concord: ManagedProcess::new("concord"),
            yamabiko: Vec::new(), yamabiko_ids: Vec::new(),
            adaptive: HashMap::new(), adaptive_prev: HashMap::new(),
            wake_listeners: HashMap::new(), wake_cb: Arc::new(Mutex::new(None)),
            rendered_paths: HashMap::new(),
            config_hashes: HashMap::new(), spawned_hashes: HashMap::new(),
            sleeping: HashSet::new(), idle_since: HashMap::new(), stopped: true,
            version_cache: HashMap::new() }
    }
    pub fn is_stopped(&self) -> bool { self.stopped }
    /// Single yamabiko spawn point so every start path (sync, wake,
    /// adaptive restart, watchdog via start_all) gets the same env.
    fn spawn_yamabiko(proc: &mut ManagedProcess, state: &AppState,
                      cfg: &std::path::Path) -> Result<(), String> {
        let envs = yamabiko_envs(state.settings.yamabiko_threads);
        let refs: Vec<(&str, &str)> = envs.iter()
            .map(|(k, v)| (k.as_str(), v.as_str())).collect();
        proc.spawn(&state.settings.yamabiko_bin,
            &["-config".into(), cfg.to_string_lossy().into_owned()], &refs)
    }
    /// Restart only currently-running yamabiko processes (thread-cap
    /// change). Sleeping nodes pick the new env up on next wake.
    pub fn restart_running_yamabiko(&mut self, state: &AppState) {
        if self.stopped { return; }
        let eps = tsubasa_endpoints(state);
        for (proc, ep) in self.yamabiko.iter_mut().zip(&eps) {
            if !proc.running() { continue; }
            proc.stop();
            let cfg = self.dir.join("yamabiko").join(format!("{}.toml", ep.node_id));
            match Self::spawn_yamabiko(proc, state, &cfg) {
                Ok(()) => {
                    self.sleeping.remove(&ep.node_id);
                    if let Some(h) = self.config_hashes.get(&ep.node_id) {
                        self.spawned_hashes.insert(ep.node_id.clone(), *h);
                    }
                    proc.logs.push(format!(
                        "[threads] {} 重启 yamabiko（GOMAXPROCS={}）", ep.name,
                        if state.settings.yamabiko_threads == 0 {
                            "不限制".into()
                        } else { state.settings.yamabiko_threads.to_string() }));
                }
                Err(e) => {
                    proc.last_error = Some(e);
                    self.sleeping.insert(ep.node_id.clone());
                    self.spawned_hashes.remove(&ep.node_id);
                }
            }
        }
    }
    pub fn concord_config_path(&self) -> PathBuf { self.dir.join("concord.yaml") }
    pub fn concord_home(&self) -> PathBuf { self.dir.join("concord-home") }

    /// Write generated configs; validate with `concord -t` when the binary exists.
    pub fn render_all(&mut self, state: &AppState) -> Result<Value, String> {
        std::fs::create_dir_all(self.concord_home()).map_err(|e| e.to_string())?;
        let yaml = render_concord_yaml(state)?;
        std::fs::write(self.concord_config_path(), &yaml).map_err(|e| e.to_string())?;
        self.render_yamabiko_configs(state)?;
        let mut validation = json!({"concordCheck": "skipped (binary not found)"});
        if std::path::Path::new(&state.settings.concord_bin).exists() {
            match Command::new(&state.settings.concord_bin)
                .args(["-t", "-c"]).arg(self.concord_config_path()).output() {
                Ok(out) => {
                    validation = json!({"concordCheck": String::from_utf8_lossy(&out.stdout).trim().to_string(),
                        "concordCheckOk": out.status.success()});
                    if !out.status.success() {
                        return Err(format!("concord -t 校验失败: {} {}",
                            String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)));
                    }
                }
                Err(e) => validation = json!({"concordCheck": format!("无法运行 concord -t: {e}")}),
            }
        }
        Ok(validation)
    }
    /// Yamabiko tomls only (wake path: no concord -t, no YAML rewrite).
    fn render_yamabiko_configs(&mut self, state: &AppState) -> Result<(), String> {
        let eps = tsubasa_endpoints(state);
        let ydir = self.dir.join("yamabiko");
        std::fs::create_dir_all(&ydir).map_err(|e| e.to_string())?;
        for ep in &eps {
            let Some(node) = state.tsubasa_nodes.iter().find(|n| n.id == ep.node_id)
                else { continue };
            let path = ydir.join(format!("{}.toml", ep.node_id));
            let mut node = node.clone();
            if state.settings.adaptive_paths {
                if let Some(ad) = self.adaptive.get(&ep.node_id) {
                    node.advanced.paths = Some(ad.current);
                }
            }
            let toml = render_yamabiko_toml(&node, ep);
            // 0600 from creation: toml contains the node password.
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                let mut f = std::fs::OpenOptions::new().write(true).create(true)
                    .truncate(true).mode(0o600).open(&path)
                    .map_err(|e| e.to_string())?;
                use std::io::Write as _;
                f.write_all(toml.as_bytes()).map_err(|e| e.to_string())?;
            }
            #[cfg(not(unix))]
            std::fs::write(&path, &toml).map_err(|e| e.to_string())?;
            self.rendered_paths.insert(ep.node_id.clone(),
                node.advanced.paths.unwrap_or(4));
            let hash = {
                use std::collections::hash_map::DefaultHasher;
                use std::hash::{Hash, Hasher};
                let mut h = DefaultHasher::new(); toml.hash(&mut h); h.finish()
            };
            self.config_hashes.insert(ep.node_id.clone(), hash);
        }
        // Remove stale tomls (disabled/deleted nodes' credentials).
        let live: HashSet<String> = eps.iter()
            .map(|e| format!("{}.toml", e.node_id)).collect();
        if let Ok(entries) = std::fs::read_dir(&ydir) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.ends_with(".toml") && !live.contains(&name) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        Ok(())
    }

    pub fn start_all(&mut self, state: &AppState) -> Result<Value, String> {
        let validation = self.render_all(state)?;
        self.stopped = false;
        // yamabiko first: Concord groups may select a tsubasa outbound immediately.
        self.sync_yamabiko(state)?;
        if !self.concord.running() {
            self.concord.spawn(&state.settings.concord_bin, &[
                "run".into(), "-c".into(), self.concord_config_path().to_string_lossy().into_owned(),
                "-d".into(), self.concord_home().to_string_lossy().into_owned(),
            ], &[])?;
        }
        Ok(validation)
    }
    /// Restart only Concord (e.g. controller bind address changed; SIGHUP
    /// reload cannot be relied on to rebind the controller listener).
    pub fn restart_concord(&mut self, state: &AppState) -> Result<Value, String> {
        let validation = self.render_all(state)?;
        self.stopped = false;
        self.sync_yamabiko(state)?;
        self.concord.stop();
        self.concord.spawn(&state.settings.concord_bin, &[
            "run".into(), "-c".into(), self.concord_config_path().to_string_lossy().into_owned(),
            "-d".into(), self.concord_home().to_string_lossy().into_owned(),
        ], &[])?;
        Ok(validation)
    }
    fn sync_yamabiko(&mut self, state: &AppState) -> Result<(), String> {
        let eps = tsubasa_endpoints(state);
        let want_ids: Vec<String> = eps.iter().map(|e| e.node_id.clone()).collect();
        if want_ids != self.yamabiko_ids {
            // Preserve surviving nodes' processes: disabling/reordering
            // one node must not kill every other node's connections.
            let mut old: HashMap<String, ManagedProcess> = self.yamabiko_ids
                .drain(..).zip(self.yamabiko.drain(..)).collect();
            for (id, proc) in old.iter_mut() {
                if !want_ids.contains(id) { proc.stop(); }
            }
            self.yamabiko = eps.iter().map(|e| old.remove(&e.node_id)
                .unwrap_or_else(|| ManagedProcess::new(&format!("yamabiko:{}", e.name))))
                .collect();
            self.yamabiko_ids = want_ids;
            self.sleeping.retain(|id| self.yamabiko_ids.contains(id));
            self.spawned_hashes.retain(|id, _| self.yamabiko_ids.contains(id));
        }
        // Wake listeners own the Concord-facing SOCKS port.
        let live: HashSet<&str> = eps.iter().map(|e| e.node_id.as_str()).collect();
        for (id, wl) in self.wake_listeners.drain().collect::<Vec<_>>() {
            if live.contains(id.as_str()) && eps.iter().any(|e| e.node_id == id
                && e.socks_port == wl.port && e.internal_socks_port == wl.internal_port) {
                self.wake_listeners.insert(id, wl);
            } else { wl.shutdown(); }
        }
        let mut wake_errors: HashMap<String, String> = HashMap::new();
        for ep in &eps {
            if !self.wake_listeners.contains_key(&ep.node_id) {
                match WakeListener::start(ep.node_id.clone(), ep.socks_port,
                                          ep.internal_socks_port, self.wake_cb.clone()) {
                    Ok(wl) => { self.wake_listeners.insert(ep.node_id.clone(), wl); }
                    Err(e) => { eprintln!("{e}"); wake_errors.insert(ep.node_id.clone(), e); }
                }
            }
        }
        let sleep_enabled = state.settings.yamabiko_idle_sleep_mins > 0;
        for (proc, ep) in self.yamabiko.iter_mut().zip(&eps) {
            if let Some(e) = wake_errors.get(&ep.node_id) {
                // No wake listener -> sleeping would be unrecoverable
                // (e.g. an orphaned old yamabiko still holds the port
                // after upgrade). Keep yamabiko running instead.
                proc.last_error = Some(e.clone());
            }
            if proc.running() && wake_errors.contains_key(&ep.node_id) {
                // Resident fallback already running; keep wake error
                // visible (spawn() clears last_error on success).
                proc.last_error = wake_errors.get(&ep.node_id).cloned();
                self.sleeping.remove(&ep.node_id);
                continue;
            }
            if proc.running() {
                // Stale sleeping flag (slow bind after wake timeout):
                // a running yamabiko is awake by definition.
                self.sleeping.remove(&ep.node_id);
                // Restart only this node when its rendered config
                // changed (node edit / adaptive paths switch).
                if self.config_hashes.get(&ep.node_id)
                    != self.spawned_hashes.get(&ep.node_id)
                    && self.spawned_hashes.contains_key(&ep.node_id) {
                    proc.stop();
                } else { continue; }
            }
            if sleep_enabled
                && self.wake_listeners.contains_key(&ep.node_id)
                && self.sleeping.contains(&ep.node_id) {
                continue; // already sleeping; traffic wakes it
            }
            if sleep_enabled
                && self.wake_listeners.contains_key(&ep.node_id)
                && !self.spawned_hashes.contains_key(&ep.node_id) {
                // Fresh node: start sleeping, routing traffic wakes it.
                self.sleeping.insert(ep.node_id.clone());
                continue;
            }
            // One node's spawn failure must not block Concord or the
            // other nodes (missing yamabiko binary would take the
            // whole router down, DIRECT rules included).
            let cfg = self.dir.join("yamabiko").join(format!("{}.toml", ep.node_id));
            match Self::spawn_yamabiko(proc, state, &cfg) {
                Ok(()) => {
                    self.sleeping.remove(&ep.node_id);
                    if let Some(h) = self.config_hashes.get(&ep.node_id) {
                        self.spawned_hashes.insert(ep.node_id.clone(), *h);
                    }
                }
                Err(e) => {
                    proc.last_error = Some(e.clone());
                    eprintln!("[cores] yamabiko {} spawn failed: {e}", ep.name);
                    self.sleeping.insert(ep.node_id.clone());
                }
            }
            if let Some(e) = wake_errors.get(&ep.node_id) {
                proc.last_error = Some(e.clone());
            }
        }
        Ok(())
    }
    /// Wake one node's yamabiko (called via wake listener callback).
    pub fn ensure_yamabiko(&mut self, state: &AppState, node_id: &str) -> Result<(), String> {
        if self.stopped { return Err("核心已停止".into()); }
        // Node set may have changed outside the panel (SSH menu).
        let eps = tsubasa_endpoints(state);
        if self.yamabiko_ids != eps.iter().map(|e| e.node_id.clone()).collect::<Vec<_>>() {
            self.render_yamabiko_configs(state)?;
            self.sync_yamabiko(state)?;
        }
        let Some((i, ep)) = eps.iter().enumerate().find(|(_, e)| e.node_id == node_id)
            else { return Err("节点不存在".into()) };
        self.idle_since.remove(node_id);
        if self.yamabiko.get_mut(i).map(|p| p.running()).unwrap_or(false) {
            self.sleeping.remove(node_id);
            // Spawned but not yet bound (adaptive restart window):
            // wait for the SOCKS port instead of dropping the conn.
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if TcpStream::connect(("127.0.0.1", ep.internal_socks_port)).is_ok() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            return Err("yamabiko SOCKS 端口未就绪".into());
        }
        // Wake implies traffic: start at busy paths, not the frozen
        // idle value, or adaptive upgrade restarts yamabiko 30s later
        // and kills the very connections that woke it.
        if state.settings.adaptive_paths {
            let configured = if state.settings.adaptive_busy_paths > 0 {
                state.settings.adaptive_busy_paths
            } else {
                state.tsubasa_nodes.iter().find(|n| n.id == node_id)
                    .and_then(|n| n.advanced.paths).unwrap_or(4)
            };
            if let Some(ad) = self.adaptive.get_mut(node_id) {
                ad.current = configured;
                ad.low_since = None; ad.high_since = None; ad.defer_since = None;
            }
        }
        self.render_yamabiko_configs(state)?;
        let cfg = self.dir.join("yamabiko").join(format!("{}.toml", ep.node_id));
        if let Some(proc) = self.yamabiko.get_mut(i) {
            Self::spawn_yamabiko(proc, state, &cfg)?;
            proc.logs.push(format!("[idle-reclaim] {} 唤醒 yamabiko", ep.name));
        }
        eprintln!("[idle-reclaim] {} wake yamabiko", ep.name);
        self.sleeping.remove(node_id);
        if let Some(h) = self.config_hashes.get(node_id) {
            self.spawned_hashes.insert(node_id.to_string(), *h);
        }
        // Wait until internal SOCKS accepts (bounded).
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if TcpStream::connect(("127.0.0.1", ep.internal_socks_port)).is_ok() {
                return Ok(());
            }
            if !self.yamabiko.get_mut(i).map(|p| p.running()).unwrap_or(false) {
                self.sleeping.insert(node_id.to_string());
                return Err("yamabiko 唤醒后立即退出（看节点日志）".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // Slow bind: process alive but port late. Do NOT mark
        // sleeping, or it would never be reclaimed/adapted again.
        if !self.yamabiko.get_mut(i).map(|p| p.running()).unwrap_or(false) {
            self.sleeping.insert(node_id.to_string());
        }
        Err("yamabiko 唤醒超时".into())
    }
    /// Evaluate adaptive paths for every enabled tsubasa node; restart
    /// only the yamabiko whose paths value changed.
    pub fn adaptive_tick(&mut self, state: &AppState,
                         samples: &HashMap<String, NodeSample>) {
        if self.stopped { return; }
        let eps = tsubasa_endpoints(state);
        if self.yamabiko_ids != eps.iter().map(|e| e.node_id.clone()).collect::<Vec<_>>()
            // Retry wake listeners that failed to bind earlier
            // (port freed since): otherwise the node is dead forever.
            || eps.iter().any(|e| !self.wake_listeners.contains_key(&e.node_id)) {
            let _ = self.render_yamabiko_configs(state);
            let _ = self.sync_yamabiko(state);
        }
        let now = Instant::now();
        for (i, ep) in eps.iter().enumerate() {
            let Some(node) = state.tsubasa_nodes.iter().find(|n| n.id == ep.node_id)
                else { continue };
            let st = &state.settings;
            // Busy override only applies while adaptive is on; otherwise
            // rendered paths (node config) and ad.current (override)
            // drift forever and restart yamabiko every tick.
            let configured = if st.adaptive_paths && st.adaptive_busy_paths > 0 {
                st.adaptive_busy_paths
            } else { node.advanced.paths.unwrap_or(4) };
            let cfg = AdaptiveCfg {
                idle_paths: st.adaptive_idle_paths, busy_paths: configured,
                idle_secs: st.adaptive_idle_mins as u64 * 60,
                busy_secs: st.adaptive_busy_secs as u64,
                busy_bps: st.adaptive_busy_kbps as u64 * 1024,
                busy_conns: st.adaptive_busy_conns as usize,
                cooldown_secs: st.adaptive_cooldown_secs as u64,
            };
            let sample = samples.get(&ep.node_id).copied().unwrap_or_default();
            // Idle reclaim supersedes adaptive paths.
            let sleep_mins = state.settings.yamabiko_idle_sleep_mins;
            let wake_active = self.wake_listeners.get(&ep.node_id)
                .map(|w| w.active_conns.load(Ordering::Relaxed)).unwrap_or(0);
            // Rate from the wake listener's byte counter (both
            // directions): Concord /connections totals shrink as
            // connections close, which made delta rates stick at 0.
            // Busy-conns sample口径: Concord /connections chains
            // containing this node name, max wake-listener live conns.
            let wake_bytes = self.wake_listeners.get(&ep.node_id)
                .map(|w| w.total_bytes.load(Ordering::Relaxed)).unwrap_or(0);
            let rate = match self.adaptive_prev.get(&ep.node_id) {
                Some((prev_bytes, prev_t)) => {
                    let dt = now.duration_since(*prev_t).as_secs_f64().max(0.001);
                    (wake_bytes.saturating_sub(*prev_bytes) as f64 / dt) as u64
                }
                None => 0,
            };
            self.adaptive_prev.insert(ep.node_id.clone(), (wake_bytes, now));
            let connections = sample.connections.max(wake_active);
            // Fresh-connection guard: a conn started <20s ago may not
            // have registered bytes yet; defer switch/sleep one tick.
            // Persistent idle conns and probes do NOT protect.
            let protected = self.wake_listeners.get(&ep.node_id)
                .map(|w| w.conn_starts.lock().unwrap().iter()
                    .any(|t| now.duration_since(*t).as_secs() < 20))
                .unwrap_or(false);
            // Sustained-low-rate clock for idle reclaim.
            if rate >= ADAPTIVE_LOW_BPS {
                self.idle_since.remove(&ep.node_id);
            } else {
                self.idle_since.entry(ep.node_id.clone()).or_insert(now);
            }
            if sleep_mins == 0 && self.sleeping.contains(&ep.node_id) {
                let _ = self.ensure_yamabiko(state, &ep.node_id);
            }
            if self.sleeping.contains(&ep.node_id) {
                // Stale flag: process actually running (slow bind).
                if self.yamabiko.get_mut(i).map(|p| p.running()).unwrap_or(false) {
                    self.sleeping.remove(&ep.node_id);
                } else { continue; }
            }
            if sleep_mins > 0 && sleep_due(
                self.idle_since.get(&ep.node_id).copied(), now,
                sleep_mins as u64 * 60, rate, protected) {
                if let Some(proc) = self.yamabiko.get_mut(i) {
                    if proc.running() {
                        proc.stop();
                        proc.logs.push(format!(
                            "[idle-reclaim] {} 低流量 {} 分钟停止 yamabiko（采样 {} KiB/s · {} 连接）",
                            ep.name, sleep_mins, rate / 1024, connections));
                        eprintln!("[idle-reclaim] {} sleep yamabiko", ep.name);
                    }
                }
                self.sleeping.insert(ep.node_id.clone());
                self.idle_since.remove(&ep.node_id);
                continue;
            }
            // paths only exists in UDP mode and is ignored by raw TOML;
            // restarting those nodes would be pure disruption.
            let raw = node.advanced.raw_toml.as_deref()
                .map(|r| !r.trim().is_empty()).unwrap_or(false);
            if raw || node.transport == "tcp" || node.transport == "faketcp" {
                continue;
            }
            let ad = self.adaptive.entry(ep.node_id.clone())
                .or_insert_with(|| AdaptivePaths::new(configured));
            if ad.configured != configured && ad.current == ad.configured {
                ad.current = configured; // follow edited busy paths
            }
            let switched = ad.tick_cfg(now, rate, connections,
                                       state.settings.adaptive_paths, &cfg, protected);
            // Also restart when current drifted from what is rendered
            // (busy-paths edited, idle-paths raised to busy, ...).
            let drifted = self.rendered_paths.get(&ep.node_id)
                .map(|r| *r != ad.current).unwrap_or(false)
                && self.yamabiko.get_mut(i).map(|p| p.running()).unwrap_or(false);
            if switched.is_some() || drifted {
                let new_paths = ad.current;
                let msg = format!("[adaptive-paths] {} paths -> {} ({})",
                    ep.name, new_paths, ad.reason);
                eprintln!("{msg}");
                if let Some(proc) = self.yamabiko.get_mut(i) { proc.logs.push(msg); }
                let _ = self.render_yamabiko_configs(state);
                let mut spawned = false;
                if let Some(proc) = self.yamabiko.get_mut(i) {
                    proc.stop();
                    let cfg = self.dir.join("yamabiko").join(format!("{}.toml", ep.node_id));
                    spawned = Self::spawn_yamabiko(proc, state, &cfg).is_ok();
                    if !spawned {
                        proc.last_error = Some("自适应 paths 重启 yamabiko 失败".into());
                    }
                }
                if spawned {
                    if let Some(h) = self.config_hashes.get(&ep.node_id) {
                        self.spawned_hashes.insert(ep.node_id.clone(), *h);
                    }
                } else {
                    // Let the next wake retry instead of staying dead.
                    self.sleeping.insert(ep.node_id.clone());
                    self.spawned_hashes.remove(&ep.node_id);
                }
            }
        }
        let live: std::collections::HashSet<&str> =
            eps.iter().map(|e| e.node_id.as_str()).collect();
        self.adaptive.retain(|id, _| live.contains(id.as_str()));
        self.adaptive_prev.retain(|id, _| live.contains(id.as_str()));
        self.rendered_paths.retain(|id, _| live.contains(id.as_str()));
        self.sleeping.retain(|id| live.contains(id.as_str()));
        self.idle_since.retain(|id, _| live.contains(id.as_str()));
    }
    pub fn stop_all(&mut self) {
        self.stopped = true;
        self.concord.stop();
        for p in &mut self.yamabiko { p.stop(); }
        // Otherwise wake listeners would resurrect yamabiko after stop.
        for (_, wl) in self.wake_listeners.drain() { wl.shutdown(); }
        self.sleeping.clear();
        self.spawned_hashes.clear();
    }
    /// Reload: re-render, restart yamabiko set if nodes changed, SIGHUP Concord
    /// (it keeps the old profile if the new one fails validation).
    pub fn reload(&mut self, state: &AppState) -> Result<Value, String> {
        let validation = self.render_all(state)?;
        if self.stopped {
            // Explicit Stop is sticky: panel edits only re-render,
            // they must not resurrect cores behind the user's back.
            return Ok(validation);
        }
        // Sync restarts only nodes whose rendered config changed;
        // unchanged nodes keep their live connections.
        self.sync_yamabiko(state)?;
        if self.concord.running() {
            #[cfg(unix)]
            if let Some(pid) = self.concord.pid() {
                let _ = Command::new("kill").args(["-HUP", &pid.to_string()]).status();
            }
        } else if state.settings.auto_start_cores {
            self.start_all(state)?;
        }
        Ok(validation)
    }
    pub fn status_json(&mut self, state: &AppState) -> Value {
        let eps = tsubasa_endpoints(state);
        let mut nodes = Vec::new();
        let aligned = self.yamabiko_ids
            == eps.iter().map(|e| e.node_id.clone()).collect::<Vec<_>>();
        for (i, ep) in eps.iter().enumerate() {
            // Node set changed outside panel (SSH menu) and not yet
            // synced: don't attribute another node's process.
            let proc = if aligned {
                self.yamabiko.get_mut(i).map(|p| p.status_json())
            } else { None };
            let metrics = http_get_json_timeout(&format!("127.0.0.1:{}", ep.metrics_port),
                "/", None, Duration::from_millis(700)).unwrap_or(Value::Null);
            let control = http_get_json_timeout(&format!("127.0.0.1:{}", ep.control_port),
                "/status", None, Duration::from_millis(700)).unwrap_or(Value::Null);
            let node_paths = state.tsubasa_nodes.iter().find(|n| n.id == ep.node_id)
                .and_then(|n| n.advanced.paths).unwrap_or(4);
            let configured = if state.settings.adaptive_paths
                && state.settings.adaptive_busy_paths > 0 {
                state.settings.adaptive_busy_paths
            } else { node_paths };
            let adaptive = self.adaptive.get(&ep.node_id)
                .map(|ad| ad.status_json(state.settings.adaptive_paths))
                .unwrap_or_else(|| AdaptivePaths::new(configured)
                    .status_json(state.settings.adaptive_paths));
            let sleeping = self.sleeping.contains(&ep.node_id);
            let running = proc.as_ref()
                .and_then(|p| p.get("running")).and_then(|v| v.as_bool())
                .unwrap_or(false);
            let current = adaptive.get("currentPaths")
                .and_then(|v| v.as_u64()).unwrap_or(configured as u64) as u8;
            let paths_detail = normalize_paths(&control, &metrics, current, running, sleeping);
            nodes.push(json!({"nodeId": ep.node_id, "name": ep.name, "socksPort": ep.socks_port,
                "process": proc, "metrics": metrics, "control": control,
                "adaptivePaths": adaptive, "pathsDetail": paths_detail,
                "sleeping": sleeping,
                "wakeActiveConns": self.wake_listeners.get(&ep.node_id)
                    .map(|w| w.active_conns.load(Ordering::Relaxed)).unwrap_or(0)}));
        }
        // Version probes spawn the binaries; cache for a minute instead
        // of on every metrics tick.
        let mut version = |bin: &str| -> Option<String> {
            if let Some((at, v)) = self.version_cache.get(bin) {
                if at.elapsed() < Duration::from_secs(60) { return v.clone(); }
            }
            let v = core_version(bin);
            self.version_cache.insert(bin.to_string(), (Instant::now(), v.clone()));
            v
        };
        let concord_version = version(&state.settings.concord_bin.clone());
        let yamabiko_version = version(&state.settings.yamabiko_bin.clone());
        let st = &state.settings;
        json!({"concord": self.concord.status_json(), "tsubasa": nodes,
            "effectiveSettings": {
                "adaptivePaths": st.adaptive_paths,
                "adaptiveIdlePaths": st.adaptive_idle_paths,
                "adaptiveBusyPaths": st.adaptive_busy_paths,
                "adaptiveIdleMins": st.adaptive_idle_mins,
                "adaptiveBusySecs": st.adaptive_busy_secs,
                "adaptiveBusyKbps": st.adaptive_busy_kbps,
                "adaptiveBusyConns": st.adaptive_busy_conns,
                "adaptiveCooldownSecs": st.adaptive_cooldown_secs,
                "yamabikoIdleSleepMins": st.yamabiko_idle_sleep_mins },
            "concordVersion": concord_version,
            "yamabikoVersion": yamabiko_version})
    }
    pub fn logs(&mut self, n: usize) -> Vec<String> {
        let mut out = self.concord.logs.tail(n);
        for p in &self.yamabiko { out.extend(p.logs.tail(n)); }
        out
    }
}

pub fn core_version(bin: &str) -> Option<String> {
    if !std::path::Path::new(bin).exists() { return None; }
    // Concord uses --version, yamabiko -version; a wrong flag may still
    // exit with an error line, so only accept successful invocations.
    for flag in ["--version", "-version"] {
        // Bounded: a hung binary must not hold the cores lock forever
        // via status_json.
        let child = Command::new(bin).arg(flag)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped()).spawn();
        let out = child.ok().and_then(|mut c| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match c.try_wait() {
                    Ok(Some(_)) => break c.wait_with_output().ok(),
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => { let _ = c.kill(); let _ = c.wait(); break None; }
                }
            }
        });
        if let Some(out) = out {
            if out.status.success() {
                let text = format!("{}{}", String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr));
                if let Some(line) = text.lines().next()
                    .map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
                    return Some(line);
                }
            }
        }
    }
    None
}

/// Normalize yamabiko control /status per-path data for the overview.
/// Shapes seen: top-level `paths` (omitted when <=1 path!), and
/// `servers[].paths`. Each entry: id/active/dead/active_in/rtt_ms/
/// loss/loss_in/sent/received. Defensive about variants/renames.
/// Running node with no path data still yields `current` rows (single
/// path is omitted upstream; metrics fill rtt/loss for that row).
pub fn normalize_paths(control: &Value, metrics: &Value, current: u8,
                       running: bool, sleeping: bool) -> Value {
    if sleeping || !running { return json!([]); }
    let mut raw: Vec<&Value> = Vec::new();
    fn collect<'a>(v: Option<&'a Value>, raw: &mut Vec<&'a Value>) {
        if let Some(arr) = v.and_then(|x| x.as_array()) {
            raw.extend(arr.iter().filter(|e| e.is_object()));
        }
    }
    collect(control.get("paths"), &mut raw);
    if raw.is_empty() {
        if let Some(servers) = control.get("servers").and_then(|s| s.as_array()) {
            for s in servers { collect(s.get("paths"), &mut raw); }
        }
    }
    if raw.is_empty() { collect(control.get("stats").and_then(|s| s.get("paths")), &mut raw); }
    let num = |e: &Value, keys: &[&str]| keys.iter()
        .find_map(|k| e.get(k).and_then(|v| v.as_f64()));
    let flag = |e: &Value, keys: &[&str]| keys.iter()
        .any(|k| e.get(k).and_then(|v| v.as_bool()).unwrap_or(false));
    if raw.is_empty() {
        let n = current.max(1);
        return Value::Array((0..n).map(|i| json!({
            "id": i, "active": i == 0, "dead": false, "activeIn": i == 0,
            "rttMs": if n == 1 { metrics.get("rtt_ms").cloned().unwrap_or(Value::Null) } else { Value::Null },
            "loss": if n == 1 { metrics.get("loss_pct").and_then(|v| v.as_f64()).map(|p| json!(p / 100.0)).unwrap_or(Value::Null) } else { Value::Null },
            "lossIn": Value::Null, "sent": Value::Null, "received": Value::Null,
            "synthetic": true })).collect());
    }
    Value::Array(raw.iter().enumerate().map(|(i, e)| json!({
        "id": num(e, &["id", "index"]).map(|v| v as i64).unwrap_or(i as i64),
        "active": flag(e, &["active", "carries", "in_use"]),
        "dead": flag(e, &["dead", "down"]),
        "activeIn": flag(e, &["active_in", "activeIn", "carries_in"]),
        "rttMs": num(e, &["rtt_ms", "rttMs", "min_rtt_ms", "rtt"]),
        "loss": num(e, &["loss", "loss_out"]),
        "lossIn": num(e, &["loss_in", "lossIn"]),
        "sent": num(e, &["sent", "tx", "datagrams_sent"]),
        "received": num(e, &["received", "recv", "rx", "datagrams_received"]),
        "synthetic": false })).collect())
}

/// Minimal HTTP/1.1 client for loopback control APIs (Concord / yamabiko).
pub fn http_request(addr: &str, method: &str, path: &str, bearer: Option<&str>,
                    body: Option<&str>) -> Result<(u16, String), String> {
    http_request_timeout(addr, method, path, bearer, body, Duration::from_secs(5))
}
fn http_request_timeout(addr: &str, method: &str, path: &str, bearer: Option<&str>,
                    body: Option<&str>, timeout: Duration) -> Result<(u16, String), String> {
    let mut stream = TcpStream::connect(addr).map_err(|e| format!("连接 {addr} 失败: {e}"))?;
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(t) = bearer { req.push_str(&format!("Authorization: Bearer {t}\r\n")); }
    if let Some(b) = body {
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    if let Some(b) = body { req.push_str(b); }
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).map_err(|e| e.to_string())?;
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status: u16 = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    // Chunked transfer decoding (Concord controller may chunk).
    let body = if head.to_lowercase().contains("transfer-encoding: chunked") {
        decode_chunked(body)
    } else { body.to_string() };
    Ok((status, body))
}
fn decode_chunked(s: &str) -> String {
    let mut out = String::new(); let mut rest = s;
    loop {
        let Some((line, after)) = rest.split_once("\r\n") else { break };
        let Ok(size) = usize::from_str_radix(line.trim(), 16) else { break };
        if size == 0 { break; }
        out.push_str(&after[..size.min(after.len())]);
        rest = &after[size.min(after.len())..];
        rest = rest.strip_prefix("\r\n").unwrap_or(rest);
    }
    out
}
pub fn http_get_json(addr: &str, path: &str, bearer: Option<&str>) -> Result<Value, String> {
    http_get_json_timeout(addr, path, bearer, Duration::from_secs(5))
}
fn http_get_json_timeout(addr: &str, path: &str, bearer: Option<&str>,
                         timeout: Duration) -> Result<Value, String> {
    let (status, body) = http_request_timeout(addr, "GET", path, bearer, None, timeout)?;
    if status >= 400 { return Err(format!("HTTP {status}: {body}")); }
    serde_json::from_str(&body).map_err(|e| format!("JSON 解析失败: {e}"))
}

/// Fetch a subscription with curl (TLS handled by the system tool, size-capped).
pub fn fetch_url(url: &str) -> Result<String, String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("订阅地址必须是 http(s)://".into());
    }
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", "20", "--max-filesize", "4194304",
               "-A", "TsuRouter/0.1", url])
        .output().map_err(|e| format!("无法运行 curl: {e}"))?;
    if !out.status.success() {
        return Err(format!("订阅下载失败: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    String::from_utf8(out.stdout).map_err(|_| "订阅内容不是 UTF-8".into())
}

pub fn diagnostics(state: &AppState) -> Value {
    let tun = std::path::Path::new("/dev/net/tun").exists();
    let read = |p: &str| std::fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default();
    json!({
        "os": read("/etc/os-release").lines().find(|l| l.starts_with("PRETTY_NAME"))
            .map(|l| l.trim_start_matches("PRETTY_NAME=").trim_matches('"').to_string()),
        "kernel": read("/proc/sys/kernel/osrelease"),
        "tunDevice": tun,
        "ipForward": read("/proc/sys/net/ipv4/ip_forward"),
        "ipv6Forward": read("/proc/sys/net/ipv6/conf/all/forwarding"),
        "concordBin": state.settings.concord_bin,
        "concordExists": std::path::Path::new(&state.settings.concord_bin).exists(),
        "concordVersion": core_version(&state.settings.concord_bin),
        "yamabikoBin": state.settings.yamabiko_bin,
        "yamabikoExists": std::path::Path::new(&state.settings.yamabiko_bin).exists(),
        "yamabikoVersion": core_version(&state.settings.yamabiko_bin),
        "protocolNote": "tsubasa 协议代必须与服务端一致（如 310 与 301/300 不互通）；面板显示 yamabiko -version 供核对",
        "memTotalKb": read("/proc/meminfo").lines().next().unwrap_or("").to_string(),
        "uptimeSecs": read("/proc/uptime").split_whitespace().next()
            .and_then(|s| s.parse::<f64>().ok()).map(|v| v as u64),
    })
}

#[cfg(test)]
mod adaptive_tests {
    use super::*;
    #[test]
    fn yamabiko_threads_env_and_default() {
        assert_eq!(yamabiko_envs(0), Vec::<(String, String)>::new());
        assert_eq!(yamabiko_envs(2),
            vec![("GOMAXPROCS".to_string(), "2".to_string())]);
        assert_eq!(yamabiko_envs(64)[0].1, "64");
        // Default is 2; old state.json without the field deserializes to 2.
        assert_eq!(AppState::default().settings.yamabiko_threads, 2);
        let old: AppState = serde_json::from_value(json!({"settings": {}})).unwrap();
        assert_eq!(old.settings.yamabiko_threads, 2);
        // Validation: 0 and 1..=64 ok, above rejected.
        for (v, ok) in [(0, true), (1, true), (64, true), (65, false)] {
            let mut st = AppState::default();
            st.settings.yamabiko_threads = v;
            assert_eq!(st.validate().is_ok(), ok, "threads={v}");
        }
    }
    #[test]
    fn normalize_paths_shapes() {
        let c = json!({"paths": [
            {"id":0,"active":true,"dead":false,"rtt_ms":42,"loss":0.01,"loss_in":0.02,"sent":100,"received":99,"active_in":true},
            {"id":1,"active":false,"dead":true,"rtt_ms":0,"sent":10,"received":0}]});
        let v = normalize_paths(&c, &Value::Null, 4, true, false);
        assert_eq!(v.as_array().unwrap().len(), 2);
        assert_eq!(v[0]["rttMs"], 42.0); assert_eq!(v[0]["activeIn"], true);
        assert_eq!(v[1]["dead"], true); assert_eq!(v[1]["loss"], Value::Null);
        // servers[].paths shape
        let c2 = json!({"servers":[{"name":"x","paths":[{"id":0,"active":true,"rtt_ms":10}]}]});
        assert_eq!(normalize_paths(&c2, &Value::Null, 4, true, false).as_array().unwrap().len(), 1);
        // single path omitted upstream -> synthetic row from metrics
        let v3 = normalize_paths(&json!({}), &json!({"rtt_ms":55,"loss_pct":1.5}), 1, true, false);
        assert_eq!(v3.as_array().unwrap().len(), 1);
        assert_eq!(v3[0]["rttMs"], 55); assert_eq!(v3[0]["loss"], 0.015);
        // no data but current=4 -> 4 rows; sleeping/stopped -> none
        assert_eq!(normalize_paths(&Value::Null, &Value::Null, 4, true, false).as_array().unwrap().len(), 4);
        assert_eq!(normalize_paths(&c, &Value::Null, 4, true, true).as_array().unwrap().len(), 0);
        assert_eq!(normalize_paths(&c, &Value::Null, 4, false, false).as_array().unwrap().len(), 0);
    }
    fn t0() -> Instant { Instant::now() }
    #[test]
    fn downgrades_only_after_five_idle_minutes() {
        let mut ad = AdaptivePaths::new(4);
        let t = t0();
        assert_eq!(ad.tick(t, 0, 0, true), None);
        assert_eq!(ad.tick(t + Duration::from_secs(299), 0, 0, true), None);
        assert_eq!(ad.tick(t + Duration::from_secs(300), 0, 0, true), Some(1));
    }
    #[test]
    fn probes_and_idle_conns_do_not_block_downgrade() {
        // Delay probe every 60s (1 conn, ~2 KiB/s) + persistent idle
        // conns: downgrade still happens after idle_secs of low rate.
        let mut ad = AdaptivePaths::new(6);
        let t = t0();
        let mut switched = None;
        for sec in (0..=300).step_by(10) {
            let conns = if sec % 60 == 0 { 3 } else { 2 };
            switched = ad.tick(t + Duration::from_secs(sec), 2 * 1024, conns, true)
                .or(switched);
        }
        assert_eq!(switched, Some(1));
        assert!(ad.reason.contains("KiB/s") && ad.reason.contains("连接"));
    }
    #[test]
    fn fresh_conn_guard_defers_downgrade_at_most_60s() {
        let mut ad = AdaptivePaths::new(4);
        let t = t0();
        let cfg = AdaptiveCfg::default();
        ad.tick_cfg(t, 0, 1, true, &cfg, false);
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(300), 0, 1, true, &cfg, true), None);
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(359), 0, 1, true, &cfg, true), None);
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(361), 0, 1, true, &cfg, true), Some(1));
    }
    #[test]
    fn real_traffic_blocks_downgrade_and_resets_timer() {
        let mut ad = AdaptivePaths::new(4);
        let t = t0();
        ad.tick(t, 0, 0, true);
        ad.tick(t + Duration::from_secs(290), 1_000_000, 2, true); // full tier
        assert_eq!(ad.tick(t + Duration::from_secs(400), 0, 0, true), None);
        assert_eq!(ad.tick(t + Duration::from_secs(700), 0, 0, true), Some(1));
    }
    #[test]
    fn many_idle_conns_do_not_upgrade() {
        let mut ad = AdaptivePaths::new(4);
        ad.current = 1;
        let t = t0();
        for sec in (0..=120).step_by(10) {
            assert_eq!(ad.tick(t + Duration::from_secs(sec), 1024, 20, true), None);
        }
        assert_eq!(ad.current, 1);
        // Same conn count with real rate upgrades after busy_secs.
        ad.tick(t + Duration::from_secs(130), 100 * 1024, 20, true);
        assert_eq!(ad.tick(t + Duration::from_secs(161), 100 * 1024, 20, true), Some(4));
    }
    #[test]
    fn tier_mapping_paths6_busy15() {
        let cfg = AdaptiveCfg { idle_paths: 1, busy_paths: 6, busy_conns: 15,
            busy_bps: 256 * 1024, ..Default::default() };
        let r = 100 * 1024; // meaningful rate, below 2/3 busy_bps
        assert_eq!(desired_paths(&cfg, r, 15), 6);
        assert_eq!(desired_paths(&cfg, r, 14), 4);
        assert_eq!(desired_paths(&cfg, r, 10), 4);
        assert_eq!(desired_paths(&cfg, r, 9), 2);
        assert_eq!(desired_paths(&cfg, r, 5), 2);
        // Below 1/3 conns: rate floor tier; idle rate: idle paths
        // regardless of persistent idle connections.
        assert_eq!(desired_paths(&cfg, r, 4), 2);
        assert_eq!(desired_paths(&cfg, 2 * 1024, 20), 1);
        // Rate tiers alone.
        assert_eq!(desired_paths(&cfg, 256 * 1024, 0), 6);
        assert_eq!(desired_paths(&cfg, 180 * 1024, 0), 4);
        assert_eq!(desired_paths(&cfg, 40 * 1024, 0), 2);
    }
    #[test]
    fn tier_step_down_slow_step_up_fast() {
        let cfg = AdaptiveCfg { idle_paths: 1, busy_paths: 6, busy_conns: 15,
            idle_secs: 300, busy_secs: 10, cooldown_secs: 60,
            ..Default::default() };
        let mut ad = AdaptivePaths::new(6);
        let t = t0();
        // 7 conns meaningful rate -> target 2, only after idle_secs.
        assert_eq!(ad.tick_cfg(t, 100 * 1024, 7, true, &cfg, false), None);
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(299), 100 * 1024, 7, true, &cfg, false), None);
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(300), 100 * 1024, 7, true, &cfg, false), Some(2));
        assert!(ad.reason.contains("档位"));
        // Back to 12 conns -> target 4 after busy_secs, cooldown ignored.
        ad.tick_cfg(t + Duration::from_secs(301), 100 * 1024, 12, true, &cfg, false);
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(311), 100 * 1024, 12, true, &cfg, false), Some(4));
    }
    #[test]
    fn sleep_due_ignores_probes_but_not_traffic() {
        let t = t0();
        // Low rate for full sleep period -> due (probe conns irrelevant).
        assert!(sleep_due(Some(t), t + Duration::from_secs(300), 300, 2 * 1024, false));
        assert!(!sleep_due(Some(t), t + Duration::from_secs(299), 300, 2 * 1024, false));
        // Meaningful rate or fresh-conn guard -> not due.
        assert!(!sleep_due(Some(t), t + Duration::from_secs(600), 300, 100 * 1024, false));
        assert!(!sleep_due(Some(t), t + Duration::from_secs(330), 300, 0, true));
        // Protection is bounded: 60s past due, sleep anyway.
        assert!(sleep_due(Some(t), t + Duration::from_secs(361), 300, 0, true));
        assert!(!sleep_due(None, t + Duration::from_secs(600), 300, 0, false));
    }
    #[test]
    fn upgrades_after_sustained_traffic_with_cooldown() {
        let mut ad = AdaptivePaths::new(4);
        let t = t0();
        ad.tick(t, 0, 0, true);
        assert_eq!(ad.tick(t + Duration::from_secs(300), 0, 0, true), Some(1));
        // Step up is fast: busy_secs sustained, cooldown ignored.
        ad.tick(t + Duration::from_secs(301), 1_000_000, 8, true);
        assert_eq!(ad.tick(t + Duration::from_secs(331), 1_000_000, 8, true), Some(4));
    }
    #[test]
    fn brief_spike_does_not_upgrade() {
        let mut ad = AdaptivePaths::new(4);
        ad.current = 1;
        let t = t0();
        ad.tick(t, 1_000_000, 8, true);
        ad.tick(t + Duration::from_secs(10), 0, 0, true); // spike over, timer reset
        assert_eq!(ad.tick(t + Duration::from_secs(60), 0, 0, true), None);
        assert_eq!(ad.current, 1);
    }

    fn fake_socks(internal: TcpListener) {
        std::thread::spawn(move || {
            for stream in internal.incoming() {
                let Ok(mut st) = stream else { continue };
                std::thread::spawn(move || {
                    let mut h = [0u8; 3]; let _ = st.read_exact(&mut h);
                    let _ = st.write_all(&[5, 0]);
                    let mut req = [0u8; 10]; let _ = st.read_exact(&mut req);
                    if req[1] == 3 {
                        // UDP ASSOCIATE: bind echo UDP, reply its addr.
                        let udp = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
                        let port = udp.local_addr().unwrap().port();
                        let mut rep = vec![5, 0, 0, 1, 127, 0, 0, 1];
                        rep.extend_from_slice(&port.to_be_bytes());
                        let _ = st.write_all(&rep);
                        udp.set_read_timeout(Some(Duration::from_secs(5))).ok();
                        let mut buf = [0u8; 64];
                        if let Ok((n, from)) = udp.recv_from(&mut buf) {
                            let _ = udp.send_to(&buf[..n], from);
                        }
                        return;
                    }
                    let _ = st.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]);
                    let mut buf = [0u8; 64];
                    loop { match st.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => { let _ = st.write_all(&buf[..n]); }
                    } }
                });
            }
        });
    }
    fn free_port() -> u16 {
        TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn wake_listener_wakes_and_relays_connect() {
        // Internal port closed until the wake callback "starts yamabiko".
        // Callback is installed AFTER the listener starts, mirroring
        // main: start_all() runs before serve() sets the callback.
        let internal_port = free_port();
        let woke = Arc::new(AtomicUsize::new(0));
        let slot: WakeCallbackSlot = Arc::new(Mutex::new(None));
        let wake_port = free_port();
        let wl = WakeListener::start("n1".into(), wake_port, internal_port,
                                     slot.clone()).unwrap();
        let woke2 = woke.clone();
        let cb: WakeCallback = Arc::new(move |_id: &str| {
            woke2.fetch_add(1, Ordering::Relaxed);
            fake_socks(TcpListener::bind(("127.0.0.1", internal_port)).unwrap());
            Ok(())
        });
        *slot.lock().unwrap() = Some(cb);
        let mut c = TcpStream::connect(("127.0.0.1", wake_port)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).ok();
        // Strict client: greeting first, wait for method selection.
        c.write_all(&[5, 1, 0]).unwrap();
        let mut greet = [0u8; 2]; c.read_exact(&mut greet).unwrap();
        assert_eq!(greet, [5, 0]);
        c.write_all(&[5, 1, 0, 1, 127, 0, 0, 1, 0, 80]).unwrap();
        let mut rep = [0u8; 10]; c.read_exact(&mut rep).unwrap();
        assert_eq!(rep[1], 0);
        c.write_all(b"ping").unwrap();
        let mut echo = [0u8; 4]; c.read_exact(&mut echo).unwrap();
        assert_eq!(&echo, b"ping");
        assert_eq!(woke.load(Ordering::Relaxed), 1);
        assert!(wl.active_conns.load(Ordering::Relaxed) >= 1);
        assert!(wl.total_bytes.load(Ordering::Relaxed) >= 4);
        drop(c);
        wl.shutdown();
        // Port must be free immediately after shutdown (join).
        TcpListener::bind(("127.0.0.1", wake_port)).unwrap();
    }

    #[test]
    fn wake_listener_relays_udp_associate() {
        let internal = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let internal_port = internal.local_addr().unwrap().port();
        fake_socks(internal);
        let slot: WakeCallbackSlot = Arc::new(Mutex::new(None));
        let wake_port = free_port();
        let wl = WakeListener::start("n1".into(), wake_port, internal_port, slot).unwrap();
        let mut c = TcpStream::connect(("127.0.0.1", wake_port)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).ok();
        c.write_all(&[5, 1, 0]).unwrap();
        let mut greet = [0u8; 2]; c.read_exact(&mut greet).unwrap();
        c.write_all(&[5, 3, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
        let mut rep = [0u8; 10]; c.read_exact(&mut rep).unwrap();
        assert_eq!(rep[1], 0);
        let relay_port = u16::from_be_bytes([rep[8], rep[9]]);
        let udp = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        udp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        if udp.send_to(b"udp-ping", ("127.0.0.1", relay_port)).is_err() {
            // Some sandboxes block UDP send entirely; relay logic is
            // exercised on real hosts / CI.
            drop(c); wl.shutdown(); return;
        }
        let mut buf = [0u8; 64];
        let (n, _) = udp.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"udp-ping");
        drop(c);
        wl.shutdown();
    }

    #[test]
    fn stale_busy_timer_does_not_upgrade_early() {
        let mut ad = AdaptivePaths::new(4);
        let t = t0();
        // Busy while already at busy paths (high_since must not arm),
        // then idle downgrade, then busy must sustain full busy_secs.
        ad.tick(t, 1_000_000, 8, true);
        ad.tick(t + Duration::from_secs(10), 0, 0, true);
        assert_eq!(ad.tick(t + Duration::from_secs(310), 0, 0, true), Some(1));
        ad.tick(t + Duration::from_secs(311), 1_000_000, 8, true);
        assert_eq!(ad.tick(t + Duration::from_secs(340), 1_000_000, 8, true), None);
    }

    #[test]
    fn disabling_restores_configured_and_single_path_is_noop() {
        let mut ad = AdaptivePaths::new(4);
        ad.current = 1;
        assert_eq!(ad.tick(t0(), 0, 0, false), Some(4));
        let mut one = AdaptivePaths::new(1);
        assert_eq!(one.tick(t0() + Duration::from_secs(9999), 0, 0, true), None);
    }
}
