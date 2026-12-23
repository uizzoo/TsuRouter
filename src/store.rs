use crate::model::AppState;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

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
        // Migration: <=0.1.2 defaulted the Concord controller to loopback.
        // The controller is now LAN-facing (secret-protected) for zashboard.
        // Only the exact old default is migrated; a custom address is kept.
        if state.settings.concord_controller == "127.0.0.1:19090" {
            state.settings.concord_controller = "0.0.0.0:19090".into();
        }
        let store = Self { dir: dir.to_path_buf(), state: Arc::new(RwLock::new(state)) };
        store.save()?;
        Ok(store)
    }
    pub fn save(&self) -> Result<(), String> {
        let state = self.state.read().unwrap();
        let text = serde_json::to_string_pretty(&*state).map_err(|e| e.to_string())?;
        let tmp = self.dir.join("state.json.tmp");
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
        let snap = guard.clone();
        drop(guard);
        self.save()?;
        Ok(snap)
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
        *self.state.write().unwrap() = incoming;
        self.save()?;
        Ok(self.snapshot())
    }
}
