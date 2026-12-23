# Roadmap / 阶段状态

## 已实现（本仓库可运行代码）

- [x] 第一阶段：tsubasa 链接解析/导出/订阅导入/去重、高级参数、节点 CRUD
- [x] YAML 配置文件管理：上传/粘贴/URL、校验摘要、激活/停用/更新、
      tsubasa 注入主策略组 + TSUBASA 组、保留 provider/规则/DNS
- [x] 第二阶段：Concord 配置生成（统一策略组、DNS、规则、单一 TUN）、
      yamabiko SOCKS 适配层配置生成、透明代理/nftables/PVE 方案生成
- [x] 第三阶段：认证 API、WebSocket 实时指标、Web 面板（概览/节点/
      策略组/订阅与 YAML/规则与 DNS/连接/日志/系统）
- [x] 第四阶段：Debian LXC 安装/更新/卸载脚本、systemd 服务、核心
      下载与 SHA256 校验、TUN/环境检测
- [x] 第五阶段（部分）：单元 + API 集成测试、登录限速、CSRF、只读账号、
      状态文件权限、备份恢复

## 必须在真实环境验证（不能只靠单元测试）

- [ ] PVE 非特权 LXC 内 TUN 创建、路由、DNS hijack、LAN 转发
- [ ] yamabiko SOCKS 模式在 Concord 之后的 TCP streams 速度与稳定性
- [ ] UDP（游戏/QUIC/DNS）经 SOCKS UDP ASSOCIATE + tsubasa 的丢包与延迟
- [ ] 策略组在 tsubasa 与普通节点间切换时存量连接行为
- [ ] IPv6 全链路（TUN v6、tsubasa 隧道内 v6、DNS AAAA）
- [ ] 核心崩溃看门狗、配置重载失败时旧配置保留（Concord SIGHUP 语义）
- [ ] 与不同协议代 tsubasa 服务端（310/301）的兼容性提示准确性

## 后续

- [ ] 面板内核心一键更新（版本检查 + 校验 + 回滚）
- [ ] 每节点流量统计与历史曲线、连接详情抽屉
- [ ] GeoData/rule-provider 可视化管理
- [ ] YAML 配置文件定时自动更新（interval 已存，调度未接）
- [ ] HTTPS 面板（反向代理示例或内置 TLS）、TOTP
- [ ] GitHub Releases 预编译二进制（x86_64/aarch64）与镜像
