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
systemctl stop tsurouter 2>/dev/null || true
"$SCRIPT_DIR/install.sh" --accept-noncommercial "$@"
systemctl restart tsurouter 2>/dev/null || true
echo "更新完成。面板(开启时): http://$(hostname -I | awk '{print $1}'):9091"
echo "zashboard 后端: http://$(hostname -I | awk '{print $1}'):19090 （secret: 输入 tr 选 5）"
