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
FROM_SOURCE=0; SKIP_CORES=0; ALLOW_UNVERIFIED=0; GATEWAY=0; BINARY=""
ACCEPT_NONCOMMERCIAL="${ACCEPT_NONCOMMERCIAL:-0}"
CONCORD_VERSION="${CONCORD_VERSION:-latest}"
YAMABIKO_VERSION="${YAMABIKO_VERSION:-latest}"

usage() {
  cat <<'EOF'
Usage: install.sh [options]
  --binary PATH          install this prebuilt tsurouter binary
  --from-source          build tsurouter with cargo (installs rustup if needed)
  --skip-cores           do not download Concord / yamabiko
  --gateway              also install sysctl + nftables LAN-gateway rules
  --allow-unverified     allow a core download without a SHA256SUMS entry
  --accept-noncommercial accept yamabiko/tsubasa PolyForm Noncommercial terms
Env: CONCORD_VERSION, YAMABIKO_VERSION (release tag or "latest")
EOF
}
while [ $# -gt 0 ]; do
  case "$1" in
    --binary) BINARY="$2"; shift 2;;
    --from-source) FROM_SOURCE=1; shift;;
    --skip-cores) SKIP_CORES=1; shift;;
    --gateway) GATEWAY=1; shift;;
    --allow-unverified) ALLOW_UNVERIFIED=1; shift;;
    --accept-noncommercial) ACCEPT_NONCOMMERCIAL=1; shift;;
    -h|--help) usage; exit 0;;
    *) echo "unknown option: $1" >&2; usage; exit 2;;
  esac
done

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
echo "更新软件源（网络慢时可能需要几分钟）…"
apt-get -o Acquire::Retries=2 -o Acquire::http::Timeout=20 -o Acquire::https::Timeout=20 update
apt-get install -y curl ca-certificates nftables iproute2 python3 tar unzip openssl

id tsurouter >/dev/null 2>&1 || useradd --system --home-dir "$DATA_DIR" --shell /usr/sbin/nologin tsurouter
install -d -o tsurouter -g tsurouter -m 0700 "$DATA_DIR" "$PREFIX/bin"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(dirname "$SCRIPT_DIR")"

if [ -n "$BINARY" ]; then
  install -m 0755 "$BINARY" "$PREFIX/tsurouter"
elif [ "$FROM_SOURCE" -eq 1 ]; then
  if ! command -v cargo >/dev/null; then
    echo "安装 Rust 工具链 (rustup, minimal)…"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
    export PATH="$HOME/.cargo/bin:$PATH"
  fi
  (cd "$REPO_DIR" && cargo build --release)
  install -m 0755 "$REPO_DIR/target/release/tsurouter" "$PREFIX/tsurouter"
else
  # Default: prebuilt release binary, no Rust toolchain needed.
  ASSET="tsurouter-${ARCH}-unknown-linux-gnu"
  BASE="https://github.com/uizzoo/TsuRouter/releases/latest/download"
  echo "下载预编译二进制 $ASSET …"
  # Download to a temp file and rename over the target: overwriting a
  # running binary fails with "Text file busy", rename does not.
  curl -fL --retry 3 -o "$PREFIX/tsurouter.new" "$BASE/$ASSET"
  if curl -fsL -o /tmp/tsurouter-SHA256SUMS "$BASE/SHA256SUMS-${ARCH}-unknown-linux-gnu"; then
    if grep -q " $ASSET\$" /tmp/tsurouter-SHA256SUMS; then
      (cd "$PREFIX" && grep " $ASSET\$" /tmp/tsurouter-SHA256SUMS | sed "s| $ASSET\$| tsurouter.new|" | sha256sum -c -)
    else
      echo "警告: SHA256SUMS 中没有 $ASSET 条目，跳过校验"
    fi
  fi
  chmod 0755 "$PREFIX/tsurouter.new"
  mv -f "$PREFIX/tsurouter.new" "$PREFIX/tsurouter"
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
fetch_core() {
  local repo="$1" version="$2" pattern="$3" dest="$4"
  python3 - "$repo" "$version" "$pattern" "$dest" "$ALLOW_UNVERIFIED" <<'PYEOF'
import json, re, sys, urllib.request, hashlib, os
repo, version, pattern, dest, allow_unverified = sys.argv[1:6]
api = (f"https://api.github.com/repos/{repo}/releases/latest" if version == "latest"
       else f"https://api.github.com/repos/{repo}/releases/tags/{version}")
req = urllib.request.Request(api, headers={"User-Agent": "TsuRouter-installer",
                                           "Accept": "application/vnd.github+json"})
rel = json.load(urllib.request.urlopen(req, timeout=30))
assets = rel.get("assets", [])
sums = next((a for a in assets if a["name"] == "SHA256SUMS"), None)
checksums = {}
if sums:
    text = urllib.request.urlopen(sums["browser_download_url"], timeout=30).read().decode()
    for line in text.splitlines():
        parts = line.split()
        if len(parts) >= 2:
            checksums[parts[-1].lstrip("*")] = parts[0]
rx = re.compile(pattern)
candidates = [a for a in assets if rx.search(a["name"])]
if not candidates:
    print(f"在 {repo} {rel.get('tag_name')} 中找不到匹配 {pattern} 的资产："
          + ", ".join(a["name"] for a in assets), file=sys.stderr); sys.exit(1)
asset = sorted(candidates, key=lambda a: len(a["name"]))[0]
print(f"下载 {repo} {rel.get('tag_name')}: {asset['name']}")
data = urllib.request.urlopen(asset["browser_download_url"], timeout=300).read()
digest = hashlib.sha256(data).hexdigest()
expected = checksums.get(asset["name"])
if expected:
    if digest != expected:
        print(f"SHA256 校验失败: {asset['name']}", file=sys.stderr); sys.exit(1)
    print("SHA256 校验通过")
elif allow_unverified == "1":
    print("警告: 无 SHA256SUMS 条目，按 --allow-unverified 继续")
else:
    print("该资产没有 SHA256SUMS 条目；确认风险后加 --allow-unverified", file=sys.stderr); sys.exit(1)
with open(dest, "wb") as f: f.write(data)
print(dest)
PYEOF
}

if [ "$SKIP_CORES" -eq 0 ]; then
  if [ "$ACCEPT_NONCOMMERCIAL" != "1" ]; then
    echo "yamabiko/tsubasa 为 PolyForm Noncommercial 1.0.0：仅限非商业使用，商业使用需作者单独授权。"
    if [ -t 0 ]; then
      read -r -p "确认非商业使用并下载 yamabiko？[y/N] " ans
      case "$ans" in y|Y) ;; *) echo "跳过 yamabiko（tsubasa 节点将不可用）"; SKIP_YAMABIKO=1;; esac
    else
      echo "非交互环境：请加 --accept-noncommercial，或 --skip-cores"; exit 1
    fi
  fi
  TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
  echo "== 下载 Concord =="
  if fetch_core "concord-net/concord" "$CONCORD_VERSION" \
      "concord-.*-${ARCH}-unknown-linux-gnu$" "$TMP/concord"; then
    install -m 0755 "$TMP/concord" "$PREFIX/bin/concord"
  else
    echo "Concord 下载失败，可稍后手动放置到 $PREFIX/bin/concord" >&2
  fi
  if [ "${SKIP_YAMABIKO:-0}" != "1" ]; then
    echo "== 下载 yamabiko =="
    if fetch_core "AFK-in-RL/yamabiko" "$YAMABIKO_VERSION" \
        "(linux|Linux).*(${ARCH}|amd64|arm64).*\.(tar\.gz|tgz|zip)$" "$TMP/yamabiko.archive"; then
      mkdir -p "$TMP/yama"
      tar -xzf "$TMP/yamabiko.archive" -C "$TMP/yama" 2>/dev/null \
        || unzip -q -o "$TMP/yamabiko.archive" -d "$TMP/yama"
      BIN="$(find "$TMP/yama" -type f -name yamabiko | head -n1)"
      [ -n "$BIN" ] && install -m 0755 "$BIN" "$PREFIX/bin/yamabiko" \
        || echo "压缩包中找不到 yamabiko 二进制" >&2
    else
      echo "yamabiko 下载失败，可稍后手动放置到 $PREFIX/bin/yamabiko" >&2
    fi
  fi
  "$PREFIX/bin/concord" --version 2>/dev/null || true
  "$PREFIX/bin/yamabiko" -version 2>/dev/null || true
  echo "注意: tsubasa 协议代必须与服务端一致（如 310 与 301/300 不互通）。"
fi

echo "== systemd 服务 =="
if [ -f "$REPO_DIR/deploy/systemd/tsurouter.service" ]; then
  install -m 0644 "$REPO_DIR/deploy/systemd/tsurouter.service" /etc/systemd/system/tsurouter.service
  systemctl daemon-reload
  systemctl enable --now tsurouter
  systemctl --no-pager --full status tsurouter | head -n 12 || true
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
