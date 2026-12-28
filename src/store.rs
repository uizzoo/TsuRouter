use crate::model::AppState;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// Older versions accepted values the new validation rejects (paths>8,
/// fec.gen>256, keepalive "1h", port base that only fit the old 3-port
/// stride). Clamp on load so one legacy field cannot freeze every
/// subsequent panel write.
fn sanitize_legacy(state: &mut AppState) {
    for n in &mut state.tsubasa_nodes {
        let a = &mut n.advanced;
        if let Some(p) = a.paths { a.paths = Some(p.clamp(1, 8)); }
        if let Some(g) = a.fec_gen { a.fec_gen = Some(g.clamp(1, 256)); }
        if let Some(m) = a.fec_min { a.fec_min = Some(m.min(64).min(a.fec_gen.unwrap_or(64))); }
        if let Some(t) = a.fec_target {
            if !(t > 0.0 && t < 1.0) { a.fec_target = Some(0.001); }
        }
        if let Some(k) = &a.keepalive {
            if crate::tsubasa::validate_keepalive(k).is_err() {
                a.keepalive = Some("15s".into());
            } else {
                a.keepalive = Some(k.trim().to_string());
            }
        }
    }
    let st = &mut state.settings;
    st.adaptive_idle_paths = st.adaptive_idle_paths.clamp(1, 8);
    if st.adaptive_busy_paths > 8 { st.adaptive_busy_paths = 8; }
    // busy=1 can never satisfy idle<busy (idle is at least 1), so it
    // would fail validation forever. Raise it to the smallest usable
    // busy value instead of silently dropping the cap to 0 (=node paths).
    if st.adaptive_busy_paths == 1 { st.adaptive_busy_paths = 2; }
    if st.adaptive_busy_paths > 0 && st.adaptive_idle_paths >= st.adaptive_busy_paths {
        st.adaptive_idle_paths = st.adaptive_busy_paths.saturating_sub(1).max(1);
    }
    st.adaptive_idle_mins = st.adaptive_idle_mins.clamp(1, 1440);
    st.adaptive_busy_secs = st.adaptive_busy_secs.clamp(1, 3600);
    st.adaptive_cooldown_secs = st.adaptive_cooldown_secs.min(86400);
    if st.adaptive_busy_kbps == 0 { st.adaptive_busy_kbps = 256; }
    st.adaptive_busy_kbps = st.adaptive_busy_kbps.min(10_000_000);
    if st.adaptive_busy_conns == 0 { st.adaptive_busy_conns = 4; }
    st.adaptive_busy_conns = st.adaptive_busy_conns.min(1_000_000);
    st.yamabiko_idle_sleep_mins = st.yamabiko_idle_sleep_mins.min(1440);
    // 0 = unlimited is a deliberate setting; only clamp above the cap.
    st.yamabiko_threads = st.yamabiko_threads.min(64);
    if !["rule", "global", "direct"].contains(&st.mode.as_str()) {
        st.mode = "rule".into();
    }
    if !["mixed", "system", "gvisor"].contains(&st.tun_stack.as_str()) {
        st.tun_stack = "mixed".into();
    }
    if !["debug", "info", "warning", "error", "silent"].contains(&st.log_level.as_str()) {
        st.log_level = "info".into();
    }
    if st.tun_device.is_empty() || st.tun_device.len() > 15
        || !st.tun_device.chars().all(|c| c.is_ascii_alphanumeric()
            || matches!(c, '-' | '_' | '.')) {
        st.tun_device = "tsurouter0".into();
    }
    st.lan_cidrs.retain(|c| valid_cidr(c));
    let controller_port = match st.concord_controller.parse::<std::net::SocketAddr>() {
        Ok(a) if a.port() != 0 => a.port(),
        _ => {
            st.concord_controller = "0.0.0.0:19090".into();
            19090
        }
    };
    let enabled = state.tsubasa_nodes.iter().filter(|n| n.enabled).count() as u32;
    let range_conflicts = |base: u16| -> bool {
        if base == 0 { return true; }
        if enabled == 0 { return false; }
        let lo = base as u32;
        let hi = lo + enabled * 4 - 1;
        hi > 65535
            || (lo..=hi).contains(&(controller_port as u32))
            || (st.mixed_port != 0 && (lo..=hi).contains(&(st.mixed_port as u32)))
    };
    if range_conflicts(st.yamabiko_port_base) && !range_conflicts(21000) {
        st.yamabiko_port_base = 21000;
    }
}

fn valid_cidr(s: &str) -> bool {
    let Some((ip, prefix)) = s.split_once('/') else { return false };
    let Ok(addr) = ip.parse::<std::net::IpAddr>() else { return false };
    let Ok(prefix) = prefix.parse::<u32>() else { return false };
    prefix <= if addr.is_ipv6() { 128 } else { 32 }
}

/// Cross-process write lock via flock(2) on a persistent lockfile.
/// The previous O_EXCL + mtime-staleness scheme could steal a live
/// lock (holder descheduled >10s, or clock/mtime in the future making
/// a crashed holder's lock look fresh forever) and its Drop unlinked
/// whatever file sat at the path — possibly another process's fresh
/// lock. flock is released by the kernel on crash/exit, needs no
/// staleness heuristic, and the file is never unlinked (unlinking a
/// flock file lets a second process create a new inode and lock that
/// instead, defeating the lock).
struct SaveLock { _file: std::fs::File }
impl SaveLock {
    fn acquire(dir: &Path) -> Result<Self, String> {
        Self::acquire_timeout(dir, std::time::Duration::from_secs(3))
    }
    fn acquire_timeout(dir: &Path, timeout: std::time::Duration) -> Result<Self, String> {
        let path = dir.join("state.json.lock");
        let file = open_lockfile(dir, &path)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            extern "C" { fn flock(fd: i32, operation: i32) -> i32; }
            const LOCK_EX: i32 = 2;
            const LOCK_NB: i32 = 4;
            let deadline = std::time::Instant::now() + timeout;
            loop {
                if unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0 {
                    return Ok(Self { _file: file });
                }
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::WouldBlock {
                    return Err(format!("锁定 state.json 写锁失败: {err}"));
                }
                if std::time::Instant::now() >= deadline {
                    return Err("state.json 正被其他进程写入，请稍后重试".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        #[cfg(not(unix))]
        {
            let _ = timeout;
            Ok(Self { _file: file })
        }
    }
}

fn open_lockfile(dir: &Path, path: &Path) -> Result<std::fs::File, String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // The data dir itself is 0700; a permissive lockfile mode lets
        // both the service user and a root-run menu open it regardless
        // of who created it first (a root-created 0600 file would lock
        // the service out of its own state).
        opts.mode(0o666);
    }
    match opts.open(path) {
        Ok(f) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                // Repair a lockfile created by an older version (0600,
                // possibly root-owned) when we are able to: chmod if we
                // own it, chown to the data-dir owner if we are root.
                let _ = f.set_permissions(std::fs::Permissions::from_mode(0o666));
                if let (Ok(fm), Ok(dm)) = (f.metadata(), std::fs::metadata(dir)) {
                    if fm.uid() != dm.uid() || fm.gid() != dm.gid() {
                        let owner = format!("{}:{}", dm.uid(), dm.gid());
                        match std::process::Command::new("chown")
                            .arg(&owner).arg(path).status() {
                            Ok(st) if st.success() => {}
                            _ => eprintln!(
                                "warning: chown {} 为 {owner} 失败，服务用户可能无法写 state.json",
                                path.display()),
                        }
                    }
                }
            }
            Ok(f)
        }
        // Not writable (e.g. root-created 0644): flock(LOCK_EX) works
        // on a read-only fd, so fall back to that instead of failing.
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            std::fs::File::open(path)
                .map_err(|e| format!("打开 state.json 写锁失败: {e}"))
        }
        Err(e) => Err(format!("创建 state.json 写锁失败: {e}")),
    }
}

fn fixup(state: &mut AppState) {
    if state.concord_secret.is_empty() {
        state.concord_secret = crate::auth::random_token();
    }
    sanitize_legacy(state);
}

#[derive(Clone)]
pub struct Store {
    pub dir: PathBuf,
    pub state: Arc<RwLock<AppState>>,
}
impl Store {
    fn load(dir: &Path) -> Result<(AppState, Option<String>), String> {
        let path = dir.join("state.json");
        if path.exists() {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("读取 state.json 失败: {e}"))?;
            let state = serde_json::from_str(&text)
                .map_err(|e| format!("state.json 解析失败: {e}"))?;
            Ok((state, Some(text)))
        } else {
            Ok((AppState::default(), None))
        }
    }

    /// Writable open (serve / menu / import): persists load-time
    /// fixups, but re-reads under the write lock first so a fixup save
    /// can never clobber a concurrent panel/menu write that landed
    /// after our initial read.
    pub fn open(dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建数据目录失败: {e}"))?;
        let (mut state, original) = Self::load(dir)?;
        let before = serde_json::to_string(&state).unwrap_or_default();
        fixup(&mut state);
        let changed = original.is_none()
            || serde_json::to_string(&state).unwrap_or_default() != before;
        let store = Self { dir: dir.to_path_buf(), state: Arc::new(RwLock::new(state)) };
        if changed {
            store.persist_fixup(original.as_deref())?;
        }
        Ok(store)
    }

    /// Read-only open (check / render / diagnostics / list / backup):
    /// never creates the data dir and never writes fixups back, so a
    /// read-only CLI invocation cannot rewrite state.json at all.
    /// Fixups still apply in memory for this process's view.
    pub fn open_readonly(dir: &Path) -> Result<Self, String> {
        let (mut state, _) = Self::load(dir)?;
        fixup(&mut state);
        Ok(Self { dir: dir.to_path_buf(), state: Arc::new(RwLock::new(state)) })
    }

    fn persist_fixup(&self, original: Option<&str>) -> Result<(), String> {
        let _lock = SaveLock::acquire(&self.dir)?;
        let path = self.dir.join("state.json");
        let current = match std::fs::read_to_string(&path) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("读取 state.json 失败: {e}")),
        };
        if current.as_deref() == original {
            // Nobody else wrote since our read: persist our fixups.
            let state = self.state.read().unwrap().clone();
            return self.write_state_locked(&state);
        }
        // Someone else wrote in between. Their version wins: re-parse,
        // re-apply fixups to *that*, adopt it in memory, and only
        // write if fixups still change something.
        let mut fresh: AppState = match &current {
            Some(t) => serde_json::from_str(t)
                .map_err(|e| format!("state.json 解析失败: {e}"))?,
            None => AppState::default(),
        };
        let before = serde_json::to_string(&fresh).unwrap_or_default();
        fixup(&mut fresh);
        let changed = current.is_none()
            || serde_json::to_string(&fresh).unwrap_or_default() != before;
        *self.state.write().unwrap() = fresh.clone();
        if changed {
            self.write_state_locked(&fresh)?;
        }
        Ok(())
    }

    pub fn save(&self) -> Result<(), String> {
        let state = self.state.read().unwrap().clone();
        self.save_state(&state)
    }
    fn save_state(&self, state: &AppState) -> Result<(), String> {
        // Cross-process write lock (panel service vs SSH menu/CLI):
        // serializes the tmp-write+rename so two processes cannot
        // interleave replacements. This does not merge divergent
        // in-memory snapshots (menu edits still need a service
        // restart, as the menu itself says), it only prevents torn
        // or reordered file replacement.
        let _lock = SaveLock::acquire(&self.dir)?;
        self.write_state_locked(state)
    }
    /// Caller must hold SaveLock.
    fn write_state_locked(&self, state: &AppState) -> Result<(), String> {
        let text = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;
        // Random create_new tmp at 0600 from birth: state.json holds
        // secrets, so it must never exist world-readable (the old code
        // created with the umask default and chmodded afterwards),
        // and a predictable name would let a local user pre-plant a
        // symlink for root's menu to write through.
        let mut tmp = None;
        let mut file = None;
        for _ in 0..16 {
            let cand = self.dir.join(format!(
                "state.json.tmp.{}-{}", std::process::id(),
                &crate::auth::random_token()[..16]));
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&cand) {
                Ok(f) => { tmp = Some(cand); file = Some(f); break; }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("创建 state.json 临时文件失败: {e}")),
            }
        }
        let (Some(tmp), Some(mut f)) = (tmp, file) else {
            return Err("创建 state.json 临时文件失败: 随机名反复冲突".into());
        };
        let result = (|| -> Result<(), String> {
            use std::io::Write;
            f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                f.set_permissions(std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| e.to_string())?;
                // The SSH menu/CLI is often run as root while the service
                // runs as the tsurouter user. Preserve the data
                // directory's ownership so a root-run menu cannot lock
                // the service out of its own state.
                if let (Ok(tmp_meta), Ok(dir_meta)) =
                    (f.metadata(), std::fs::metadata(&self.dir)) {
                    if tmp_meta.uid() != dir_meta.uid()
                        || tmp_meta.gid() != dir_meta.gid() {
                        let owner = format!("{}:{}", dir_meta.uid(), dir_meta.gid());
                        let status = std::process::Command::new("chown")
                            .arg(&owner).arg(&tmp).status()
                            .map_err(|e| format!("chown state.json 失败: {e}"))?;
                        if !status.success() {
                            return Err(format!("chown state.json 为 {owner} 失败"));
                        }
                    }
                }
            }
            // Flush data + metadata (mode/owner) to disk before the
            // rename so a power loss cannot leave state.json pointing
            // at a zero-length/partial or wrongly-permissioned file.
            f.sync_all().map_err(|e| e.to_string())?;
            drop(f);
            std::fs::rename(&tmp, self.dir.join("state.json"))
                .map_err(|e| e.to_string())?;
            // fsync the directory so the rename itself is durable.
            #[cfg(unix)]
            if let Ok(d) = std::fs::File::open(&self.dir) { let _ = d.sync_all(); }
            Ok(())
        })();
        if result.is_err() {
            // Never leave a secret-bearing tmp behind on failure.
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
    pub fn snapshot(&self) -> AppState { self.state.read().unwrap().clone() }
    /// Mutate + validate + persist atomically; rolls back on validation failure.
    pub fn update<F: FnOnce(&mut AppState) -> Result<(), String>>(&self, f: F) -> Result<AppState, String> {
        let mut guard = self.state.write().unwrap();
        let backup = guard.clone();
        if let Err(e) = f(&mut guard).and_then(|_| guard.validate()) {
            *guard = backup;
            return Err(e);
        }
        // Persist while holding the write lock: concurrent updates must
        // not interleave tmp-file writes/renames, and a save failure
        // rolls the in-memory state back too.
        if let Err(e) = self.save_state(&guard) {
            *guard = backup;
            return Err(e);
        }
        Ok(guard.clone())
    }
    pub fn backup_json(&self) -> Result<String, String> {
        serde_json::to_string_pretty(&self.snapshot()).map_err(|e| e.to_string())
    }
    pub fn restore_json(&self, text: &str) -> Result<AppState, String> {
        let mut incoming: AppState = serde_json::from_str(text)
            .map_err(|e| format!("备份解析失败: {e}"))?;
        // Sanitize BEFORE validating: a backup from an older version
        // may carry values the current validation rejects (paths>8,
        // busy_paths=1, threads>64…); clamping first is the whole
        // point of sanitize_legacy, validating first made restore of
        // such backups impossible.
        sanitize_legacy(&mut incoming);
        // Never let a backup silently replace credentials with empty ones.
        let current = self.snapshot();
        if incoming.admin_password_hash.is_empty() {
            incoming.admin_password_hash = current.admin_password_hash;
        }
        if incoming.concord_secret.is_empty() { incoming.concord_secret = current.concord_secret; }
        if incoming.viewer_password_hash.is_empty() {
            incoming.viewer_password_hash = current.viewer_password_hash;
        }
        if incoming.concord_secret.is_empty() {
            incoming.concord_secret = crate::auth::random_token();
        }
        incoming.validate()?;
        let mut guard = self.state.write().unwrap();
        let backup = guard.clone();
        *guard = incoming;
        if let Err(e) = self.save_state(&guard) {
            *guard = backup;
            return Err(e);
        }
        Ok(guard.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("tsurouter-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    #[test]
    fn legacy_values_sanitized_not_frozen() {
        let dir = temp_dir("legacy");
        std::fs::write(dir.join("state.json"), r#"{
          "settings": {"yamabikoPortBase": 65530},
          "tsubasaNodes": [
            {"id":"a","name":"A","server":"a.example:1","password":"pw",
             "advanced":{"paths":12,"fecGen":512,"fecMin":99,"fecTarget":0,"keepalive":"1h"}},
            {"id":"b","name":"B","server":"b.example:1","password":"pw"}
          ]}"#).unwrap();
        let store = Store::open(&dir).unwrap();
        let st = store.snapshot();
        assert_eq!(st.settings.yamabiko_port_base, 21000);
        assert_eq!(st.tsubasa_nodes[0].advanced.paths, Some(8));
        assert_eq!(st.tsubasa_nodes[0].advanced.keepalive.as_deref(), Some("15s"));
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        // Unrelated write works again.
        assert!(store.update(|s| { s.settings.mode = "global".into(); Ok(()) }).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn sanitize_busy_paths_one_and_threads() {
        let dir = temp_dir("busy1");
        std::fs::write(dir.join("state.json"), r#"{
          "settings": {"adaptiveIdlePaths": 1, "adaptiveBusyPaths": 1,
                       "yamabikoThreads": 999}}"#).unwrap();
        let store = Store::open(&dir).unwrap();
        let st = store.snapshot();
        assert_eq!(st.settings.adaptive_busy_paths, 2);
        assert_eq!(st.settings.yamabiko_threads, 64);
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn readonly_open_never_writes() {
        let dir = temp_dir("readonly");
        let legacy = r#"{"settings": {"adaptiveBusyPaths": 1}}"#;
        std::fs::write(dir.join("state.json"), legacy).unwrap();
        let store = Store::open_readonly(&dir).unwrap();
        // Fixup visible in memory, file untouched on disk.
        assert_eq!(store.snapshot().settings.adaptive_busy_paths, 2);
        assert_eq!(std::fs::read_to_string(dir.join("state.json")).unwrap(), legacy);
        // Missing dir: no creation either.
        let missing = dir.join("nope");
        let _ = Store::open_readonly(&missing).unwrap();
        assert!(!missing.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn restore_legacy_backup_sanitizes_before_validate() {
        let dir = temp_dir("restore");
        let store = Store::open(&dir).unwrap();
        let restored = store.restore_json(r#"{
          "settings": {"adaptiveBusyPaths": 1, "yamabikoThreads": 999},
          "tsubasaNodes": [
            {"id":"a","name":"A","server":"a.example:1","password":"pw",
             "advanced":{"paths":12,"keepalive":"1h"}}
          ]}"#).unwrap();
        assert_eq!(restored.settings.adaptive_busy_paths, 2);
        assert_eq!(restored.settings.yamabiko_threads, 64);
        assert_eq!(restored.tsubasa_nodes[0].advanced.paths, Some(8));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[cfg(unix)]
    #[test]
    fn flock_excludes_second_holder_and_file_persists() {
        let dir = temp_dir("flock");
        let lock = SaveLock::acquire(&dir).unwrap();
        // A second holder must time out, not steal the lock — even
        // though the lockfile's mtime is fresh/stale/future.
        assert!(SaveLock::acquire_timeout(
            &dir, std::time::Duration::from_millis(100)).is_err());
        drop(lock);
        // Drop must not unlink: the file stays for the next holder
        // (same inode), and re-acquiring works immediately.
        assert!(dir.join("state.json.lock").exists());
        let _lock2 = SaveLock::acquire_timeout(
            &dir, std::time::Duration::from_millis(100)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
