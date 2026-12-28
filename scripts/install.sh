#!/usr/bin/env bash
# TsuRouter installer for Debian 12/13 (Proxmox VE LXC first).
# TsuRouter itself is GPL-3.0-or-later. The optional cores are NOT bundled:
#   - Concord: GPL-3.0-or-later, downloaded from concord-net/concord releases.
#   - yamabiko/tsubasa: PolyForm Noncommercial 1.0.0 (source-available, NOT
#     open source). Downloading it is only permitted for noncommercial use;
#     commercial use needs a separate licence from its author.
set -euo pipefail

PREFIX=/usr/lib/tsurouter
DATA_DIR=/var/lib/tsurouter
FROM_SOURCE=0; SKIP_CORES=0; ALLOW_UNVERIFIED=0; GATEWAY=0; BINARY=""; FORCE_CORES=0
# Set when a core download / service install fails but the rest of
# the install can continue; the script still exits non-zero at the
# end so callers (update.sh, automation) do not see false success.
CORE_FAILED=0; SERVICE_FAILED=0
ACCEPT_NONCOMMERCIAL="${ACCEPT_NONCOMMERCIAL:-0}"
CONCORD_VERSION="${CONCORD_VERSION:-latest}"
YAMABIKO_VERSION="${YAMABIKO_VERSION:-latest}"

usage() {
  cat <<'EOF'
Usage: install.sh [options]
  --binary PATH          install this prebuilt tsurouter binary
  --from-source          build tsurouter with cargo (installs rustup if needed)
  --skip-cores           do not download Concord / yamabiko
  --force-cores          re-download cores even if installed version matches
  --gateway              also install sysctl + nftables LAN-gateway rules
  --allow-unverified     allow a core download without a SHA256SUMS entry
  --accept-noncommercial accept yamabiko/tsubasa PolyForm Noncommercial terms
Env: CONCORD_VERSION, YAMABIKO_VERSION (release tag or "latest")
EOF
}
while [ $# -gt 0 ]; do
  case "$1" in
    --binary)
      if [ $# -lt 2 ] || [ -z "$2" ] || [ "${2#--}" != "$2" ]; then
        echo "--binary 需要一个文件路径参数" >&2; usage; exit 2
      fi
      BINARY="$2"; shift 2;;
    --from-source) FROM_SOURCE=1; shift;;
    --skip-cores) SKIP_CORES=1; shift;;
    --force-cores) FORCE_CORES=1; shift;;
    --gateway) GATEWAY=1; shift;;
    --allow-unverified) ALLOW_UNVERIFIED=1; shift;;
    --accept-noncommercial) ACCEPT_NONCOMMERCIAL=1; shift;;
    -h|--help) usage; exit 0;;
    *) echo "unknown option: $1" >&2; usage; exit 2;;
  esac
done

# --- core version helpers (extracted by tests; keep markers) ---
# Root must never execute a core binary the service user can write:
# state.json may point at $DATA_DIR/bin/<core>-<version> (panel
# downloads, tsurouter-writable), and a planted binary there would
# run as root on every install/update. Identity therefore comes
# from the versioned filename when present; only an unversioned
# binary in an expected directory is probed, and then dropped to
# the tsurouter user. Anything else (outside the expected dirs,
# symlink, missing) has unknown identity and is never executed.

# filename_identity BIN: bin/concord-0.1.1_3 -> 0.1.1+3,
# bin/yamabiko-313.34 -> 313.34; unversioned name -> empty.
filename_identity() {
  local base
  base="$(basename "$1")"
  if [[ "$base" =~ ^(concord|yamabiko)-([0-9]+(\.[0-9]+)+)(_([0-9]+))?$ ]]; then
    if [ -n "${BASH_REMATCH[5]:-}" ]; then
      printf '%s+%s' "${BASH_REMATCH[2]}" "${BASH_REMATCH[5]}"
    else
      printf '%s' "${BASH_REMATCH[2]}"
    fi
  fi
}
# Expected core locations: panel/script versioned files under
# $DATA_DIR/bin, or the root-owned $PREFIX/bin default.
bin_path_expected() {
  local dir
  dir="$(dirname "$1")"
  [ "$dir" = "${DATA_DIR:-/var/lib/tsurouter}/bin" ] \
    || [ "$dir" = "${PREFIX:-/usr/lib/tsurouter}/bin" ]
}
# probe_version BIN FLAG: run BIN FLAG as the tsurouter user (never
# as root), only for a regular non-symlink file in an expected
# directory. Prints the first version-like token, empty on any
# failure (including no runuser / no tsurouter user: fail closed).
probe_version() {
  local bin="$1" flag="$2" out
  [ -f "$bin" ] && [ ! -L "$bin" ] && [ -x "$bin" ] || return 0
  bin_path_expected "$bin" || return 0
  command -v runuser >/dev/null 2>&1 || return 0
  out="$(runuser -u tsurouter -- /usr/bin/env -i \
      HOME="${DATA_DIR:-/var/lib/tsurouter}" PATH=/usr/bin:/bin \
      timeout -k 1 5 "$bin" "$flag" 2>&1 | head -n 1)" || true
  printf '%s' "$out" | grep -oE '[0-9]+(\.[0-9]+)+(\+[0-9]+)?' | head -n 1 || true
}
# version_matches HAVE WANT: equal ignoring a leading v. A
# build-less HAVE does NOT match a +build WANT (Concord prints
# 0.1.1 for both v0.1.1+3 and +4; unknown build must not claim
# current). HAVE with build vs build-less WANT matches on base.
version_matches() {
  local have="${1#v}" want="${2#v}"
  [ -n "$have" ] && [ -n "$want" ] || return 1
  [ "$have" = "$want" ] && return 0
  case "$want" in *+*) case "$have" in *+*) return 1;; *) return 1;; esac;; esac
  [ "${have%%+*}" = "$want" ] && return 0
  return 1
}
# installed_identity BIN TOKEN: recover a +build the token lacks
# from a versioned filename (bin/concord-0.1.1_3 -> 0.1.1+3).
installed_identity() {
  local bin="$1" have="$2" fid
  case "$have" in *+*|"") printf '%s' "$have"; return;; esac
  fid="$(filename_identity "$bin")"
  case "$fid" in
    "${have}+"*) printf '%s' "$fid";;
    *) printf '%s' "$have";;
  esac
}
# bin_identity BIN FLAG: version identity without root execution.
# Versioned filename wins; unversioned files are probed dropped.
# Missing/symlink/outside-expected-dir -> empty (unknown).
bin_identity() {
  local bin="$1" flag="$2" id have
  [ -f "$bin" ] && [ ! -L "$bin" ] || return 0
  bin_path_expected "$bin" || return 0
  id="$(filename_identity "$bin")"
  if [ -n "$id" ]; then printf '%s' "$id"; return; fi
  have="$(probe_version "$bin" "$flag")"
  [ -n "$have" ] && installed_identity "$bin" "$have"
  return 0
}
# Kept name for callers/tests: same no-root-exec identity.
installed_version() { bin_identity "$1" "$2"; }
# version_newer A B: A strictly newer than B (numeric segments,
# then +build; build-less counts as build 0). Mirrors core_update.rs.
version_newer() {
  local a="${1#v}" b="${2#v}" ab bb abu=0 bbu=0 i x y
  ab="${a%%+*}"; bb="${b%%+*}"
  case "$a" in *+*) abu="${a##*+}";; esac
  case "$b" in *+*) bbu="${b##*+}";; esac
  case "$abu" in *[!0-9]*|"") abu=0;; esac
  case "$bbu" in *[!0-9]*|"") bbu=0;; esac
  local -a ap bp
  IFS=. read -r -a ap <<<"$ab"
  IFS=. read -r -a bp <<<"$bb"
  for ((i = 0; i < ${#ap[@]} || i < ${#bp[@]}; i++)); do
    x="${ap[i]:-0}"; y="${bp[i]:-0}"
    x="${x//[!0-9]/}"; y="${y//[!0-9]/}"
    [ -n "$x" ] || x=0; [ -n "$y" ] || y=0
    [ "$((10#$x))" -gt "$((10#$y))" ] && return 0
    [ "$((10#$x))" -lt "$((10#$y))" ] && return 1
  done
  [ "$((10#$abu))" -gt "$((10#$bbu))" ]
}
# Resolve "latest" to a release tag via the GitHub API (cheap; no asset).
resolve_latest() {
  python3 - "$1" <<'PYEOF' 2>/dev/null
import json, sys, urllib.request
req = urllib.request.Request(
    f"https://api.github.com/repos/{sys.argv[1]}/releases/latest",
    headers={"User-Agent": "TsuRouter-installer",
             "Accept": "application/vnd.github+json"})
print(json.load(urllib.request.urlopen(req, timeout=15)).get("tag_name", ""))
PYEOF
}
# state_bin KEY: raw settings value from state.json ("" if absent).
state_bin() {
  python3 - "${DATA_DIR:-/var/lib/tsurouter}/state.json" "$1" 2>/dev/null <<'PYEOF'
import json, sys
try:
    print(json.load(open(sys.argv[1]))["settings"].get(sys.argv[2], ""))
except Exception:
    print("")
PYEOF
}
# switch_state_bin KEY NEW EXPECTED_OLD: compare-and-swap the bin
# path in state.json under flock. The current value is re-checked
# inside the lock against the value the caller based its decision
# on; a concurrent panel/menu switch aborts instead of being
# clobbered by a stale decision. The lockfile is forced to 0666 +
# data-dir owner (a root-created 0644 lockfile would lock the
# service user out of its own state); a symlinked lockfile is
# refused, never followed. No state.json + EXPECTED_OLD="" is a
# no-op (the $PREFIX/bin default is effective); no state.json with
# a non-empty EXPECTED_OLD is an inconsistency and fails.
switch_state_bin() {
  local data="${DATA_DIR:-/var/lib/tsurouter}"
  if [ ! -f "$data/state.json" ]; then
    if [ -n "$3" ]; then
      echo "state.json 不存在，但决策时 $1 生效路径为 $3，不一致，未切换" >&2
      return 1
    fi
    return 0
  fi
  python3 - "$data" "$1" "$2" "$3" <<'PYEOF'
import fcntl, json, os, stat, sys, tempfile
data, key, value, expected = sys.argv[1:5]
lock_path = os.path.join(data, "state.json.lock")
try:
    fd = os.open(lock_path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o666)
except OSError as e:
    print(f"打开 state.json.lock 失败: {e}", file=sys.stderr); sys.exit(1)
if not stat.S_ISREG(os.fstat(fd).st_mode):
    print("state.json.lock 不是普通文件，拒绝", file=sys.stderr); sys.exit(1)
dst = os.stat(data)
try:
    os.fchmod(fd, 0o666)
    os.fchown(fd, dst.st_uid, dst.st_gid)
except OSError as e:
    print(f"修复 state.json.lock 权限/属主失败: {e}", file=sys.stderr); sys.exit(1)
lock = os.fdopen(fd, "r+")
fcntl.flock(lock, fcntl.LOCK_EX)
path = os.path.join(data, "state.json")
try:
    with open(path) as f:
        state = json.load(f)
except Exception as e:
    print(f"读取 state.json 失败: {e}", file=sys.stderr); sys.exit(1)
current = state.get("settings", {}).get(key, "") or ""
if current != expected:
    print(f"state.json {key} 已被并发修改: 决策时 {expected!r}，"
          f"当前 {current!r}，未切换（请重跑安装脚本重新判断）",
          file=sys.stderr)
    sys.exit(3)
state.setdefault("settings", {})[key] = value
fd, tmp = tempfile.mkstemp(dir=data, prefix="state.json.tmp.")
try:
    with os.fdopen(fd, "w") as f:
        json.dump(state, f, ensure_ascii=False, indent=2)
        f.write("\n"); f.flush(); os.fsync(f.fileno())
    os.chmod(tmp, 0o600)
    os.chown(tmp, dst.st_uid, dst.st_gid)
    os.rename(tmp, path)
    dfd = os.open(data, os.O_DIRECTORY)
    try: os.fsync(dfd)
    finally: os.close(dfd)
except BaseException as e:
    try: os.unlink(tmp)
    except OSError: pass
    print(f"写入 state.json 失败: {e}", file=sys.stderr); sys.exit(1)
PYEOF
}
# install_core SRC ID STATE_KEY TAG FLAG EXPECTED_OLD
# TAG is the actual release tag (from fetch_core) or the prefix
# copy's identity — never re-resolved here, so the versioned
# filename always names the binary actually installed. The staged
# binary is probed as tsurouter in $DATA_DIR/bin and must report
# TAG before it is named dest; after naming, the filename identity
# is re-checked against TAG. chown failures and state-switch
# failures are hard errors with the inconsistency spelled out
# (dest/prefix updated but state still pointing elsewhere).
# Sets INSTALLED_DEST on success.
install_core() {
  local src="$1" id="$2" key="$3" tag="$4" flag="$5" old="$6"
  local safe dest staging probed ident rc
  if [ -z "$tag" ]; then
    echo "$id 安装失败: 没有实际 tag，拒绝用猜测版本命名" >&2; return 1
  fi
  safe="$(printf '%s' "${tag#v}" | tr -c 'A-Za-z0-9._-' '_')"
  if [ -L "${DATA_DIR}/bin" ]; then
    echo "$id 安装失败: $DATA_DIR/bin 是符号链接，拒绝写入" >&2; return 1
  fi
  install -d -o tsurouter -g tsurouter -m 0755 "$DATA_DIR/bin" || return 1
  dest="$DATA_DIR/bin/${id}-${safe}"
  staging="$(mktemp "$DATA_DIR/bin/.${id}.staging.XXXXXX")" || return 1
  if ! install_atomic "$src" "$staging"; then
    rm -f "$staging"; echo "$id 安装失败: 暂存 $staging 失败，未切换 state" >&2
    return 1
  fi
  probed="$(probe_version "$staging" "$flag")"
  ident=""; [ -n "$probed" ] && ident="$(installed_identity "$dest" "$probed")"
  if [ -z "$ident" ] || ! version_matches "$ident" "$tag"; then
    rm -f "$staging"
    echo "$id 自检失败: 期望 $tag，实际 ${probed:-无版本输出}，未命名、未切换 state（生效路径不变）" >&2
    return 1
  fi
  if ! mv -f "$staging" "$dest"; then
    rm -f "$staging"; echo "$id 安装失败: 命名 $dest 失败，未切换 state" >&2
    return 1
  fi
  sync "$DATA_DIR/bin" 2>/dev/null || true
  if ! chown tsurouter:tsurouter "$dest"; then
    echo "$id 安装不一致: $dest 已命名但 chown tsurouter 失败，未切换 state（生效路径仍为 ${old:-$PREFIX/bin/$id}）" >&2
    return 1
  fi
  if ! chmod 0755 "$dest"; then
    echo "$id 安装不一致: $dest 已命名但 chmod 0755 失败，未切换 state（生效路径仍为 ${old:-$PREFIX/bin/$id}）" >&2
    return 1
  fi
  ident="$(filename_identity "$dest")"
  if ! version_matches "$ident" "$tag"; then
    echo "$id 安装不一致: 命名后 identity ${ident:-空} 与 tag $tag 不符，未切换 state" >&2
    return 1
  fi
  INSTALLED_DEST="$dest"
  # $PREFIX/bin copy stays as the no-state default; root-owned so
  # the service user cannot replace what a later root install or
  # a state-less start would run.
  if ! install_atomic "$src" "$PREFIX/bin/$id"; then
    echo "$id 安装不一致: $dest 已安装，但 $PREFIX/bin/$id 同步失败，未切换 state（生效路径仍为 ${old:-$PREFIX/bin/$id}）" >&2
    return 1
  fi
  if ! chown root:root "$PREFIX/bin/$id" || ! chmod 0755 "$PREFIX/bin/$id"; then
    echo "$id 安装不一致: $dest 已安装，但 $PREFIX/bin/$id 属主/权限修复失败，未切换 state" >&2
    return 1
  fi
  rc=0; switch_state_bin "$key" "$dest" "$old" || rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "$id 安装不一致: $dest 与 $PREFIX/bin/$id 已更新，但 state.json $key 未切换（仍为 $(state_bin "$key")，期望旧值 ${old:-空}），生效内核不是新装的 $tag" >&2
    return 1
  fi
  if [ -f "$DATA_DIR/state.json" ] && [ "$(state_bin "$key")" != "$dest" ]; then
    echo "$id 安装不一致: state.json $key 回读为 $(state_bin "$key")，不是 $dest" >&2
    return 1
  fi
  echo "$id $tag 已安装到 $dest 并切换 state.json 生效路径"
}
# sync_prefix_from_effective ID FLAG EFF_BIN EFF_ID: effective is
# current but the $PREFIX/bin default is missing/stale — copy the
# effective binary over it (root-owned 0755) and verify identity,
# so losing state.json cannot resurrect an old core.
sync_prefix_from_effective() {
  local id="$1" flag="$2" eff_bin="$3" eff_id="$4" got
  if ! install_atomic "$eff_bin" "$PREFIX/bin/$id" \
      || ! chown root:root "$PREFIX/bin/$id" \
      || ! chmod 0755 "$PREFIX/bin/$id"; then
    echo "$id 不一致: 生效版 $eff_id 已最新，但同步 $PREFIX/bin/$id 失败（无 state 时会跑旧版）" >&2
    return 1
  fi
  # Verify by content, not identity alone: the plain prefix name
  # cannot encode a +build, so its probed identity (0.1.1) never
  # equals a build-carrying effective identity (0.1.1+4) even when
  # the bytes are identical.
  got="$(bin_identity "$PREFIX/bin/$id" "$flag")"
  if ! cmp -s "$eff_bin" "$PREFIX/bin/$id" \
      || { [ "$got" != "$eff_id" ] && [ "$got" != "${eff_id%%+*}" ]; }; then
    echo "$id 不一致: $PREFIX/bin/$id 同步后与生效版 $eff_id 不一致（identity ${got:-空}）" >&2
    return 1
  fi
  echo "$id 已把生效版 $eff_id 同步到 $PREFIX/bin/$id"
}
# reconcile_core ID NAME REPO WANT FLAG STATE_KEY RAW_OLD
# Decides current / download / skip for one core. RAW_OLD is the
# state.json value the decision is based on ("" = prefix default);
# RECONCILE_OLD carries the CAS expectation for a later download
# install (updated if a local switch happened first).
# Returns: 0 = current (prefix verified in sync),
#          1 = download needed,
#          2 = skip download (latest unresolvable or local switch
#              failed; CORE_FAILED set only on real failure —
#              an unresolvable latest with a usable core is a
#              warning, never reported as "already latest").
reconcile_core() {
  local id="$1" name="$2" repo="$3" want="$4" flag="$5" key="$6" raw="$7"
  local prefix_bin="$PREFIX/bin/$id" eff_bin eff_id prefix_id target=""
  eff_bin="$raw"; [ -n "$eff_bin" ] || eff_bin="$prefix_bin"
  eff_id="$(bin_identity "$eff_bin" "$flag")"
  if [ "$eff_bin" = "$prefix_bin" ]; then prefix_id="$eff_id"
  else prefix_id="$(bin_identity "$prefix_bin" "$flag")"; fi
  RECONCILE_OLD="$raw"
  if [ "$want" = "latest" ]; then
    target="$(resolve_latest "$repo")"
  else
    target="$want"
  fi
  # satisfies IDENTITY: identity is the target, or (latest only)
  # newer than it — a manually installed newer core is not
  # downgraded to the latest release. Pinned wants exact.
  _satisfies() {
    [ -n "$1" ] || return 1
    version_matches "$1" "$target" && return 0
    [ "$want" = "latest" ] && version_newer "$1" "$target"
  }
  if [ "${FORCE_CORES:-0}" -eq 1 ]; then
    if [ -z "$target" ]; then
      # Forced re-download will likely fail at the same API, but
      # local unification (newer prefix -> effective) still runs.
      local saved_failed="${CORE_FAILED:-0}"
      _local_unify "$id" "$name" "$flag" "$key" "$raw" \
        "$eff_bin" "$eff_id" "$prefix_bin" "$prefix_id" || true
      # A failed pre-switch is superseded by the forced download
      # below (its own CAS/install reports any real failure).
      CORE_FAILED="$saved_failed"
      echo "$name 查不到最新版，按 --force-cores 仍尝试下载"
    else
      echo "$name 按 --force-cores 重新下载 $target（生效 ${eff_id:-无}）"
    fi
    return 1
  fi
  if [ -z "$target" ]; then
    # Latest unresolvable: skip only the download. Local
    # unification still runs, and the result is explicitly NOT
    # "already latest" — an old prefix copy switched in because
    # the effective binary is missing does not become current.
    local unify_rc=0
    _local_unify "$id" "$name" "$flag" "$key" "$raw" \
      "$eff_bin" "$eff_id" "$prefix_bin" "$prefix_id" || unify_rc=$?
    if [ "$unify_rc" -eq 0 ]; then
      eff_id="$prefix_id"
    elif [ "$unify_rc" -eq 2 ]; then
      return 2
    fi
    if [ -z "$eff_id" ]; then
      echo "$name 查不到最新版且无可用生效内核，尝试下载" >&2
      return 1
    fi
    echo "跳过 $name 下载：查不到最新版（网络/API），保留生效版 $eff_id（未确认已最新；--force-cores 可强制）"
    return 2
  fi
  if ! _satisfies "$eff_id" && _satisfies "$prefix_id"; then
    # Prefix copy already satisfies the target; switch effective
    # over instead of downloading.
    if install_core "$prefix_bin" "$id" "$key" "$prefix_id" "$flag" "$raw"; then
      RECONCILE_OLD="$INSTALLED_DEST"
      echo "$name 生效路径已切换到 $prefix_id（与目标 $target 一致）"
      return 0
    fi
    CORE_FAILED=1; return 2
  fi
  if _satisfies "$eff_id"; then
    if [ "$eff_bin" != "$prefix_bin" ] && ! cmp -s "$eff_bin" "$prefix_bin"; then
      if [ "$want" = "latest" ] && [ -n "$prefix_id" ] \
          && version_newer "$prefix_id" "$eff_id"; then
        # Prefix is even newer: unify effective up to it.
        if install_core "$prefix_bin" "$id" "$key" "$prefix_id" "$flag" "$raw"; then
          RECONCILE_OLD="$INSTALLED_DEST"
          echo "$name 生效路径已切换到更新的 $prefix_id"
          return 0
        fi
        CORE_FAILED=1; return 2
      fi
      sync_prefix_from_effective "$id" "$flag" "$eff_bin" "$eff_id" \
        || { CORE_FAILED=1; return 2; }
    fi
    echo "跳过 $name 下载：生效版本 $eff_id 与目标 $target 一致（--force-cores 可强制重下）"
    return 0
  fi
  echo "$name 生效 ${eff_id:-无/未知}，目标 $target，需要下载"
  return 1
}
# _local_unify ID NAME FLAG KEY RAW EFF_BIN EFF_ID PREFIX_BIN PREFIX_ID
# Latest unknown: if the prefix copy is newer than effective (or
# effective is missing/unknown) switch effective to it. Returns
# 0 = switched, 1 = nothing to unify, 2 = switch failed.
_local_unify() {
  local id="$1" name="$2" flag="$3" key="$4" raw="$5"
  local eff_bin="$6" eff_id="$7" prefix_bin="$8" prefix_id="$9"
  [ "$eff_bin" != "$prefix_bin" ] || return 1
  [ -n "$prefix_id" ] || return 1
  if [ -n "$eff_id" ] && ! version_newer "$prefix_id" "$eff_id"; then
    return 1
  fi
  echo "$name 本地统一：prefix 版 $prefix_id 切换为生效（原生效 ${eff_id:-无/未知}）"
  if install_core "$prefix_bin" "$id" "$key" "$prefix_id" "$flag" "$raw"; then
    RECONCILE_OLD="$INSTALLED_DEST"
    return 0
  fi
  CORE_FAILED=1
  return 2
}
# Safe archive extraction: reject absolute/.. members and
# symlink/hardlink entries (same policy as panel core update).
safe_extract() {
  python3 - "$1" "$2" <<'PYEOF'
import os, sys, tarfile, zipfile
archive, dest = sys.argv[1:3]
os.makedirs(dest, exist_ok=True)
def safe(name):
    return name and not name.startswith("/") and ".." not in name.split("/")
if zipfile.is_zipfile(archive):
    with zipfile.ZipFile(archive) as z:
        for info in z.infolist():
            if not safe(info.filename):
                print(f"压缩包含不安全路径: {info.filename}", file=sys.stderr); sys.exit(1)
            mode = (info.external_attr >> 16) & 0o170000
            if mode == 0o120000:
                print(f"压缩包含符号链接: {info.filename}", file=sys.stderr); sys.exit(1)
        z.extractall(dest)
else:
    with tarfile.open(archive, "r:*") as t:
        members = t.getmembers()
        for m in members:
            if not safe(m.name) or m.issym() or m.islnk():
                print(f"压缩包含不安全路径: {m.name}", file=sys.stderr); sys.exit(1)
        t.extractall(dest, members=[m for m in members if m.isfile() or m.isdir()])
PYEOF
}
# --- end core version helpers ---

# install_atomic SRC DEST [MODE]: copy to a mktemp file in DEST's directory
# and rename over DEST. Overwriting a running binary in place fails with
# "Text file busy"; rename does not, and readers never see a half-written
# file. The random name also avoids fixed-path symlink races.
install_atomic() {
  local src="$1" dest="$2" mode="${3:-0755}" tmp
  tmp="$(mktemp "$(dirname "$dest")/.$(basename "$dest").new.XXXXXX")" || return 1
  if ! install -m "$mode" "$src" "$tmp"; then rm -f "$tmp"; return 1; fi
  # Flush before rename: a power loss must not leave DEST pointing at
  # a zero-length/partial binary. Clean the tmp up on any failure.
  if ! sync "$tmp" 2>/dev/null; then
    if ! sync; then rm -f "$tmp"; return 1; fi
  fi
  if ! mv -f "$tmp" "$dest"; then rm -f "$tmp"; return 1; fi
  sync "$(dirname "$dest")" 2>/dev/null || true
}

[ "$(id -u)" -eq 0 ] || { echo "请以 root 运行（LXC 内: sudo -i）" >&2; exit 1; }
. /etc/os-release 2>/dev/null || true
case "${ID:-}" in
  debian) case "${VERSION_ID:-}" in 12|13) ;; *) echo "警告: 未测试的 Debian 版本 ${VERSION_ID:-?}（目标 12/13）";; esac;;
  *) echo "警告: 非 Debian 系统（${ID:-unknown}），继续但不保证可用";;
esac
ARCH="$(uname -m)"
case "$ARCH" in x86_64|aarch64) ;; *) echo "不支持的架构: $ARCH" >&2; exit 1;; esac

echo "== 环境检测 =="
if [ -e /dev/net/tun ]; then echo "TUN 设备: 存在"; else
  echo "TUN 设备: 缺失！非特权 LXC 需在 PVE 宿主机配置（见 docs/pve-lxc.md）:"
  echo "  features: nesting=1"
  echo "  lxc.cgroup2.devices.allow: c 10:200 rwm"
  echo "  lxc.mount.entry: /dev/net/tun dev/net/tun none bind,create=file"
fi
command -v systemctl >/dev/null && echo "systemd: 存在" || echo "systemd: 缺失（面板可手动运行，无法开机自启）"
ip -brief addr 2>/dev/null | head -n 5 || true

echo "== 安装依赖 =="
export DEBIAN_FRONTEND=noninteractive
DEPS="curl ca-certificates nftables iproute2 python3 tar unzip openssl"
MISSING=""
for pkg in $DEPS; do
  dpkg-query -W -f='${Status}' "$pkg" 2>/dev/null | grep -q "install ok installed" \
    || MISSING="$MISSING $pkg"
done
if [ -z "$MISSING" ]; then
  echo "依赖已齐全，跳过 apt"
else
  echo "更新软件源（网络慢时可能需要几分钟）…"
  apt-get -o Acquire::Retries=2 -o Acquire::http::Timeout=20 -o Acquire::https::Timeout=20 update
  # shellcheck disable=SC2086
  apt-get install -y $MISSING
fi

id tsurouter >/dev/null 2>&1 || useradd --system --home-dir "$DATA_DIR" --shell /usr/sbin/nologin tsurouter
install -d -o tsurouter -g tsurouter -m 0700 "$DATA_DIR"
# $PREFIX/bin must be root-owned 0755: it held tsurouter-owned
# 0700 before, letting the service user replace binaries a later
# root install (or a state-less start) would run. Refuse symlinks
# so install -d cannot be redirected at a service-writable dir.
if [ -L "$PREFIX" ] || [ -L "$PREFIX/bin" ]; then
  echo "错误: $PREFIX 或 $PREFIX/bin 是符号链接，拒绝安装" >&2; exit 1
fi
install -d -o root -g root -m 0755 "$PREFIX" "$PREFIX/bin"
for core in concord yamabiko; do
  if [ -f "$PREFIX/bin/$core" ] && [ ! -L "$PREFIX/bin/$core" ]; then
    chown root:root "$PREFIX/bin/$core"
    chmod 0755 "$PREFIX/bin/$core"
  fi
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(dirname "$SCRIPT_DIR")"

if [ -n "$BINARY" ]; then
  [ -f "$BINARY" ] || { echo "--binary 文件不存在: $BINARY" >&2; exit 1; }
  install_atomic "$BINARY" "$PREFIX/tsurouter"
elif [ "$FROM_SOURCE" -eq 1 ]; then
  if ! command -v cargo >/dev/null; then
    echo "安装 Rust 工具链 (rustup, minimal)…"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
    export PATH="$HOME/.cargo/bin:$PATH"
  fi
  (cd "$REPO_DIR" && cargo build --release)
  install_atomic "$REPO_DIR/target/release/tsurouter" "$PREFIX/tsurouter"
else
  # Default: prebuilt release binary, no Rust toolchain needed.
  ASSET="tsurouter-${ARCH}-unknown-linux-gnu"
  BASE="https://github.com/uizzoo/TsuRouter/releases/latest/download"
  echo "下载预编译二进制 $ASSET …"
  # Download to a mktemp file in $PREFIX and rename over the target:
  # overwriting a running binary fails with "Text file busy", rename
  # does not. HTTPS only, including redirects.
  DL_TMP="$(mktemp "$PREFIX/.tsurouter.new.XXXXXX")"
  SUMS_TMP="$(mktemp)"
  # Clean partial downloads on interrupt/failure too, not just on the
  # explicit error paths below.
  trap 'rm -f "$DL_TMP" "$SUMS_TMP"' EXIT INT TERM
  if ! curl -fL --proto '=https' --tlsv1.2 --retry 3 -o "$DL_TMP" "$BASE/$ASSET"; then
    echo "下载 $ASSET 失败" >&2; exit 1
  fi
  # A missing/unfetchable SHA256SUMS must fail closed, not silently
  # install an unverified binary. --allow-unverified is the explicit
  # escape hatch (e.g. a mirror that does not carry the sums file).
  # Parse the sums entry tolerantly: "hash  name", "hash *name"
  # (binary mode) and CRLF line endings all occur in the wild.
  EXPECTED=""
  if curl -fsL --proto '=https' --tlsv1.2 -o "$SUMS_TMP" \
       "$BASE/SHA256SUMS-${ARCH}-unknown-linux-gnu"; then
    EXPECTED="$(awk -v a="$ASSET" '
      { name = $2; sub(/^\*/, "", name); sub(/\r$/, "", name)
        if (name == a) { print tolower($1); exit } }' "$SUMS_TMP")"
  fi
  if [ -n "$EXPECTED" ]; then
    ACTUAL="$(sha256sum "$DL_TMP" | awk '{print tolower($1)}')"
    if [ "$ACTUAL" != "$EXPECTED" ]; then
      echo "SHA256 校验失败: $ASSET（期望 $EXPECTED，实际 $ACTUAL），已中止安装" >&2
      exit 1
    fi
    echo "SHA256 校验通过: $ASSET"
  elif [ "$ALLOW_UNVERIFIED" -eq 1 ]; then
    echo "警告: SHA256SUMS 下载失败或无 $ASSET 条目，按 --allow-unverified 继续"
  else
    echo "SHA256SUMS 下载失败或无 $ASSET 条目，已中止安装（确认风险后加 --allow-unverified，或用 --binary 安装本地文件）" >&2
    exit 1
  fi
  rm -f "$SUMS_TMP"
  chmod 0755 "$DL_TMP"
  sync "$DL_TMP" 2>/dev/null || sync
  mv -f "$DL_TMP" "$PREFIX/tsurouter"
  sync "$PREFIX" 2>/dev/null || true
  trap - EXIT INT TERM
fi

# SSH menu / CLI entry point: `tsurouter menu`, shortcut: bare `tr`
ln -sf "$PREFIX/tsurouter" /usr/local/bin/tsurouter
cat > /usr/local/bin/tr <<'TREOF'
#!/bin/sh
# TsuRouter shortcut: bare `tr` in a terminal opens the SSH menu.
# With arguments (or piped stdin) it falls through to the system tr(1),
# so scripts that use tr keep working unchanged.
if [ $# -eq 0 ] && [ -t 0 ] && [ -t 1 ]; then
  exec /usr/lib/tsurouter/tsurouter menu
fi
if [ "$1" = "menu" ]; then
  exec /usr/lib/tsurouter/tsurouter menu
fi
for real in /usr/bin/tr /bin/tr; do
  [ -x "$real" ] && exec "$real" "$@"
done
echo "tr: system tr not found" >&2
exit 127
TREOF
chmod 0755 /usr/local/bin/tr

# Download a GitHub release asset matching a python regex, verify SHA256SUMS.
# Sets FETCHED_TAG to the release's actual tag_name; install_core
# names the versioned file from it instead of re-resolving
# "latest" (a second resolve could return a newer tag than the
# binary actually downloaded). Exit codes: 0 ok; 3 SHA256 mismatch
# (caller must abort — possible tampering); 4 no usable SHA256SUMS
# entry and --allow-unverified not given; 1 any other
# download/API failure. A SHA256SUMS *download* failure follows
# the same --allow-unverified semantics as a missing entry, for
# both cores and the tsurouter binary itself.
FETCHED_TAG=""
fetch_core() {
  local repo="$1" version="$2" pattern="$3" dest="$4" out rc=0 line
  FETCHED_TAG=""
  out="$(python3 - "$repo" "$version" "$pattern" "$dest" "$ALLOW_UNVERIFIED" <<'PYEOF'
import json, re, sys, urllib.request, urllib.error, hashlib, os
repo, version, pattern, dest, allow_unverified = sys.argv[1:6]
api = (f"https://api.github.com/repos/{repo}/releases/latest" if version == "latest"
       else f"https://api.github.com/repos/{repo}/releases/tags/{version}")
req = urllib.request.Request(api, headers={"User-Agent": "TsuRouter-installer",
                                           "Accept": "application/vnd.github+json"})
try:
    rel = json.load(urllib.request.urlopen(req, timeout=30))
except Exception as e:
    print(f"查询 {repo} release 失败: {e}", file=sys.stderr); sys.exit(1)
assets = rel.get("assets", [])
tag = str(rel.get("tag_name", ""))
if not tag:
    print(f"{repo} release 没有 tag_name，拒绝安装", file=sys.stderr); sys.exit(1)
sums = next((a for a in assets if a["name"] == f"SHA256SUMS-{tag.lstrip('v')}"), None) \
    or next((a for a in assets if a["name"] == "SHA256SUMS"), None) \
    or next((a for a in assets if a["name"].startswith("SHA256SUMS-")
             and not a["name"].endswith(".sig")), None)
checksums = {}
if sums:
    if not sums["browser_download_url"].startswith("https://"):
        print("SHA256SUMS 下载地址不是 HTTPS，拒绝", file=sys.stderr); sys.exit(4)
    try:
        text = urllib.request.urlopen(
            sums["browser_download_url"], timeout=30).read().decode()
    except Exception as e:
        # Same semantics as a missing entry: --allow-unverified is the
        # explicit escape hatch, otherwise fail closed.
        if allow_unverified == "1":
            print(f"警告: SHA256SUMS 下载失败 ({e})，按 --allow-unverified 继续")
            text = ""
        else:
            print(f"SHA256SUMS 下载失败: {e}；确认风险后加 --allow-unverified",
                  file=sys.stderr); sys.exit(4)
    for line in text.splitlines():
        parts = line.split()
        if len(parts) >= 2:
            # Tolerate "hash *name" (binary mode) and CRLF endings.
            checksums[parts[-1].lstrip("*").rstrip("\r")] = parts[0].lower()
rx = re.compile(pattern)
candidates = [a for a in assets if rx.search(a["name"])]
if not candidates:
    print(f"在 {repo} {rel.get('tag_name')} 中找不到匹配 {pattern} 的资产："
          + ", ".join(a["name"] for a in assets), file=sys.stderr); sys.exit(1)
asset = sorted(candidates, key=lambda a: len(a["name"]))[0]
print(f"下载 {repo} {rel.get('tag_name')}: {asset['name']}")
if not asset["browser_download_url"].startswith("https://"):
    print("资产下载地址不是 HTTPS，拒绝", file=sys.stderr); sys.exit(1)
try:
    data = urllib.request.urlopen(asset["browser_download_url"], timeout=300).read()
except Exception as e:
    print(f"下载 {asset['name']} 失败: {e}", file=sys.stderr); sys.exit(1)
digest = hashlib.sha256(data).hexdigest()
expected = checksums.get(asset["name"])
if expected:
    if digest != expected:
        print(f"SHA256 校验失败: {asset['name']}（期望 {expected}，实际 {digest}）",
              file=sys.stderr); sys.exit(3)
    print("SHA256 校验通过")
elif allow_unverified == "1":
    print("警告: 无 SHA256SUMS 条目，按 --allow-unverified 继续")
else:
    print("该资产没有 SHA256SUMS 条目；确认风险后加 --allow-unverified", file=sys.stderr); sys.exit(4)
with open(dest, "wb") as f: f.write(data)
print(f"__TSUROUTER_TAG__={tag}")
PYEOF
)" || rc=$?
  if [ -n "$out" ]; then
    while IFS= read -r line; do
      case "$line" in
        __TSUROUTER_TAG__=*) FETCHED_TAG="${line#__TSUROUTER_TAG__=}";;
        *) printf '%s\n' "$line";;
      esac
    done <<<"$out"
  fi
  if [ "$rc" -eq 0 ] && [ -z "$FETCHED_TAG" ]; then
    echo "下载 $repo 成功但未返回实际 tag，拒绝猜测版本命名" >&2
    return 1
  fi
  return "$rc"
}

if [ "$SKIP_CORES" -eq 0 ]; then
  # Panel core updates land in $DATA_DIR/bin/<core>-<version> and
  # state.json points there; reconcile_core judges the *effective*
  # binary (by filename identity / dropped-privilege probe, never
  # root execution), unifies a newer $PREFIX/bin copy locally even
  # when "latest" cannot be resolved, and only then downloads.
  # Unified location: versioned file in $DATA_DIR/bin + state.json
  # switched by CAS; $PREFIX/bin copy is the no-state default.
  CONCORD_RAW="$(state_bin concordBin)"
  YAMABIKO_RAW="$(state_bin yamabikoBin)"
  CONCORD_DL=0; YAMABIKO_DL=0; CONCORD_OLD="$CONCORD_RAW"; YAMABIKO_OLD="$YAMABIKO_RAW"
  rc=0
  reconcile_core concord Concord "concord-net/concord" "$CONCORD_VERSION" \
    --version concordBin "$CONCORD_RAW" || rc=$?
  CONCORD_OLD="$RECONCILE_OLD"
  [ "$rc" -eq 1 ] && CONCORD_DL=1
  rc=0
  reconcile_core yamabiko yamabiko "AFK-in-RL/yamabiko" "$YAMABIKO_VERSION" \
    -version yamabikoBin "$YAMABIKO_RAW" || rc=$?
  YAMABIKO_OLD="$RECONCILE_OLD"
  [ "$rc" -eq 1 ] && YAMABIKO_DL=1
  if [ "$YAMABIKO_DL" -eq 1 ] && [ "$ACCEPT_NONCOMMERCIAL" != "1" ]; then
    echo "yamabiko/tsubasa 为 PolyForm Noncommercial 1.0.0：仅限非商业使用，商业使用需作者单独授权。"
    if [ -t 0 ]; then
      read -r -p "确认非商业使用并下载 yamabiko？[y/N] " ans
      case "$ans" in y|Y) ;; *) echo "跳过 yamabiko（tsubasa 节点将不可用）"; SKIP_YAMABIKO=1;; esac
    else
      echo "非交互环境：请加 --accept-noncommercial，或 --skip-cores"; exit 1
    fi
  fi
  TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
  if [ "$CONCORD_DL" -eq 1 ]; then
    echo "== 下载 Concord =="
    rc=0
    fetch_core "concord-net/concord" "$CONCORD_VERSION" \
        "concord-.*-${ARCH}-unknown-linux-gnu$" "$TMP/concord" || rc=$?
    if [ "$rc" -eq 0 ]; then
      install_core "$TMP/concord" concord concordBin \
        "$FETCHED_TAG" --version "$CONCORD_OLD" || CORE_FAILED=1
    elif [ "$rc" -eq 3 ]; then
      echo "Concord SHA256 校验失败，已中止安装（不要使用该文件；检查网络/镜像后重试）" >&2
      exit 1
    elif [ "$rc" -eq 4 ]; then
      echo "Concord 无可用 SHA256SUMS 校验，已中止安装（确认风险后加 --allow-unverified）" >&2
      exit 1
    else
      echo "Concord 下载失败，可稍后手动放置到 $PREFIX/bin/concord" >&2
      CORE_FAILED=1
    fi
  fi
  if [ "$YAMABIKO_DL" -eq 1 ] && [ "${SKIP_YAMABIKO:-0}" != "1" ]; then
    echo "== 下载 yamabiko =="
    GOARCH=amd64; [ "$ARCH" = "aarch64" ] && GOARCH=arm64
    rc=0
    fetch_core "AFK-in-RL/yamabiko" "$YAMABIKO_VERSION" \
        "^yamabiko-[0-9].*-linux-${GOARCH}\.(tar\.gz|tgz|zip)$" "$TMP/yamabiko.archive" || rc=$?
    if [ "$rc" -eq 0 ]; then
      YAMABIKO_TAG="$FETCHED_TAG"
      mkdir -p "$TMP/yama"
      if safe_extract "$TMP/yamabiko.archive" "$TMP/yama"; then
        BIN="$(find "$TMP/yama" -type f -name yamabiko | head -n1)"
        if [ -n "$BIN" ]; then
          install_core "$BIN" yamabiko yamabikoBin \
            "$YAMABIKO_TAG" -version "$YAMABIKO_OLD" || CORE_FAILED=1
        else
          echo "yamabiko 压缩包中找不到 yamabiko 二进制" >&2
          CORE_FAILED=1
        fi
      else
        echo "yamabiko 压缩包解压失败" >&2
        CORE_FAILED=1
      fi
    elif [ "$rc" -eq 3 ]; then
      echo "yamabiko SHA256 校验失败，已中止安装（不要使用该文件；检查网络/镜像后重试）" >&2
      exit 1
    elif [ "$rc" -eq 4 ]; then
      echo "yamabiko 无可用 SHA256SUMS 校验，已中止安装（确认风险后加 --allow-unverified）" >&2
      exit 1
    else
      echo "yamabiko 下载失败，可稍后手动放置到 $PREFIX/bin/yamabiko" >&2
      CORE_FAILED=1
    fi
  fi
  # Report the effective (state-pointed) binaries after any switch
  # by identity only — never execute them as root.
  CONCORD_BIN="$(state_bin concordBin)"; [ -n "$CONCORD_BIN" ] || CONCORD_BIN="$PREFIX/bin/concord"
  YAMABIKO_BIN="$(state_bin yamabikoBin)"; [ -n "$YAMABIKO_BIN" ] || YAMABIKO_BIN="$PREFIX/bin/yamabiko"
  CONCORD_ID="$(bin_identity "$CONCORD_BIN" --version)"
  YAMABIKO_ID="$(bin_identity "$YAMABIKO_BIN" -version)"
  echo "生效 Concord: $CONCORD_BIN ${CONCORD_ID:-(不可用/未知)}"
  echo "生效 yamabiko: $YAMABIKO_BIN ${YAMABIKO_ID:-(不可用/未知)}"
  echo "注意: yamabiko 310/312/313 同代互通；新功能需 tsubasa 服务端也升级。"
fi

echo "== systemd 服务 =="
UNIT_SRC="$REPO_DIR/deploy/systemd/tsurouter.service"
UNIT_DST=/etc/systemd/system/tsurouter.service
if ! command -v systemctl >/dev/null; then
  echo "错误: 无 systemctl，systemd 服务未安装（不会开机自启；可手动运行 $PREFIX/tsurouter serve）" >&2
  SERVICE_FAILED=1
elif [ -f "$UNIT_SRC" ]; then
  # Preserve a locally customized unit instead of silently clobbering it.
  if [ -f "$UNIT_DST" ] && ! cmp -s "$UNIT_SRC" "$UNIT_DST"; then
    UNIT_BAK="$UNIT_DST.bak-$(date +%Y%m%d%H%M%S)"
    cp -a "$UNIT_DST" "$UNIT_BAK"
    echo "现有 unit 与仓库版不同，已备份到 $UNIT_BAK 后更新（自定义改动请对照合并）"
  fi
  install_atomic "$UNIT_SRC" "$UNIT_DST" 0644
  systemctl daemon-reload
  systemctl enable tsurouter
  if [ "${TSUROUTER_INSTALL_NO_START:-0}" = "1" ]; then
    # update.sh restarts once itself; starting here too would bounce
    # the service twice.
    echo "已更新 unit，服务由 update.sh 重启"
  elif systemctl is-active --quiet tsurouter; then
    # enable --now would leave the old binary running on a re-install.
    systemctl restart tsurouter
    systemctl --no-pager --full status tsurouter | head -n 12 || true
  else
    systemctl start tsurouter
    systemctl --no-pager --full status tsurouter | head -n 12 || true
  fi
elif [ -f "$UNIT_DST" ]; then
  echo "警告: 仓库里找不到 $UNIT_SRC，保留现有 $UNIT_DST 不动" >&2
  systemctl daemon-reload
  systemctl enable tsurouter
  if [ "${TSUROUTER_INSTALL_NO_START:-0}" != "1" ]; then
    systemctl restart tsurouter || systemctl start tsurouter
  fi
else
  echo "错误: 找不到 $UNIT_SRC 且系统无现有 unit，服务未安装（请从完整仓库目录运行 install.sh）" >&2
  exit 1
fi

if [ "$GATEWAY" -eq 1 ]; then
  echo "== 局域网网关 sysctl/nftables =="
  cat > /etc/sysctl.d/99-tsurouter.conf <<'EOF'
net.ipv4.ip_forward=1
net.ipv6.conf.all.forwarding=1
net.ipv6.conf.all.accept_ra=2
net.ipv6.conf.default.accept_ra=2
net.ipv4.conf.all.rp_filter=2
EOF
  sysctl --system >/dev/null || true
  echo "nftables 规则请在面板「规则与 DNS → 查看方案」确认后手动应用，避免锁死网络。"
fi

IP="$(hostname -I 2>/dev/null | awk '{print $1}')"
echo
echo "完成。面板(开启时): http://${IP:-<LXC-IP>}:9091  （首次打开设置管理员密码）"
echo "zashboard 后端: 用你 YAML 里 external-controller 的端口连 http://${IP:-<LXC-IP>}:<端口> （secret 在 SSH 菜单里看: 输入 tr 选 5）"
echo "SSH 交互菜单: 输入 tr （导入 tsubasa 节点/YAML、查看状态、开关面板）"
echo "把局域网设备的网关与 DNS 指向本机 IP，即可作为旁路由使用。"
if [ "$CORE_FAILED" -ne 0 ] || [ "$SERVICE_FAILED" -ne 0 ]; then
  [ "$CORE_FAILED" -ne 0 ] && echo "注意: 有内核下载/安装失败（见上），相关节点暂不可用" >&2
  [ "$SERVICE_FAILED" -ne 0 ] && echo "注意: systemd 服务未安装（见上）" >&2
  exit 1
fi
