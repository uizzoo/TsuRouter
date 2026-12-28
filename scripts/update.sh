#!/usr/bin/env bash
# Update TsuRouter + cores in place, backing up state first.
set -euo pipefail
DATA_DIR=/var/lib/tsurouter
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
[ "$(id -u)" -eq 0 ] || { echo "请以 root 运行" >&2; exit 1; }
if [ -f "$DATA_DIR/state.json" ]; then
  cp -a "$DATA_DIR/state.json" "$DATA_DIR/state.json.bak-$(date +%Y%m%d%H%M%S)"
  echo "状态已备份到 $DATA_DIR/"
fi
WAS_ACTIVE=0
systemctl is-active --quiet tsurouter 2>/dev/null && WAS_ACTIVE=1
# If install fails after we stopped the service, bring it back up
# (possibly on a partially updated binary — still better than leaving
# the LAN without its gateway) instead of staying down silently.
restore_on_failure() {
  local rc=$?
  if [ "$rc" -ne 0 ] && [ "$WAS_ACTIVE" -eq 1 ]; then
    echo "更新失败（exit $rc），尝试恢复 tsurouter 服务…" >&2
    systemctl start tsurouter 2>/dev/null \
      || echo "警告: 服务恢复失败，请手动 systemctl start tsurouter 并看 journalctl -u tsurouter" >&2
  fi
  exit "$rc"
}
trap restore_on_failure EXIT
systemctl stop tsurouter 2>/dev/null || true
# NO_START: install.sh must not start the service itself, or it would
# bounce twice (enable --now there + restart here).
TSUROUTER_INSTALL_NO_START=1 "$SCRIPT_DIR/install.sh" --accept-noncommercial "$@"
trap - EXIT
if systemctl restart tsurouter 2>/dev/null; then
  :
elif systemctl start tsurouter 2>/dev/null; then
  :
else
  echo "错误: tsurouter 服务未能启动，请看 journalctl -u tsurouter" >&2
  exit 1
fi
echo "更新完成。面板(开启时): http://$(hostname -I | awk '{print $1}'):9091"
echo "zashboard 后端: 用你 YAML 里 external-controller 的端口连接 （secret: 输入 tr 选 5）"
