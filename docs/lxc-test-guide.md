# TsuRouter LXC 安装测试指南（0.1.0）

目标：先在一台测试设备上验证，不要一开始就改全家 DHCP。

## 0. 准备

- PVE 新建 Debian 12/13 非特权 LXC，2 核、2 GB 内存、8 GB 磁盘。
- 网卡桥接 LAN，固定 IP，例如 `192.168.1.2/24`，网关 `192.168.1.1`。
- 记下 CTID、LXC IP、主路由 IP、LAN 网段。

## 1. PVE 宿主机放行 TUN

在 PVE 宿主机 shell 执行（把 100 换成你的 CTID）：

```bash
pct stop 100
cat >> /etc/pve/lxc/100.conf <<'EOF'
features: nesting=1
lxc.cgroup2.devices.allow: c 10:200 rwm
lxc.mount.entry: /dev/net/tun dev/net/tun none bind,create=file
EOF
pct start 100
pct enter 100
```

注意：如果 conf 里已有 `features:` 行，不要重复添加，把 `nesting=1` 合并进去。

## 2. 容器内基础检查

```bash
cat /etc/os-release
uname -m
ip -brief addr
ls -l /dev/net/tun
apt-get update && apt-get install -y iproute2 curl ca-certificates tar
ip tuntap add dev test0 mode tun && ip link del test0 && echo TUN-OK
```

必须看到 `TUN-OK`。如果报 `Operation not permitted`，先停在这里排查
PVE 配置，不要继续装。

## 3. 上传并安装

把上一条消息里的两个附件下载到电脑，再传到 LXC（把 IP 换成你的）：

```bash
scp TsuRouter-0.1.0-source.tar.gz tsurouter-linux-x86_64 root@192.168.1.2:/root/
```

进入 LXC 后：

```bash
cd /root
tar -xzf TsuRouter-0.1.0-source.tar.gz
cd TsuRouter
bash scripts/install.sh --binary /root/tsurouter-linux-x86_64 --gateway
```

安装过程会下载 Concord 与 yamabiko 并校验 SHA256；yamabiko 为
PolyForm Noncommercial，仅限非商业使用，脚本会要求确认。
如果你的 LXC 是 arm64，不要用这个 x86_64 二进制，改用
`bash scripts/install.sh --from-source --gateway` 在容器内编译。

## 4. 验证服务与面板

```bash
systemctl status tsurouter --no-pager
ss -lntup | grep -E '9091|7890|1053'
curl -s http://127.0.0.1:9091/api/v1/health; echo
/usr/lib/tsurouter/bin/concord --version
/usr/lib/tsurouter/bin/yamabiko -version
```

浏览器打开 `http://192.168.1.2:9091`，设置管理员密码（至少 10 位）。
在面板「系统 → 诊断」确认 TUN、核心版本；tsubasa 协议代必须与服务端
一致（如 310 与 301/300 不互通）。

## 5. 导入你的 YAML 与 tsubasa 节点

1. 面板「订阅」→「YAML 配置文件」→ 上传你的 mihomo/Concord YAML →
   上传并激活。确认摘要里的节点、策略组、订阅 provider、规则数量对。
2. 面板「节点」→ 导入 `tsubasa://` 链接。
3. 面板「策略组」确认主选择组里能看到 tsubasa 节点和 `TSUBASA` 组。
4. 先选一个普通节点测延迟，再切到 tsubasa 节点测延迟。
5. 面板左下角点「启动/重载」核心，看「日志」页有没有报错。

## 6. 单设备旁路由测试

只改一台测试电脑/手机：IP 自动获取，手动把网关和 DNS 都改成 LXC IP
（例如 `192.168.1.2`）。然后测试：

```bash
ping 192.168.1.1
ping 223.5.5.5
nslookup www.baidu.com
nslookup www.google.com
curl -I https://www.baidu.com
curl -I https://www.google.com
curl -s https://api.ipify.org; echo
```

再在面板看：实时速度、连接列表的链路与规则、tsubasa RTT/丢包/FEC 补回。
切换策略组节点后重复 `curl https://api.ipify.org`，确认出口真的变了。

UDP 测试：用支持 UDP 的应用（游戏、QUIC、视频通话）实际跑几分钟；
也可以在测试机上用 `iperf3 -u` 或 DNS 查询观察是否稳定。

## 7. 出问题时收集这些信息发回来

不要发密码、订阅链接、节点链接。发下面命令输出即可：

```bash
systemctl status tsurouter --no-pager
journalctl -u tsurouter -n 100 --no-pager
ip -brief addr; ip route; ip -6 route
ss -lntup | grep -E '9091|7890|1053|21000'
ls -l /dev/net/tun
cat /proc/sys/net/ipv4/ip_forward
/usr/lib/tsurouter/bin/concord --version
/usr/lib/tsurouter/bin/yamabiko -version
```

## 8. 回滚

测试设备把网关/DNS 改回自动即可恢复。卸载：

```bash
cd /root/TsuRouter
bash scripts/uninstall.sh          # 保留数据
bash scripts/uninstall.sh --purge  # 连数据一起删
```
