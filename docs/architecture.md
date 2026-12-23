# 架构

## 为什么是这个适配层

阅读四个参考仓库后的关键事实：

- **tsubasa / yamabiko**（Go，PolyForm Noncommercial）：tsubasa 是 UDP 抗丢包
  隧道（FEC、streams、多路径、look/obfs）；yamabiko 是其客户端，有 TUN 模式
  与 **SOCKS5+HTTP 代理模式**（`socks-listen`，含 UDP ASSOCIATE）、本地
  control API（`/status` 等）与 metrics JSON。官方链接格式
  `tsubasa://密码@host:port?obfs=tls&look=quic&sni=…&ip=…#名称`。
- **TsuXray**（Android）：tsubasa 走集成 TUN 直喂、普通节点走 Xray+hev，
  两条路径互斥切换；高级参数与链接扩展（`x-transport=auto`、`x-fec-target`、
  paths）值得兼容。
- **Concord**（Rust，GPL-3.0）：Clash 配置、策略组（含 smart）、
  proxy/rule providers、DNS、内置 TUN、Clash REST controller（zashboard
  兼容）与 JSON-RPC 嵌入 API；`concord -t` 可校验配置，SIGHUP 热重载。

## 联合分流方案（单一 TUN）

```
LAN ─▶ Concord TUN（唯一透明入口，规则/DNS/策略组）
         ├─ DIRECT / REJECT
         ├─ Concord 原生节点（VLESS/Trojan/SS/订阅 provider…）
         └─ socks5 127.0.0.1:21000+3n ─▶ yamabiko 进程 n（SOCKS 模式）
                                          └─ tsubasa 隧道（streams/FEC）
```

- 每个启用的 tsubasa 节点一个 yamabiko 进程，端口由
  `settings.yamabikoPortBase` 起每节点占 3 个（socks/control/metrics）。
- Concord 侧该节点就是普通 `socks5` 出口（`udp: true`），因此可进入
  select/url-test/fallback/load-balance/smart 任意策略组，与普通节点
  自由切换；延迟测速走 Concord 的 `/proxies/:name/delay`。
- TCP：Concord 把连接交给 yamabiko SOCKS，yamabiko 以 streams 方式过
  隧道（服务端需 `tsubasa-tun -streams`，否则 packet mode 明显变慢）。
- UDP：SOCKS UDP ASSOCIATE 进 yamabiko，再以数据报过隧道受 FEC 保护；
  `streams.udp` 默认关（上游实测数据报走 streams 丢包更差）。
- DNS：只由 Concord 处理（fake-ip + respect-rules + TUN dns-hijack）；
  yamabiko 配置里 `[names] enabled=false`、`route.domestic="none"`，
  避免双重分流。SOCKS 目标域名由 Concord 解析后以 IP 形式或域名形式
  交给 yamabiko，解析出口与规则一致，防 DNS 泄漏。
- 防循环：tsubasa 出口在 Concord 中 `interface-name: lo` 绑定回环；
  Concord `routing-mark` + `strict-route` 保证核心自身出站不进 TUN；
  yamabiko 到 tsubasa 服务器的连接走物理网卡（auto-detect-interface
  选错时，按面板「透明代理方案」给服务器 IP 加 host route）。

上游 yamabiko 明确说「运行在另一个代理客户端之后未经测试、不推荐」。
这是本项目最大的实测风险点：设计上成立（SOCKS 是其正式模式），但
UDP/DNS/长连接/切换必须在真实 LXC + 真实链路上验证，见 roadmap。

## YAML 配置文件（订阅文件）合并规则

用户最终使用方式是放一个 mihomo/Concord YAML（自带订阅 provider、节点、
策略组、规则）。TsuRouter 把它作为**基础配置**管理：

1. 上传/粘贴/URL 导入 → 解析校验 → 摘要（节点/组/provider/规则数与警告）。
2. 激活后渲染 Concord 配置时：
   - 保留文件内的 `proxies`、`proxy-providers`、`proxy-groups`、
     `rule-providers`、`rules`、`dns`、`tun` 及其余顶层键；
   - 每个 tsubasa 节点添加一个同名的 socks5 出口，并把节点名加入主选择组
     （或用户指定的注入组）；不生成额外策略组；
   - 追加面板手动添加的普通节点（重名跳过）；
   - 强制 `external-controller` 为局域网监听（默认 `0.0.0.0:19090`，供
     zashboard 使用）、`secret` 为 TsuRouter 随机值（SSH 菜单查看）；
   - 缺失的 `dns`/`tun`/`profile` 等由面板设置补齐；文件自带的 `dns`/`tun`
     原样保留不改（仅 respect-rules 缺 proxy-server-nameserver 时补齐，
     否则 Concord 拒绝配置）。
3. URL 型 YAML 可一键更新（重新拉取 → 校验 → 重载）；上传型重新上传。
4. 未激活任何 YAML 时，用面板自建的节点/组/规则/DNS 生成配置。

YAML 中 `type: tsubasa` 的条目 Concord 不认识，摘要会警告；tsubasa
节点请用 `tsubasa://` 链接在面板单独导入，再以同名 socks5 出口进入策略组。

## 进程与状态

- `tsurouter`（Rust 单二进制）：面板/API/WebSocket（面板可关，关后裸核
  运行只留静态状态页）、SSH 交互菜单（`tr` / `tsurouter menu`）、状态
  （`state.json`，0600，原子写）、配置生成、核心进程监管
  （崩溃看门狗、日志环形缓冲、SIGHUP 重载）。日常选节点/连接/延迟走
  zashboard 连 Concord controller（局域网 + secret）。
- `concord`、`yamabiko`：独立子进程，配置由 TsuRouter 生成到数据目录
  （`concord.yaml`、`yamabiko/<node>.toml`，0600 含密码）。
- 核心二进制不打包进仓库：安装脚本从官方 Releases 下载并校验
  SHA256SUMS；许可证见 README。
