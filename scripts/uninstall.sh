#!/usr/bin/env bash
# Remove TsuRouter. Data (nodes/passwords) is kept unless --purge.
set -euo pipefail
[ "$(id -u)" -eq 0 ] || { echo "请以 root 运行" >&2; exit 1; }
systemctl disable --now tsurouter 2>/dev/null || true
rm -f /etc/systemd/system/tsurouter.service /etc/sysctl.d/99-tsurouter.conf
systemctl daemon-reload 2>/dev/null || true
rm -rf /usr/lib/tsurouter
rm -f /usr/local/bin/tsurouter
# Remove the `tr` shortcut only if it is ours.
if grep -q "TsuRouter shortcut" /usr/local/bin/tr 2>/dev/null; then
  rm -f /usr/local/bin/tr
fi
if [ "${1:-}" = "--purge" ]; then
  rm -rf /var/lib/tsurouter
  userdel tsurouter 2>/dev/null || true
  echo "已卸载并清除数据。"
else
  echo "已卸载程序，数据保留在 /var/lib/tsurouter（--purge 可一并删除）。"
fi
echo "如曾应用 nftables 网关规则: nft delete table inet tsurouter"
