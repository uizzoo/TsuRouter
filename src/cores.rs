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

/// Poison-tolerant lock: a thread that panicked while holding one of
/// these mutexes (log ring, wake slots, probe cache) must not wedge
/// every later caller via unwrap() on a poisoned lock. The guarded
/// data is plain counters/queues/snapshots, safe to keep using.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Default)]
pub struct LogRing(pub Arc<Mutex<VecDeque<String>>>);
impl LogRing {
    pub fn push(&self, mut line: String) {
        // Cap stored line length: a core spewing one endless line must
        // not grow memory via the ring (1000 lines x unbounded).
        const MAX_LOG_LINE: usize = 16 * 1024;
        if line.len() > MAX_LOG_LINE {
            let mut cut = MAX_LOG_LINE;
            while !line.is_char_boundary(cut) { cut -= 1; }
            line.truncate(cut);
            line.push_str("…[截断]");
        }
        let mut g = lock(&self.0);
        if g.len() >= 1000 { g.pop_front(); }
        g.push_back(line);
    }
    pub fn tail(&self, n: usize) -> Vec<String> {
        let g = lock(&self.0);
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
                let spawned = std::thread::Builder::new().spawn(move || {
                    // Lossy per-line: one invalid-UTF8 line must not end
                    // the drain thread (pipe would fill and block core).
                    let mut reader = BufReader::new(s);
                    let mut buf = Vec::new();
                    loop {
                        buf.clear();
                        // Cap per read: a newline-free flood is drained
                        // in 64 KiB chunks instead of buffering forever.
                        match Read::take(&mut reader, 64 * 1024)
                            .read_until(b'\n', &mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => logs.push(format!("[{name}] {}",
                                String::from_utf8_lossy(&buf).trim_end())),
                        }
                    }
                });
                if let Err(e) = spawned {
                    // No drain thread: the pipe would fill and block
                    // the core. Kill the just-spawned child instead
                    // of leaving a wedged process registered as up.
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("启动 {} 日志线程失败: {e}", self.name));
                }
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
            // Still not reaped (e.g. uninterruptible sleep): dropping
            // Child would leave a zombie until we exit. Hand it to a
            // detached reaper instead of blocking the cores lock.
            let _ = std::thread::Builder::new()
                .spawn(move || { let _ = c.wait(); });
        }
    }
    pub fn status_json(&mut self) -> Value {
        let running = self.running();
        json!({"name": self.name, "running": running, "pid": self.pid(),
            "uptimeSecs": self.started_at.map(|t| t.elapsed().as_secs()),
            "restarts": self.restarts, "lastError": self.last_error})
    }
}


/// Adaptive paths state machine (per tsubasa node). Paths are
/// allocated on demand by sustained byte rate only -- connection
/// count is displayed but never raises the tier (many idle /
/// background connections used to pull up extra paths at a mere
/// 32 KiB/s). Switching hot-applies via the yamabiko control
/// socket when available, so downgrade can be reasonably prompt;
/// hysteresis (downgrade thresholds at 70% of upgrade) plus the
/// idle timer and cooldown keep it from flapping.
#[derive(Debug, Clone)]
pub struct AdaptivePaths {
    pub configured: u8,
    pub current: u8,
    pub target: u8,
    pub reason: String,
    pub last_change_reason: String,
    last_change_at: Option<Instant>,
    low_since: Option<Instant>,
    high_since: Option<Instant>,
    defer_since: Option<Instant>,
    last_switch: Option<Instant>,
    pub rate_bps: u64,
    pub connections: usize,
    /// Kernel has no hot-apply (<=312 / no control socket): tier
    /// switches are held at the current paths instead of restarting
    /// yamabiko (which dropped live connections). Cleared when the
    /// target again equals current or a hot-apply succeeds.
    pub hot_unavailable: bool,
    /// Backoff after yamabiko rejects a config (400): retrying the
    /// same rendered config every tick would render+POST forever
    /// (the busy<=idle drift path re-fires each tick).
    pub rejected_until: Option<Instant>,
}
pub const ADAPTIVE_LOW_BPS: u64 = 32 * 1024;
/// Panel-editable adaptive-paths parameters (persisted in settings).
#[derive(Debug, Clone, Copy)]
pub struct AdaptiveCfg {
    pub idle_paths: u8,
    pub busy_paths: u8, // resolved cap (0 in settings = node paths)
    pub idle_secs: u64,
    pub busy_secs: u64,
    /// Per-tier sustained-rate thresholds in B/s for 2..=8 paths.
    pub tier_bps: [u64; 7],
    pub cooldown_secs: u64,
}
impl Default for AdaptiveCfg {
    fn default() -> Self { Self { idle_paths: 1, busy_paths: 4, idle_secs: 120,
        busy_secs: 15,
        tier_bps: [512, 2048, 5120, 10240, 16384, 24576, 32768]
            .map(|k| k * 1024),
        cooldown_secs: 30 } }
}
/// Sustained rate needed to justify `paths` paths (paths >= 2),
/// from the independently configured per-tier thresholds.
fn tier_threshold(cfg: &AdaptiveCfg, paths: u8) -> u64 {
    let i = (paths.saturating_sub(2) as usize).min(cfg.tier_bps.len() - 1);
    cfg.tier_bps[i].max(1)
}
/// On-demand path target from sustained rate alone. `current`
/// applies hysteresis: dropping below the current tier requires
/// falling under 70% of that tier's upgrade threshold, so a rate
/// hovering at a boundary does not flap. Connection count never
/// raises the target.
pub fn desired_paths(cfg: &AdaptiveCfg, rate_bps: u64, current: u8) -> u8 {
    let cap = cfg.busy_paths.max(cfg.idle_paths);
    let mut raw = cfg.idle_paths;
    while raw < cap && rate_bps > tier_threshold(cfg, raw + 1) {
        raw += 1;
    }
    if raw < current && current > cfg.idle_paths
        && rate_bps.saturating_mul(10)
            >= tier_threshold(cfg, current).saturating_mul(7) {
        return current.min(cap);
    }
    raw
}
impl AdaptivePaths {
    pub fn new(configured: u8) -> Self {
        Self { configured, current: configured, target: configured,
            reason: "配置值".into(), last_change_reason: String::new(),
            last_change_at: None,
            low_since: None, high_since: None, defer_since: None, last_switch: None,
            rate_bps: 0, connections: 0, hot_unavailable: false,
            rejected_until: None }
    }
    /// Record a wake/sleep/switch event for the panel's
    /// "最近变化" line, so the user can see what moved paths.
    pub fn note_change(&mut self, now: Instant, why: String) {
        self.last_change_reason = why;
        self.last_change_at = Some(now);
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
        if self.hot_unavailable {
            // Hold BEFORE the busy<=idle branch below: that branch
            // unconditionally sets current=busy, and the drift
            // check then re-rendered + re-POSTed a failing hot-apply
            // every 10s tick forever.
            let want = if !enabled || cfg.busy_paths <= cfg.idle_paths {
                self.configured
            } else {
                desired_paths(cfg, rate_bps, self.current)
            };
            self.target = want;
            if want == self.current {
                self.reason = format!(
                    "采样 {} KiB/s · {} 连接 · 档位目标 {} 条，保持 {} 条（内核不支持热调，升级 yamabiko 到 313+ 后自动升降档）",
                    rate_bps / 1024, connections, want, self.current);
                return None;
            } else {
                self.low_since = None; self.high_since = None;
                self.reason = format!(
                    "采样 {} KiB/s · {} 连接 · 档位目标 {} 条，内核不支持热调，保持 {} 条（升级 yamabiko 到 313+ 后自动升降档）",
                    rate_bps / 1024, connections, want, self.current);
                return None;
            }
        }
        if cfg.busy_paths <= cfg.idle_paths {
            self.current = cfg.busy_paths; self.target = cfg.busy_paths;
            self.low_since = None; self.high_since = None;
            // Reason must follow the (possibly just-edited) config:
            // leaving the previous tick's text here showed a stale
            // downgrade/upgrade countdown that will never fire.
            self.reason = format!(
                "采样 {} KiB/s · {} 连接，忙档 {} ≤ 空闲档 {}，保持 {} 条",
                rate_bps / 1024, connections, cfg.busy_paths,
                cfg.idle_paths, self.current);
            return None;
        }
        if !enabled {
            self.low_since = None; self.high_since = None;
            self.target = self.configured;
            if self.current != self.configured {
                self.current = self.configured; self.low_since = None; self.high_since = None;
                self.reason = "自适应关闭，恢复配置值".into();
                self.last_switch = Some(now);
                self.note_change(now, self.reason.clone());
                return Some(self.current);
            }
            // Keep the reason current: leaving the last adaptive
            // countdown here froze a downgrade promise in the panel
            // after adaptive was switched off.
            self.reason = format!(
                "采样 {} KiB/s · {} 连接 · 自适应关，保持配置 {} 条",
                rate_bps / 1024, connections, self.current);
            return None;
        }
        let cooled = self.last_switch
            .map(|t| now.duration_since(t).as_secs() >= cfg.cooldown_secs)
            .unwrap_or(true);
        let desired = desired_paths(cfg, rate_bps, self.current);
        self.target = desired;
        let sample = format!("采样 {} KiB/s · {} 连接 · 档位目标 {} 条",
            rate_bps / 1024, connections, desired);
        if desired > self.current {
            // Step up after busy_secs sustained; cooldown does not
            // block (hysteresis + slow step-down prevent flapping).
            self.low_since = None; self.defer_since = None;
            let since = *self.high_since.get_or_insert(now);
            let elapsed = now.duration_since(since).as_secs();
            self.reason = format!("{sample}，持续 {}/{} 秒后升档", elapsed, cfg.busy_secs);
            if elapsed >= cfg.busy_secs {
                self.current = desired; self.high_since = None;
                self.last_switch = Some(now);
                self.reason = format!("升档到 {} 条（{sample}）", desired);
                self.note_change(now, self.reason.clone());
                return Some(self.current);
            }
        } else if desired < self.current {
            // Step down after the target stays below current for
            // idle_secs + cooldown. Fresh-conn guard defers at most
            // one watchdog tick (10s): background churn keeps a
            // <20s-old connection present at almost every tick, so a
            // longer defer silently pushed downgrade past the
            // displayed idle deadline. One tick is enough for a real
            // burst's bytes to show up in the rate sample.
            self.high_since = None;
            let since = *self.low_since.get_or_insert(now);
            let elapsed = now.duration_since(since).as_secs();
            let defer_expired = self.defer_since
                .map(|t| now.duration_since(t).as_secs() >= 10).unwrap_or(false);
            if cooled && elapsed >= cfg.idle_secs && protected && !defer_expired {
                self.defer_since.get_or_insert(now);
            }
            // Remaining wait is whichever gate opens last: the idle
            // timer or the switch cooldown. Showing only the idle
            // countdown promised a downgrade the cooldown then
            // silently postponed past the displayed deadline.
            let idle_left = cfg.idle_secs.saturating_sub(elapsed);
            let cooldown_left = self.last_switch
                .map(|t| cfg.cooldown_secs
                    .saturating_sub(now.duration_since(t).as_secs()))
                .unwrap_or(0);
            let remaining = idle_left.max(cooldown_left);
            self.reason = if remaining > idle_left {
                format!("{sample}，已低档 {}/{} 秒，冷却还剩 {} 秒后降档",
                    elapsed, cfg.idle_secs, remaining)
            } else if elapsed >= cfg.idle_secs && protected && !defer_expired {
                format!("{sample}，已低档 {}/{} 秒，新连接保护延后一轮降档",
                    elapsed, cfg.idle_secs)
            } else {
                format!("{sample}，已低档 {}/{} 秒后降档", elapsed, cfg.idle_secs)
            };
            if cooled && elapsed >= cfg.idle_secs && (!protected || defer_expired) {
                self.current = desired; self.low_since = None; self.defer_since = None;
                self.last_switch = Some(now);
                self.reason = format!("降档到 {} 条（{sample}）", desired);
                self.note_change(now, self.reason.clone());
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
            "currentPaths": self.current, "targetPaths": self.target,
            "reason": self.reason,
            "lastChangeReason": self.last_change_reason,
            "lastChangeSecsAgo": self.last_change_at
                .map(|t| t.elapsed().as_secs()),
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
            // Fresh-conn guard: one tick only, same as downgrade.
            elapsed >= sleep_secs && (!protected || elapsed >= sleep_secs + 10)
        }).unwrap_or(false)
}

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
    /// Clone of the UDP wake socket so shutdown() can shutdown(2)
    /// the fd and wake the blocking recv without sending a dummy
    /// datagram (which some sandboxes/firewalls drop).
    udp: Option<UdpSocket>,
}
const WAKE_MAX_CONNS: usize = 1024;
/// RAII for one wake-listener connection: built FIRST in the handler
/// thread (before any locking that could panic) so active_conns /
/// conn_starts are always returned; a leaked count would eventually
/// hit WAKE_MAX_CONNS and refuse everything. Drop decrements the
/// counter before touching any lock, and all locks are
/// poison-tolerant, so drop itself cannot panic and abort.
struct WakeConnGuard {
    active: Arc<AtomicUsize>,
    starts: Arc<Mutex<Vec<Instant>>>,
    started: Instant,
    last: Arc<Mutex<Instant>>,
}
impl WakeConnGuard {
    fn new(active: Arc<AtomicUsize>, starts: Arc<Mutex<Vec<Instant>>>,
           last: Arc<Mutex<Instant>>) -> Self {
        let started = Instant::now();
        *lock(&last) = started;
        lock(&starts).push(started);
        Self { active, starts, started, last }
    }
}
impl Drop for WakeConnGuard {
    fn drop(&mut self) {
        // Counter first: even if the bookkeeping below somehow
        // failed, the connection slot is freed.
        self.active.fetch_sub(1, Ordering::Relaxed);
        // Remove own start, not pop(): connections finish out of order.
        let mut v = lock(&self.starts);
        if let Some(i) = v.iter().position(|t| *t == self.started) {
            v.remove(i);
        }
        drop(v);
        *lock(&self.last) = Instant::now();
    }
}
impl WakeListener {
    fn start(node_id: String, port: u16, internal_port: u16,
             wake: WakeCallbackSlot) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .map_err(|e| format!("唤醒监听 127.0.0.1:{port} 失败: {e}"))?;
        // Blocking accept: an idle listener must cost zero timer
        // wakeups (the old 50ms poll woke ~20x/s per node forever,
        // keeping small hosts out of deep idle). shutdown() wakes
        // it with a dummy self-connect.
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
            let accept = std::thread::Builder::new().spawn(move || {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if stop.load(Ordering::Relaxed) { break; }
                            if active.fetch_add(1, Ordering::Relaxed) >= WAKE_MAX_CONNS {
                                active.fetch_sub(1, Ordering::Relaxed);
                                drop(stream); continue;
                            }
                            let (node_id, wake, last, bytes, stop, starts) =
                                (node_id.clone(), wake.clone(), last.clone(),
                                 bytes.clone(), stop.clone(), starts.clone());
                            let active_conn = active.clone();
                            let spawned = std::thread::Builder::new().spawn(move || {
                                // Guard first, before anything that
                                // could panic: the slot counted above
                                // is returned on every exit path.
                                let _guard = WakeConnGuard::new(
                                    active_conn, starts, last.clone());
                                let _ = handle_wake_conn(stream, &node_id, internal_port,
                                                         &wake, &stop, &last, &bytes);
                            });
                            if spawned.is_err() {
                                // Roll the slot back; closure (and its
                                // stream) was dropped with the failure.
                                active.fetch_sub(1, Ordering::Relaxed);
                                std::thread::sleep(Duration::from_millis(200));
                            }
                        }
                        Err(_) => {
                            if stop.load(Ordering::Relaxed) { break; }
                            std::thread::sleep(Duration::from_millis(200));
                        }
                    }
                }
            });
            match accept {
                Ok(h) => handles.push(h),
                // No accept thread = dead listener holding the port;
                // fail the start so sync keeps yamabiko resident.
                Err(e) => return Err(format!("唤醒监听线程启动失败: {e}")),
            }
        }
        // Direct UDP datagrams to the SOCKS port only wake the node
        // (Concord uses UDP ASSOCIATE, handled in the TCP path).
        // Throttled: a datagram flood must not flood the wake channel.
        let mut udp_clone: Option<UdpSocket> = None;
        if let Ok(udp) = UdpSocket::bind(("127.0.0.1", port)) {
            udp_clone = udp.try_clone().ok();
            // Blocking recv, same reasoning as accept above;
            // shutdown() wakes it with a dummy datagram.
            let (stop, last) = (stop.clone(), last_activity.clone());
            let udp_thread = std::thread::Builder::new().spawn(move || {
                let mut buf = [0u8; 2048];
                let mut last_wake: Option<Instant> = None;
                loop {
                    match udp.recv(&mut buf) {
                      Ok(_) => {
                        if stop.load(Ordering::Relaxed) { break; }
                        *lock(&last) = Instant::now();
                        if last_wake.map(|t| t.elapsed() >= Duration::from_secs(5))
                            .unwrap_or(true) {
                            last_wake = Some(Instant::now());
                            let cb = lock(&wake).clone();
                            if let Some(w) = cb {
                                // Detached: shutdown() joins this thread
                                // while holding the cores lock the wake
                                // callback needs; inline would stall 20s.
                                let node_id = node_id.clone();
                                let _ = std::thread::Builder::new()
                                    .spawn(move || { let _ = w(&node_id); });
                            }
                        }
                      }
                      Err(_) => {
                        if stop.load(Ordering::Relaxed) { break; }
                        std::thread::sleep(Duration::from_millis(200));
                      }
                    }
                }
            });
            // UDP wake is a bonus path; its thread failing to spawn
            // must not take the TCP listener down with it.
            if let Ok(h) = udp_thread { handles.push(h); }
        }
        Ok(Self { port, internal_port, stop, last_activity, active_conns,
                  total_bytes, conn_starts, handles, udp: udp_clone })
    }
    /// Stop and join so the port is actually free before a rebind
    /// (node disable/re-enable or port reshuffle on reload).
    fn shutdown(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake the blocking accept/recv so join returns promptly.
        let _ = TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], self.port)),
            Duration::from_millis(500));
        #[cfg(unix)]
        if let Some(udp) = &self.udp {
            use std::os::unix::io::AsRawFd;
            extern "C" { fn shutdown(fd: i32, how: i32) -> i32; }
            unsafe { shutdown(udp.as_raw_fd(), 2); } // SHUT_RDWR
        }
        #[cfg(not(unix))]
        if let Ok(udp) = UdpSocket::bind(("127.0.0.1", 0)) {
            let _ = udp.send_to(b"x", ("127.0.0.1", self.port));
        }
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
    client.set_write_timeout(Some(Duration::from_secs(30))).ok();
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
    // Listener stopped (node disabled / ports reshuffled): the
    // internal port may already belong to a different node. Never
    // wake or relay into it from a stale listener (cross-node串话).
    if stop.load(Ordering::Relaxed) { return Err("唤醒监听已停止".into()); }
    // Fast path: yamabiko already listening -> no wake-channel round
    // trip (and no cores lock) per connection. active_conns was
    // incremented before we got here, so idle reclaim cannot stop
    // yamabiko between this check and the relay.
    // Connect + SOCKS greeting; on any failure wake yamabiko and
    // retry once (covers sleeping, spawn/bind window, and a stale
    // process squatting the internal port).
    let try_up = |port: u16| -> Result<TcpStream, String> {
        // connect_timeout: a squatter filling the accept queue must
        // not park this thread (and its active_conns slot) forever.
        let mut s = TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_secs(2)).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(10))).ok();
        s.set_write_timeout(Some(Duration::from_secs(10))).ok();
        s.write_all(&[5, 1, 0]).map_err(|e| e.to_string())?;
        let mut greet = [0u8; 2]; read_exact(&mut s, &mut greet)?;
        if greet != [5, 0] { return Err("yamabiko socks greeting rejected".into()); }
        Ok(s)
    };
    let mut up = match try_up(internal_port) {
        Ok(s) => s,
        Err(_) => {
            if stop.load(Ordering::Relaxed) {
                return Err("唤醒监听已停止".into());
            }
            let cb = lock(&wake).clone();
            match cb {
                Some(w) => w(node_id)?,
                None => return Err("唤醒回调未就绪".into()),
            }
            // Stopped while waking (can take seconds): re-check
            // before dialing the internal port, it may be another
            // node's yamabiko by now.
            if stop.load(Ordering::Relaxed) {
                return Err("唤醒监听已停止".into());
            }
            try_up(internal_port)
                .map_err(|e| format!("连接 yamabiko 内部端口失败: {e}"))?
        }
    };
    if stop.load(Ordering::Relaxed) {
        let _ = up.shutdown(std::net::Shutdown::Both);
        return Err("唤醒监听已停止".into());
    }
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
            let alive_relay = alive.clone();
            let relay_thread = std::thread::Builder::new().spawn(move || {
                let mut buf = vec![0u8; 65536];
                while alive_relay.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) {
                    match relay.recv_from(&mut buf) {
                        Ok((n, from)) => {
                            *lock(&last) = Instant::now();
                            if from == target {
                                bytes.fetch_add(n as u64, Ordering::Relaxed);
                                if let Some(c) = *lock(&client_addr) {
                                    let _ = relay.send_to(&buf[..n], c);
                                }
                            } else {
                                // First sender locks the association;
                                // other local senders cannot hijack it.
                                let mut slot = lock(&client_addr);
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
            if let Err(e) = relay_thread {
                alive.store(false, Ordering::Relaxed);
                return Err(format!("UDP 中继线程启动失败: {e}"));
            }
        }
        // Hold association until client TCP closes.
        client.set_read_timeout(Some(Duration::from_millis(500))).ok();
        let mut buf = [0u8; 1024];
        use std::io::Read as _;
        while !stop.load(Ordering::Relaxed) {
            match client.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => { *lock(&last) = Instant::now(); }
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
#[derive(Clone, Copy, PartialEq, Debug)]
enum CopyEnd { Eof, Error, Stopped }

/// Splice bounds. Half-close drain is an *idle* timeout refreshed by
/// every successful write-out, so a long response after the client
/// half-closes is not truncated at a fixed 15s; a silent peer still
/// frees the slot after the idle window, and a trickling peer is
/// bounded by the total drain cap. The write path itself is bounded
/// both ways: no progress for `write_idle`, or one buffer taking
/// longer than `write_total` however slowly it trickles, ends the
/// relay instead of pinning the thread/active_conns slot forever.
#[derive(Clone, Copy)]
struct SpliceTimeouts {
    drain_idle: Duration,
    drain_total: Duration,
    write_idle: Duration,
    write_total: Duration,
}
impl Default for SpliceTimeouts {
    fn default() -> Self {
        Self { drain_idle: Duration::from_secs(15),
               drain_total: Duration::from_secs(600),
               write_idle: Duration::from_secs(30),
               write_total: Duration::from_secs(120) }
    }
}
#[derive(Default)]
struct DrainState {
    idle_deadline: Option<Instant>,
    total_deadline: Option<Instant>,
}
impl DrainState {
    /// First EOF arms the drain; a second EOF must not extend the
    /// total cap.
    fn begin(&mut self, now: Instant, t: &SpliceTimeouts) {
        if self.total_deadline.is_none() {
            self.total_deadline = Some(now + t.drain_total);
            self.idle_deadline = Some(now + t.drain_idle);
        }
    }
    /// Write-out progress refreshes the idle deadline, never past
    /// the total cap.
    fn touch(&mut self, now: Instant, t: &SpliceTimeouts) {
        if let Some(total) = self.total_deadline {
            self.idle_deadline = Some((now + t.drain_idle).min(total));
        }
    }
    fn expired(&self, now: Instant) -> bool {
        self.idle_deadline.map(|d| now >= d).unwrap_or(false)
    }
}

fn splice(client: TcpStream, up: TcpStream, last: &Arc<Mutex<Instant>>,
          bytes: &Arc<AtomicU64>, stop: &Arc<AtomicBool>) -> Result<(), String> {
    splice_timeouts(client, up, last, bytes, stop, SpliceTimeouts::default())
}
fn splice_timeouts(client: TcpStream, up: TcpStream, last: &Arc<Mutex<Instant>>,
          bytes: &Arc<AtomicU64>, stop: &Arc<AtomicBool>,
          timeouts: SpliceTimeouts) -> Result<(), String> {
    // Read-timeout loop: listener shutdown (node disabled/stop)
    // terminates established relays instead of leaking threads/fds
    // and pinning the node awake forever. The poll slice also bounds
    // how late a drain-idle expiry is noticed.
    let poll = timeouts.drain_idle.clamp(Duration::from_millis(50),
                                         Duration::from_secs(1));
    client.set_read_timeout(Some(poll)).ok();
    up.set_read_timeout(Some(poll)).ok();
    client.set_write_timeout(Some(timeouts.write_idle)).ok();
    up.set_write_timeout(Some(timeouts.write_idle)).ok();
    let clones = (client.try_clone(), up.try_clone(),
                  client.try_clone(), up.try_clone());
    let (mut c1, mut u1, c_down, u_down) = match clones {
        (Ok(a), Ok(b), Ok(c), Ok(d)) => (a, b, c, d),
        _ => {
            let _ = client.shutdown(std::net::Shutdown::Both);
            let _ = up.shutdown(std::net::Shutdown::Both);
            return Err("splice 克隆套接字失败".into());
        }
    };
    // Half-close: a clean EOF in one direction only shuts down the
    // destination's write side; the other direction keeps draining
    // (client shutdown(Write) then awaiting the response is legal and
    // must not be truncated). Errors and external stop shut down
    // both sockets immediately.
    let done = Arc::new(AtomicBool::new(false));
    let drain: Arc<Mutex<DrainState>> = Arc::new(Mutex::new(DrainState::default()));
    let (last2, bytes2, stop2, done2, drain2) =
        (last.clone(), bytes.clone(), stop.clone(), done.clone(),
         drain.clone());
    let (c_down2, u_down2) = (c_down.try_clone().ok(), u_down.try_clone().ok());
    let t = std::thread::Builder::new().spawn(move || {
        let end = copy_touch(&mut c1, &mut u1, &last2, &bytes2, &stop2,
                             &done2, &drain2, &timeouts);
        match end {
            CopyEnd::Eof => {
                lock(&drain2).begin(Instant::now(), &timeouts);
                if let Some(s) = &u_down2 { let _ = s.shutdown(std::net::Shutdown::Write); }
            }
            CopyEnd::Error | CopyEnd::Stopped => {
                done2.store(true, Ordering::Relaxed);
                if let Some(s) = &c_down2 { let _ = s.shutdown(std::net::Shutdown::Both); }
                if let Some(s) = &u_down2 { let _ = s.shutdown(std::net::Shutdown::Both); }
            }
        }
    });
    let t = match t {
        Ok(t) => t,
        Err(e) => {
            let _ = client.shutdown(std::net::Shutdown::Both);
            let _ = up.shutdown(std::net::Shutdown::Both);
            return Err(format!("splice 线程启动失败: {e}"));
        }
    };
    let (mut c2, mut u2) = (client, up);
    let end = copy_touch(&mut u2, &mut c2, last, bytes, stop, &done,
                         &drain, &timeouts);
    match end {
        CopyEnd::Eof => {
            lock(&drain).begin(Instant::now(), &timeouts);
            let _ = c_down.shutdown(std::net::Shutdown::Write);
        }
        CopyEnd::Error | CopyEnd::Stopped => {
            done.store(true, Ordering::Relaxed);
            let _ = c_down.shutdown(std::net::Shutdown::Both);
            let _ = u_down.shutdown(std::net::Shutdown::Both);
        }
    }
    let _ = t.join();
    let _ = c_down.shutdown(std::net::Shutdown::Both);
    let _ = u_down.shutdown(std::net::Shutdown::Both);
    Ok(())
}
/// write_all with anti-trickle bounds. The socket write timeout is
/// sliced so stop/done/drain expiry are noticed while blocked, and
/// progress is judged two ways: a stall longer than `write_idle`,
/// or the whole buffer taking longer than `write_total` even with
/// a byte trickling through now and then, both end the relay.
/// Every successful write-out refreshes the drain idle deadline.
#[allow(clippy::too_many_arguments)]
fn write_all_bounded(to: &mut TcpStream, buf: &[u8],
                     last: &Arc<Mutex<Instant>>,
                     stop: &Arc<AtomicBool>, done: &Arc<AtomicBool>,
                     drain: &Arc<Mutex<DrainState>>,
                     timeouts: &SpliceTimeouts) -> Result<(), CopyEnd> {
    let started = Instant::now();
    let mut last_progress = started;
    let mut written = 0;
    while written < buf.len() {
        if stop.load(Ordering::Relaxed) { return Err(CopyEnd::Stopped); }
        if done.load(Ordering::Relaxed) { return Err(CopyEnd::Error); }
        let now = Instant::now();
        if lock(drain).expired(now) { return Err(CopyEnd::Stopped); }
        if now.duration_since(last_progress) >= timeouts.write_idle
            || now.duration_since(started) >= timeouts.write_total {
            return Err(CopyEnd::Error);
        }
        // Slice the blocking write so the checks above stay live;
        // a progressing peer returns from write() immediately.
        to.set_write_timeout(Some(Duration::from_millis(100))).ok();
        match to.write(&buf[written..]) {
            Ok(0) => return Err(CopyEnd::Error),
            Ok(n) => {
                written += n;
                let now = Instant::now();
                last_progress = now;
                *lock(last) = now;
                lock(drain).touch(now, timeouts);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut
                || e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Err(CopyEnd::Error),
        }
    }
    Ok(())
}
#[allow(clippy::too_many_arguments)]
fn copy_touch(from: &mut TcpStream, to: &mut TcpStream, last: &Arc<Mutex<Instant>>,
              bytes: &Arc<AtomicU64>, stop: &Arc<AtomicBool>,
              done: &Arc<AtomicBool>,
              drain: &Arc<Mutex<DrainState>>,
              timeouts: &SpliceTimeouts) -> CopyEnd {
    use std::io::Read as _;
    let mut buf = vec![0u8; 32768];
    loop {
        if stop.load(Ordering::Relaxed) { return CopyEnd::Stopped; }
        if done.load(Ordering::Relaxed) { return CopyEnd::Error; }
        if lock(drain).expired(Instant::now()) { return CopyEnd::Stopped; }
        match from.read(&mut buf) {
            Ok(0) => return CopyEnd::Eof,
            Ok(n) => {
                *lock(last) = Instant::now();
                // Both directions: download-heavy traffic must count
                // as activity (rate thresholds are total KiB/s).
                bytes.fetch_add(n as u64, Ordering::Relaxed);
                if let Err(end) = write_all_bounded(
                    to, &buf[..n], last, stop, done, drain, timeouts) {
                    return end;
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => return CopyEnd::Error,
        }
    }
}

/// Environment for yamabiko (Go) processes: cap GOMAXPROCS to cut
/// scheduler/GC CPU on small hosts. 0 = unset (Go default).
pub fn yamabiko_envs(threads: u32) -> Vec<(String, String)> {
    if threads == 0 { Vec::new() }
    else { vec![("GOMAXPROCS".into(), threads.to_string())] }
}

/// Write a secret-bearing generated config atomically at 0600:
/// temp file in the same directory (0600 from creation, explicitly
/// re-chmodded), then rename over the target. Rename also fixes the
/// mode of a pre-existing 0644 file, which truncate-in-place would
/// keep. `tmp_name` lets the caller keep a meaningful extension
/// (concord -t validates the temp file before it is swapped in).
fn write_secret_tmp(dir: &std::path::Path, tmp_name: &str, content: &str)
    -> Result<PathBuf, String>
{
    static SEQ: AtomicU64 = AtomicU64::new(0);
    // create_new + retry on collision: a stale temp from a crashed
    // run (same pid reused, same seq) or a concurrent render must not
    // fail the write, and must never be truncated/deleted by us --
    // it may be another writer's in-flight config.
    for _ in 0..32 {
        // Unique suffix before the extension, so validators that key
        // off the file extension still see e.g. a .yaml temp file.
        let uniq = format!("-{}-{}", std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed));
        let tmp = dir.join(match tmp_name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => format!("{stem}{uniq}.{ext}"),
            _ => format!("{tmp_name}{uniq}"),
        });
        #[cfg(unix)]
        let created = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new().write(true)
                .create_new(true).mode(0o600).open(&tmp)
        };
        #[cfg(not(unix))]
        let created = std::fs::OpenOptions::new().write(true)
            .create_new(true).open(&tmp);
        let mut f = match created {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        };
        let write = (|| -> Result<(), String> {
            f.write_all(content.as_bytes()).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
            // Created 0600 already; re-chmod is belt-and-braces, its
            // failure must not fail a write that is already safe.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Err(e) = std::fs::set_permissions(&tmp,
                    std::fs::Permissions::from_mode(0o600)) {
                    eprintln!("[cores] 警告：临时配置 {} chmod 0600 失败: {e}",
                        tmp.display());
                }
            }
            Ok(())
        })();
        if let Err(e) = write {
            drop(f);
            let _ = std::fs::remove_file(&tmp); // ours: we created it
            return Err(e);
        }
        return Ok(tmp);
    }
    Err("临时配置文件名反复冲突，放弃写入".into())
}
fn commit_secret_tmp(tmp: &std::path::Path, target: &std::path::Path)
    -> Result<(), String>
{
    std::fs::rename(tmp, target).map_err(|e| {
        let _ = std::fs::remove_file(tmp);
        e.to_string()
    })?;
    // Rename already committed the new config (at the temp's 0600).
    // A chmod failure here must be a warning, not an error: reporting
    // failure would tell the caller the old config is still live
    // when it has in fact been replaced.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(target,
            std::fs::Permissions::from_mode(0o600)) {
            eprintln!("[cores] 警告：{} chmod 0600 失败: {e}", target.display());
        }
    }
    Ok(())
}
fn write_secret_atomic(target: &std::path::Path, content: &str)
    -> Result<(), String>
{
    let dir = target.parent().ok_or("配置路径无父目录")?;
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let tmp = write_secret_tmp(dir, &format!(".{name}.tmp"), content)?;
    commit_secret_tmp(&tmp, target)
}

/// Is a leftover temp file old enough to sweep? Age-gated so a
/// concurrent render's in-flight check-temp (same name pattern) is
/// never deleted under it. Unknown/future mtime = keep.
fn temp_is_stale(modified: Option<std::time::SystemTime>,
                 now: std::time::SystemTime, max_age: Duration) -> bool {
    modified.and_then(|m| now.duration_since(m).ok())
        .map(|age| age >= max_age).unwrap_or(false)
}
fn sweep_stale_temps(dir: &std::path::Path, pred: impl Fn(&str) -> bool) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if pred(&name) && temp_is_stale(
                e.metadata().and_then(|m| m.modified()).ok(),
                std::time::SystemTime::now(), Duration::from_secs(600)) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// Drain a child pipe (capped) in a thread, delivering via channel
/// so collecting can time out: a grandchild inheriting the pipe must
/// not wedge the waiter after the child itself has exited.
fn drain_pipe(pipe: Option<Box<dyn Read + Send>>, cap: u64)
    -> Option<std::sync::mpsc::Receiver<Vec<u8>>>
{
    let mut r = pipe?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new().spawn(move || {
        let mut buf = Vec::new();
        let _ = Read::take(&mut r, cap).read_to_end(&mut buf);
        let _ = tx.send(buf);
    }).ok()?;
    Some(rx)
}
fn collect_pipe(rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>) -> Vec<u8> {
    rx.and_then(|rx| rx.recv_timeout(Duration::from_millis(300)).ok())
        .unwrap_or_default()
}

/// Run `concord -t -c <tmp>` bounded: output drained with caps in
/// reader threads (a chatty/hung validator must not block on a full
/// pipe or hold the cores lock forever), killed on timeout.
/// Err = could not exec / timed out (caller keeps the old config);
/// Ok((success, stdout, stderr)) = validator ran.
fn run_concord_check(bin: &str, tmp: &std::path::Path, timeout: Duration)
    -> Result<(bool, String, String), String>
{
    let mut child = Command::new(bin).args(["-t", "-c"]).arg(tmp)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|e| format!("无法运行 concord -t: {e}"))?;
    let out_rx = drain_pipe(child.stdout.take()
        .map(|s| Box::new(s) as Box<dyn Read + Send>), 256 * 1024);
    let err_rx = drain_pipe(child.stderr.take()
        .map(|s| Box::new(s) as Box<dyn Read + Send>), 256 * 1024);
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("concord -t 超时（{} 秒）已终止",
                    timeout.as_secs()));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("concord -t 等待失败: {e}"));
            }
        }
    };
    let stdout = collect_pipe(out_rx);
    let stderr = collect_pipe(err_rx);
    Ok((status.success(),
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned()))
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
    /// Last render error logged per node (adaptive retry dedup).
    render_err_logged: HashMap<String, String>,
    /// Explicit-stop / desired-running: true only before first start
    /// or after user stop. A failed start leaves this false so the
    /// watchdog retries with backoff instead of treating the failure
    /// as a manual stop forever.
    stopped: bool,
    last_start_error: Option<String>,
    start_failures: u32,
    next_start_retry: Option<Instant>,
    /// Shared status-probe cache, refreshed by a background thread so
    /// status_json never does network/subprocess work under the cores
    /// lock (WS metrics calls it every second per panel; a wedged
    /// yamabiko used to stall wake/watchdog for 700ms x2 per node).
    probe_cache: Arc<Mutex<ProbeCache>>,
    /// (yamabiko bin, supports 313 control-socket hot-apply),
    /// probed once per bin path on wake.
    hot_capable: Option<(String, bool)>,
}
#[derive(Clone)]
struct ProbeTarget { key: String, sock: PathBuf, control_port: u16, metrics_port: u16 }
#[derive(Default)]
struct ProbeCache {
    /// Node-probe freshness, separate from versions: a slow version
    /// subprocess must not drag node data stale (or vice versa).
    nodes_at: Option<Instant>,
    nodes: HashMap<String, (Value, Value)>, // key -> (control, metrics)
    versions: HashMap<String, (Instant, Option<String>)>,
    targets: Vec<ProbeTarget>,
    bins: Vec<String>,
    /// (generation, claimed-at) of the in-flight refresh per kind.
    /// A claim older than its takeover window is presumed wedged and
    /// may be taken over; the generation stops the wedged thread,
    /// if it ever finishes, from overwriting its successor or
    /// clearing the successor's flag. gen_versions is also bumped by
    /// clear_version_cache so a pre-update probe cannot write the
    /// old binary's version back.
    refreshing_nodes: Option<(u64, Instant)>,
    refreshing_versions: Option<(u64, Instant)>,
    gen_nodes: u64,
    gen_versions: u64,
}
/// Total budget for one node-probe round (all nodes in parallel,
/// each probe capped by the remaining budget).
const NODE_PROBE_DEADLINE: Duration = Duration::from_millis(2500);
const NODE_REFRESH_TAKEOVER: Duration = Duration::from_secs(6);
const VERSION_REFRESH_TAKEOVER: Duration = Duration::from_secs(10);
impl ProbeCache {
    fn stale_nodes(&self, targets: &[ProbeTarget]) -> bool {
        self.nodes_at.map(|t| t.elapsed() >= Duration::from_millis(900))
            .unwrap_or(true)
            || targets.iter().any(|t| !self.nodes.contains_key(&t.key))
    }
    fn stale_version_bins(&self, bins: &[String]) -> Vec<String> {
        bins.iter().filter(|b| self.versions.get(*b)
            .map(|(at, _)| at.elapsed() >= Duration::from_secs(60))
            .unwrap_or(true)).cloned().collect()
    }
}
/// Claim a refresh slot unless a live claim is within its takeover
/// window. Returns the claim generation.
fn claim_refresh(slot: &mut Option<(u64, Instant)>, gen: &mut u64,
                 takeover: Duration) -> Option<u64> {
    if let Some((_, since)) = slot {
        if since.elapsed() < takeover { return None; }
        eprintln!("[cores] status 探测疑似楔死（{} 秒），接管刷新",
            since.elapsed().as_secs());
    }
    *gen += 1;
    *slot = Some((*gen, Instant::now()));
    Some(*gen)
}
fn release_refresh(slot: &mut Option<(u64, Instant)>, gen: u64) {
    if slot.map(|(g, _)| g) == Some(gen) { *slot = None; }
}
/// Spawn single-flight background refreshes (nodes and versions
/// independently; no-op per kind if one is already running and not
/// wedged). Results land in the shared cache; callers serve the
/// previous snapshot meanwhile. Thread-spawn failure rolls the
/// claim back so the next poll retries instead of waiting out the
/// takeover window.
fn spawn_probe_refresh(cache: Arc<Mutex<ProbeCache>>,
                       targets: Vec<ProbeTarget>, bins: Vec<String>) {
    let (node_claim, version_claim, version_bins) = {
        let mut g = lock(&cache);
        g.targets = targets.clone();
        g.bins = bins.clone();
        let nodes_stale = g.stale_nodes(&targets);
        let version_bins = g.stale_version_bins(&bins);
        let ProbeCache { refreshing_nodes, gen_nodes,
                         refreshing_versions, gen_versions, .. } = &mut *g;
        let node_claim = if nodes_stale {
            claim_refresh(refreshing_nodes, gen_nodes, NODE_REFRESH_TAKEOVER)
        } else { None };
        let version_claim = if version_bins.is_empty() { None } else {
            claim_refresh(refreshing_versions, gen_versions,
                          VERSION_REFRESH_TAKEOVER)
        };
        (node_claim, version_claim, version_bins)
    };
    if let Some(gen) = node_claim {
        let cache2 = cache.clone();
        let spawned = std::thread::Builder::new().spawn(move || {
            struct Reset(Arc<Mutex<ProbeCache>>, u64);
            impl Drop for Reset {
                fn drop(&mut self) {
                    release_refresh(&mut lock(&self.0).refreshing_nodes, self.1);
                }
            }
            let _reset = Reset(cache2.clone(), gen);
            let deadline = Instant::now() + NODE_PROBE_DEADLINE;
            let budget = move || deadline.checked_duration_since(Instant::now())
                .map(|left| left.min(Duration::from_millis(700)))
                .filter(|b| *b >= Duration::from_millis(50));
            let probed: HashMap<String, (Value, Value)> = std::thread::scope(|s| {
                let mut handles = Vec::new();
                let mut out: HashMap<String, (Value, Value)> = HashMap::new();
                for t in &targets {
                    match std::thread::Builder::new().spawn_scoped(s, move || {
                        // yamabiko 313: full control plane is the Unix
                        // socket beside the config; TCP control still
                        // answers /status read-only. 312-: TCP fallback.
                        // Every probe is capped by the round deadline.
                        let control = budget()
                            .and_then(|b| probe_yamabiko_status(
                                &t.sock, t.control_port, b).ok())
                            .unwrap_or(Value::Null);
                        // 313 metrics live in /status stats; older
                        // listen on the metrics port.
                        let metrics = budget()
                            .and_then(|b| http_get_json_timeout(
                                &format!("127.0.0.1:{}", t.metrics_port),
                                "/", None, b).ok())
                            .unwrap_or_else(|| control.get("stats")
                                .cloned().unwrap_or(Value::Null));
                        (t.key.clone(), (control, metrics))
                    }) {
                        Ok(h) => handles.push(h),
                        Err(_) => { out.insert(t.key.clone(),
                            (Value::Null, Value::Null)); }
                    }
                }
                for h in handles {
                    if let Ok((k, v)) = h.join() { out.insert(k, v); }
                }
                out
            });
            let mut g = lock(&cache2);
            if g.gen_nodes == gen {
                g.nodes = probed;
                g.nodes_at = Some(Instant::now());
            }
        });
        if spawned.is_err() {
            release_refresh(&mut lock(&cache).refreshing_nodes, gen);
        }
    }
    if let Some(gen) = version_claim {
        let cache2 = cache.clone();
        let spawned = std::thread::Builder::new().spawn(move || {
            struct Reset(Arc<Mutex<ProbeCache>>, u64);
            impl Drop for Reset {
                fn drop(&mut self) {
                    release_refresh(&mut lock(&self.0).refreshing_versions,
                                    self.1);
                }
            }
            let _reset = Reset(cache2.clone(), gen);
            // Bins in parallel: two hung binaries cost one timeout,
            // not two, and never delay node freshness (separate claim).
            let versions: Vec<(String, Option<String>)> =
                std::thread::scope(|s| {
                    let mut handles = Vec::new();
                    for b in &version_bins {
                        if let Ok(h) = std::thread::Builder::new()
                            .spawn_scoped(s, move || (b.clone(), core_version(b))) {
                            handles.push(h);
                        }
                        // Spawn failure: skip caching, next poll retries.
                    }
                    handles.into_iter().filter_map(|h| h.join().ok()).collect()
                });
            let mut g = lock(&cache2);
            if g.gen_versions == gen {
                for (b, v) in versions {
                    g.versions.insert(b, (Instant::now(), v));
                }
            }
        });
        if spawned.is_err() {
            release_refresh(&mut lock(&cache).refreshing_versions, gen);
        }
    }
}
impl CoreManager {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, concord: ManagedProcess::new("concord"),
            yamabiko: Vec::new(), yamabiko_ids: Vec::new(),
            adaptive: HashMap::new(), adaptive_prev: HashMap::new(),
            wake_listeners: HashMap::new(), wake_cb: Arc::new(Mutex::new(None)),
            rendered_paths: HashMap::new(),
            config_hashes: HashMap::new(), spawned_hashes: HashMap::new(),
            sleeping: HashSet::new(), idle_since: HashMap::new(),
            render_err_logged: HashMap::new(), stopped: true,
            last_start_error: None, start_failures: 0, next_start_retry: None,
            probe_cache: Arc::new(Mutex::new(ProbeCache::default())),
            hot_capable: None }
    }
    pub fn is_stopped(&self) -> bool { self.stopped }
    /// 313+ yamabiko hot-applies paths via its control socket;
    /// older kernels cannot, and tier switches must not restart
    /// them. Probed once per bin path (version subprocess), cached.
    fn yamabiko_hot_capable(&mut self, state: &AppState) -> bool {
        let bin = &state.settings.yamabiko_bin;
        if let Some((b, ok)) = &self.hot_capable {
            if b == bin { return *ok; }
        }
        let ok = core_version(bin)
            .map(|v| yamabiko_version_hot_capable(&v)).unwrap_or(false);
        self.hot_capable = Some((bin.clone(), ok));
        ok
    }
    pub fn start_retry_due(&self) -> bool {
        !self.stopped && self.next_start_retry
            .map(|t| Instant::now() >= t).unwrap_or(true)
    }
    fn note_start_result(&mut self, r: &Result<Value, String>) {
        match r {
            Ok(_) => {
                self.last_start_error = None;
                self.start_failures = 0;
                self.next_start_retry = None;
            }
            Err(e) => {
                self.last_start_error = Some(e.clone());
                self.start_failures = self.start_failures.saturating_add(1);
                let backoff = [5u64, 10, 20, 40, 60]
                    [(self.start_failures as usize - 1).min(4)];
                self.next_start_retry =
                    Some(Instant::now() + Duration::from_secs(backoff));
            }
        }
    }
    pub fn clear_version_cache(&mut self) {
        // The hot-apply capability verdict is a version judgment too:
        // after a core update (even to the same bin path) it must be
        // re-probed, or adaptive paths stay held at the old tier
        // forever with a stale "upgrade to 313+" prompt.
        self.hot_capable = None;
        // Drop cached versions and refresh in the background right
        // away (post core-update), so the next status poll already
        // shows the new binary's version.
        let (targets, bins) = {
            let mut g = lock(&self.probe_cache);
            g.versions.clear();
            // Invalidate any in-flight version probe (it may be
            // reading the old binary) and free its claim; node
            // freshness is untouched.
            g.gen_versions += 1;
            g.refreshing_versions = None;
            (g.targets.clone(), g.bins.clone())
        };
        if !bins.is_empty() {
            spawn_probe_refresh(self.probe_cache.clone(), targets, bins);
        }
    }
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
    /// `include_dead`: also (re)start nodes whose process is not
    /// running — core-update rollback must revive nodes the new binary
    /// killed, which the running-only restart would skip. Sleeping
    /// nodes are still left asleep either way.
    pub fn restart_running_yamabiko(&mut self, state: &AppState,
                                    include_dead: bool)
        -> Result<(), String>
    {
        if self.stopped { return Ok(()); }
        // Render before touching any process: restarting first and
        // rendering later (or never, when the node set is unchanged)
        // half-commits -- processes come back on the stale on-disk
        // toml while spawned_hash is stamped with a config_hash that
        // may not match what they actually loaded, and a render
        // failure after the kill leaves nodes down for nothing.
        self.render_yamabiko_configs(state)?;
        // Realign next: zip() below pairs processes with endpoints
        // positionally, so a node set changed outside the panel would
        // restart the wrong process with another node's config.
        let eps0 = tsubasa_endpoints(state);
        if self.yamabiko_ids
            != eps0.iter().map(|e| e.node_id.clone()).collect::<Vec<_>>() {
            self.sync_yamabiko(state)?;
        }
        let mut errors = Vec::new();
        let mut restarted: Vec<usize> = Vec::new();
        let eps = tsubasa_endpoints(state);
        for (i, (proc, ep)) in self.yamabiko.iter_mut().zip(&eps).enumerate() {
            if !proc.running()
                && !(include_dead && !self.sleeping.contains(&ep.node_id)) {
                continue;
            }
            proc.stop();
            let cfg = self.dir.join("yamabiko").join(format!("{}.toml", ep.node_id));
            match Self::spawn_yamabiko(proc, state, &cfg) {
                Ok(()) => {
                    restarted.push(i);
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
                    errors.push(format!("{}: {e}", ep.name));
                    proc.last_error = Some(e);
                    self.sleeping.remove(&ep.node_id); // was awake; rollback/wake must retry it
                    self.spawned_hashes.remove(&ep.node_id);
                }
            }
        }
        // spawn() only proves exec succeeded; a binary that prints its
        // version but exits on the config would report a successful
        // core update and never roll back. Give restarted processes a
        // moment and verify they are still alive.
        if !restarted.is_empty() {
            std::thread::sleep(Duration::from_millis(700));
            for i in restarted {
                let ep = &eps[i];
                if !self.yamabiko[i].running() {
                    let e = self.yamabiko[i].last_error.clone()
                        .unwrap_or_else(|| "进程启动后立即退出".into());
                    errors.push(format!("{}: {e}", ep.name));
                    self.sleeping.remove(&ep.node_id); // was awake; rollback/wake must retry it
                    self.spawned_hashes.remove(&ep.node_id);
                }
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
    }
    pub fn concord_config_path(&self) -> PathBuf { self.dir.join("concord.yaml") }
    pub fn concord_home(&self) -> PathBuf { self.dir.join("concord-home") }

    /// Write generated configs; validate with `concord -t` when the binary exists.
    pub fn render_all(&mut self, state: &AppState) -> Result<Value, String> {
        std::fs::create_dir_all(self.concord_home()).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        // Sweep stale check-temp files from a crashed render (they
        // contain the same secrets as concord.yaml). Age-gated: a
        // fresh one may be a concurrent render's in-flight temp.
        sweep_stale_temps(&self.dir, |name|
            name.starts_with(".concord.check-") && name.ends_with(".yaml"));
        let yaml = render_concord_yaml(state)?;
        // Validate-then-swap: concord.yaml embeds node passwords and
        // the controller secret. Write 0600 temp (same dir, .yaml
        // name so relative paths resolve as for the real file),
        // concord -t it, and only then rename over the live config;
        // a failed check leaves the previous config untouched.
        let tmp = write_secret_tmp(&self.dir, ".concord.check.yaml", &yaml)?;
        let mut validation = json!({"concordCheck": "skipped (binary not found)"});
        if std::path::Path::new(&state.settings.concord_bin).exists() {
            // Exec failure / timeout / validation failure all keep
            // the previous config: only a validator that actually ran
            // and passed lets the new config replace the live one.
            // (Binary absent entirely = first install, check skipped.)
            match run_concord_check(&state.settings.concord_bin, &tmp,
                                    Duration::from_secs(20)) {
                Ok((true, stdout, _)) => {
                    validation = json!({"concordCheck": stdout.trim().to_string(),
                        "concordCheckOk": true});
                }
                Ok((false, stdout, stderr)) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(format!("concord -t 校验失败: {stdout} {stderr}"));
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(format!("{e}（保留旧配置）"));
                }
            }
        }
        commit_secret_tmp(&tmp, &self.concord_config_path())?;
        self.render_yamabiko_configs(state)?;
        Ok(validation)
    }
    /// Yamabiko tomls only (wake path: no concord -t, no YAML rewrite).
    fn render_yamabiko_configs(&mut self, state: &AppState) -> Result<(), String> {
        let eps = tsubasa_endpoints(state);
        let ydir = self.dir.join("yamabiko");
        std::fs::create_dir_all(&ydir).map_err(|e| e.to_string())?;
        // Holds node passwords (tomls) and control sockets: 0700.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&ydir,
                std::fs::Permissions::from_mode(0o700));
        }
        // Two-phase: write every toml first, commit rendered_paths /
        // config_hashes only when the whole batch succeeded. Updating
        // metadata per node meant a later node's write failure left
        // earlier nodes marked rendered at the new paths while their
        // processes still ran the old config, and adaptive drift
        // detection then never retried.
        let mut pending: Vec<(String, u8, u64)> = Vec::new();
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
            // Incremental: one node's tier switch re-renders every
            // toml; unchanged content must not rewrite the file
            // (flash wear + mtime churn on small hosts). Mode is
            // still enforced: a looser pre-existing file rewrites.
            let unchanged = std::fs::read_to_string(&path)
                .map(|old| old == toml).unwrap_or(false);
            #[cfg(unix)]
            let mode_ok = {
                use std::os::unix::fs::PermissionsExt;
                // symlink_metadata: a same-content symlink (or a
                // setuid 04600 file) must rewrite into a plain 0600
                // file, not be preserved by the skip.
                std::fs::symlink_metadata(&path)
                    .map(|m| m.file_type().is_file()
                        && m.permissions().mode() & 0o7777 == 0o600)
                    .unwrap_or(false)
            };
            #[cfg(not(unix))]
            let mode_ok = true;
            if !unchanged || !mode_ok {
                // Atomic 0600 replace: toml contains the node password.
                write_secret_atomic(&path, &toml)?;
            }
            let hash = {
                use std::collections::hash_map::DefaultHasher;
                use std::hash::{Hash, Hasher};
                let mut h = DefaultHasher::new(); toml.hash(&mut h); h.finish()
            };
            pending.push((ep.node_id.clone(),
                          node.advanced.paths.unwrap_or(4), hash));
        }
        for (id, paths, hash) in pending {
            self.rendered_paths.insert(id.clone(), paths);
            self.config_hashes.insert(id, hash);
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
        // Stale atomic-write temps from a crashed render (age-gated,
        // same as the concord check-temps).
        sweep_stale_temps(&ydir, |name| name.starts_with('.')
            && name.contains(".toml-") && name.ends_with(".tmp"));
        Ok(())
    }

    pub fn start_all(&mut self, state: &AppState) -> Result<Value, String> {
        // Desired-running first: if render/spawn fails (DNS down,
        // transient config), stopped stays false and the watchdog
        // retries with backoff. Previously stopped=true initial
        // value survived a failed first start and watchdog read it
        // as manual stop, never retrying.
        self.stopped = false;
        let result = (|| -> Result<Value, String> {
            let validation = self.render_all(state)?;
            // yamabiko first: Concord groups may select a tsubasa
            // outbound immediately.
            self.sync_yamabiko(state)?;
            if !self.concord.running() {
                self.concord.spawn(&state.settings.concord_bin, &[
                    "run".into(), "-c".into(),
                    self.concord_config_path().to_string_lossy().into_owned(),
                    "-d".into(),
                    self.concord_home().to_string_lossy().into_owned(),
                ], &[])?;
                // spawn() only proves exec succeeded. A Concord that
                // exits instantly (bad profile, port taken) must be
                // a start failure here, or note_start_result clears
                // lastStartError/backoff and the watchdog never
                // retries a router that is actually down.
                std::thread::sleep(Duration::from_millis(700));
                if !self.concord.running() {
                    return Err(format!("Concord 启动后立即退出: {}",
                        self.concord.last_error.clone()
                            .unwrap_or_else(|| "进程退出".into())));
                }
            }
            Ok(validation)
        })();
        self.note_start_result(&result);
        result
    }
    /// Restart only Concord (e.g. controller bind address changed; SIGHUP
    /// reload cannot be relied on to rebind the controller listener).
    pub fn restart_concord(&mut self, state: &AppState) -> Result<Value, String> {
        let validation = self.render_all(state)?;
        if self.stopped {
            // Explicit stop is sticky (same as reload): a settings
            // edit (controller bind) only re-renders, it must not
            // resurrect cores the user stopped.
            return Ok(validation);
        }
        self.sync_yamabiko(state)?;
        self.concord.stop();
        self.concord.spawn(&state.settings.concord_bin, &[
            "run".into(), "-c".into(), self.concord_config_path().to_string_lossy().into_owned(),
            "-d".into(), self.concord_home().to_string_lossy().into_owned(),
        ], &[])?;
        // Same instant-exit trap as yamabiko: a new Concord that dies
        // on startup must fail here so core update rolls back.
        std::thread::sleep(Duration::from_millis(700));
        if !self.concord.running() {
            return Err(format!("Concord 启动后立即退出: {}",
                self.concord.last_error.clone().unwrap_or_default()));
        }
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
            self.config_hashes.retain(|id, _| self.yamabiko_ids.contains(id));
            self.rendered_paths.retain(|id, _| self.yamabiko_ids.contains(id));
            self.idle_since.retain(|id, _| self.yamabiko_ids.contains(id));
            self.adaptive_prev.retain(|id, _| self.yamabiko_ids.contains(id));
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
        // Processes spawned by this sync, liveness-checked together
        // after the loop (one 700ms wait, not one per node).
        let mut spawned: Vec<usize> = Vec::new();
        for (idx, (proc, ep)) in self.yamabiko.iter_mut().zip(&eps).enumerate() {
            if let Some(e) = wake_errors.get(&ep.node_id) {
                // No wake listener -> sleeping would be unrecoverable
                // (e.g. an orphaned old yamabiko still holds the port
                // after upgrade). Keep yamabiko resident instead --
                // but a wake-bind failure must not skip applying a
                // diverged config to the resident process below.
                proc.last_error = Some(e.clone());
            }
            // We stopped a running process to apply its new config:
            // the sleep/fresh checks below must not park it instead
            // of respawning (spawned_hash may be cleared, which the
            // fresh-node check would misread as never-started).
            let mut restarting = false;
            if proc.running() {
                // Stale sleeping flag (slow bind after wake timeout):
                // a running yamabiko is awake by definition.
                self.sleeping.remove(&ep.node_id);
                // Config diverged from what this process loaded
                // (node edit / adaptive switch / cleared spawned
                // hash after a rejected hot-apply): hot-apply via
                // the 313 control socket when yamabiko confirms
                // nothing waits for a restart. Live connections
                // survive a hot-apply; only no-socket / restart-
                // required outcomes fall back to a restart.
                if config_diverged(self.config_hashes.get(&ep.node_id),
                                   self.spawned_hashes.get(&ep.node_id)) {
                    match hot_apply_yamabiko_config(&self.dir, &ep.node_id) {
                        Ok(()) => {
                            eprintln!("[cores] yamabiko {} 配置热调生效不重启",
                                      ep.name);
                            proc.logs.push(format!(
                                "[cores] {} 配置热调生效（连接不断）", ep.name));
                            match self.config_hashes.get(&ep.node_id) {
                                Some(h) => { self.spawned_hashes
                                    .insert(ep.node_id.clone(), *h); }
                                None => { self.spawned_hashes
                                    .remove(&ep.node_id); }
                            }
                            self.render_err_logged.remove(&ep.node_id);
                            if let Some(ad) = self.adaptive.get_mut(&ep.node_id) {
                                ad.hot_unavailable = false;
                                ad.rejected_until = None;
                            }
                            continue;
                        }
                        Err(e) if e.is_invalid() => {
                            // Rejected config: keep the healthy old
                            // process (restarting would spawn into
                            // the same bad config and kill live
                            // connections) and surface the error.
                            // Stamp spawned_hash as attempted (like
                            // the unavailable branch): clearing it
                            // made adaptive_tick see divergence and
                            // re-POST the same bad config every 10s.
                            // A fixing edit changes the hash and
                            // re-triggers reconciliation.
                            let msg = e.message().to_string();
                            if self.render_err_logged.get(&ep.node_id)
                                != Some(&msg) {
                                eprintln!("[cores] yamabiko {} 配置被拒，保留旧进程: {msg}",
                                          ep.name);
                                proc.logs.push(format!(
                                    "[cores] {} 配置被拒，保留旧进程: {msg}",
                                    ep.name));
                                self.render_err_logged
                                    .insert(ep.node_id.clone(), msg.clone());
                            }
                            proc.last_error = Some(match wake_errors.get(&ep.node_id) {
                                Some(w) => combine_errors(w, &msg),
                                None => msg,
                            });
                            match self.config_hashes.get(&ep.node_id) {
                                Some(h) => { self.spawned_hashes
                                    .insert(ep.node_id.clone(), *h); }
                                None => { self.spawned_hashes
                                    .remove(&ep.node_id); }
                            }
                            continue;
                        }
                        Err(e) if matches!(e, HotApplyError::Unavailable(_)) => {
                            // No control socket (old kernel): hold
                            // the running process and its paths.
                            // Restarting to apply a tier/config
                            // change is exactly what hot-apply
                            // replaced; the edit lands on next wake
                            // or after upgrading yamabiko to 313+.
                            let msg = format!(
                                "内核不支持热调，保持当前配置运行（升级 yamabiko 到 313+ 后生效）: {e}");
                            if self.render_err_logged.get(&ep.node_id)
                                != Some(&msg) {
                                eprintln!("[cores] yamabiko {} {msg}", ep.name);
                                proc.logs.push(format!(
                                    "[cores] {} {msg}", ep.name));
                                self.render_err_logged
                                    .insert(ep.node_id.clone(), msg.clone());
                            }
                            proc.last_error = Some(msg);
                            if let Some(ad) = self.adaptive.get_mut(&ep.node_id) {
                                ad.hot_unavailable = true;
                            }
                            // Stamp as attempted: retrying sync every
                            // tick would hot-apply-fail forever; a
                            // further edit changes the hash and
                            // re-triggers reconciliation.
                            match self.config_hashes.get(&ep.node_id) {
                                Some(h) => { self.spawned_hashes
                                    .insert(ep.node_id.clone(), *h); }
                                None => { self.spawned_hashes
                                    .remove(&ep.node_id); }
                            }
                            continue;
                        }
                        Err(e) => {
                            // Restart-required field on a hot-capable
                            // kernel (listen/password/...): a config
                            // edit, not a tier switch -- restart to
                            // apply it.
                            eprintln!("[cores] yamabiko {} 配置需重启生效: {e}",
                                      ep.name);
                            proc.stop();
                            restarting = true;
                        }
                    }
                } else { continue; }
            }
            if !restarting && sleep_enabled
                && self.wake_listeners.contains_key(&ep.node_id)
                && self.sleeping.contains(&ep.node_id) {
                continue; // already sleeping; traffic wakes it
            }
            if !restarting && sleep_enabled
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
                    spawned.push(idx);
                    self.sleeping.remove(&ep.node_id);
                    if let Some(h) = self.config_hashes.get(&ep.node_id) {
                        self.spawned_hashes.insert(ep.node_id.clone(), *h);
                    }
                }
                Err(e) => {
                    proc.last_error = Some(e.clone());
                    eprintln!("[cores] yamabiko {} spawn failed: {e}", ep.name);
                    self.sleeping.insert(ep.node_id.clone());
                    self.spawned_hashes.remove(&ep.node_id);
                }
            }
            if let Some(e) = wake_errors.get(&ep.node_id) {
                // Keep the wake error visible without hiding a spawn
                // error behind it (spawn() clears last_error).
                proc.last_error = Some(match &proc.last_error {
                    Some(prev) => combine_errors(e, prev),
                    None => e.clone(),
                });
            }
        }
        // spawn() only proves exec succeeded: a yamabiko that exits
        // instantly on its config must not stay registered as
        // running with spawned_hash stamped. Mark it sleeping with
        // the exit error and clear spawned_hash so wake/adaptive
        // reconciliation retries instead of trusting a dead process.
        if !spawned.is_empty() {
            std::thread::sleep(Duration::from_millis(700));
            for idx in spawned {
                let ep = &eps[idx];
                if !self.yamabiko[idx].running() {
                    let exit = self.yamabiko[idx].last_error.clone()
                        .unwrap_or_else(|| "进程启动后立即退出".into());
                    let msg = match wake_errors.get(&ep.node_id) {
                        Some(w) => combine_errors(w, &exit),
                        None => exit,
                    };
                    eprintln!("[cores] yamabiko {} 启动后立即退出: {msg}", ep.name);
                    self.yamabiko[idx].logs.push(format!(
                        "[cores] {} 启动后立即退出: {msg}", ep.name));
                    self.yamabiko[idx].last_error = Some(msg);
                    self.sleeping.insert(ep.node_id.clone());
                    self.spawned_hashes.remove(&ep.node_id);
                }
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
        let Some(ep) = eps.iter().find(|e| e.node_id == node_id)
            else { return Err("节点不存在".into()) };
        // Index into the process table by id, not by endpoint
        // position: after a sync rebuild the two orders agree, but
        // never let a stale index wake/stop another node's process.
        let Some(i) = self.yamabiko_ids.iter().position(|id| id == node_id)
            else { return Err("节点不存在".into()) };
        self.idle_since.remove(node_id);
        if self.yamabiko.get_mut(i).map(|p| p.running()).unwrap_or(false) {
            self.sleeping.remove(node_id);
            // Reconcile divergence before declaring the node ready:
            // a running process on a stale config (edit landed while
            // it was up, earlier hot-apply rejected) must get the
            // new config hot-applied / restarted here, not serve
            // traffic on the old one forever. Render first so the
            // hash reflects current state; on render/sync failure
            // the old process keeps serving and the error stays
            // visible in last_error instead of dropping the wake.
            match self.render_yamabiko_configs(state) {
                Ok(()) => {
                    if config_diverged(self.config_hashes.get(node_id),
                                       self.spawned_hashes.get(node_id)) {
                        if let Err(e) = self.sync_yamabiko(state) {
                            eprintln!("[cores] yamabiko {} 分叉对账失败，保留旧进程: {e}",
                                      ep.name);
                            if let Some(proc) = self.yamabiko.get_mut(i) {
                                proc.last_error = Some(format!(
                                    "配置对账失败，保留旧进程: {e}"));
                            }
                        }
                    }
                }
                Err(e) => {
                    eprintln!("[cores] yamabiko {} 渲染失败，保留旧进程: {e}",
                              ep.name);
                    if let Some(proc) = self.yamabiko.get_mut(i) {
                        proc.last_error = Some(format!(
                            "渲染 yamabiko 配置失败，保留旧进程: {e}"));
                    }
                }
            }
            if self.yamabiko.get_mut(i).map(|p| p.running()).unwrap_or(false) {
                // Spawned but not yet bound (adaptive restart window):
                // wait for the SOCKS port instead of dropping the conn.
                let deadline = Instant::now() + Duration::from_secs(10);
                while Instant::now() < deadline {
                    if TcpStream::connect_timeout(
                        &std::net::SocketAddr::from(([127, 0, 0, 1], ep.internal_socks_port)),
                        Duration::from_millis(200)).is_ok() {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                return Err("yamabiko SOCKS 端口未就绪".into());
            }
            // Reconciliation restarted it and the new process died
            // (sync marked it sleeping): fall through to the wake
            // spawn below for one immediate retry at busy paths.
        }
        // Wake at the idle tier (usually 1 path): a connectivity
        // check must not pull up every path. Sustained bandwidth
        // hot-applies more paths on demand. Old kernels without
        // hot-apply wake at the configured paths and simply hold
        // them -- tier switches never restart yamabiko anymore.
        if state.settings.adaptive_paths {
            let configured = if state.settings.adaptive_busy_paths > 0 {
                state.settings.adaptive_busy_paths
            } else {
                state.tsubasa_nodes.iter().find(|n| n.id == node_id)
                    .and_then(|n| n.advanced.paths).unwrap_or(4)
            };
            let hot = self.yamabiko_hot_capable(state);
            let start = if hot {
                state.settings.adaptive_idle_paths.min(configured)
            } else { configured };
            let ad = self.adaptive.entry(node_id.to_string())
                .or_insert_with(|| AdaptivePaths::new(configured));
            ad.configured = configured;
            ad.current = start;
            ad.target = start;
            ad.hot_unavailable = !hot;
            ad.low_since = None; ad.high_since = None; ad.defer_since = None;
            ad.note_change(Instant::now(), format!(
                "唤醒启动 {} 条（{}）", start,
                if hot { "热调按需升档" } else { "内核不支持热调，保持配置条数" }));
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
            if TcpStream::connect_timeout(
                    &std::net::SocketAddr::from(([127, 0, 0, 1], ep.internal_socks_port)),
                    Duration::from_millis(200)).is_ok() {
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
    pub fn adaptive_tick(&mut self, state: &AppState) {
        if self.stopped { return; }
        let eps = tsubasa_endpoints(state);
        let aligned = self.yamabiko_ids
            == eps.iter().map(|e| e.node_id.clone()).collect::<Vec<_>>();
        // A running node whose rendered config diverged from what it
        // loaded (edit outside reload, rejected hot-apply cleared
        // spawned_hash) reconciles via sync; sleeping nodes are
        // excluded -- they pick the config up on wake, and syncing
        // them every tick would re-render forever without progress.
        let diverged_running = aligned && eps.iter().enumerate().any(|(i, ep)|
            self.yamabiko.get_mut(i).map(|p| p.running()).unwrap_or(false)
                && config_diverged(self.config_hashes.get(&ep.node_id),
                                   self.spawned_hashes.get(&ep.node_id)));
        if !aligned
            // Retry wake listeners that failed to bind earlier
            // (port freed since): otherwise the node is dead forever.
            || eps.iter().any(|e| !self.wake_listeners.contains_key(&e.node_id))
            || diverged_running {
            // On render/sync failure keep the old processes and retry
            // next tick: syncing against stale/missing tomls (or with
            // a misaligned process table) stops/spawns wrong nodes.
            if let Err(e) = self.render_yamabiko_configs(state)
                .and_then(|()| self.sync_yamabiko(state)) {
                eprintln!("[adaptive] render/sync failed, retry next tick: {e}");
                return;
            }
        }
        if self.yamabiko_ids
            != eps.iter().map(|e| e.node_id.clone()).collect::<Vec<_>>() {
            return; // never index the process table by endpoint position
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
                tier_bps: std::array::from_fn(|i| st.adaptive_tiers_kbps()[i]
                    as u64 * 1024),
                cooldown_secs: st.adaptive_cooldown_secs as u64,
            };
            // Idle reclaim supersedes adaptive paths.
            let sleep_mins = state.settings.yamabiko_idle_sleep_mins;
            let wake_active = self.wake_listeners.get(&ep.node_id)
                .map(|w| w.active_conns.load(Ordering::Relaxed)).unwrap_or(0);
            // Rate from the wake listener's byte counter (both
            // directions): Concord /connections totals shrink as
            // connections close, which made delta rates stick at 0.
            // Connection count is display-only now (tiers are
            // rate-driven), so the watchdog no longer fetches
            // Concord /connections every 10s.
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
            let connections = wake_active;
            // Fresh-connection guard: a conn started <20s ago may not
            // have registered bytes yet; defer switch/sleep one tick.
            // Persistent idle conns and probes do NOT protect.
            let protected = self.wake_listeners.get(&ep.node_id)
                .map(|w| lock(&w.conn_starts).iter()
                    .any(|t| now.duration_since(*t).as_secs() < 20))
                .unwrap_or(false);
            // Sustained-low-rate clock for idle reclaim.
            if rate >= ADAPTIVE_LOW_BPS {
                self.idle_since.remove(&ep.node_id);
            } else {
                self.idle_since.entry(ep.node_id.clone()).or_insert(now);
            }
            if sleep_mins == 0 && self.sleeping.contains(&ep.node_id) {
                if let Err(e) = self.ensure_yamabiko(state, &ep.node_id) {
                    if self.render_err_logged.get(&ep.node_id) != Some(&e) {
                        eprintln!("[idle-reclaim] {} wake failed, retry: {e}", ep.name);
                        self.render_err_logged.insert(ep.node_id.clone(), e);
                    }
                }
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
                if let Some(ad) = self.adaptive.get_mut(&ep.node_id) {
                    ad.note_change(now, format!(
                        "空闲回收睡眠（低流量 {} 分钟，采样 {} KiB/s）",
                        sleep_mins, rate / 1024));
                }
                continue;
            }
            // paths only exists in UDP mode and is ignored by raw TOML;
            // restarting those nodes would be pure disruption.
            let raw = node.advanced.raw_toml.as_deref()
                .map(|r| !r.trim().is_empty()).unwrap_or(false);
            if raw || node.transport == "tcp" || node.transport == "faketcp" {
                continue;
            }
            // Refresh the capability verdict for the current bin
            // (cached per bin path, re-probed after core updates):
            // a node held on an old kernel must resume adaptive
            // switching once yamabiko is upgraded to 313+, without
            // waiting for a sleep/wake cycle to re-learn it.
            let prev_bin = self.hot_capable.as_ref().map(|(b, _)| b.clone());
            let hot = self.yamabiko_hot_capable(state);
            let ad = self.adaptive.entry(ep.node_id.clone())
                .or_insert_with(|| AdaptivePaths::new(configured));
            if ad.configured != configured && ad.current == ad.configured {
                ad.current = configured; // follow edited busy paths
            }
            // Only a bin change (or a not-capable verdict) resets the
            // flag: overwriting it every tick from the version cache
            // erased a socket-missing verdict learned from a failed
            // hot-apply and re-POSTed on a timer forever.
            if !hot || prev_bin.as_deref() != Some(state.settings.yamabiko_bin.as_str()) {
                ad.hot_unavailable = !hot;
            }
            let old_paths = self.rendered_paths.get(&ep.node_id)
                .copied().unwrap_or(ad.current);
            // What the running process actually has: on a failed
            // apply, current must revert to THIS, not old_paths --
            // with adaptive off, rendered_paths is the node config
            // (e.g. 4) while the process still runs the old tier
            // (1), and reverting to rendered falsely reported 4.
            let prev_current = ad.current;
            let switched = ad.tick_cfg(now, rate, connections,
                                       state.settings.adaptive_paths, &cfg, protected);
            // Also apply when current drifted from what is rendered
            // (busy-paths edited, idle-paths raised to busy, ...).
            let drifted = !ad.hot_unavailable
                && self.rendered_paths.get(&ep.node_id)
                .map(|r| *r != ad.current).unwrap_or(false)
                && self.yamabiko.get_mut(i).map(|p| p.running()).unwrap_or(false);
            if (switched.is_some() || drifted)
                && ad.rejected_until.map(|t| now < t).unwrap_or(false) {
                // Same config was just rejected; hold the old tier
                // until the backoff expires instead of render+POST
                // every 10s tick.
                ad.current = prev_current;
                ad.reason = format!(
                    "配置被 yamabiko 拒绝，保持 {} 条（稍后重试）", prev_current);
                continue;
            }
            if switched.is_some() || drifted {
                let new_paths = ad.current;
                let reason = ad.reason.clone();
                let spawned_before = self.spawned_hashes.get(&ep.node_id).copied();
                // Render first: on failure keep the running process
                // on its old config and retry next tick (rendered_paths
                // still differs from ad.current, so drift re-fires).
                if let Err(e) = self.render_yamabiko_configs(state) {
                    if self.render_err_logged.get(&ep.node_id) != Some(&e) {
                        eprintln!("[adaptive-paths] {} render failed, keep running: {e}",
                            ep.name);
                        if let Some(proc) = self.yamabiko.get_mut(i) {
                            proc.logs.push(format!(
                                "[adaptive-paths] {} 渲染配置失败，保留旧进程: {e}", ep.name));
                            proc.last_error = Some(format!("渲染 yamabiko 配置失败: {e}"));
                        }
                        self.render_err_logged.insert(ep.node_id.clone(), e);
                    }
                    continue;
                }
                self.render_err_logged.remove(&ep.node_id);
                let running = self.yamabiko.get_mut(i)
                    .map(|p| p.running()).unwrap_or(false);
                if !running {
                    // Next spawn picks the rendered paths up.
                    continue;
                }
                // Tier switches are hot-apply only. Restarting
                // yamabiko to change paths dropped live connections;
                // a kernel without the control socket simply holds
                // its current paths until upgraded to 313+.
                match hot_apply_yamabiko_config(&self.dir, &ep.node_id) {
                    Ok(()) => {
                        let msg = format!(
                            "[adaptive-paths] {} paths -> {} 热调生效不重启 ({})",
                            ep.name, new_paths, reason);
                        eprintln!("{msg}");
                        if let Some(proc) = self.yamabiko.get_mut(i) {
                            proc.logs.push(msg);
                        }
                        if let Some(ad) = self.adaptive.get_mut(&ep.node_id) {
                            ad.hot_unavailable = false;
                        }
                        match self.config_hashes.get(&ep.node_id) {
                            Some(h) => { self.spawned_hashes
                                .insert(ep.node_id.clone(), *h); }
                            None => { self.spawned_hashes
                                .remove(&ep.node_id); }
                        }
                    }
                    Err(e) => {
                        let invalid = e.is_invalid();
                        let msg = e.message().to_string();
                        // Hold the old tier: revert current and the
                        // rendered toml so nothing diverges and no
                        // restart is ever triggered for a tier switch.
                        if let Some(ad) = self.adaptive.get_mut(&ep.node_id) {
                            ad.current = prev_current;
                            ad.target = new_paths;
                            if invalid {
                                ad.rejected_until = Some(
                                    now + Duration::from_secs(60));
                            } else { ad.hot_unavailable = true; }
                            ad.reason = if invalid {
                                format!("配置被 yamabiko 拒绝，保持 {} 条: {msg}",
                                    prev_current)
                            } else {
                                format!("内核不支持热调，保持 {} 条（升级 yamabiko 到 313+ 后自动升降档）",
                                    prev_current)
                            };
                            ad.note_change(now, ad.reason.clone());
                        }
                        let _ = self.render_yamabiko_configs(state);
                        match spawned_before {
                            Some(h) => { self.spawned_hashes
                                .insert(ep.node_id.clone(), h); }
                            None => { self.spawned_hashes
                                .remove(&ep.node_id); }
                        }
                        if self.render_err_logged.get(&ep.node_id) != Some(&msg) {
                            eprintln!("[adaptive-paths] {} 热调未生效，保持 {} 条: {msg}",
                                      ep.name, old_paths);
                            if let Some(proc) = self.yamabiko.get_mut(i) {
                                proc.logs.push(format!(
                                    "[adaptive-paths] {} 热调未生效，保持 {} 条: {msg}",
                                    ep.name, old_paths));
                            }
                            self.render_err_logged
                                .insert(ep.node_id.clone(), msg.clone());
                        }
                        if let Some(proc) = self.yamabiko.get_mut(i) {
                            proc.last_error = Some(msg);
                        }
                    }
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
        self.next_start_retry = None;
        self.start_failures = 0;
        // A deliberate stop is not a start failure: the stale error
        // must not linger in status as if the router were broken.
        self.last_start_error = None;
        self.concord.stop();
        for p in &mut self.yamabiko { p.stop(); }
        // Otherwise wake listeners would resurrect yamabiko after stop.
        for (_, wl) in self.wake_listeners.drain() { wl.shutdown(); }
        self.sleeping.clear();
        self.spawned_hashes.clear();
        // Stale idle/adaptive clocks must not fire on the first tick
        // after an immediate start (stop+start restart): idle_since
        // from before the stop would sleep fresh nodes at once, and
        // adaptive_prev compares against dead listeners' counters.
        self.idle_since.clear();
        self.adaptive_prev.clear();
        for ad in self.adaptive.values_mut() { ad.reset_timers(); }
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
            {
                // A failed SIGHUP (process died between the running
                // check and the signal, kill missing) means Concord
                // never saw the new profile; reporting success here
                // left the panel believing the edit was live.
                let pid = self.concord.pid()
                    .ok_or("Concord 运行中但无 pid，无法 SIGHUP 重载")?;
                sighup(pid)?;
            }
        } else {
            // Desired-running (not stopped, checked above) but
            // Concord is down -- it died, or a previous start
            // failed. A reload is the user's explicit apply action,
            // so try to start it directly instead of gating on
            // auto_start_cores (that setting governs boot, and
            // gating here left a desired-running router down with
            // only yamabiko synced).
            self.start_all(state)?;
        }
        Ok(validation)
    }
    pub fn status_json(&mut self, state: &AppState) -> Value {
        // Snapshot-only under the cores lock: control/metrics/version
        // probes run in a single-flight background thread and land in
        // probe_cache; this serves the last snapshot (<= ~1s stale)
        // instead of stalling wake/watchdog behind 700ms probes.
        let eps = tsubasa_endpoints(state);
        let aligned = self.yamabiko_ids
            == eps.iter().map(|e| e.node_id.clone()).collect::<Vec<_>>();
        struct Snap { proc: Option<Value>, adaptive: Value, sleeping: bool,
                      running: bool, current: u8, wake_active: usize,
                      target: Option<ProbeTarget> }
        let mut snaps = Vec::new();
        for (i, ep) in eps.iter().enumerate() {
            // Node set changed outside panel (SSH menu) and not yet
            // synced: don't attribute another node's process.
            let proc = if aligned {
                self.yamabiko.get_mut(i).map(|p| p.status_json())
            } else { None };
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
            // Only running nodes are probed: sleeping/dead nodes have
            // nothing answering, probing them just burns timeouts.
            let target = running.then(|| ProbeTarget {
                key: format!("{}|{}|{}", ep.node_id, ep.control_port, ep.metrics_port),
                sock: self.dir.join("yamabiko").join(format!("{}.sock", ep.node_id)),
                control_port: ep.control_port, metrics_port: ep.metrics_port });
            snaps.push(Snap { proc, adaptive, sleeping, running, current,
                wake_active: self.wake_listeners.get(&ep.node_id)
                    .map(|w| w.active_conns.load(Ordering::Relaxed)).unwrap_or(0),
                target });
        }
        let targets: Vec<ProbeTarget> = snaps.iter()
            .filter_map(|s| s.target.clone()).collect();
        let bins = vec![state.settings.concord_bin.clone(),
                        state.settings.yamabiko_bin.clone()];
        let (cached_nodes, concord_version, yamabiko_version, stale) = {
            let g = lock(&self.probe_cache);
            (g.nodes.clone(),
             g.versions.get(&bins[0]).and_then(|(_, v)| v.clone()),
             g.versions.get(&bins[1]).and_then(|(_, v)| v.clone()),
             g.stale_nodes(&targets)
                 || !g.stale_version_bins(&bins).is_empty())
        };
        if stale {
            spawn_probe_refresh(self.probe_cache.clone(), targets, bins);
        }
        let mut nodes = Vec::new();
        for (ep, snap) in eps.iter().zip(snaps) {
            let (control, metrics) = snap.target.as_ref()
                .and_then(|t| cached_nodes.get(&t.key).cloned())
                .unwrap_or((Value::Null, Value::Null));
            let paths_detail = normalize_paths(&control, &metrics,
                snap.current, snap.running, snap.sleeping);
            nodes.push(json!({"nodeId": ep.node_id, "name": ep.name, "socksPort": ep.socks_port,
                "process": snap.proc, "metrics": metrics, "control": control,
                "adaptivePaths": snap.adaptive, "pathsDetail": paths_detail,
                "sleeping": snap.sleeping,
                "wakeActiveConns": snap.wake_active}));
        }
        let st = &state.settings;
        json!({"concord": self.concord.status_json(), "tsubasa": nodes,
            "desiredRunning": !self.stopped,
            "lastStartError": self.last_start_error,
            "effectiveSettings": {
                "adaptivePaths": st.adaptive_paths,
                "adaptiveIdlePaths": st.adaptive_idle_paths,
                "adaptiveBusyPaths": st.adaptive_busy_paths,
                "adaptiveIdleMins": st.adaptive_idle_mins,
                "adaptiveBusySecs": st.adaptive_busy_secs,
                "adaptiveBusyKbps": st.adaptive_busy_kbps,
                "adaptiveBusyConns": st.adaptive_busy_conns,
                "adaptivePathKbps": st.adaptive_path_kbps,
                "adaptivePathTiersKbps": st.adaptive_tiers_kbps(),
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

/// "yamabiko 313.34 (wire protocol 2; ...)" -> hot-apply capable
/// from 313 (control socket POST /config). Unparseable = not capable
/// (conservative: hold paths, never restart for a tier switch).
pub fn yamabiko_version_hot_capable(version: &str) -> bool {
    version.split(|c: char| !c.is_ascii_digit() && c != '.')
        .filter(|t| t.contains('.'))
        .find_map(|t| t.split('.').next()?.parse::<u32>().ok())
        .map(|major| major >= 313).unwrap_or(false)
}

pub fn core_version(bin: &str) -> Option<String> {
    if !std::path::Path::new(bin).exists() { return None; }
    // Concord uses --version, yamabiko -version; a wrong flag may still
    // exit with an error line, so only accept successful invocations.
    for flag in ["--version", "-version"] {
        // Bounded total: a hung binary (or one whose grandchild holds
        // the output pipe) must not wedge the version probe.
        let child = Command::new(bin).arg(flag)
            .stdin(Stdio::null())
            .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
        let Ok(mut c) = child else { continue };
        let out_rx = drain_pipe(c.stdout.take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>), 64 * 1024);
        let err_rx = drain_pipe(c.stderr.take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>), 64 * 1024);
        let deadline = Instant::now() + Duration::from_secs(2);
        let status = loop {
            match c.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => { let _ = c.kill(); let _ = c.wait(); break None; }
            }
        };
        if let Some(status) = status {
            if status.success() {
                let text = format!("{}{}",
                    String::from_utf8_lossy(&collect_pipe(out_rx)),
                    String::from_utf8_lossy(&collect_pipe(err_rx)));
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
    // Total deadline, not per-read: a peer trickling one byte per
    // read-timeout window must not wedge the caller (status probe)
    // forever. connect_timeout too: read/write timeouts alone don't
    // bound a connect to a squatter with a full accept queue.
    let deadline = Instant::now() + timeout;
    let left = |deadline: Instant| deadline
        .checked_duration_since(Instant::now())
        .filter(|d| *d >= Duration::from_millis(10))
        .ok_or_else(|| format!("连接 {addr} 超时"));
    let sock = std::net::ToSocketAddrs::to_socket_addrs(&addr)
        .map_err(|e| format!("解析 {addr} 失败: {e}"))?.next()
        .ok_or_else(|| format!("解析 {addr} 失败: 无地址"))?;
    let mut stream = TcpStream::connect_timeout(&sock, left(deadline)?)
        .map_err(|e| format!("连接 {addr} 失败: {e}"))?;
    stream.set_write_timeout(Some(left(deadline)?)).ok();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(t) = bearer { req.push_str(&format!("Authorization: Bearer {t}\r\n")); }
    if let Some(b) = body {
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    if let Some(b) = body { req.push_str(b); }
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    // Bytes, not read_to_string: a chunk boundary can split a UTF-8
    // char (Chinese node names), making the raw stream invalid UTF-8.
    let mut raw: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 16384];
    loop {
        stream.set_read_timeout(Some(left(deadline)?)).ok();
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if raw.len() > 16_777_216 { break; }
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    let (head, body) = split_http(&raw);
    let status: u16 = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    Ok((status, body))
}
/// Split an HTTP response into head text + decoded body text.
fn split_http(raw: &[u8]) -> (String, String) {
    let pos = raw.windows(4).position(|w| w == b"\r\n\r\n");
    let (head, body) = match pos {
        Some(i) => (&raw[..i], &raw[i + 4..]),
        None => (raw, &[][..]),
    };
    let head = String::from_utf8_lossy(head).into_owned();
    let body = if head.to_lowercase().contains("transfer-encoding: chunked") {
        decode_chunked(body)
    } else {
        String::from_utf8_lossy(body).into_owned()
    };
    (head, body)
}
fn decode_chunked(bytes: &[u8]) -> String {
    let mut out: Vec<u8> = Vec::new();
    let mut rest = bytes;
    loop {
        let Some(pos) = rest.windows(2).position(|w| w == b"\r\n") else { break };
        let line = String::from_utf8_lossy(&rest[..pos]);
        // Chunk extensions ("a; ext=1") are legal; parse size only.
        let size_str = line.trim().split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_str, 16) else { break };
        if size == 0 { break; }
        let after = &rest[pos + 2..];
        let take = size.min(after.len());
        out.extend_from_slice(&after[..take]);
        rest = &after[take..];
        if rest.starts_with(b"\r\n") { rest = &rest[2..]; }
    }
    String::from_utf8_lossy(&out).into_owned()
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

/// yamabiko /status probe shared by panel and SSH menu: 313 full
/// control plane is the Unix socket beside the config; TCP control
/// still answers /status read-only; 312- only has TCP.
pub fn probe_yamabiko_status(sock: &std::path::Path, control_port: u16,
                             timeout: Duration) -> Result<Value, String> {
    unix_get_json(sock, "/status", timeout).or_else(|sock_err| {
        http_get_json_timeout(&format!("127.0.0.1:{control_port}"),
                              "/status", None, timeout)
            .map_err(|tcp_err| format!("socket: {sock_err}; tcp: {tcp_err}"))
    })
}

/// HTTP over a Unix socket (yamabiko 313 control plane).
fn unix_http(sock: &std::path::Path, method: &str, path: &str,
             body: Option<&str>, timeout: Duration)
    -> Result<(u16, String), String>
{
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        // Total deadline like http_request_timeout: trickling peers
        // must not wedge the status probe past its round budget.
        let deadline = Instant::now() + timeout;
        let mut stream = UnixStream::connect(sock)
            .map_err(|e| format!("连接 {} 失败: {e}", sock.display()))?;
        stream.set_write_timeout(Some(timeout)).ok();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
        if let Some(b) = body {
            req.push_str(&format!(
                "Content-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n",
                b.len()));
        }
        req.push_str("\r\n");
        if let Some(b) = body { req.push_str(b); }
        stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
        let mut raw: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 16384];
        loop {
            let left = deadline.checked_duration_since(Instant::now())
                .filter(|d| *d >= Duration::from_millis(10))
                .ok_or_else(|| "unix socket 读取超时".to_string())?;
            stream.set_read_timeout(Some(left)).ok();
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    raw.extend_from_slice(&chunk[..n]);
                    // Cap: a wedged/malicious socket must not stream
                    // unbounded data into the status thread.
                    if raw.len() > 1_048_576 { break; }
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        let (head, body) = split_http(&raw);
        let status: u16 = head.split_whitespace().nth(1)
            .and_then(|s| s.parse().ok()).unwrap_or(0);
        return Ok((status, body));
    }
    #[cfg(not(unix))]
    Err("unix socket 不可用".into())
}
fn unix_get_json(sock: &std::path::Path, path: &str, timeout: Duration)
    -> Result<Value, String>
{
    let (status, body) = unix_http(sock, "GET", path, None, timeout)?;
    if status >= 400 { return Err(format!("HTTP {status}: {body}")); }
    serde_json::from_str(&body).map_err(|e| format!("JSON 解析失败: {e}"))
}

/// Why a hot-apply did not take. The distinction decides whether
/// the caller may restart the process:
/// - `Invalid`: yamabiko rejected the new config (POST /config 400)
///   or the rendered file is unreadable. Restarting would kill the
///   healthy old process and spawn one that exits on the same bad
///   config, so the caller keeps the old process, surfaces the
///   error and clears spawned_hash so reconciliation retries once
///   the config is fixed.
/// - `RestartNeeded`: saved, but some setting only takes effect on
///   restart (or the reply/status shape cannot confirm otherwise).
/// - `Unavailable`: no control socket (<=312) or it did not answer;
///   the only way to apply the saved config is a restart.
#[derive(Debug)]
pub enum HotApplyError {
    Invalid(String),
    RestartNeeded(String),
    Unavailable(String),
}
impl HotApplyError {
    pub fn message(&self) -> &str {
        match self {
            HotApplyError::Invalid(m)
            | HotApplyError::RestartNeeded(m)
            | HotApplyError::Unavailable(m) => m,
        }
    }
    pub fn is_invalid(&self) -> bool {
        matches!(self, HotApplyError::Invalid(_))
    }
}
impl std::fmt::Display for HotApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}
impl std::error::Error for HotApplyError {}

#[derive(Clone, Copy, PartialEq, Debug)]
enum PostOutcome { InEffect, RestartRequired, Unknown }
/// Judge a POST /config reply by its suffix ("saved N bytes: in
/// effect" vs "...: restart required: socks-listen"). A restart
/// mention anywhere after the save confirmation wins over a partial
/// "in effect" (some settings live, some pending); explicit
/// negations ("no restart required") do not count.
fn classify_post_response(resp: &str) -> PostOutcome {
    let lower = resp.to_lowercase();
    let cleaned = lower
        .replace("no restart required", "")
        .replace("restart not required", "")
        .replace("without restart", "")
        .replace("no restart needed", "");
    if cleaned.contains("restart") {
        return PostOutcome::RestartRequired;
    }
    if lower.contains("in effect") {
        return PostOutcome::InEffect;
    }
    PostOutcome::Unknown
}
/// /status settings shape must be complete before it can confirm a
/// hot-apply: a missing/renamed `restart` or `problem` field used
/// to default to empty and report success for a config that was in
/// fact still waiting for a restart. Returns (restart, problem).
fn validate_status_shape(st: &Value) -> Result<(Vec<String>, String), String> {
    let settings = st.get("settings").and_then(|v| v.as_object())
        .ok_or("yamabiko /status 缺少 settings 对象，无法确认热调")?;
    let restart = settings.get("restart").and_then(|v| v.as_array())
        .ok_or("yamabiko /status settings.restart 不是数组，无法确认热调")?;
    let mut names = Vec::new();
    for item in restart {
        names.push(item.as_str()
            .ok_or("yamabiko /status settings.restart 含非字符串，无法确认热调")?
            .to_string());
    }
    let problem = settings.get("problem").and_then(|v| v.as_str())
        .ok_or("yamabiko /status settings.problem 不是字符串，无法确认热调")?;
    Ok((names, problem.to_string()))
}

/// Hot-apply a rendered yamabiko config via the 313 control socket
/// (POST /config: "in effect as saved, what is open stays open").
/// Verified against official 313.34: POSTing the TOML with a new
/// `paths` logs "in effect as saved: paths", same pid, and
/// /status settings.restart stays empty.
pub fn hot_apply_yamabiko_config(dir: &std::path::Path, node_id: &str)
    -> Result<(), HotApplyError>
{
    let cfg = dir.join("yamabiko").join(format!("{node_id}.toml"));
    let sock = dir.join("yamabiko").join(format!("{node_id}.sock"));
    let body = std::fs::read_to_string(&cfg)
        .map_err(|e| HotApplyError::Invalid(
            format!("读 {} 失败: {e}", cfg.display())))?;
    let (status, resp) = unix_http(&sock, "POST", "/config", Some(&body),
                                   Duration::from_secs(5))
        .map_err(HotApplyError::Unavailable)?;
    if status == 400 {
        // Invalid config: yamabiko kept the old settings. The
        // caller must not restart into the same bad config.
        return Err(HotApplyError::Invalid(
            format!("POST /config HTTP 400: {}", resp.trim())));
    }
    if status >= 400 {
        return Err(HotApplyError::RestartNeeded(
            format!("POST /config HTTP {status}: {}", resp.trim())));
    }
    match classify_post_response(&resp) {
        PostOutcome::RestartRequired => {
            return Err(HotApplyError::RestartNeeded(format!(
                "yamabiko 仍需重启才生效: {}", resp.trim())));
        }
        PostOutcome::Unknown => {
            return Err(HotApplyError::RestartNeeded(format!(
                "POST /config 未确认生效: {}", resp.trim())));
        }
        PostOutcome::InEffect => {}
    }
    // POST already confirmed "in effect" by its suffix; a /status
    // fetch failure after that must not turn a successful hot-apply
    // into a connection-killing restart. Only a status reply that
    // actually arrived is judged, and its shape must be complete.
    let st = match unix_get_json(&sock, "/status", Duration::from_secs(2)) {
        Ok(st) => st,
        Err(_) => return Ok(()),
    };
    let (restart, problem) = validate_status_shape(&st)
        .map_err(HotApplyError::RestartNeeded)?;
    if !restart.is_empty() {
        return Err(HotApplyError::RestartNeeded(
            format!("yamabiko 仍需重启才生效: {restart:?}")));
    }
    if !problem.is_empty() {
        return Err(HotApplyError::RestartNeeded(
            format!("yamabiko 设置未生效: {problem}")));
    }
    Ok(())
}

/// Rendered config vs the config the running process was spawned /
/// hot-applied with. `None` on either side (never rendered, or
/// spawned_hash cleared after a rejected hot-apply / instant exit)
/// counts as diverged whenever the other side is known, so
/// reconciliation retries instead of treating the node as settled.
fn config_diverged(config: Option<&u64>, spawned: Option<&u64>) -> bool {
    config != spawned
}
fn combine_errors(first: &str, second: &str) -> String {
    if first == second { first.to_string() }
    else { format!("{first}; {second}") }
}

/// SIGHUP a process, surfacing a non-zero kill exit (no such
/// process, permission) instead of silently pretending the reload
/// was delivered.
#[cfg(unix)]
fn sighup(pid: u32) -> Result<(), String> {
    let status = Command::new("kill").args(["-HUP", &pid.to_string()])
        .status().map_err(|e| format!("SIGHUP Concord (pid {pid}) 失败: {e}"))?;
    if status.success() { Ok(()) }
    else { Err(format!("SIGHUP Concord (pid {pid}) 失败: {status}")) }
}

/// Fetch a subscription with curl (TLS handled by the system tool, size-capped).
pub fn fetch_url(url: &str) -> Result<String, String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("订阅地址必须是 http(s)://".into());
    }
    const MAX: u64 = 4_194_304;
    // --proto/--proto-redir: redirects must stay http(s) (curl's
    // default redirect set also allows ftp). --max-filesize only
    // fires when the server sends Content-Length, so stdout is also
    // read with a hard cap below instead of buffering unboundedly.
    let mut child = Command::new("curl")
        .args(["-fsSL", "--proto", "=http,https", "--proto-redir", "=http,https",
               "--max-redirs", "5", "--connect-timeout", "10",
               "--max-time", "20", "--max-filesize", "4194304",
               "-A", "TsuRouter/0.1", "--", url])
        .stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|e| format!("无法运行 curl: {e}"))?;
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let err_thread = match std::thread::Builder::new().spawn(move || {
        let mut buf = Vec::new();
        let _ = Read::take(&mut stderr, 8192).read_to_end(&mut buf);
        buf
    }) {
        Ok(t) => t,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("订阅下载线程启动失败: {e}"));
        }
    };
    let mut out = Vec::new();
    let read_res = Read::take(&mut stdout, MAX + 1).read_to_end(&mut out);
    if out.len() as u64 > MAX {
        let _ = child.kill();
        let _ = child.wait();
        let _ = err_thread.join();
        return Err("订阅内容超过 4 MiB 上限".into());
    }
    if let Err(e) = read_res {
        let _ = child.kill();
        let _ = child.wait();
        let _ = err_thread.join();
        return Err(format!("订阅下载失败: {e}"));
    }
    let status = child.wait().map_err(|e| format!("无法运行 curl: {e}"))?;
    let err = err_thread.join().unwrap_or_default();
    if !status.success() {
        return Err(format!("订阅下载失败: {}",
            String::from_utf8_lossy(&err).trim()));
    }
    String::from_utf8(out).map_err(|_| "订阅内容不是 UTF-8".into())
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
        "protocolNote": "yamabiko 310/312/313/314 同代互通（新客户端可连旧服务端，新功能需服务端也升新版）；面板显示 yamabiko -version 供核对",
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

    /// Fake 313 control socket for hot-apply tests: answers POST
    /// /config with (post_status, post_body), then GET /status with
    /// status_body -- or drops the listener after the POST when
    /// status_body is None (status fetch then fails to connect).
    #[cfg(unix)]
    fn serve_hot(dir: &std::path::Path, post_status: u16, post_body: &'static str,
                 status_body: Option<&'static str>)
        -> std::thread::JoinHandle<Vec<String>>
    {
        use std::os::unix::net::UnixListener;
        std::fs::create_dir_all(dir.join("yamabiko")).unwrap();
        let sock = dir.join("yamabiko").join("n1.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            let mut reqs = Vec::new();
            let rounds = if status_body.is_some() { 2 } else { 1 };
            for round in 0..rounds {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                // Read headers, then Content-Length body.
                let mut need = None;
                loop {
                    let n = stream.read(&mut chunk).unwrap();
                    if n == 0 { break; }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    if need.is_none() {
                        if let Some(pos) = text.find("\r\n\r\n") {
                            let len: usize = text[..pos].lines()
                                .find_map(|l| l.to_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse().ok()))
                                .unwrap_or(0);
                            need = Some(pos + 4 + len);
                        }
                    }
                    if need.map(|t| buf.len() >= t).unwrap_or(false) { break; }
                }
                reqs.push(String::from_utf8_lossy(&buf).into_owned());
                let (code, body) = if round == 0 {
                    (post_status, post_body.to_string())
                } else {
                    (200, status_body.unwrap().to_string())
                };
                let resp = format!("HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                   body.len(), body);
                stream.write_all(resp.as_bytes()).unwrap();
            }
            reqs
        })
    }
    #[cfg(unix)]
    fn hot_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tsu-hot-{tag}-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(
                std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(dir.join("yamabiko")).unwrap();
        std::fs::write(dir.join("yamabiko").join("n1.toml"),
                       "paths = 1\n").unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn hot_apply_posts_config_and_checks_restart() {
        let dir = hot_dir("basic");
        let ok_status = "{\"settings\":{\"problem\":\"\",\"restart\":[]}}";
        let h = serve_hot(&dir, 200, "saved 10 bytes: in effect", Some(ok_status));
        hot_apply_yamabiko_config(&dir, "n1").unwrap();
        let reqs = h.join().unwrap();
        assert!(reqs[0].starts_with("POST /config"), "{}", reqs[0]);
        assert!(reqs[0].contains("paths = 1"), "{}", reqs[0]);
        assert!(reqs[1].starts_with("GET /status"), "{}", reqs[1]);
        // Restart-required setting -> RestartNeeded so caller restarts.
        let h = serve_hot(&dir, 200, "saved 10 bytes: in effect",
            Some("{\"settings\":{\"problem\":\"\",\"restart\":[\"socks-listen\"]}}"));
        let err = hot_apply_yamabiko_config(&dir, "n1").unwrap_err();
        assert!(matches!(err, HotApplyError::RestartNeeded(_)), "{err}");
        assert!(err.message().contains("仍需重启"), "{err}");
        let _ = h.join();
        // No socket (<=312) -> Unavailable, caller restarts.
        let _ = std::fs::remove_file(dir.join("yamabiko").join("n1.sock"));
        let err = hot_apply_yamabiko_config(&dir, "n1").unwrap_err();
        assert!(matches!(err, HotApplyError::Unavailable(_)), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn hot_apply_invalid_config_is_distinct_from_restart() {
        let dir = hot_dir("invalid");
        // POST 400: caller must keep the old process, not restart.
        let h = serve_hot(&dir, 400, "invalid config: paths out of range", None);
        let err = hot_apply_yamabiko_config(&dir, "n1").unwrap_err();
        assert!(err.is_invalid(), "{err}");
        assert!(err.message().contains("invalid config"), "{err}");
        let _ = h.join();
        // Other HTTP errors still fall back to restart.
        let h = serve_hot(&dir, 404, "not found", None);
        let err = hot_apply_yamabiko_config(&dir, "n1").unwrap_err();
        assert!(matches!(err, HotApplyError::RestartNeeded(_)), "{err}");
        let _ = h.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn hot_apply_status_shape_must_be_complete() {
        let dir = hot_dir("shape");
        // Missing restart/problem used to default to empty = success.
        for body in ["{}",
                     "{\"settings\":{}}",
                     "{\"settings\":{\"restart\":[]}}",
                     "{\"settings\":{\"problem\":\"\"}}",
                     "{\"settings\":{\"problem\":\"\",\"restart\":\"socks\"}}",
                     "{\"settings\":{\"problem\":1,\"restart\":[]}}",
                     "{\"settings\":{\"problem\":\"\",\"restart\":[1]}}"] {
            let h = serve_hot(&dir, 200, "saved 10 bytes: in effect", Some(body));
            let err = hot_apply_yamabiko_config(&dir, "n1").unwrap_err();
            assert!(matches!(err, HotApplyError::RestartNeeded(_)),
                    "{body} -> {err}");
            let _ = h.join();
        }
        // Non-empty problem with complete shape -> restart fallback.
        let h = serve_hot(&dir, 200, "saved 10 bytes: in effect",
            Some("{\"settings\":{\"problem\":\"listen failed\",\"restart\":[]}}"));
        let err = hot_apply_yamabiko_config(&dir, "n1").unwrap_err();
        assert!(err.message().contains("listen failed"), "{err}");
        let _ = h.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn hot_apply_post_suffix_decides_when_status_fails() {
        let dir = hot_dir("suffix");
        // POST confirmed in effect, /status unreachable: success,
        // no connection-killing restart.
        let h = serve_hot(&dir, 200, "saved 10 bytes: in effect", None);
        hot_apply_yamabiko_config(&dir, "n1").unwrap();
        let _ = h.join();
        // POST suffix says restart pending: restart even though
        // /status cannot be fetched to confirm.
        let h = serve_hot(&dir, 200,
            "saved 10 bytes: in effect; restart required: socks-listen", None);
        let err = hot_apply_yamabiko_config(&dir, "n1").unwrap_err();
        assert!(matches!(err, HotApplyError::RestartNeeded(_)), "{err}");
        let _ = h.join();
        // Unrecognised suffix: cannot confirm, restart.
        let h = serve_hot(&dir, 200, "saved 10 bytes", None);
        let err = hot_apply_yamabiko_config(&dir, "n1").unwrap_err();
        assert!(matches!(err, HotApplyError::RestartNeeded(_)), "{err}");
        let _ = h.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_response_classification() {
        assert_eq!(classify_post_response("saved 10 bytes: in effect"),
                   PostOutcome::InEffect);
        assert_eq!(classify_post_response(
            "saved: in effect, no restart required"), PostOutcome::InEffect);
        assert_eq!(classify_post_response(
            "saved: restart required: socks-listen"),
            PostOutcome::RestartRequired);
        assert_eq!(classify_post_response(
            "in effect as saved: paths; restart required: listen"),
            PostOutcome::RestartRequired);
        assert_eq!(classify_post_response("saved 10 bytes"),
                   PostOutcome::Unknown);
        // Divergence: either side unknown counts when the other is set.
        assert!(!config_diverged(None, None));
        assert!(!config_diverged(Some(&7), Some(&7)));
        assert!(config_diverged(Some(&7), None));
        assert!(config_diverged(None, Some(&7)));
        assert!(config_diverged(Some(&7), Some(&8)));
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
    #[test]
    fn chunked_decode_utf8_split() {
        // Chunk boundary inside a multi-byte char: raw stream is not
        // valid UTF-8, decoded body must come back intact.
        let body = "{\"name\":\"节点甲\"}";
        let bytes = body.as_bytes();
        let cut = body.find('节').unwrap() + 1; // inside the 3-byte char
        let mut wire = format!("{:x}\r\n", cut).into_bytes();
        wire.extend_from_slice(&bytes[..cut]);
        wire.extend_from_slice(format!("\r\n{:x}\r\n", bytes.len() - cut).as_bytes());
        wire.extend_from_slice(&bytes[cut..]);
        wire.extend_from_slice(b"\r\n0\r\n\r\n");
        assert_eq!(decode_chunked(&wire), body);
        assert_eq!(decode_chunked(b"5\r\nhello\r\n0\r\n\r\n"), "hello");
        // Chunk extensions and truncated final chunk must not panic.
        assert_eq!(decode_chunked(b"5; ext=1\r\nhello\r\n0\r\n\r\n"), "hello");
        assert_eq!(decode_chunked(b"a\r\nhel"), "hel");
        let (head, decoded) = split_http(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n");
        assert!(head.contains("200"));
        assert_eq!(decoded, "hello");
    }
    fn t0() -> Instant { Instant::now() }
    #[test]
    fn downgrades_only_after_idle_minutes() {
        let mut ad = AdaptivePaths::new(4);
        let t = t0();
        assert_eq!(ad.tick(t, 0, 0, true), None);
        assert_eq!(ad.tick(t + Duration::from_secs(119), 0, 0, true), None);
        assert_eq!(ad.tick(t + Duration::from_secs(120), 0, 0, true), Some(1));
    }
    #[test]
    fn probes_and_idle_conns_do_not_block_downgrade() {
        // Delay probe every 60s (1 conn, ~2 KiB/s) + persistent idle
        // conns: downgrade still happens after idle_secs of low rate.
        let mut ad = AdaptivePaths::new(6);
        let t = t0();
        let mut switched = None;
        for sec in (0..=120).step_by(10) {
            let conns = if sec % 60 == 0 { 3 } else { 2 };
            switched = ad.tick(t + Duration::from_secs(sec), 2 * 1024, conns, true)
                .or(switched);
        }
        assert_eq!(switched, Some(1));
        assert!(ad.reason.contains("KiB/s") && ad.reason.contains("连接"));
    }
    #[test]
    fn fresh_conn_guard_defers_downgrade_one_tick() {
        let mut ad = AdaptivePaths::new(4);
        let t = t0();
        let cfg = AdaptiveCfg::default();
        ad.tick_cfg(t, 0, 1, true, &cfg, false);
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(120), 0, 1, true, &cfg, true), None);
        assert!(ad.reason.contains("新连接保护"), "{}", ad.reason);
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(129), 0, 1, true, &cfg, true), None);
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(130), 0, 1, true, &cfg, true), Some(1));
    }
    #[test]
    fn screenshot_low_rate_fresh_conns_still_downgrade() {
        // User screenshot: 1 KiB/s, 11 conns, target 1, idle 120s,
        // cooldown 30s, still 4 paths at 150/120s. Background churn
        // keeps a <20s-old connection present at every tick
        // (protected=true); that must defer at most one tick, not
        // silently add 60s past the displayed idle deadline.
        let cfg = AdaptiveCfg { idle_paths: 1, busy_paths: 4,
            idle_secs: 120, busy_secs: 5, tier_bps: AdaptiveCfg::default().tier_bps,
            cooldown_secs: 30 };
        let mut ad = AdaptivePaths::new(4);
        let t = t0();
        let mut switched_at = None;
        for sec in (0..=150).step_by(10) {
            if ad.tick_cfg(t + Duration::from_secs(sec), 1024, 11,
                           true, &cfg, true).is_some() {
                switched_at = Some(sec);
                break;
            }
        }
        assert_eq!(switched_at, Some(130), "reason={}", ad.reason);
        assert_eq!(ad.current, 1);
    }
    #[test]
    fn real_traffic_blocks_downgrade_and_resets_timer() {
        let mut ad = AdaptivePaths::new(4);
        let t = t0();
        ad.tick(t, 0, 0, true);
        ad.tick(t + Duration::from_secs(110), 20 * 1024 * 1024, 2, true);
        assert_eq!(ad.tick(t + Duration::from_secs(220), 0, 0, true), None);
        assert_eq!(ad.tick(t + Duration::from_secs(340), 0, 0, true), Some(1));
    }
    #[test]
    fn many_idle_conns_do_not_upgrade() {
        let mut ad = AdaptivePaths::new(4);
        ad.current = 1;
        let t = t0();
        // 20 connections at background-sync rate: never upgrades.
        for sec in (0..=120).step_by(10) {
            assert_eq!(ad.tick(t + Duration::from_secs(sec), 100 * 1024, 20, true), None);
        }
        assert_eq!(ad.current, 1);
        // Sustained rate above the 512 KiB/s tier upgrades to 2.
        ad.tick(t + Duration::from_secs(130), 600 * 1024, 20, true);
        assert_eq!(ad.tick(t + Duration::from_secs(144), 600 * 1024, 20, true), None);
        assert_eq!(ad.tick(t + Duration::from_secs(145), 600 * 1024, 20, true), Some(2));
    }
    #[test]
    fn tier_mapping_on_demand_bandwidth() {
        let cfg = AdaptiveCfg { idle_paths: 1, busy_paths: 8,
            ..Default::default() };
        let kib = 1024u64;
        // Daily use stays on one path regardless of connections.
        assert_eq!(desired_paths(&cfg, 32 * kib, 1), 1);
        assert_eq!(desired_paths(&cfg, 500 * kib, 1), 1);
        assert_eq!(desired_paths(&cfg, 512 * kib, 1), 1);
        assert_eq!(desired_paths(&cfg, 513 * kib, 1), 2);
        assert_eq!(desired_paths(&cfg, 2 * 1024 * kib, 1), 2);
        assert_eq!(desired_paths(&cfg, 3 * 1024 * kib, 1), 3);
        assert_eq!(desired_paths(&cfg, 6 * 1024 * kib, 1), 4);
        assert_eq!(desired_paths(&cfg, 11 * 1024 * kib, 1), 5);
        assert_eq!(desired_paths(&cfg, 40 * 1024 * kib, 1), 8);
        // Cap respected; hysteresis holds tier at 70% of threshold.
        let cfg4 = AdaptiveCfg { busy_paths: 4, ..cfg };
        assert_eq!(desired_paths(&cfg4, 40 * 1024 * kib, 1), 4);
        assert_eq!(desired_paths(&cfg, 400 * kib, 2), 2);
        assert_eq!(desired_paths(&cfg, 300 * kib, 2), 1);
        // Independently configured tiers are honoured as-is.
        let cfg_custom = AdaptiveCfg { tier_bps:
            [100, 200, 300, 400, 500, 600, 700].map(|k| k * 1024), ..cfg };
        assert_eq!(desired_paths(&cfg_custom, 150 * kib, 1), 2);
        assert_eq!(desired_paths(&cfg_custom, 250 * kib, 1), 3);
        assert_eq!(desired_paths(&cfg_custom, 750 * kib, 1), 8);
        // Hysteresis: 70% of the custom 3-path threshold (200).
        assert_eq!(desired_paths(&cfg_custom, 150 * kib, 3), 3);
        assert_eq!(desired_paths(&cfg_custom, 130 * kib, 3), 2);
        // Idle floor above 1 respected.
        let cfg_idle2 = AdaptiveCfg { idle_paths: 2, ..cfg };
        assert_eq!(desired_paths(&cfg_idle2, 0, 2), 2);
    }
    #[test]
    fn hot_unavailable_holds_paths_and_prompts_upgrade() {
        let mut ad = AdaptivePaths::new(4);
        ad.hot_unavailable = true;
        let t = t0();
        for sec in [0, 600, 3600] {
            assert_eq!(ad.tick(t + Duration::from_secs(sec), 0, 0, true), None);
        }
        assert_eq!(ad.current, 4);
        assert_eq!(ad.target, 1);
        assert!(ad.reason.contains("不支持热调"), "{}", ad.reason);
        assert!(yamabiko_version_hot_capable("yamabiko 313.34 (wire protocol 2)"));
        assert!(!yamabiko_version_hot_capable("yamabiko 312.25 (wire protocol 2)"));
        assert!(!yamabiko_version_hot_capable("unknown"));
    }
    #[test]
    fn hot_unavailable_busy_le_idle_holds_current() {
        // busy<=idle must not raise current behind the hold: the
        // drift check would re-POST a failing hot-apply every tick
        // and the panel would report paths the process never got.
        let cfg = AdaptiveCfg { idle_paths: 4, busy_paths: 4,
            ..Default::default() };
        let mut ad = AdaptivePaths::new(4);
        ad.current = 1; ad.hot_unavailable = true;
        let t = t0();
        for sec in [0, 10, 20] {
            assert_eq!(ad.tick_cfg(t + Duration::from_secs(sec),
                0, 0, true, &cfg, false), None);
            assert_eq!(ad.current, 1);
        }
        // Disabled adaptive + hot unavailable also holds.
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(30),
            0, 0, false, &AdaptiveCfg::default(), false), None);
        assert_eq!(ad.current, 1);
    }
    #[test]
    fn tier_step_down_slow_step_up_fast() {
        let cfg = AdaptiveCfg { idle_paths: 1, busy_paths: 6,
            idle_secs: 300, busy_secs: 10, cooldown_secs: 60,
            ..Default::default() };
        let mut ad = AdaptivePaths::new(6);
        let t = t0();
        // 600 KiB/s -> target 2, only after idle_secs.
        assert_eq!(ad.tick_cfg(t, 600 * 1024, 7, true, &cfg, false), None);
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(299), 600 * 1024, 7, true, &cfg, false), None);
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(300), 600 * 1024, 7, true, &cfg, false), Some(2));
        assert!(ad.reason.contains("档位"));
        // 3 MiB/s -> target 3 after busy_secs, cooldown ignored.
        ad.tick_cfg(t + Duration::from_secs(301), 3 * 1024 * 1024, 12, true, &cfg, false);
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(311), 3 * 1024 * 1024, 12, true, &cfg, false), Some(3));
    }
    #[test]
    fn sleep_due_ignores_probes_but_not_traffic() {
        let t = t0();
        // Low rate for full sleep period -> due (probe conns irrelevant).
        assert!(sleep_due(Some(t), t + Duration::from_secs(300), 300, 2 * 1024, false));
        assert!(!sleep_due(Some(t), t + Duration::from_secs(299), 300, 2 * 1024, false));
        // Meaningful rate or fresh-conn guard -> not due.
        assert!(!sleep_due(Some(t), t + Duration::from_secs(600), 300, 100 * 1024, false));
        assert!(!sleep_due(Some(t), t + Duration::from_secs(305), 300, 0, true));
        // Protection is bounded: one tick past due, sleep anyway.
        assert!(sleep_due(Some(t), t + Duration::from_secs(310), 300, 0, true));
        assert!(!sleep_due(None, t + Duration::from_secs(600), 300, 0, false));
    }
    #[test]
    fn upgrades_after_sustained_traffic_with_cooldown() {
        let mut ad = AdaptivePaths::new(4);
        let t = t0();
        ad.tick(t, 0, 0, true);
        assert_eq!(ad.tick(t + Duration::from_secs(120), 0, 0, true), Some(1));
        ad.tick(t + Duration::from_secs(121), 20 * 1024 * 1024, 8, true);
        assert_eq!(ad.tick(t + Duration::from_secs(136), 20 * 1024 * 1024, 8, true), Some(4));
        assert!(ad.last_change_reason.contains("升档"));
    }
    #[test]
    fn screenshot_idle_conns_do_not_upgrade_from_one() {
        // User screenshot: 1 KiB/s, 7 connections, target/current 1,
        // yet yamabiko detail showed 4 flows with 2 active. Our
        // state machine must not be the one raising paths: below
        // the 32 KiB/s meaningful-rate floor the desired tier is
        // idle regardless of connection count, indefinitely.
        let cfg = AdaptiveCfg { idle_paths: 1, busy_paths: 4,
            idle_secs: 120, busy_secs: 5, tier_bps: AdaptiveCfg::default().tier_bps,
            cooldown_secs: 30 };
        let mut ad = AdaptivePaths::new(4);
        ad.current = 1;
        let t = t0();
        for secs in [0, 10, 60, 300, 600] {
            assert_eq!(ad.tick_cfg(t + Duration::from_secs(secs),
                1024, 7, true, &cfg, true), None);
            assert_eq!(ad.current, 1);
        }
        assert!(ad.reason.contains("档位目标 1 条"), "{}", ad.reason);
        assert!(ad.reason.contains("保持 1 条"), "{}", ad.reason);
    }
    #[test]
    fn brief_spike_does_not_upgrade() {
        let mut ad = AdaptivePaths::new(4);
        ad.current = 1;
        let t = t0();
        ad.tick(t, 20 * 1024 * 1024, 8, true);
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
        *lock(&slot) = Some(cb);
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
        // active_conns slot is returned on disconnect.
        let deadline = Instant::now() + Duration::from_secs(2);
        while wl.active_conns.load(Ordering::Relaxed) != 0
            && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(wl.active_conns.load(Ordering::Relaxed), 0);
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
        ad.tick(t, 20 * 1024 * 1024, 8, true);
        ad.tick(t + Duration::from_secs(10), 0, 0, true);
        assert_eq!(ad.tick(t + Duration::from_secs(130), 0, 0, true), Some(1));
        ad.tick(t + Duration::from_secs(131), 20 * 1024 * 1024, 8, true);
        assert_eq!(ad.tick(t + Duration::from_secs(145), 20 * 1024 * 1024, 8, true), None);
        assert_eq!(ad.tick(t + Duration::from_secs(146), 20 * 1024 * 1024, 8, true), Some(4));
    }

    #[test]
    fn disabling_restores_configured_and_single_path_is_noop() {
        let mut ad = AdaptivePaths::new(4);
        ad.current = 1;
        assert_eq!(ad.tick(t0(), 0, 0, false), Some(4));
        let mut one = AdaptivePaths::new(1);
        assert_eq!(one.tick(t0() + Duration::from_secs(9999), 0, 0, true), None);
    }
    #[cfg(unix)]
    #[test]
    fn secret_write_is_atomic_0600_and_fixes_old_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir()
            .join(format!("tsu-secret-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("node.toml");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target,
            std::fs::Permissions::from_mode(0o644)).unwrap();
        write_secret_atomic(&target, "new-secret").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new-secret");
        assert_eq!(std::fs::metadata(&target).unwrap()
            .permissions().mode() & 0o777, 0o600);
        // No temp leftovers.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn render_all_validation_failure_keeps_old_concord_yaml() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir()
            .join(format!("tsu-render-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("concord.yaml"), "previous-good").unwrap();
        std::fs::set_permissions(dir.join("concord.yaml"),
            std::fs::Permissions::from_mode(0o644)).unwrap();
        // Fake concord that fails -t.
        let fake = dir.join("fake-concord");
        std::fs::write(&fake, "#!/bin/sh\necho bad config\nexit 1\n").unwrap();
        std::fs::set_permissions(&fake,
            std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut state = AppState::default();
        state.settings.concord_bin = fake.to_string_lossy().into_owned();
        let mut mgr = CoreManager::new(dir.clone());
        assert!(mgr.render_all(&state).is_err());
        assert_eq!(std::fs::read_to_string(dir.join("concord.yaml")).unwrap(),
            "previous-good");
        // Fake concord that passes: swapped in at 0600.
        std::fs::write(&fake, "#!/bin/sh\necho ok\nexit 0\n").unwrap();
        mgr.render_all(&state).unwrap();
        assert_ne!(std::fs::read_to_string(dir.join("concord.yaml")).unwrap(),
            "previous-good");
        assert_eq!(std::fs::metadata(dir.join("concord.yaml")).unwrap()
            .permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn status_json_does_not_block_on_version_probe() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir()
            .join(format!("tsu-status-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("slow-bin");
        std::fs::write(&fake,
            "#!/bin/sh\nsleep 3\necho slow 1.0\n").unwrap();
        std::fs::set_permissions(&fake,
            std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut state = AppState::default();
        state.settings.concord_bin = fake.to_string_lossy().into_owned();
        state.settings.yamabiko_bin = fake.to_string_lossy().into_owned();
        let mut mgr = CoreManager::new(dir.clone());
        let t = Instant::now();
        let v = mgr.status_json(&state);
        assert!(t.elapsed() < Duration::from_secs(1),
            "status_json blocked {:?}", t.elapsed());
        assert_eq!(v["concordVersion"], Value::Null); // fills in background
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fetch_url_rejects_file_redirect_and_oversize() {
        // Redirect to file:// must not be followed.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut st, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = st.read(&mut buf);
                let _ = st.write_all(b"HTTP/1.1 302 Found\r\nLocation: file:///etc/passwd\r\nContent-Length: 0\r\n\r\n");
            }
        });
        assert!(fetch_url(&format!("http://127.0.0.1:{port}/sub")).is_err());
        assert!(fetch_url("file:///etc/passwd").is_err());
        // Oversize body without Content-Length (close-delimited):
        // --max-filesize cannot fire, the read cap must.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut st, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = st.read(&mut buf);
                let _ = st.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                let chunk = vec![b'a'; 65536];
                for _ in 0..80 { // 5 MiB
                    if st.write_all(&chunk).is_err() { break; }
                }
            }
        });
        assert!(fetch_url(&format!("http://127.0.0.1:{port}/sub")).is_err());
    }

    #[test]
    fn probe_claim_takeover_and_release_generation() {
        let mut slot: Option<(u64, Instant)> = None;
        let mut gen = 0u64;
        let g1 = claim_refresh(&mut slot, &mut gen, Duration::from_secs(6)).unwrap();
        // Live claim blocks a second refresh.
        assert!(claim_refresh(&mut slot, &mut gen, Duration::from_secs(6)).is_none());
        // Wedged claim (older than takeover) is taken over.
        slot = Some((g1, Instant::now() - Duration::from_secs(7)));
        let g2 = claim_refresh(&mut slot, &mut gen, Duration::from_secs(6)).unwrap();
        assert_ne!(g1, g2);
        // The wedged thread finishing late must not clear the
        // successor's claim; the successor's own release does.
        release_refresh(&mut slot, g1);
        assert_eq!(slot.map(|(g, _)| g), Some(g2));
        release_refresh(&mut slot, g2);
        assert!(slot.is_none());
    }
    #[test]
    fn probe_node_and_version_freshness_separate() {
        let mut cache = ProbeCache::default();
        cache.nodes_at = Some(Instant::now());
        // Fresh nodes, no versions: only versions stale.
        assert!(!cache.stale_nodes(&[]));
        assert_eq!(cache.stale_version_bins(&["a".into()]).len(), 1);
        cache.versions.insert("a".into(), (Instant::now(), Some("1".into())));
        assert!(cache.stale_version_bins(&["a".into()]).is_empty());
        // Stale nodes do not make versions stale.
        cache.nodes_at = Some(Instant::now() - Duration::from_secs(5));
        assert!(cache.stale_nodes(&[]));
        assert!(cache.stale_version_bins(&["a".into()]).is_empty());
    }
    #[test]
    fn poisoned_locks_do_not_wedge() {
        let ring = LogRing::default();
        let ring2 = ring.clone();
        let _ = std::thread::spawn(move || {
            let _g = lock(&ring2.0);
            panic!("poison it");
        }).join();
        ring.push("still works".into());
        assert_eq!(ring.tail(1), vec!["still works".to_string()]);
        // WakeConnGuard over a poisoned starts mutex: builds, drops,
        // and returns the active slot.
        let active = Arc::new(AtomicUsize::new(1));
        let starts: Arc<Mutex<Vec<Instant>>> = Arc::new(Mutex::new(Vec::new()));
        let starts2 = starts.clone();
        let _ = std::thread::spawn(move || {
            let _g = lock(&starts2);
            panic!("poison it");
        }).join();
        let last = Arc::new(Mutex::new(Instant::now()));
        let guard = WakeConnGuard::new(active.clone(), starts.clone(), last);
        assert_eq!(lock(&starts).len(), 1);
        drop(guard);
        assert_eq!(active.load(Ordering::Relaxed), 0);
        assert!(lock(&starts).is_empty());
    }
    #[test]
    fn temp_sweep_age_gated() {
        let now = std::time::SystemTime::now();
        assert!(!temp_is_stale(Some(now), now, Duration::from_secs(600)));
        assert!(temp_is_stale(Some(now - Duration::from_secs(601)), now,
            Duration::from_secs(600)));
        assert!(!temp_is_stale(None, now, Duration::from_secs(600)));
        assert!(!temp_is_stale(Some(now + Duration::from_secs(60)), now,
            Duration::from_secs(600)));
        // Fresh in-flight temp survives a sweep.
        let dir = std::env::temp_dir()
            .join(format!("tsu-sweep-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fresh = dir.join(".concord.check-1-0.yaml");
        std::fs::write(&fresh, "in-flight").unwrap();
        sweep_stale_temps(&dir, |n| n.starts_with(".concord.check-"));
        assert!(fresh.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn secret_tmp_collision_retries_without_truncating() {
        let dir = std::env::temp_dir()
            .join(format!("tsu-collide-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Pre-create candidate names with sentinels (gaps every 10
        // so the bounded retry can land); the writer must skip
        // existing files, never truncate them.
        for i in (0..2000).filter(|i| i % 10 != 9) {
            std::fs::write(dir.join(format!(".check-{}-{i}.yaml",
                std::process::id())), "sentinel").unwrap();
        }
        let tmp = write_secret_tmp(&dir, ".check.yaml", "new-config").unwrap();
        assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "new-config");
        for i in (0..2000).filter(|i| i % 10 != 9) {
            let f = dir.join(format!(".check-{}-{i}.yaml", std::process::id()));
            if f != tmp {
                assert_eq!(std::fs::read_to_string(&f).unwrap(), "sentinel");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn concord_check_timeout_kills_and_exec_failure_errors() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir()
            .join(format!("tsu-check-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("c.yaml");
        std::fs::write(&cfg, "x").unwrap();
        // Hung validator: killed at the deadline, not waited out.
        let slow = dir.join("slow-concord");
        std::fs::write(&slow, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&slow,
            std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = Instant::now();
        let err = run_concord_check(&slow.to_string_lossy(), &cfg,
            Duration::from_millis(300)).unwrap_err();
        assert!(err.contains("超时"), "{err}");
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        // Exec failure is an error (caller keeps the old config).
        assert!(run_concord_check("/nonexistent/concord", &cfg,
            Duration::from_secs(1)).is_err());
        let noexec = dir.join("noexec-concord");
        std::fs::write(&noexec, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&noexec,
            std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(run_concord_check(&noexec.to_string_lossy(), &cfg,
            Duration::from_secs(1)).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn render_all_exec_failure_keeps_old_concord_yaml() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir()
            .join(format!("tsu-render-exec-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("concord.yaml"), "previous-good").unwrap();
        // Binary exists but is not executable: exec fails, old kept.
        let fake = dir.join("fake-concord");
        std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake,
            std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut state = AppState::default();
        state.settings.concord_bin = fake.to_string_lossy().into_owned();
        let mut mgr = CoreManager::new(dir.clone());
        assert!(mgr.render_all(&state).is_err());
        assert_eq!(std::fs::read_to_string(dir.join("concord.yaml")).unwrap(),
            "previous-good");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let a = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (b, _) = listener.accept().unwrap();
        (a, b)
    }
    #[test]
    fn splice_stop_shuts_down_both() {
        // External stop (listener shutdown): splice must return
        // promptly instead of pinning on a silent upstream.
        let (mut client, splice_c) = tcp_pair();
        let (splice_u, mut upstream) = tcp_pair();
        upstream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let last = Arc::new(Mutex::new(Instant::now()));
        let bytes = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = splice(splice_c, splice_u, &last, &bytes, &stop);
            let _ = tx.send(());
        });
        client.write_all(b"hello").unwrap();
        let mut buf = [0u8; 5];
        upstream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        drop(client);
        stop2.store(true, Ordering::Relaxed);
        rx.recv_timeout(Duration::from_secs(3))
            .expect("splice pinned after stop");
        // Upstream side was shut down too.
        let mut one = [0u8; 1];
        assert!(matches!(upstream.read(&mut one), Ok(0) | Err(_)));
    }
    #[test]
    fn splice_half_close_drains_response() {
        // Client half-closes its write side after the request and
        // keeps reading: the upstream response must arrive complete.
        let (mut client, splice_c) = tcp_pair();
        let (splice_u, mut upstream) = tcp_pair();
        let last = Arc::new(Mutex::new(Instant::now()));
        let bytes = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        std::thread::spawn(move || {
            let _ = splice(splice_c, splice_u, &last, &bytes, &stop);
        });
        client.write_all(b"request").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut buf = [0u8; 7];
        upstream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"request");
        // Upstream sees EOF on its read side, then responds.
        let mut one = [0u8; 1];
        assert_eq!(upstream.read(&mut one).unwrap(), 0);
        let payload = vec![b'x'; 100_000];
        upstream.write_all(&payload).unwrap();
        upstream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut got = Vec::new();
        client.set_read_timeout(Some(Duration::from_secs(5))).ok();
        client.read_to_end(&mut got).unwrap();
        assert_eq!(got, payload);
    }
    #[test]
    fn finish_wake_refuses_when_listener_stopped() {
        let (client, _peer) = tcp_pair();
        let woke = Arc::new(AtomicUsize::new(0));
        let woke2 = woke.clone();
        let slot: WakeCallbackSlot = Arc::new(Mutex::new(Some(
            Arc::new(move |_id: &str| {
                woke2.fetch_add(1, Ordering::Relaxed); Ok(())
            }) as WakeCallback)));
        let stop = Arc::new(AtomicBool::new(true));
        let last = Arc::new(Mutex::new(Instant::now()));
        let bytes = Arc::new(AtomicU64::new(0));
        let err = finish_wake(client, "n1", 1, &slot, &stop, &last, &bytes,
            1, [5, 1, 0, 1], Some((0, vec![127, 0, 0, 1, 0, 80])))
            .unwrap_err();
        assert!(err.contains("已停止"), "{err}");
        assert_eq!(woke.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn http_trickle_hits_total_deadline() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut st, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = st.read(&mut buf);
                // One byte per 200ms: per-read timeouts never fire.
                for _ in 0..50 {
                    if st.write_all(b"x").is_err() { break; }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        });
        let t = Instant::now();
        assert!(http_get_json_timeout(&format!("127.0.0.1:{port}"), "/",
            None, Duration::from_millis(500)).is_err());
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    }

    #[test]
    fn cooldown_reason_remaining_is_max_of_idle_and_cooldown() {
        let cfg = AdaptiveCfg { idle_paths: 1, busy_paths: 4,
            idle_secs: 60, cooldown_secs: 300, ..Default::default() };
        let mut ad = AdaptivePaths::new(4);
        let t = t0();
        ad.last_switch = Some(t);
        // Idle gate opens in 60s, cooldown in 300s: the displayed
        // remaining wait must be the later of the two.
        assert_eq!(ad.tick_cfg(t, 0, 0, true, &cfg, false), None);
        assert!(ad.reason.contains("冷却还剩 300 秒"), "{}", ad.reason);
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(50), 0, 0, true, &cfg, false), None);
        assert!(ad.reason.contains("冷却还剩 250 秒"), "{}", ad.reason);
        // Once cooldown is the shorter gate, plain idle countdown.
        let cfg2 = AdaptiveCfg { cooldown_secs: 10, ..cfg };
        assert_eq!(ad.tick_cfg(t + Duration::from_secs(50), 0, 0, true, &cfg2, false), None);
        assert!(ad.reason.contains("已低档 50/60 秒后降档"), "{}", ad.reason);
    }

    #[test]
    fn busy_le_idle_updates_reason() {
        let cfg = AdaptiveCfg { idle_paths: 2, busy_paths: 2,
            ..Default::default() };
        let mut ad = AdaptivePaths::new(4);
        ad.reason = "旧文案".into();
        assert_eq!(ad.tick_cfg(t0(), 0, 0, true, &cfg, false), None);
        assert_eq!(ad.current, 2);
        assert!(ad.reason.contains("忙档 2 ≤ 空闲档 2"), "{}", ad.reason);
        assert!(!ad.reason.contains("旧文案"), "{}", ad.reason);
    }

    #[cfg(unix)]
    fn mgr_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tsu-mgr-{tag}-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(
                std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    #[cfg(unix)]
    fn one_node_state(port_base: u16) -> AppState {
        let mut state = AppState::default();
        state.settings.yamabiko_port_base = port_base;
        let mut node = crate::model::TsubasaNode::default();
        node.id = "n1".into(); node.name = "HK".into();
        node.server = "s.example:15300".into(); node.password = "pw".into();
        node.enabled = true; node.advanced.paths = Some(4);
        state.tsubasa_nodes.push(node);
        state
    }
    #[cfg(unix)]
    fn sleep_proc() -> ManagedProcess {
        let mut proc = ManagedProcess::new("yamabiko:HK");
        proc.spawn("sleep", &["30".into()], &[]).unwrap();
        proc
    }
    #[cfg(unix)]
    fn write_script(dir: &std::path::Path, name: &str, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path,
            std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }
    #[cfg(unix)]
    fn mgr_with_sleeping_proc(dir: PathBuf) -> CoreManager {
        let mut mgr = CoreManager::new(dir);
        mgr.stopped = false;
        mgr.yamabiko_ids = vec!["n1".into()];
        mgr.yamabiko = vec![sleep_proc()];
        mgr
    }

    #[cfg(unix)]
    #[test]
    fn sync_invalid_hot_apply_keeps_old_process() {
        let dir = mgr_dir("sync-invalid");
        std::fs::create_dir_all(dir.join("yamabiko")).unwrap();
        std::fs::write(dir.join("yamabiko").join("n1.toml"), "paths = 1\n").unwrap();
        let state = one_node_state(free_port());
        let mut mgr = mgr_with_sleeping_proc(dir.clone());
        mgr.config_hashes.insert("n1".into(), 2);
        mgr.spawned_hashes.insert("n1".into(), 1);
        let pid = mgr.yamabiko[0].pid();
        let h = serve_hot(&dir, 400, "invalid config: bad paths", None);
        mgr.sync_yamabiko(&state).unwrap();
        let _ = h.join();
        // Old process untouched, error surfaced, spawned stamped
        // as attempted so adaptive_tick does not re-POST the same
        // bad config every 10s (a fixing edit changes the hash).
        assert!(mgr.yamabiko[0].running());
        assert_eq!(mgr.yamabiko[0].pid(), pid);
        assert!(mgr.yamabiko[0].last_error.as_deref()
            .unwrap_or("").contains("invalid config"));
        assert_eq!(mgr.spawned_hashes.get("n1"), Some(&2));
        assert!(!mgr.sleeping.contains("n1"));
        mgr.stop_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn sync_wake_bind_failure_still_applies_config() {
        let dir = mgr_dir("sync-wake-fail");
        std::fs::create_dir_all(dir.join("yamabiko")).unwrap();
        std::fs::write(dir.join("yamabiko").join("n1.toml"), "paths = 1\n").unwrap();
        let base = free_port();
        let _occupier = TcpListener::bind(("127.0.0.1", base)).unwrap();
        let state = one_node_state(base);
        let mut mgr = mgr_with_sleeping_proc(dir.clone());
        mgr.config_hashes.insert("n1".into(), 2);
        mgr.spawned_hashes.insert("n1".into(), 1);
        let pid = mgr.yamabiko[0].pid();
        let h = serve_hot(&dir, 200, "saved 10 bytes: in effect",
            Some("{\"settings\":{\"problem\":\"\",\"restart\":[]}}"));
        mgr.sync_yamabiko(&state).unwrap();
        let _ = h.join();
        // Config applied despite the wake-bind failure, which stays
        // visible in last_error.
        assert_eq!(mgr.spawned_hashes.get("n1"), Some(&2));
        assert_eq!(mgr.yamabiko[0].pid(), pid);
        assert!(mgr.yamabiko[0].last_error.as_deref()
            .unwrap_or("").contains("唤醒监听"));
        mgr.stop_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn sync_spawn_instant_exit_marks_sleeping() {
        let dir = mgr_dir("sync-instant-exit");
        let mut state = one_node_state(free_port());
        state.settings.yamabiko_idle_sleep_mins = 0;
        state.settings.yamabiko_bin =
            write_script(&dir, "fake-yamabiko", "#!/bin/sh\necho bad config\nexit 1\n");
        let mut mgr = CoreManager::new(dir.clone());
        mgr.stopped = false;
        mgr.yamabiko_ids = vec!["n1".into()];
        mgr.yamabiko = vec![ManagedProcess::new("yamabiko:HK")];
        mgr.config_hashes.insert("n1".into(), 5);
        mgr.sync_yamabiko(&state).unwrap();
        assert!(!mgr.yamabiko[0].running());
        assert!(mgr.sleeping.contains("n1"));
        assert!(!mgr.spawned_hashes.contains_key("n1"));
        assert!(mgr.yamabiko[0].last_error.as_deref()
            .unwrap_or("").contains("进程退出"));
        mgr.stop_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn adaptive_tick_reconciles_diverged_running_node() {
        let dir = mgr_dir("adaptive-diverged");
        let base = free_port();
        let mut state = one_node_state(base);
        state.settings.adaptive_paths = false;
        let mut mgr = mgr_with_sleeping_proc(dir.clone());
        let wl = WakeListener::start("n1".into(), base, base + 1,
                                     mgr.wake_cb.clone()).unwrap();
        mgr.wake_listeners.insert("n1".into(), wl);
        mgr.adaptive.insert("n1".into(), AdaptivePaths::new(4));
        mgr.rendered_paths.insert("n1".into(), 4);
        mgr.config_hashes.insert("n1".into(), 9);
        mgr.spawned_hashes.insert("n1".into(), 1);
        let pid = mgr.yamabiko[0].pid();
        let h = serve_hot(&dir, 200, "saved 10 bytes: in effect",
            Some("{\"settings\":{\"problem\":\"\",\"restart\":[]}}"));
        mgr.adaptive_tick(&state);
        let _ = h.join();
        assert_eq!(mgr.spawned_hashes.get("n1"),
                   mgr.config_hashes.get("n1"));
        assert_eq!(mgr.yamabiko[0].pid(), pid);
        mgr.stop_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn adaptive_switch_without_hot_apply_holds_paths_no_restart() {
        // No control socket (old kernel): a tier switch must hold
        // the current paths and prompt an upgrade, never restart
        // yamabiko (the old restart-to-downgrade path is gone).
        let dir = mgr_dir("adaptive-no-hot");
        let base = free_port();
        let state = one_node_state(base);
        let mut mgr = mgr_with_sleeping_proc(dir.clone());
        let wl = WakeListener::start("n1".into(), base, base + 1,
                                     mgr.wake_cb.clone()).unwrap();
        mgr.wake_listeners.insert("n1".into(), wl);
        let mut ad = AdaptivePaths::new(4);
        ad.current = 1; // drifted from rendered 4 -> switch attempt
        mgr.adaptive.insert("n1".into(), ad);
        mgr.rendered_paths.insert("n1".into(), 4);
        mgr.config_hashes.insert("n1".into(), 42);
        mgr.spawned_hashes.insert("n1".into(), 42);
        let pid = mgr.yamabiko[0].pid();
        mgr.adaptive_tick(&state);
        assert!(mgr.yamabiko[0].running());
        assert_eq!(mgr.yamabiko[0].pid(), pid);
        assert!(!mgr.sleeping.contains("n1"));
        let ad = mgr.adaptive.get("n1").unwrap();
        // Honest hold: current stays what the process runs (1),
        // not the rendered/configured 4 it never applied.
        assert_eq!(ad.current, 1);
        assert!(ad.hot_unavailable);
        assert!(ad.reason.contains("不支持热调"), "{}", ad.reason);
        assert_eq!(mgr.rendered_paths.get("n1"), Some(&4));
        mgr.stop_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn wake_starts_at_idle_paths_on_hot_kernel_full_on_old() {
        for (version, want) in [("313.34", 1u8), ("312.25", 4u8)] {
            let dir = mgr_dir(&format!("wake-{version}"));
            let base = free_port();
            let mut state = one_node_state(base);
            // Fake yamabiko: -version prints, otherwise listens on
            // the internal SOCKS port so ensure's ready-wait passes.
            state.settings.yamabiko_bin = write_script(&dir, "fake-yamabiko",
                &format!("#!/bin/sh
if [ \"$1\" = \"-version\" ]; then echo \"yamabiko {version} (wire protocol 2)\"; exit 0; fi
exec python3 -c \"import socket,time; s=socket.socket(); s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1); s.bind(('127.0.0.1',{})); s.listen(5); time.sleep(30)\"
", base + 1));
            let mut mgr = CoreManager::new(dir.clone());
            mgr.stopped = false;
            mgr.yamabiko_ids = vec!["n1".into()];
            mgr.yamabiko = vec![ManagedProcess::new("yamabiko:HK")];
            mgr.sleeping.insert("n1".into());
            mgr.ensure_yamabiko(&state, "n1").unwrap();
            assert_eq!(mgr.adaptive.get("n1").unwrap().current, want,
                "version {version}");
            assert!(mgr.yamabiko[0].running());
            mgr.stop_all();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[cfg(unix)]
    #[test]
    fn render_yamabiko_configs_skips_unchanged_toml() {
        use std::os::unix::fs::MetadataExt;
        let dir = mgr_dir("render-incremental");
        let state = one_node_state(free_port());
        let mut mgr = CoreManager::new(dir.clone());
        mgr.render_yamabiko_configs(&state).unwrap();
        let toml = dir.join("yamabiko").join("n1.toml");
        let ino = std::fs::metadata(&toml).unwrap().ino();
        mgr.render_yamabiko_configs(&state).unwrap();
        assert_eq!(std::fs::metadata(&toml).unwrap().ino(), ino,
            "unchanged toml must not be rewritten");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_reconciles_diverged_running_node() {
        let dir = mgr_dir("ensure-diverged");
        let base = free_port();
        // Internal SOCKS port accepting, so ensure's ready-wait passes.
        let _internal = TcpListener::bind(("127.0.0.1", base + 1)).unwrap();
        let state = one_node_state(base);
        let mut mgr = mgr_with_sleeping_proc(dir.clone());
        mgr.config_hashes.insert("n1".into(), 9);
        mgr.spawned_hashes.insert("n1".into(), 1);
        let pid = mgr.yamabiko[0].pid();
        let h = serve_hot(&dir, 200, "saved 10 bytes: in effect",
            Some("{\"settings\":{\"problem\":\"\",\"restart\":[]}}"));
        mgr.ensure_yamabiko(&state, "n1").unwrap();
        let _ = h.join();
        assert_eq!(mgr.spawned_hashes.get("n1"),
                   mgr.config_hashes.get("n1"));
        assert_eq!(mgr.yamabiko[0].pid(), pid);
        mgr.stop_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn restart_running_renders_before_touching_processes() {
        let dir = mgr_dir("restart-render");
        // yamabiko path is a regular file: render must fail before
        // any process is stopped.
        std::fs::write(dir.join("yamabiko"), "not a dir").unwrap();
        let mut state = one_node_state(free_port());
        let mut mgr = mgr_with_sleeping_proc(dir.clone());
        let pid = mgr.yamabiko[0].pid();
        assert!(mgr.restart_running_yamabiko(&state, false).is_err());
        assert!(mgr.yamabiko[0].running());
        assert_eq!(mgr.yamabiko[0].pid(), pid);
        // Renderable again: toml is written, then the restart happens.
        std::fs::remove_file(dir.join("yamabiko")).unwrap();
        state.settings.yamabiko_bin =
            write_script(&dir, "fake-yamabiko", "#!/bin/sh\nexec sleep 30\n");
        mgr.restart_running_yamabiko(&state, false).unwrap();
        assert!(dir.join("yamabiko").join("n1.toml").exists());
        assert!(mgr.yamabiko[0].running());
        assert_ne!(mgr.yamabiko[0].pid(), pid);
        mgr.stop_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn start_all_instant_exit_is_start_failure_with_backoff() {
        let dir = mgr_dir("start-instant-exit");
        let mut state = AppState::default();
        state.settings.concord_bin = write_script(&dir, "fake-concord",
            "#!/bin/sh\nif [ \"$1\" = \"-t\" ]; then exit 0; fi\necho boom\nexit 1\n");
        let mut mgr = CoreManager::new(dir.clone());
        let err = mgr.start_all(&state).unwrap_err();
        assert!(err.contains("立即退出"), "{err}");
        // Retained for status, and the watchdog backs off.
        assert!(mgr.last_start_error.as_deref()
            .unwrap_or("").contains("立即退出"));
        assert_eq!(mgr.start_failures, 1);
        assert!(!mgr.start_retry_due());
        assert!(mgr.status_json(&state)["lastStartError"].is_string());
        // Deliberate stop clears the retained error.
        mgr.stop_all();
        assert!(mgr.last_start_error.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn reload_desired_running_starts_down_concord() {
        // SIGHUP to a nonexistent pid is an error, not silent success.
        assert!(sighup(999_999).is_err());
        let dir = mgr_dir("reload-start");
        let mut state = AppState::default();
        state.settings.auto_start_cores = false; // boot setting only
        state.settings.concord_bin = write_script(&dir, "fake-concord",
            "#!/bin/sh\nif [ \"$1\" = \"-t\" ]; then exit 0; fi\nexec sleep 30\n");
        let mut mgr = CoreManager::new(dir.clone());
        mgr.stopped = false; // desired-running, Concord down
        mgr.reload(&state).unwrap();
        assert!(mgr.concord.running());
        mgr.stop_all();
        assert!(mgr.last_start_error.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drain_state_idle_refresh_and_total_cap() {
        let timeouts = SpliceTimeouts {
            drain_idle: Duration::from_millis(300),
            drain_total: Duration::from_secs(1),
            ..Default::default() };
        let t = t0();
        let mut drain = DrainState::default();
        assert!(!drain.expired(t));
        drain.begin(t, &timeouts);
        assert!(drain.expired(t + Duration::from_millis(300)));
        // Write-out at +200ms refreshes idle to +500ms.
        drain.touch(t + Duration::from_millis(200), &timeouts);
        assert!(!drain.expired(t + Duration::from_millis(400)));
        assert!(drain.expired(t + Duration::from_millis(500)));
        // Refresh near the cap is clamped to the total deadline.
        drain.touch(t + Duration::from_millis(900), &timeouts);
        assert!(!drain.expired(t + Duration::from_millis(999)));
        assert!(drain.expired(t + Duration::from_secs(1)));
        // A second EOF does not extend the total cap.
        drain.begin(t + Duration::from_secs(2), &timeouts);
        assert!(drain.expired(t + Duration::from_secs(2)));
    }

    #[test]
    fn splice_drain_idle_refresh_keeps_long_response() {
        let timeouts = SpliceTimeouts {
            drain_idle: Duration::from_millis(300),
            drain_total: Duration::from_secs(5),
            write_idle: Duration::from_secs(2),
            write_total: Duration::from_secs(5) };
        let (mut client, splice_c) = tcp_pair();
        let (splice_u, mut upstream) = tcp_pair();
        let last = Arc::new(Mutex::new(Instant::now()));
        let bytes = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        std::thread::spawn(move || {
            let _ = splice_timeouts(splice_c, splice_u, &last, &bytes,
                                    &stop, timeouts);
        });
        client.write_all(b"request").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut buf = [0u8; 7];
        upstream.read_exact(&mut buf).unwrap();
        // Response trickles for ~1s, well past the 300ms idle
        // window; each write-out refreshes the drain.
        let sender = std::thread::spawn(move || {
            for _ in 0..10 {
                if upstream.write_all(b"chunk").is_err() { break; }
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = upstream.shutdown(std::net::Shutdown::Write);
        });
        client.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut got = Vec::new();
        client.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"chunk".repeat(10));
        let _ = sender.join();
    }

    #[test]
    fn splice_silent_drain_expires_on_idle() {
        let timeouts = SpliceTimeouts {
            drain_idle: Duration::from_millis(300),
            drain_total: Duration::from_secs(30),
            write_idle: Duration::from_secs(2),
            write_total: Duration::from_secs(5) };
        let (mut client, splice_c) = tcp_pair();
        let (splice_u, mut upstream) = tcp_pair();
        let last = Arc::new(Mutex::new(Instant::now()));
        let bytes = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = splice_timeouts(splice_c, splice_u, &last, &bytes,
                                    &stop, timeouts);
            let _ = tx.send(());
        });
        client.write_all(b"request").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut buf = [0u8; 7];
        upstream.read_exact(&mut buf).unwrap();
        // Upstream stays silent and open: idle expiry frees splice.
        rx.recv_timeout(Duration::from_secs(3))
            .expect("splice pinned by silent drain peer");
        drop(upstream);
        drop(client);
    }

    #[test]
    fn splice_write_trickle_bounded_by_total() {
        let (mut a, mut b) = tcp_pair();
        // Fill both kernel buffers so writes actually block.
        a.set_nonblocking(true).unwrap();
        let chunk = vec![b'x'; 65536];
        for _ in 0..1024 {
            match a.write(&chunk) {
                Ok(_) => {}
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        a.set_nonblocking(false).unwrap();
        // Peer trickles: 1 KiB per 100ms, far too slow for 4 MiB.
        // Stop flag: after the assertion the reader must not spend
        // minutes draining the filled buffers at trickle rate.
        let reader_stop = Arc::new(AtomicBool::new(false));
        let reader_stop2 = reader_stop.clone();
        b.set_read_timeout(Some(Duration::from_millis(200))).ok();
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            while !reader_stop2.load(Ordering::Relaxed) {
                match b.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => std::thread::sleep(Duration::from_millis(100)),
                    Err(_) => {}
                }
            }
        });
        let timeouts = SpliceTimeouts {
            write_idle: Duration::from_secs(5),
            write_total: Duration::from_millis(600),
            ..Default::default() };
        let last = Arc::new(Mutex::new(Instant::now()));
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let drain = Arc::new(Mutex::new(DrainState::default()));
        let t = Instant::now();
        let err = write_all_bounded(&mut a, &vec![b'y'; 4 * 1024 * 1024],
                                    &last, &stop, &done, &drain, &timeouts)
            .unwrap_err();
        assert_eq!(err, CopyEnd::Error);
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        reader_stop.store(true, Ordering::Relaxed);
        drop(a);
        let _ = reader.join();
    }
}
