# Proxmox VE + Debian LXC 部署

## 1. 创建容器

- 模板：Debian 12/13；非特权容器（unprivileged）优先。
- 网络：桥接到 LAN，给容器一个固定 IP（旁路由网关地址），如 `192.168.1.2/24`，
  网关填主路由 `192.168.1.1`。
- 资源：2 核 / 1–2 GB 内存起步（FEC/streams 吃 CPU，长距离高丢包建议更多）。

## 2. 放行 TUN（PVE 宿主机）

编辑 `/etc/pve/lxc/<CTID>.conf`，加入：

```
features: nesting=1
lxc.cgroup2.devices.allow: c 10:200 rwm
lxc.mount.entry: /dev/net/tun dev/net/tun none bind,create=file
```

重启容器后在容器内验证：

```bash
ls -l /dev/net/tun
ip tuntap add dev test0 mode tun && ip link del test0 && echo TUN-OK
```

若 `ip tuntap` 报 `Operation not permitted`：确认容器已重启、配置写在
正确的 CTID 文件、且宿主机内核加载了 `tun` 模块（`modprobe tun`）。
特权容器可直接用，但不推荐。

## 3. 安装

```bash
apt-get update && apt-get install -y git curl
git clone https://github.com/uizzoo/TsuRouter.git tsurouter && cd tsurouter
bash scripts/install.sh --from-source --gateway
```

安装脚本会检测 TUN/systemd/架构、安装依赖、下载并校验 Concord 与
yamabiko（yamabiko 为非商业许可，需确认）、创建 `tsurouter` 系统用户与
systemd 服务并开机自启。

## 4. 使用

1. 打开 `http://<LXC-IP>:9091`，设置管理员密码。
2. 「订阅」页上传你的 mihomo/Concord YAML 并激活（或先导入节点）。
3. 「节点」页导入 `tsubasa://` 链接；它会出现在策略组里。
4. 局域网设备（或主路由 DHCP）把网关与 DNS 指向 LXC IP。
5. 面板「系统 → 诊断」确认核心版本与 TUN 状态；注意 tsubasa 协议代
   必须与服务端一致。

## 5. 网关转发

`--gateway` 会写入 sysctl（`ip_forward` 等）。nftables 规则在面板
「规则与 DNS → 查看 nftables / PVE LXC 方案」生成，确认 LAN 网段无误后
再手动应用，避免误配锁死网络：

```bash
nft -f /path/to/tsurouter.nft   # 面板方案保存为文件后
nft list table inet tsurouter
```

回滚：`nft delete table inet tsurouter`。

## 6. 更新与卸载

```bash
bash scripts/update.sh            # 先备份 state.json，再更新程序与核心
bash scripts/uninstall.sh         # 保留数据
bash scripts/uninstall.sh --purge # 连数据一起删
```

## 故障排查

- 面板打不开：`systemctl status tsurouter`、`journalctl -u tsurouter -n 100`。
- Concord 起不来：面板日志页看 `concord -t` 校验输出；YAML 摘要的警告。
- tsubasa 连不上：先核对协议代与服务端 `-streams/-fec/-obfs/-look`
  是否对齐（look/obfs 两端必须一致）；再看节点 RTT/丢包指标。
- LAN 设备上不了网：确认网关/DNS 指向、ip_forward、nftables 转发、
  以及 Concord TUN 是否已创建（`ip link show tsurouter0`）。
- DNS 泄漏自查：设备上 `nslookup` 应被 hijack；面板连接列表看 DNS
  连接的链路是否符合规则。
