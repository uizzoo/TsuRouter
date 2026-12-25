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
    if st.adaptive_busy_paths > 0 && st.adaptive_idle_paths >= st.adaptive_busy_paths {
        st.adaptive_idle_paths = st.adaptive_busy_paths.saturating_sub(1).max(1);
    }
    st.adaptive_idle_mins = st.adaptive_idle_mins.clamp(1, 1440);
    st.adaptive_busy_secs = st.adaptive_busy_secs.clamp(1, 3600);
    st.adaptive_cooldown_secs = st.adaptive_cooldown_secs.min(86400);
    if st.adaptive_busy_kbps == 0 { st.adaptive_busy_kbps = 256; }
    if st.adaptive_busy_conns == 0 { st.adaptive_busy_conns = 4; }
    st.yamabiko_idle_sleep_mins = st.yamabiko_idle_sleep_mins.min(1440);
    let enabled = state.tsubasa_nodes.iter().filter(|n| n.enabled).count() as u32;
    if st.yamabiko_port_base == 0
        || (enabled > 0 && st.yamabiko_port_base as u32 + enabled * 4 - 1 > 65535) {
        st.yamabiko_port_base = 21000;
    }
}

#[derive(Clone)]
pub struct Store {
    pub dir: PathBuf,
    pub state: Arc<RwLock<AppState>>,
}
impl Store {
    pub fn open(dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建数据目录失败: {e}"))?;
        let path = dir.join("state.json");
        let mut state: AppState = if path.exists() {
            let text = std::fs::read_to_string(&path).map_err(|e| format!("读取 state.json 失败: {e}"))?;
            serde_json::from_str(&text).map_err(|e| format!("state.json 解析失败: {e}"))?
        } else { AppState::default() };
        if state.concord_secret.is_empty() {
            state.concord_secret = crate::auth::random_token();
        }
        sanitize_legacy(&mut state);
        let store = Self { dir: dir.to_path_buf(), state: Arc::new(RwLock::new(state)) };
        store.save()?;
        Ok(store)
    }
    pub fn save(&self) -> Result<(), String> {
        let state = self.state.read().unwrap().clone();
        self.save_state(&state)
    }
    fn save_state(&self, state: &AppState) -> Result<(), String> {
        let text = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;
        let tmp = self.dir.join(format!("state.json.tmp.{}-{:?}",
            std::process::id(), std::thread::current().id()));
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            // The SSH menu/CLI is often run as root while the service runs as
            // the tsurouter user. Preserve the data directory's ownership so
            // a root-run menu cannot lock the service out of its own state.
            if let (Ok(tmp_meta), Ok(dir_meta)) =
                (std::fs::metadata(&tmp), std::fs::metadata(&self.dir)) {
                if tmp_meta.uid() != dir_meta.uid() || tmp_meta.gid() != dir_meta.gid() {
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
        std::fs::rename(&tmp, self.dir.join("state.json")).map_err(|e| e.to_string())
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
        incoming.validate()?;
        // Never let a backup silently replace credentials with empty ones.
        let current = self.snapshot();
        if incoming.admin_password_hash.is_empty() {
            incoming.admin_password_hash = current.admin_password_hash;
        }
        if incoming.concord_secret.is_empty() { incoming.concord_secret = current.concord_secret; }
        if incoming.viewer_password_hash.is_empty() {
            incoming.viewer_password_hash = current.viewer_password_hash;
        }
        sanitize_legacy(&mut incoming);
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
    #[test]
    fn legacy_values_sanitized_not_frozen() {
        let dir = std::env::temp_dir()
            .join(format!("tsurouter-test-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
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
}
