//! Panel-side core (Concord / yamabiko) update check + download.
//!
//! No GitHub API: unauthenticated API quota is per-IP and easily exhausted
//! on shared egress. `releases/latest` redirects to the tag, and the
//! `expanded_assets` fragment lists asset names; downloads go through the
//! plain release download URLs. Every asset is verified against the
//! release's SHA256SUMS (yamabiko: `SHA256SUMS-<version>`, Concord:
//! `SHA256SUMS`); no entry = no install.
//!
//! Updated binaries land in `<data>/bin/` because the systemd unit runs as
//! the tsurouter user with /usr/lib read-only. The caller points the
//! settings' bin path at the new file and restarts the core; the previous
//! binary/setting stay intact for rollback.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// One panel core update at a time: concurrent clicks/tabs would share
/// the tmp dir and staged file and corrupt each other's install.
static UPDATE_LOCK: Mutex<()> = Mutex::new(());
/// cores/check hits GitHub; cache briefly so reopening the system page
/// (or a viewer refreshing) does not re-query every time.
static CHECK_CACHE: Mutex<Option<(Instant, String, Value)>> = Mutex::new(None);

pub fn core_spec(id: &str) -> Option<(&'static str, &'static str)> {
    match id {
        "concord" => Some(("Concord", "concord-net/concord")),
        "yamabiko" => Some(("yamabiko", "AFK-in-RL/yamabiko")),
        _ => None,
    }
}

/// First version-like token of a `--version` line:
/// "concord 0.1.1+3" -> "0.1.1+3", "yamabiko 313.34 (wire…)" -> "313.34".
pub fn version_token(line: &str) -> Option<String> {
    for tok in line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '+')) {
        let t = tok.trim_matches('.');
        let parts: Vec<&str> = t.split('+').collect();
        let base = parts[0];
        if base.split('.').count() >= 2
            && base.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        {
            return Some(t.to_string());
        }
    }
    None
}

/// Equal ignoring a leading v; when one side lacks a +build suffix compare
/// the base only (concord prints 0.1.1 for tag v0.1.1+3).
pub fn version_matches(have: &str, want: &str) -> bool {
    let have = have.trim_start_matches('v');
    let want = want.trim_start_matches('v');
    if have.is_empty() || want.is_empty() { return false; }
    if have == want { return true; }
    let hb = have.split('+').next().unwrap_or(have);
    let wb = want.split('+').next().unwrap_or(want);
    (!have.contains('+') || !want.contains('+')) && hb == wb
}

/// Numeric ordering for update offers: a manually installed newer core
/// must not be "updated" down to the latest release tag. Unparseable
/// sides compare equal (matches-check already ran).
pub fn version_newer(want: &str, have: &str) -> bool {
    fn parts(v: &str) -> Vec<u64> {
        v.trim_start_matches('v').split('+').next().unwrap_or("")
            .split('.').map(|p| p.parse().unwrap_or(0)).collect()
    }
    fn build(v: &str) -> u64 {
        v.split('+').nth(1).and_then(|b| b.parse().ok()).unwrap_or(0)
    }
    let (w, h) = (parts(want), parts(have));
    for i in 0..w.len().max(h.len()) {
        let (a, b) = (w.get(i).copied().unwrap_or(0),
                      h.get(i).copied().unwrap_or(0));
        if a != b { return a > b; }
    }
    build(want) > build(have)
}

fn curl(args: &[&str], max_secs: &str) -> Result<Vec<u8>, String> {
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", max_secs, "--max-filesize", "2097152",
               "-A", "TsuRouter/0.1"])
        .args(args)
        .output()
        .map_err(|e| format!("无法运行 curl: {e}"))?;
    if !out.status.success() {
        return Err(format!("curl 失败: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(out.stdout)
}

fn urlencode(s: &str) -> String {
    s.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}

fn urldecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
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

/// Latest release tag via the releases/latest redirect (no API quota).
pub fn latest_tag(repo: &str) -> Result<String, String> {
    let url = format!("https://github.com/{repo}/releases/latest");
    let out = Command::new("curl")
        .args(["-sI", "--max-time", "15", "-A", "TsuRouter/0.1", &url])
        .output()
        .map_err(|e| format!("无法运行 curl: {e}"))?;
    let head = String::from_utf8_lossy(&out.stdout);
    parse_latest_tag(&head)
        .ok_or_else(|| format!("查不到 {repo} 最新版（网络或 GitHub 不可达）"))
}

/// Parse the releases/latest redirect from `curl -sI` output. Behind an
/// HTTP proxy the output starts with the proxy's own
/// `HTTP/1.1 200 Connection Established` block before the real 302, so
/// take the LAST status line and any Location header, never the first.
pub fn parse_latest_tag(head: &str) -> Option<String> {
    let mut status = 0u16;
    let mut tag = None;
    for line in head.lines() {
        if line.starts_with("HTTP/") {
            status = line.split_whitespace().nth(1)
                .and_then(|s| s.parse().ok()).unwrap_or(0);
            continue;
        }
        // Header name is case-insensitive; the tag value is not.
        let Some((name, loc)) = line.split_once(':') else { continue };
        if !name.eq_ignore_ascii_case("location") { continue; }
        if let Some(t) = loc.trim().split("/releases/tag/").nth(1) {
            let t = t.trim_end_matches('/');
            if !t.is_empty() && !t.contains('/') {
                tag = Some(urldecode(t));
            }
        }
    }
    if (300..400).contains(&status) { tag } else { None }
}

/// Asset file names of a release, parsed from the expanded_assets fragment.
pub fn parse_asset_names(html: &str) -> Vec<String> {
    let mut names = Vec::new();
    for part in html.split("releases/download/").skip(1) {
        // <tag>/<name>" — name ends at the quote.
        if let Some(rest) = part.split_once('/') {
            let name = rest.1.split('"').next().unwrap_or("");
            let name = urldecode(name);
            if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

pub fn asset_names(repo: &str, tag: &str) -> Result<Vec<String>, String> {
    let url = format!("https://github.com/{repo}/releases/expanded_assets/{}",
        urlencode(tag));
    let html = String::from_utf8_lossy(&curl(&[&url], "20")?).into_owned();
    let names = parse_asset_names(&html);
    if names.is_empty() { return Err(format!("{repo} {tag} 资产列表为空")); }
    Ok(names)
}

pub fn pick_asset(id: &str, names: &[String], arch: &str) -> Option<String> {
    let go_arch = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => return None,
    };
    // Second dash segment must start with a digit/v<digit> (the version),
    // so gui/panel variants never win over the core asset.
    let versioned = |n: &str, prefix: &str| n.strip_prefix(prefix)
        .and_then(|r| r.split('-').next())
        .map(|seg| seg.trim_start_matches('v')
            .chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false))
        .unwrap_or(false);
    let mut cands: Vec<&String> = names.iter().filter(|n| match id {
        // Bare binary, not the .tar.gz twin.
        "concord" => versioned(n, "concord-")
            && n.ends_with(&format!("-{arch}-unknown-linux-gnu")),
        "yamabiko" => versioned(n, "yamabiko-")
            && n.ends_with(&format!("-linux-{go_arch}.tar.gz")),
        _ => false,
    }).collect();
    cands.sort_by_key(|n| n.len());
    cands.first().map(|n| (*n).clone())
}

pub fn pick_sums(names: &[String], tag: &str) -> Option<String> {
    let exact = format!("SHA256SUMS-{}", tag.trim_start_matches('v'));
    if names.iter().any(|n| n == &exact) { return Some(exact); }
    if names.iter().any(|n| n == "SHA256SUMS") {
        return Some("SHA256SUMS".into());
    }
    names.iter()
        .find(|n| n.starts_with("SHA256SUMS-") && !n.ends_with(".sig"))
        .cloned()
}

/// Asset names come from a scraped HTML fragment; never let one become
/// a path (../, absolute, separators) when joined into the tmp dir.
fn safe_asset_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".."
        && name.chars().all(|c| c.is_ascii_alphanumeric()
            || matches!(c, '.' | '-' | '_' | '+'))
}

pub fn sums_entry(text: &str, asset: &str) -> Option<String> {
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(hash), Some(name)) = (it.next(), it.next()) else { continue };
        if name.trim_start_matches('*') == asset
            && hash.len() == 64
            && hash.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Some(hash.to_lowercase());
        }
    }
    None
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    Ok(format!("{:x}", Sha256::digest(&data)))
}

fn download(url: &str, dest: &Path, max_bytes: &str) -> Result<(), String> {
    let out = Command::new("curl")
        .args(["-fsSL", "--retry", "2", "--max-time", "300",
               "--max-filesize", max_bytes, "-A", "TsuRouter/0.1", "-o"])
        .arg(dest).arg(url)
        .output()
        .map_err(|e| format!("无法运行 curl: {e}"))?;
    if !out.status.success() {
        return Err(format!("下载失败 {url}: {}",
            String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(())
}

/// Installed version identity: `--version` token plus, when the
/// token lacks a +build suffix (Concord prints "0.1.1" for tag
/// v0.1.1+3), the build recovered from a panel-installed versioned
/// filename (bin/concord-0.1.1_3 -> 0.1.1+3). Without this, +3 and
/// +4 are indistinguishable and a build-only upgrade reads as
/// already-latest forever. External binaries (no versioned name)
/// keep the bare token.
pub fn installed_identity(token: Option<String>, bin: &str) -> Option<String> {
    let token = token?;
    if token.contains('+') { return Some(token); }
    let base = bin.rsplit('/').next().unwrap_or(bin);
    // <id>-<version>[_<build>] where version == token
    if let Some(rest) = base.split_once('-').map(|(_, r)| r) {
        if let Some(build) = rest.strip_prefix(&format!("{token}_")) {
            if !build.is_empty() && build.chars().all(|c| c.is_ascii_digit()) {
                return Some(format!("{token}+{build}"));
            }
        }
    }
    Some(token)
}

/// Is the installed identity the wanted tag? Exact when both carry
/// a build; a build-less identity against a +build tag is NOT
/// current (unknown build must not claim latest) unless the
/// filename identity above recovered the build.
pub fn identity_is_current(installed: &str, tag: &str) -> bool {
    let have = installed.trim_start_matches('v');
    let want = tag.trim_start_matches('v');
    if have == want { return true; }
    if want.contains('+') && !have.contains('+') { return false; }
    version_matches(have, want)
}

/// Does a probed binary's identity exactly match the target tag,
/// build included? The identity combines the `--version` token
/// with the build recovered from the versioned filename it will
/// live under (`path_for_identity`), so a token carrying a
/// different build, or a base that differs at all, never matches —
/// unlike a base-only comparison, which would happily reuse /
/// install a +3 binary under a +4 name when the token prints the
/// build. A missing/unparseable token never matches.
pub fn identity_matches_tag(token: Option<String>, path_for_identity: &str,
                            tag: &str) -> bool {
    installed_identity(token, path_for_identity)
        .map(|id| identity_is_current(&id, tag))
        .unwrap_or(false)
}

/// Reuse an already-downloaded dest only when it is a regular
/// file whose identity exactly matches the tag. Anything else at
/// dest — wrong version/build, unparseable, symlink, directory —
/// is deleted so the caller re-downloads instead of pointing the
/// settings at a binary that is not what its name claims (a
/// symlinked dest would otherwise be returned as "installed" and
/// the settings switched onto whatever it points at).
fn dest_reuse_ok(dest: &Path, tag: &str) -> bool {
    let Ok(md) = std::fs::symlink_metadata(dest) else { return false };
    if md.file_type().is_file() {
        let token = crate::cores::core_version(&dest.to_string_lossy())
            .and_then(|l| version_token(&l));
        if identity_matches_tag(token, &dest.to_string_lossy(), tag) {
            return true;
        }
    }
    let _ = std::fs::remove_file(dest)
        .or_else(|_| std::fs::remove_dir(dest));
    false
}

pub fn check_cores(concord_bin: &str, yamabiko_bin: &str) -> Value {
    let key = format!("{concord_bin}\n{yamabiko_bin}");
    if let Ok(cache) = CHECK_CACHE.lock() {
        if let Some((at, k, v)) = &*cache {
            if *k == key && at.elapsed() < Duration::from_secs(60) {
                return v.clone();
            }
        }
    }
    let v = json!({"cores": [check_core("concord", concord_bin),
                              check_core("yamabiko", yamabiko_bin)]});
    if let Ok(mut cache) = CHECK_CACHE.lock() {
        *cache = Some((Instant::now(), key, v.clone()));
    }
    v
}

pub fn check_core(id: &str, bin: &str) -> Value {
    let Some((name, repo)) = core_spec(id) else {
        return json!({"id": id, "error": "未知内核"});
    };
    let raw = crate::cores::core_version(bin);
    let installed = installed_identity(
        raw.as_deref().and_then(version_token), bin);
    match latest_tag(repo) {
        Ok(tag) => {
            let up = installed.as_deref()
                .map(|v| !identity_is_current(v, &tag)
                    && version_newer(&tag, v))
                .unwrap_or(true);
            json!({"id": id, "name": name, "installed": installed,
                   "installedRaw": raw, "latest": tag, "updateAvailable": up})
        }
        Err(e) => json!({"id": id, "name": name, "installed": installed,
                          "installedRaw": raw, "latest": null,
                          "updateAvailable": false, "error": e}),
    }
}

/// Transaction-level update lock: held by the caller across
/// download + settings switch + restart + rollback. Locking only the
/// download let a second update interleave its switch/restart and
/// then be overwritten by the first transaction's stale rollback.
pub struct UpdateGuard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);
pub fn try_acquire_update() -> Result<UpdateGuard, String> {
    match UPDATE_LOCK.try_lock() {
        Ok(g) => Ok(UpdateGuard(g)),
        Err(std::sync::TryLockError::Poisoned(p)) => Ok(UpdateGuard(p.into_inner())),
        Err(std::sync::TryLockError::WouldBlock) =>
            Err("已有内核更新正在进行，请等它完成".into()),
    }
}

pub enum Downloaded {
    AlreadyCurrent(String),
    Installed { tag: String, bin: PathBuf },
}

/// Download + verify + install the latest core into `<data>/bin/<id>-<version>`.
/// The running core is untouched; the caller switches the bin setting and
/// restarts, rolling the setting back if the restart fails. Previous
/// versioned binaries stay in bin/ for that rollback.
pub fn download_core(id: &str, current_bin: &str, data_dir: &Path)
    -> Result<Downloaded, String>
{
    let _guard = try_acquire_update()?;
    download_core_locked(id, current_bin, data_dir)
}

/// Caller must hold the transaction guard (try_acquire_update).
pub fn download_core_locked(id: &str, current_bin: &str, data_dir: &Path)
    -> Result<Downloaded, String>
{
    let (_, repo) = core_spec(id).ok_or("未知内核")?;
    let tag = latest_tag(repo)?;
    let installed = installed_identity(
        crate::cores::core_version(current_bin)
            .and_then(|l| version_token(&l)), current_bin);
    if let Some(v) = &installed {
        if identity_is_current(v, &tag) || !version_newer(&tag, v) {
            return Ok(Downloaded::AlreadyCurrent(tag));
        }
    }
    // Versioned destination: rollback is just pointing the setting back
    // at the previous file (overwriting bin/<id> in place would make a
    // second update's rollback restore the new binary). Reuse an
    // already-downloaded copy of this exact version.
    let bin_dir = data_dir.join("bin");
    // Tag comes from a redirect Location (percent-decoded): sanitize
    // before it becomes a filename so %2F-style tags cannot traverse.
    let safe_tag: String = tag.trim_start_matches('v').chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
            c } else { '_' }).collect();
    let dest = bin_dir.join(format!("{id}-{safe_tag}"));
    if dest_reuse_ok(&dest, &tag) {
        return Ok(Downloaded::Installed { tag, bin: dest });
    }
    let arch = std::env::consts::ARCH;
    let names = asset_names(repo, &tag)?;
    let asset = pick_asset(id, &names, arch)
        .ok_or_else(|| format!("{repo} {tag} 没有 {arch} 资产: {}", names.join(", ")))?;
    let sums_name = pick_sums(&names, &tag)
        .ok_or_else(|| format!("{repo} {tag} 没有 SHA256SUMS，拒绝未校验安装"))?;
    if !safe_asset_name(&asset) || !safe_asset_name(&sums_name) {
        return Err(format!("资产名不安全，拒绝安装: {asset} / {sums_name}"));
    }
    let base = format!("https://github.com/{repo}/releases/download/{}",
        urlencode(&tag));
    std::fs::create_dir_all(&bin_dir).map_err(|e| e.to_string())?;
    let tmp = bin_dir.join(format!(".{id}-update"));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let result = (|| -> Result<PathBuf, String> {
        let sums_path = tmp.join("SHA256SUMS");
        download(&format!("{base}/{}", urlencode(&sums_name)), &sums_path, "1048576")?;
        let sums = std::fs::read_to_string(&sums_path).map_err(|e| e.to_string())?;
        let expected = sums_entry(&sums, &asset)
            .ok_or_else(|| format!("SHA256SUMS 里没有 {asset} 条目，拒绝安装"))?;
        let asset_path = tmp.join(&asset);
        download(&format!("{base}/{}", urlencode(&asset)), &asset_path, "67108864")?;
        let digest = sha256_file(&asset_path)?;
        if digest != expected {
            return Err(format!("SHA256 校验失败: {asset}"));
        }
        // Extract / locate the binary.
        let bin_src = if asset.ends_with(".tar.gz") {
            // Reject traversal members before extracting anything.
            let list = Command::new("tar").args(["-tzf"]).arg(&asset_path)
                .output().map_err(|e| format!("无法运行 tar: {e}"))?;
            if !list.status.success() {
                return Err("压缩包目录读取失败".into());
            }
            for member in String::from_utf8_lossy(&list.stdout).lines() {
                if member.starts_with('/')
                    || member.split('/').any(|seg| seg == "..")
                {
                    return Err(format!("压缩包含不安全路径: {member}"));
                }
            }
            let out = Command::new("tar")
                .args(["--no-same-owner", "--no-same-permissions", "-xzf"])
                .arg(&asset_path).arg("-C").arg(&tmp)
                .output().map_err(|e| format!("无法运行 tar: {e}"))?;
            if !out.status.success() {
                return Err(format!("解压失败: {}",
                    String::from_utf8_lossy(&out.stderr).trim()));
            }
            find_file(&tmp, id).ok_or_else(|| format!("压缩包里找不到 {id} 二进制"))?
        } else {
            asset_path.clone()
        };
        let src_meta = std::fs::metadata(&bin_src).map_err(|e| e.to_string())?;
        if src_meta.len() > 134_217_728 {
            return Err("内核二进制异常过大，拒绝安装".into());
        }
        let staged = bin_dir.join(format!(".{id}.new-{}", std::process::id()));
        let staged_guard = StagedGuard(staged.clone());
        std::fs::copy(&bin_src, &staged).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staged,
                std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        }
        // The staged binary must actually run and report the target version
        // before it replaces anything.
        let got = crate::cores::core_version(&staged.to_string_lossy())
            .and_then(|l| version_token(&l));
        if !identity_matches_tag(got.clone(), &dest.to_string_lossy(), &tag) {
            return Err(format!("新二进制版本自检失败: 期望 {tag}，得到 {:?}",
                got));
        }
        // A stray directory/symlink at dest would make rename fail
        // forever; clear anything that is not a regular file.
        if let Ok(md) = std::fs::symlink_metadata(&dest) {
            if !md.file_type().is_file() {
                let _ = std::fs::remove_file(&dest)
                    .or_else(|_| std::fs::remove_dir(&dest));
            }
        }
        std::fs::rename(&staged, &dest).map_err(|e| e.to_string())?;
        staged_guard.disarm();
        Ok(dest.clone())
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(Downloaded::Installed { tag, bin: result? })
}

/// Removes the staged file on any early return (disk-full copy, failed
/// self-check) so partial binaries do not accumulate in bin/.
struct StagedGuard(PathBuf);
impl StagedGuard {
    fn disarm(mut self) { self.0 = PathBuf::new(); }
}
impl Drop for StagedGuard {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    // Never follow symlinks: a crafted archive must not point the
    // "binary" at a file outside the extraction dir.
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((d, depth)) = stack.pop() {
        if depth > 8 { continue; }
        for e in std::fs::read_dir(&d).ok()?.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() { continue; }
            let p = e.path();
            if ft.is_dir() { stack.push((p, depth + 1)); }
            else if ft.is_file()
                && p.file_name().map(|n| n == name).unwrap_or(false)
            {
                return Some(p);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_token_and_match() {
        assert_eq!(version_token("yamabiko 313.34 (wire protocol 2)").as_deref(),
            Some("313.34"));
        assert_eq!(version_token("concord 0.1.1").as_deref(), Some("0.1.1"));
        assert!(version_matches("0.1.1", "v0.1.1+3"));
        assert!(version_matches("312.25", "v312.25"));
        assert!(!version_matches("312.25", "v313.34"));
        assert!(!version_matches("0.1.1+2", "v0.1.1+3"));
    }
    #[test]
    fn build_identity_from_versioned_filename() {
        // Concord prints 0.1.1 for both +3 and +4; the panel's
        // versioned filename is the only build evidence.
        assert_eq!(installed_identity(Some("0.1.1".into()),
            "/var/lib/tsurouter/bin/concord-0.1.1_3").as_deref(),
            Some("0.1.1+3"));
        assert!(!identity_is_current("0.1.1+3", "v0.1.1+4"));
        assert!(version_newer("v0.1.1+4", "0.1.1+3"));
        assert!(identity_is_current("0.1.1+3", "v0.1.1+3"));
        // Token with build wins; external path stays bare and a
        // +build tag is not claimed current on unknown build.
        assert_eq!(installed_identity(Some("0.1.1+2".into()),
            "/x/bin/concord-0.1.1_3").as_deref(), Some("0.1.1+2"));
        assert_eq!(installed_identity(Some("0.1.1".into()),
            "/usr/lib/tsurouter/bin/concord").as_deref(), Some("0.1.1"));
        assert!(!identity_is_current("0.1.1", "v0.1.1+4"));
        assert!(identity_is_current("313.34", "v313.34"));
        // Transaction lock excludes a second holder.
        let _g = try_acquire_update().unwrap();
        assert!(try_acquire_update().is_err());
    }
    #[test]
    fn dest_reuse_and_staged_identity_exact() {
        // Token build must match the tag build exactly: a +3
        // binary staged for a +4 tag is rejected even though the
        // base matches; build-less token + versioned dest name
        // (Concord) matches; wrong base / no token never match.
        let dest = "/data/bin/concord-0.1.1_4";
        assert!(identity_matches_tag(Some("0.1.1".into()), dest, "v0.1.1+4"));
        assert!(identity_matches_tag(Some("0.1.1+4".into()), dest, "v0.1.1+4"));
        assert!(!identity_matches_tag(Some("0.1.1+3".into()), dest, "v0.1.1+4"));
        assert!(!identity_matches_tag(Some("0.1.0".into()), dest, "v0.1.1+4"));
        assert!(!identity_matches_tag(None, dest, "v0.1.1+4"));
        assert!(identity_matches_tag(Some("313.34".into()),
            "/data/bin/yamabiko-313.34", "v313.34"));
        assert!(!identity_matches_tag(Some("312.25".into()),
            "/data/bin/yamabiko-313.34", "v313.34"));

        // dest_reuse_ok against real files: exact match reuses;
        // mismatch / symlink is deleted so caller re-downloads.
        let dir = std::env::temp_dir()
            .join(format!("tsu-core-reuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = |path: &Path, line: &str| {
            std::fs::write(path, format!("#!/bin/sh\necho {line}\n")).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path,
                    std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        };
        let dest = dir.join("concord-0.1.1_4");
        fake(&dest, "concord 0.1.1");
        assert!(dest_reuse_ok(&dest, "v0.1.1+4"));
        assert!(dest.exists());
        // Same name, content reports the older build: not reused.
        fake(&dest, "concord 0.1.1+3");
        assert!(!dest_reuse_ok(&dest, "v0.1.1+4"));
        assert!(!dest.exists(), "mismatched dest must be deleted");
        // Wrong base version: not reused, deleted.
        fake(&dest, "concord 0.1.0");
        assert!(!dest_reuse_ok(&dest, "v0.1.1+4"));
        assert!(!dest.exists());
        // Symlink dest is never reused, even to a matching binary.
        let real = dir.join("real");
        fake(&real, "concord 0.1.1");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &dest).unwrap();
        assert!(!dest_reuse_ok(&dest, "v0.1.1+4"));
        assert!(std::fs::symlink_metadata(&dest).is_err(),
            "symlink dest must be deleted");
        assert!(real.exists());
        // Missing dest: no reuse, nothing to delete.
        assert!(!dest_reuse_ok(&dest, "v0.1.1+4"));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn latest_tag_redirect_parse() {
        // Direct: plain 302.
        assert_eq!(parse_latest_tag(
            "HTTP/1.1 302 Found\r\nLocation: https://github.com/AFK-in-RL/yamabiko/releases/tag/v313.34\r\n\r\n"
        ).as_deref(), Some("v313.34"));
        // Behind an HTTP proxy curl -sI prints the proxy CONNECT block
        // (200) before the real 302; first-status parsing broke this.
        assert_eq!(parse_latest_tag(
            "HTTP/1.1 200 Connection Established\r\n\r\nHTTP/1.1 302 Found\r\nlocation: https://github.com/concord-net/concord/releases/tag/v0.1.1%2B3\r\n\r\n"
        ).as_deref(), Some("v0.1.1+3"));
        // No redirect / error page: no tag.
        assert_eq!(parse_latest_tag("HTTP/1.1 200 OK\r\n\r\n"), None);
        assert_eq!(parse_latest_tag("HTTP/1.1 404 Not Found\r\nLocation: https://github.com/x/y/releases/tag/v1\r\n"), None);
        // Version ordering: never offer a downgrade.
        assert!(version_newer("v313.34", "312.25"));
        assert!(!version_newer("v312.25", "313.34"));
        assert!(!version_newer("v313.34", "313.34"));
        assert!(version_newer("v0.1.1+3", "0.1.1+2"));
        assert!(!version_newer("v0.1.1+2", "0.1.1+3"));
        assert!(version_newer("v0.1.2", "0.1.1+9"));
    }
    #[test]
    fn asset_picking() {
        let names: Vec<String> = [
            "SHA256SUMS-313.34", "SHA256SUMS-313.34.sig",
            "yamabiko-313.34-linux-amd64.tar.gz",
            "yamabiko-313.34-linux-arm64.tar.gz",
            "yamabiko-313.34-darwin-arm64.tar.gz",
        ].iter().map(|s| s.to_string()).collect();
        assert_eq!(pick_asset("yamabiko", &names, "x86_64").as_deref(),
            Some("yamabiko-313.34-linux-amd64.tar.gz"));
        assert_eq!(pick_asset("yamabiko", &names, "aarch64").as_deref(),
            Some("yamabiko-313.34-linux-arm64.tar.gz"));
        assert_eq!(pick_sums(&names, "v313.34").as_deref(), Some("SHA256SUMS-313.34"));
        let conc: Vec<String> = [
            "SHA256SUMS",
            "concord-v0.1.1.3-x86_64-unknown-linux-gnu",
            "concord-v0.1.1.3-x86_64-unknown-linux-gnu.tar.gz",
            "concord-v0.1.1.3-aarch64-unknown-linux-gnu",
        ].iter().map(|s| s.to_string()).collect();
        assert_eq!(pick_asset("concord", &conc, "x86_64").as_deref(),
            Some("concord-v0.1.1.3-x86_64-unknown-linux-gnu"));
        assert_eq!(pick_sums(&conc, "v0.1.1+3").as_deref(), Some("SHA256SUMS"));
        // gui variant / wrong arch / unknown arch never picked.
        let gui: Vec<String> = ["yamabiko-gui-linux-amd64.tar.gz",
            "yamabiko-313.34-linux-arm64.tar.gz"]
            .iter().map(|s| s.to_string()).collect();
        assert_eq!(pick_asset("yamabiko", &gui, "x86_64"), None);
        assert_eq!(pick_asset("yamabiko", &names, "riscv64"), None);
        // Exact-version sums wins over a stray other-version file.
        let multi: Vec<String> = ["SHA256SUMS-312.25", "SHA256SUMS-313.34"]
            .iter().map(|s| s.to_string()).collect();
        assert_eq!(pick_sums(&multi, "v313.34").as_deref(),
            Some("SHA256SUMS-313.34"));
        assert!(safe_asset_name("yamabiko-313.34-linux-amd64.tar.gz"));
        assert!(!safe_asset_name("../evil"));
        assert!(!safe_asset_name("/etc/passwd"));
        assert!(!safe_asset_name("a/b"));
        assert!(!safe_asset_name(".."));
    }
    #[test]
    fn expanded_assets_and_sums_parse() {
        let html = r#"<a href="/AFK-in-RL/yamabiko/releases/download/v313.34/SHA256SUMS-313.34">x</a>
<a href="/concord-net/concord/releases/download/v0.1.1%2B3/concord-v0.1.1.3-x86_64-unknown-linux-gnu">y</a>"#;
        assert_eq!(parse_asset_names(html),
            vec!["SHA256SUMS-313.34", "concord-v0.1.1.3-x86_64-unknown-linux-gnu"]);
        let h = "a".repeat(64);
        let sums = format!("{h} *yamabiko-313.34-linux-amd64.tar.gz\n{}  other\n", "b".repeat(64));
        assert_eq!(sums_entry(&sums, "yamabiko-313.34-linux-amd64.tar.gz").as_deref(),
            Some(h.as_str()));
        assert_eq!(sums_entry(&sums, "missing"), None);
        assert_eq!(sums_entry("abc123 *x", "x"), None);
    }
}
