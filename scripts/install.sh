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
# Print the first version-like token from a binary's version output,
# e.g. "concord 0.1.1+3" -> 0.1.1+3, "yamabiko 310.34" -> 310.34.
# Empty output = missing binary or unparseable version.
installed_version() {
  local bin="$1" flag="$2" out
  [ -x "$bin" ] || return 0
  out="$(timeout 5 "$bin" "$flag" 2>&1 | head -n 1)" || true
  printf '%s' "$out" | grep -oE '[0-9]+(\.[0-9]+)+(\+[0-9]+)?' | head -n 1 || true
}
# version_matches INSTALLED WANTED: equal ignoring a leading v; when one
# side has no +build suffix (some binaries print 0.1.1 for tag v0.1.1+3)
# compare the base version only, else we'd re-download on every update.
version_matches() {
  local have="${1#v}" want="${2#v}"
  [ -n "$have" ] && [ -n "$want" ] || return 1
  [ "$have" = "$want" ] && return 0
  case "$have" in *+*) ;; *) [ "$have" = "${want%%+*}" ] && return 0;; esac
  case "$want" in *+*) ;; *) [ "${have%%+*}" = "$want" ] && return 0;; esac
  return 1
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
# core_up_to_date NAME REPO WANTED BIN FLAG
# Returns 0 (and prints why) when the download can be skipped.
core_up_to_date() {
  local name="$1" repo="$2" want="$3" bin="$4" flag="$5" have
  [ "$FORCE_CORES" -eq 1 ] && return 1
  have="$(installed_version "$bin" "$flag")"
  [ -n "$have" ] || return 1
  if [ "$want" = "latest" ]; then
    want="$(resolve_latest "$repo")"
    if [ -z "$want" ]; then
      echo "跳过 $name 下载：已装 $have，查不到最新版（网络/API），保留现有内核（--force-cores 可强制）"
      return 0
    fi
  fi
  if version_matches "$have" "$want"; then
    echo "跳过 $name 下载：已装版本 $have 与目标 $want 一致（--force-cores 可强制重下）"
    return 0
  fi
  echo "$name 已装 $have，目标 $want，需要下载"
  return 1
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
install -d -o tsurouter -g tsurouter -m 0700 "$DATA_DIR" "$PREFIX/bin"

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
# Exit codes: 0 ok; 3 SHA256 mismatch (caller must abort — possible
# tampering); 4 no usable SHA256SUMS entry and --allow-unverified not
# given; 1 any other download/API failure. A SHA256SUMS *download*
# failure follows the same --allow-unverified semantics as a missing
# entry, for both cores and the tsurouter binary itself.
fetch_core() {
  local repo="$1" version="$2" pattern="$3" dest="$4"
  python3 - "$repo" "$version" "$pattern" "$dest" "$ALLOW_UNVERIFIED" <<'PYEOF'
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
tag = str(rel.get("tag_name", "")).lstrip("v")
sums = next((a for a in assets if a["name"] == f"SHA256SUMS-{tag}"), None) \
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
print(dest)
PYEOF
}

if [ "$SKIP_CORES" -eq 0 ]; then
  # Skip cores whose installed version already matches the target
  # (pinned env version, or latest release tag) — updates then only
  # replace the tsurouter binary itself.
  CONCORD_CURRENT=0; YAMABIKO_CURRENT=0
  # Panel core updates land in $DATA_DIR/bin/<core>-<version> and the
  # settings point there; check that effective binary too, or every
  # update.sh would re-download a core the panel already updated.
  state_bin() {
    python3 - "$DATA_DIR/state.json" "$1" 2>/dev/null <<'PYEOF'
import json, sys
try:
    print(json.load(open(sys.argv[1]))["settings"].get(sys.argv[2], ""))
except Exception:
    print("")
PYEOF
  }
  CONCORD_BIN="$(state_bin concordBin)"; [ -n "$CONCORD_BIN" ] || CONCORD_BIN="$PREFIX/bin/concord"
  YAMABIKO_BIN="$(state_bin yamabikoBin)"; [ -n "$YAMABIKO_BIN" ] || YAMABIKO_BIN="$PREFIX/bin/yamabiko"
  { core_up_to_date "Concord" "concord-net/concord" "$CONCORD_VERSION" \
      "$CONCORD_BIN" --version \
    || core_up_to_date "Concord" "concord-net/concord" "$CONCORD_VERSION" \
      "$PREFIX/bin/concord" --version; } && CONCORD_CURRENT=1
  { core_up_to_date "yamabiko" "AFK-in-RL/yamabiko" "$YAMABIKO_VERSION" \
      "$YAMABIKO_BIN" -version \
    || core_up_to_date "yamabiko" "AFK-in-RL/yamabiko" "$YAMABIKO_VERSION" \
      "$PREFIX/bin/yamabiko" -version; } && YAMABIKO_CURRENT=1
  if [ "$YAMABIKO_CURRENT" -eq 0 ] && [ "$ACCEPT_NONCOMMERCIAL" != "1" ]; then
    echo "yamabiko/tsubasa 为 PolyForm Noncommercial 1.0.0：仅限非商业使用，商业使用需作者单独授权。"
    if [ -t 0 ]; then
      read -r -p "确认非商业使用并下载 yamabiko？[y/N] " ans
      case "$ans" in y|Y) ;; *) echo "跳过 yamabiko（tsubasa 节点将不可用）"; SKIP_YAMABIKO=1;; esac
    else
      echo "非交互环境：请加 --accept-noncommercial，或 --skip-cores"; exit 1
    fi
  fi
  TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
  if [ "$CONCORD_CURRENT" -eq 0 ]; then
    echo "== 下载 Concord =="
    rc=0
    fetch_core "concord-net/concord" "$CONCORD_VERSION" \
        "concord-.*-${ARCH}-unknown-linux-gnu$" "$TMP/concord" || rc=$?
    if [ "$rc" -eq 0 ]; then
      install_atomic "$TMP/concord" "$PREFIX/bin/concord" || CORE_FAILED=1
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
  if [ "$YAMABIKO_CURRENT" -eq 0 ] && [ "${SKIP_YAMABIKO:-0}" != "1" ]; then
    echo "== 下载 yamabiko =="
    GOARCH=amd64; [ "$ARCH" = "aarch64" ] && GOARCH=arm64
    rc=0
    fetch_core "AFK-in-RL/yamabiko" "$YAMABIKO_VERSION" \
        "^yamabiko-[0-9].*-linux-${GOARCH}\.(tar\.gz|tgz|zip)$" "$TMP/yamabiko.archive" || rc=$?
    if [ "$rc" -eq 0 ]; then
      mkdir -p "$TMP/yama"
      if tar -xzf "$TMP/yamabiko.archive" -C "$TMP/yama" 2>/dev/null \
          || unzip -q -o "$TMP/yamabiko.archive" -d "$TMP/yama"; then
        BIN="$(find "$TMP/yama" -type f -name yamabiko | head -n1)"
        if [ -n "$BIN" ]; then
          install_atomic "$BIN" "$PREFIX/bin/yamabiko" || CORE_FAILED=1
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
  "$CONCORD_BIN" --version 2>/dev/null || "$PREFIX/bin/concord" --version 2>/dev/null || true
  "$YAMABIKO_BIN" -version 2>/dev/null || "$PREFIX/bin/yamabiko" -version 2>/dev/null || true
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
