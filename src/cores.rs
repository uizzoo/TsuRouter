use crate::concord::{render_concord_yaml, render_yamabiko_toml, tsubasa_endpoints};
use crate::model::AppState;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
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
                Err(e) => { self.last_error = Some(e.to_string()); false }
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
                    for line in BufReader::new(s).lines().map_while(Result::ok) {
                        logs.push(format!("[{name}] {line}"));
                    }
                });
            }
        }
        self.child = Some(child);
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
            let _ = c.kill(); let _ = c.wait();
        }
    }
    pub fn status_json(&mut self) -> Value {
        let running = self.running();
        json!({"name": self.name, "running": running, "pid": self.pid(),
            "uptimeSecs": self.started_at.map(|t| t.elapsed().as_secs()),
            "restarts": self.restarts, "lastError": self.last_error})
    }
}

pub struct CoreManager {
    pub dir: PathBuf,
    pub concord: ManagedProcess,
    pub yamabiko: Vec<ManagedProcess>, // parallel to enabled tsubasa nodes at last sync
    pub yamabiko_ids: Vec<String>,
}
impl CoreManager {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, concord: ManagedProcess::new("concord"),
            yamabiko: Vec::new(), yamabiko_ids: Vec::new() }
    }
    pub fn concord_config_path(&self) -> PathBuf { self.dir.join("concord.yaml") }
    pub fn concord_home(&self) -> PathBuf { self.dir.join("concord-home") }

    /// Write generated configs; validate with `concord -t` when the binary exists.
    pub fn render_all(&self, state: &AppState) -> Result<Value, String> {
        std::fs::create_dir_all(self.concord_home()).map_err(|e| e.to_string())?;
        let yaml = render_concord_yaml(state)?;
        std::fs::write(self.concord_config_path(), &yaml).map_err(|e| e.to_string())?;
        let eps = tsubasa_endpoints(state);
        let ydir = self.dir.join("yamabiko");
        std::fs::create_dir_all(&ydir).map_err(|e| e.to_string())?;
        for ep in &eps {
            let Some(node) = state.tsubasa_nodes.iter().find(|n| n.id == ep.node_id)
                else { continue };
            let path = ydir.join(format!("{}.toml", ep.node_id));
            std::fs::write(&path, render_yamabiko_toml(node, ep)).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            { use std::os::unix::fs::PermissionsExt;
              let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)); }
        }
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

    pub fn start_all(&mut self, state: &AppState) -> Result<Value, String> {
        let validation = self.render_all(state)?;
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
            for p in &mut self.yamabiko { p.stop(); }
            self.yamabiko = eps.iter().map(|e| ManagedProcess::new(&format!("yamabiko:{}", e.name))).collect();
            self.yamabiko_ids = want_ids;
        }
        for (proc, ep) in self.yamabiko.iter_mut().zip(&eps) {
            if !proc.running() {
                let cfg = self.dir.join("yamabiko").join(format!("{}.toml", ep.node_id));
                proc.spawn(&state.settings.yamabiko_bin,
                    &["-config".into(), cfg.to_string_lossy().into_owned()], &[])?;
            }
        }
        Ok(())
    }
    pub fn stop_all(&mut self) {
        self.concord.stop();
        for p in &mut self.yamabiko { p.stop(); }
    }
    /// Reload: re-render, restart yamabiko set if nodes changed, SIGHUP Concord
    /// (it keeps the old profile if the new one fails validation).
    pub fn reload(&mut self, state: &AppState) -> Result<Value, String> {
        let validation = self.render_all(state)?;
        // Node set / ports may have changed: restart yamabiko processes whose
        // config file changed by simply cycling the whole set (fast, loopback).
        for p in &mut self.yamabiko { p.stop(); }
        self.yamabiko_ids.clear();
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
        for (i, ep) in eps.iter().enumerate() {
            let proc = self.yamabiko.get_mut(i).map(|p| p.status_json());
            let metrics = http_get_json(&format!("127.0.0.1:{}", ep.metrics_port), "/", None)
                .unwrap_or(Value::Null);
            let control = http_get_json(&format!("127.0.0.1:{}", ep.control_port), "/status", None)
                .unwrap_or(Value::Null);
            nodes.push(json!({"nodeId": ep.node_id, "name": ep.name, "socksPort": ep.socks_port,
                "process": proc, "metrics": metrics, "control": control}));
        }
        json!({"concord": self.concord.status_json(), "tsubasa": nodes,
            "concordVersion": core_version(&state.settings.concord_bin),
            "yamabikoVersion": core_version(&state.settings.yamabiko_bin)})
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
        if let Ok(out) = Command::new(bin).arg(flag).output() {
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

/// Minimal HTTP/1.1 client for loopback control APIs (Concord / yamabiko).
pub fn http_request(addr: &str, method: &str, path: &str, bearer: Option<&str>,
                    body: Option<&str>) -> Result<(u16, String), String> {
    let mut stream = TcpStream::connect(addr).map_err(|e| format!("连接 {addr} 失败: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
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
    let (status, body) = http_request(addr, "GET", path, bearer, None)?;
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
