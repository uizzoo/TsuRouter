# TsuRouter

一体化旁路由管理系统：把 **tsubasa 隧道节点**与 **Concord（Clash 规则引擎）**
放进同一个策略组，运行在 **Proxmox VE + Debian 12/13 LXC**
（优先非特权容器）。后端与面板均为 Rust 单二进制（面板内嵌，无外部 CDN）。

> 目标体验：类似 OpenClash 的规则分流 + 类似 TsuXray 的 tsubasa 原生节点管理。
> 日常选节点/看连接/测延迟用 zashboard；TsuRouter 面板只负责导入 tsubasa
> 节点与管理 YAML 配置，可随时关闭裸核运行，SSH 里也有交互菜单。

## 截图

> 截图为演示数据（example 域名），非真实节点。

![概览与 tsubasa paths 实时](docs/screenshots/overview.png)

![策略组](docs/screenshots/groups.png)

<img src="docs/screenshots/nodes-mobile.png" alt="节点页（手机端）" width="360">

## 架构（一句话）

**单一透明代理入口**：只有 Concord 创建 TUN 并做规则/DNS 分流。每个
tsubasa 节点在 Concord 配置里对应一个同名的 `socks5` 出口（指向各自的
yamabiko SOCKS5 模式进程，无第二个 TUN，TCP 走 streams、UDP 走 SOCKS
UDP ASSOCIATE），并加入主策略组；除此之外不改你的配置，兼容性最高。
节点选择、测延迟都在 zashboard 里和普通节点一起完成。

```
LAN 设备 ──网关/DNS──▶ LXC: Concord TUN（规则/DNS/策略组）
                              ├─ DIRECT
                              ├─ VLESS/Trojan/SS…（Concord 原生）
                              └─ socks5://127.0.0.1:21000 ─▶ yamabiko(SOCKS) ─▶ tsubasa 服务端
```

详见 [docs/architecture.md](docs/architecture.md)。

## 功能

- **tsubasa 节点**：添加/编辑/删除、官方 `tsubasa://` 链接导入导出、base64
  订阅、去重更新；高级参数（paths、FEC gen/min/target/HARQ、look/obfs、
  transport auto、max-rate、hop、reorder、streams、原始 TOML 逃生口）。
- **Concord 节点与订阅**：VLESS（含 REALITY/WS/gRPC/xhttp）、Trojan、SS、
  VMess、SOCKS5、HTTP 链接导入；Clash 订阅走 proxy-provider。
- **YAML 配置文件管理**：上传/粘贴/URL 导入完整的 mihomo/Concord YAML
  （自带订阅 provider、节点、策略组、规则、DNS），校验摘要、激活/停用/
  在线更新；激活后保留文件内容，只添加每个 tsubasa 节点对应的同名
  socks5 节点并加入主策略组。示例见 [examples/profile.yaml](examples/profile.yaml)。
- **联合分流**：策略组里 tsubasa 节点与普通节点一起选；规则、私有网段/CN
  直连、fake-ip DNS、respect-rules。
- **透明代理**：Concord TUN（TCP/UDP、IPv4/IPv6、DNS hijack）、局域网网关
  nftables/sysctl 方案、防路由循环（回环绑定 + routing-mark + strict-route）。
- **面板（可关）**：导入/管理 tsubasa 节点与 Concord YAML 配置、实时速度、
  tsubasa RTT/残余丢包/FEC 补回、日志、核心启停、备份恢复、诊断。面板有
  开关：关闭后裸核运行，只留静态状态页；重新打开走 SSH 菜单。
- **zashboard 日常管理**：选节点、看连接、测延迟全在 zashboard，tsubasa
  节点就在策略组里和普通节点一起选。controller 端口和 secret 完全按你
  YAML 里写的来，TsuRouter 不改（未激活 YAML 时才用面板设置，默认
  `0.0.0.0:19090`）。secret 在 SSH 菜单里查看。
- **SSH 交互菜单**：输入 `tr`（即 `tsurouter menu`） 导入 tsubasa 节点/YAML、查看节点与
  核心状态、显示 zashboard 连接信息、开关面板。
- **安全**：管理员/只读双账号（PBKDF2-HMAC-SHA256）、会话 Cookie
  （HttpOnly/SameSite=Strict）、CSRF 请求头、登录限速、状态文件 0600。
  Concord controller 的监听与 secret 按你的 YAML 原样（secret 不下发浏览器，
  只在 SSH 菜单显示，勿外发；不要把 controller 端口映射到公网）。
- **API**：REST `/api/v1/*` + WebSocket `/api/v1/ws` 实时指标（见下）。

## 快速开始（Debian LXC）

先在 PVE 宿主机给非特权容器放行 TUN，见 [docs/pve-lxc.md](docs/pve-lxc.md)。
然后在容器内：

```bash
git clone https://github.com/uizzoo/TsuRouter.git tsurouter && cd tsurouter
bash scripts/install.sh --gateway
# yamabiko/tsubasa 为非商业许可，安装时会要求确认；也可 --skip-cores 后手动放核心
```

打开 `http://<LXC-IP>:9091`，首次设置管理员密码，导入 tsubasa 节点与
YAML 配置；或在 SSH 里输入 `tr` 导入。日常管理把 zashboard
后端指向你 YAML 里 `external-controller` 的端口（secret 在菜单选 5 查看）。
局域网设备把网关与 DNS 指向 LXC 的 IP。

本地开发运行：

```bash
cargo run -- serve --data ./data --listen 127.0.0.1:9091
cargo test
```

## API 摘要

| 接口 | 说明 |
|---|---|
| `POST /api/v1/auth/setup` / `login` / `logout` | 初始化与登录 |
| `GET /api/v1/state` | 全部配置（已脱敏） |
| `POST /api/v1/tsubasa/import` | 导入 tsubasa/普通节点链接或订阅文本 |
| `GET/POST/PUT/DELETE /api/v1/tsubasa/nodes[/:id]` | tsubasa 节点 CRUD |
| `POST/PUT/DELETE /api/v1/proxy/nodes[/:id]` | Concord 节点 CRUD |
| `POST/PUT/DELETE /api/v1/subscriptions[/:id]`，`POST …/:id/refresh` | 订阅 |
| `GET/POST /api/v1/profiles`，`GET/PUT/DELETE /api/v1/profiles/:id` | YAML 配置文件 |
| `POST /api/v1/profiles/:id/activate\|refresh`，`POST /api/v1/profiles/deactivate` | 激活/更新 YAML |
| `POST/PUT/DELETE /api/v1/groups[/:id]`，`PUT /api/v1/groups/:name/select` | 策略组与切换 |
| `PUT /api/v1/rules` / `dns` / `settings` | 规则、DNS、透明代理设置 |
| `GET /api/v1/metrics`，`WS /api/v1/ws` | 实时流量/连接/tsubasa 指标 |
| `GET /api/v1/connections`，`GET /api/v1/nodes/:name/delay` | 连接与延迟（经 Concord） |
| `POST /api/v1/cores/start\|stop\|restart\|reload\|render` | 核心管理 |
| `GET /api/v1/backup`，`POST /api/v1/backup/restore` | 备份恢复（含密钥，妥善保管） |
| `GET /api/v1/system/diagnostics`，`…/transparent-plan` | 诊断与网关方案 |

修改类请求需管理员会话，并带请求头 `X-TsuRouter: 1`（或 Bearer token）。

## 许可证与第三方

- TsuRouter 自身：**GPL-3.0-or-later**。
- Concord：GPL-3.0-or-later，作为独立进程调用，不打包进本仓库；
  安装脚本从其官方 GitHub Releases 下载并校验 SHA256SUMS。
- tsubasa / yamabiko：**PolyForm Noncommercial 1.0.0**（source-available，
  非开源）。本仓库不包含其代码或二进制；安装脚本经你确认后从官方
  Releases 下载。**商业使用需向其作者另行取得授权。**
- TsuXray 仅作功能参考，未复制其代码。

## 已知限制（请先读）

1. yamabiko 上游明确提示「运行在另一个代理客户端之后未经测试、不推荐」。
   TsuRouter 的 SOCKS 适配层正是这种用法：TCP streams 与 UDP ASSOCIATE
   在设计上成立，但**必须在你的真实链路/LXC 上实测**（尤其 UDP、DNS、
   长连接与切换行为），不能只看面板能打开。
2. tsubasa 协议代必须两端一致（如 310 与 301/300 不互通）；面板诊断页会
   显示 yamabiko 版本，升级核心前先确认服务端版本。
3. 非特权 LXC 能否创建 TUN、改路由取决于 PVE 宿主机配置与内核；
   `tsurouter diagnostics` 与安装脚本会检测 `/dev/net/tun`。
4. 内核更新：面板「系统 → 内核」可检查 Concord / yamabiko 官方最新版并
   一键更新（SHA256 校验、失败回滚）；也可重新运行 update.sh。GeoData
   可视化、每节点流量统计为后续工作，见 docs/roadmap.md。
