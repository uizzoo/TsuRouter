use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub type JsonMap = Map<String, Value>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct TsubasaAdvanced {
    pub paths: Option<u8>,
    pub fec_enabled: bool,
    pub fec_gen: Option<u32>,
    pub fec_min: Option<u32>,
    pub fec_target: Option<f64>,
    pub fec_harq: bool,
    pub mtu: Option<u32>,
    pub tun_mtu: Option<u32>,
    pub max_rate: Option<String>,
    pub conn_window: Option<String>,
    pub keepalive: Option<String>,
    pub hop: Option<String>,
    pub reorder: bool,
    pub reorder_hold: Option<String>,
    pub window: Option<String>,
    pub policy: Option<String>,
    pub calibrate: bool,
    pub pmtu: bool,
    pub streams_tcp: bool,
    pub streams_udp: bool,
    pub cc_enabled: bool,
    pub raw_toml: Option<String>,
    /// Unknown x-* query parameters are preserved verbatim for forward compatibility.
    pub extra: BTreeMap<String, String>,
}
impl Default for TsubasaAdvanced {
    fn default() -> Self {
        Self {
            paths: Some(4), fec_enabled: true, fec_gen: Some(16), fec_min: None,
            fec_target: Some(0.001), fec_harq: true, mtu: Some(1452), tun_mtu: Some(1380),
            max_rate: None, conn_window: None, keepalive: Some("15s".into()), hop: None,
            reorder: true, reorder_hold: None, window: Some("auto".into()),
            policy: Some("auto".into()), calibrate: true, pmtu: true,
            streams_tcp: true, streams_udp: false, cc_enabled: false,
            raw_toml: None, extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct TsubasaNode {
    pub id: String,
    pub name: String,
    pub server: String, // host:port, IPv6 bracketed
    pub password: String,
    /// udp | tcp | faketcp | faketcp-auto | auto (TsuXray extension, mapped at render time)
    pub transport: String,
    pub obfs: bool,
    pub obfs_prefix: String, // tls | none | ""
    pub sni: String,
    pub look: String, // "" | quic | tls
    pub via: String,
    pub ip: String, // tunnel address CIDR, may be empty
    pub enabled: bool,
    /// Policy groups this node's socks5 outbound is injected into.
    /// Empty = profile inject_groups, else auto main group.
    pub inject_groups: Vec<String>,
    pub advanced: TsubasaAdvanced,
    pub source: String, // manual | subscription id
}
impl Default for TsubasaNode {
    fn default() -> Self {
        Self { id: String::new(), name: String::new(), server: String::new(), password: String::new(),
            transport: "udp".into(), obfs: false, obfs_prefix: String::new(), sni: String::new(),
            look: String::new(), via: String::new(), ip: String::new(), enabled: true, inject_groups: Vec::new(),
            advanced: TsubasaAdvanced::default(), source: "manual".into() }
    }
}
impl TsubasaNode {
    pub fn dedupe_key(&self) -> String {
        format!("{}|{}|{}|{}|{}|{}|{}", self.server.to_lowercase(), self.password,
            self.transport, self.look, self.sni, self.via, self.ip)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ProxyNode {
    pub id: String,
    pub name: String,
    pub kind: String, // vless/trojan/ss/vmess/socks5/http/wireguard/...
    /// Clash/Concord proxy mapping, rendered verbatim (name/type/server/port/...).
    pub config: JsonMap,
    pub enabled: bool,
    pub source: String,
}
impl Default for ProxyNode {
    fn default() -> Self { Self { id: String::new(), name: String::new(), kind: String::new(),
        config: JsonMap::new(), enabled: true, source: "manual".into() } }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Subscription {
    pub id: String,
    pub name: String,
    pub url: String,
    /// concord = Clash proxy-provider; tsubasa = tsubasa:// list
    pub kind: String,
    pub interval_secs: u64,
    pub enabled: bool,
    pub last_updated_unix: Option<u64>,
    pub last_error: Option<String>,
}
impl Default for Subscription {
    fn default() -> Self { Self { id: String::new(), name: String::new(), url: String::new(),
        kind: "concord".into(), interval_secs: 86400, enabled: true,
        last_updated_unix: None, last_error: None } }
}

/// A managed mihomo/Concord YAML profile file (subscription-style config with
/// its own proxies, proxy-providers, proxy-groups, rule-providers and rules).
/// When active, it is the base Concord profile; TsuRouter injects tsubasa
/// outbounds into it instead of generating groups/rules from scratch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ProfileFile {
    pub id: String,
    pub name: String,
    pub filename: String,
    pub content: String,
    /// upload | url | path
    pub source: String,
    pub url: String,
    pub interval_secs: u64,
    /// Groups that receive the tsubasa socks5 outbounds (one per node,
    /// named after the node). Empty = auto (main select group).
    pub inject_groups: Vec<String>,
    pub last_updated_unix: Option<u64>,
    pub last_error: Option<String>,
}
impl Default for ProfileFile {
    fn default() -> Self { Self { id: String::new(), name: String::new(),
        filename: "profile.yaml".into(), content: String::new(), source: "upload".into(),
        url: String::new(), interval_secs: 86400, inject_groups: Vec::new(),
        last_updated_unix: None, last_error: None } }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct PolicyGroup {
    pub id: String,
    pub name: String,
    pub kind: String, // select|url-test|fallback|load-balance|smart
    pub members: Vec<String>, // node names, group names, DIRECT, REJECT, provider:<name>
    pub url: String,
    pub interval_secs: u64,
    pub tolerance_ms: u64,
    pub selected: Option<String>,
}
impl Default for PolicyGroup {
    fn default() -> Self { Self { id: String::new(), name: String::new(), kind: "select".into(),
        members: Vec::new(), url: "https://www.gstatic.com/generate_204".into(),
        interval_secs: 300, tolerance_ms: 50, selected: None } }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct DnsConfig {
    pub enable: bool,
    pub listen: String,
    pub enhanced_mode: String, // fake-ip | redir-host
    pub fake_ip_range: String,
    pub fake_ip_filter: Vec<String>,
    pub default_nameserver: Vec<String>,
    pub nameserver: Vec<String>,
    pub fallback: Vec<String>,
    pub nameserver_policy: BTreeMap<String, Vec<String>>,
    pub respect_rules: bool,
    pub ipv6: bool,
    pub prefer_h3: bool,
}
impl Default for DnsConfig {
    fn default() -> Self { Self {
        enable: true, listen: "0.0.0.0:1053".into(), enhanced_mode: "fake-ip".into(),
        fake_ip_range: "198.18.0.1/16".into(),
        fake_ip_filter: vec!["*.lan".into(), "*.local".into(), "localhost.ptlogin2.qq.com".into()],
        default_nameserver: vec!["223.5.5.5".into(), "119.29.29.29".into()],
        nameserver: vec!["https://dns.alidns.com/dns-query".into(), "https://doh.pub/dns-query".into()],
        fallback: vec!["https://1.1.1.1/dns-query".into(), "https://8.8.8.8/dns-query".into()],
        nameserver_policy: BTreeMap::new(), respect_rules: true, ipv6: true, prefer_h3: false,
    } }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct RouterSettings {
    pub mode: String, // rule|global|direct
    pub mixed_port: u16,
    pub allow_lan: bool,
    pub bind_address: String,
    pub ipv6: bool,
    pub log_level: String,
    pub unified_delay: bool,
    pub tcp_concurrent: bool,
    pub geodata_mode: bool,
    pub geo_auto_update: bool,
    pub profile_store_selected: bool,
    pub profile_store_fake_ip: bool,
    // Transparent proxy (single Concord TUN entry)
    pub tun_enable: bool,
    pub tun_device: String,
    pub tun_stack: String, // mixed|system|gvisor
    pub tun_mtu: u32,
    pub tun_auto_route: bool,
    pub tun_auto_detect_interface: bool,
    pub tun_strict_route: bool,
    pub tun_dns_hijack: Vec<String>,
    pub routing_mark: u32,
    pub lan_gateway: bool,
    pub lan_cidrs: Vec<String>,
    pub china_direct: bool,
    pub block_quic_udp443: bool,
    // Core binaries (managed as child processes, never bundled)
    pub concord_bin: String,
    pub yamabiko_bin: String,
    pub concord_controller: String, // LAN-facing for zashboard, secret-protected
    pub panel_enabled: bool, // false = bare-core mode, minimal status page only
    pub yamabiko_port_base: u16,
    pub auto_start_cores: bool,
    /// Idle minutes before a tsubasa node's yamabiko sleeps (0 = never).
    pub yamabiko_idle_sleep_mins: u32,
    /// GOMAXPROCS for yamabiko processes (Go thread cap, lowers CPU on
    /// small hosts). 0 = unset, Go default (visible CPU count).
    pub yamabiko_threads: u32,
    /// Adaptive paths: idle/low-traffic tsubasa nodes drop to paths=1
    /// (yamabiko restart), sustained traffic restores configured paths.
    pub adaptive_paths: bool,
    pub adaptive_idle_paths: u8,      // paths when idle (default 1)
    pub adaptive_busy_paths: u8,      // 0 = use each node's configured paths
    pub adaptive_idle_mins: u32,      // idle minutes before downgrade
    pub adaptive_busy_secs: u32,      // sustained busy seconds before upgrade
    pub adaptive_busy_kbps: u32,      // busy traffic threshold KiB/s
    pub adaptive_busy_conns: u32,     // busy connection threshold
    pub adaptive_cooldown_secs: u32,  // min seconds between switches
}
impl RouterSettings {
    /// Address TsuRouter itself dials to reach the Concord controller.
    /// The controller normally binds 0.0.0.0/[::] for zashboard on the LAN;
    /// dialing the unspecified address is not portable, so use loopback.
    pub fn controller_dial_addr(&self) -> String {
        if let Ok(addr) = self.concord_controller.parse::<std::net::SocketAddr>() {
            if addr.ip().is_unspecified() {
                let ip: std::net::IpAddr = if addr.is_ipv6() {
                    std::net::Ipv6Addr::LOCALHOST.into()
                } else {
                    std::net::Ipv4Addr::LOCALHOST.into()
                };
                return std::net::SocketAddr::new(ip, addr.port()).to_string();
            }
        }
        self.concord_controller.clone()
    }
}
impl Default for RouterSettings {
    fn default() -> Self { Self {
        mode: "rule".into(), mixed_port: 7890, allow_lan: true, bind_address: "*".into(),
        ipv6: true, log_level: "info".into(), unified_delay: true, tcp_concurrent: true,
        geodata_mode: true, geo_auto_update: true, profile_store_selected: true,
        profile_store_fake_ip: true,
        tun_enable: true, tun_device: "tsurouter0".into(), tun_stack: "mixed".into(),
        tun_mtu: 1500, tun_auto_route: true, tun_auto_detect_interface: true,
        tun_strict_route: true, tun_dns_hijack: vec!["any:53".into(), "tcp://any:53".into()],
        routing_mark: 0x2026, lan_gateway: true,
        lan_cidrs: vec!["192.168.0.0/16".into(), "10.0.0.0/8".into(), "172.16.0.0/12".into()],
        china_direct: true, block_quic_udp443: false,
        concord_bin: "/usr/lib/tsurouter/bin/concord".into(),
        yamabiko_bin: "/usr/lib/tsurouter/bin/yamabiko".into(),
        concord_controller: "0.0.0.0:19090".into(), panel_enabled: true,
        yamabiko_port_base: 21000, auto_start_cores: true, yamabiko_idle_sleep_mins: 10,
        yamabiko_threads: 2,
        adaptive_paths: true, adaptive_idle_paths: 1, adaptive_busy_paths: 0,
        adaptive_idle_mins: 5, adaptive_busy_secs: 30, adaptive_busy_kbps: 256,
        adaptive_busy_conns: 4, adaptive_cooldown_secs: 120,
    } }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct AppState {
    pub version: u32,
    pub tsubasa_nodes: Vec<TsubasaNode>,
    pub proxy_nodes: Vec<ProxyNode>,
    pub subscriptions: Vec<Subscription>,
    pub profiles: Vec<ProfileFile>,
    pub active_profile_id: Option<String>,
    pub groups: Vec<PolicyGroup>,
    pub rules: Vec<String>,
    pub dns: DnsConfig,
    pub settings: RouterSettings,
    /// PBKDF2 record "pbkdf2-sha256$iter$salt_b64$hash_b64"; empty = first-run setup required.
    pub admin_password_hash: String,
    pub viewer_password_hash: String,
    pub concord_secret: String,
}
impl Default for AppState {
    fn default() -> Self { Self {
        version: 1, tsubasa_nodes: Vec::new(), proxy_nodes: Vec::new(),
        subscriptions: Vec::new(), profiles: Vec::new(), active_profile_id: None,
        groups: vec![
            PolicyGroup { id: "g-proxy".into(), name: "PROXY".into(), kind: "select".into(),
                members: vec!["AUTO".into(), "DIRECT".into()], ..Default::default() },
            PolicyGroup { id: "g-auto".into(), name: "AUTO".into(), kind: "url-test".into(),
                members: Vec::new(), ..Default::default() },
        ],
        rules: Vec::new(), dns: DnsConfig::default(), settings: RouterSettings::default(),
        admin_password_hash: String::new(), viewer_password_hash: String::new(),
        concord_secret: String::new(),
    } }
}
impl AppState {
    /// All selectable outbound names (tsubasa + concord nodes + groups + builtins).
    pub fn outbound_names(&self) -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        for n in self.tsubasa_nodes.iter().filter(|n| n.enabled) { v.push(n.name.clone()); }
        for n in self.proxy_nodes.iter().filter(|n| n.enabled) { v.push(n.name.clone()); }
        for g in &self.groups { v.push(g.name.clone()); }
        v.push("DIRECT".into()); v.push("REJECT".into());
        v
    }
    pub fn validate(&self) -> Result<(), String> {
        let controller: std::net::SocketAddr = self.settings.concord_controller.parse()
            .map_err(|_| format!("Concord controller 地址无效: {}（应为 IP:端口，如 0.0.0.0:19090）",
                self.settings.concord_controller))?;
        if controller.port() == 0 {
            return Err("Concord controller 端口不能为 0".into());
        }
        let st = &self.settings;
        if !(1..=8).contains(&st.adaptive_idle_paths) || st.adaptive_busy_paths > 8 {
            return Err("自适应 paths 必须在 1-8（忙时 0=用节点配置）".into());
        }
        if st.adaptive_busy_paths > 0 && st.adaptive_idle_paths >= st.adaptive_busy_paths {
            return Err("自适应空闲 paths 必须小于忙时 paths".into());
        }
        if st.adaptive_idle_mins == 0 || st.adaptive_idle_mins > 1440
            || st.adaptive_busy_secs == 0 || st.adaptive_busy_secs > 3600
            || st.adaptive_cooldown_secs > 86400
            || st.adaptive_busy_kbps == 0 || st.adaptive_busy_conns == 0 {
            return Err("自适应 paths 参数超出范围（忙阈值不能为 0）".into());
        }
        if st.yamabiko_idle_sleep_mins > 1440 {
            return Err("空闲回收分钟必须在 0-1440（0=永不休眠）".into());
        }
        if st.yamabiko_threads > 64 {
            return Err("yamabiko 线程数必须在 0-64（0=不限制）".into());
        }
        // 4 ports per enabled tsubasa node from yamabiko_port_base.
        let enabled = self.tsubasa_nodes.iter().filter(|n| n.enabled).count() as u32;
        if st.yamabiko_port_base == 0 {
            return Err("yamabiko 端口基数不能为 0".into());
        }
        if enabled > 0 {
            let lo = st.yamabiko_port_base as u32;
            let hi = lo + enabled * 4 - 1;
            if hi > 65535 {
                return Err("yamabiko 端口基数太高，节点端口超出 65535".into());
            }
            for (what, port) in [("Concord controller", controller.port()),
                                 ("mixed-port", st.mixed_port)] {
                if port != 0 && (lo..=hi).contains(&(port as u32)) {
                    return Err(format!("yamabiko 端口段 {lo}-{hi} 与 {what} 端口 {port} 冲突"));
                }
            }
        }
        for n in &self.tsubasa_nodes {
            let a = &n.advanced;
            if let Some(p) = a.paths { if !(1..=8).contains(&p) {
                return Err(format!("节点 {} paths 必须在 1-8", n.name)); } }
            if let Some(t) = a.fec_target { if !(t > 0.0 && t < 1.0) {
                return Err(format!("节点 {} fec.target 必须在 (0,1)", n.name)); } }
            if let Some(g) = a.fec_gen { if !(1..=256).contains(&g) {
                return Err(format!("节点 {} fec.gen 必须在 1-256", n.name)); } }
            if let Some(m) = a.fec_min { if m > 64 {
                return Err(format!("节点 {} fec.min 必须在 0-64（空/0=自适应）", n.name)); } }
            if let (Some(m), Some(g)) = (a.fec_min, a.fec_gen) {
                if m > g { return Err(format!("节点 {} fec.min 不能大于 fec.gen", n.name)); }
            }
            if let Some(k) = &a.keepalive {
                let k = k.trim();
                let secs = k.strip_suffix('s').and_then(|v| v.parse::<u64>().ok())
                    .or_else(|| k.strip_suffix('m')
                        .and_then(|v| v.parse::<u64>().ok())
                        .and_then(|v| v.checked_mul(60)));
                if !matches!(secs, Some(1..=600)) {
                    return Err(format!("节点 {} keepalive 应为 1s-10m，如 15s、1m", n.name));
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        for name in self.tsubasa_nodes.iter().map(|n| &n.name)
            .chain(self.proxy_nodes.iter().map(|n| &n.name))
            .chain(self.groups.iter().map(|g| &g.name)) {
            if name.trim().is_empty() { return Err("节点/策略组名称不能为空".into()); }
            if ["DIRECT", "REJECT", "GLOBAL"].contains(&name.as_str()) {
                return Err(format!("名称 {name} 为保留字"));
            }
            if !seen.insert(name.clone()) { return Err(format!("名称重复: {name}（统一策略组要求全局唯一）")); }
        }
        // Disabled nodes still exist as group members (they are filtered
        // at render); validating against enabled-only names would make
        // disabling a referenced node impossible.
        let names: std::collections::HashSet<String> = self.tsubasa_nodes.iter()
            .map(|n| n.name.clone())
            .chain(self.proxy_nodes.iter().map(|n| n.name.clone()))
            .chain(self.groups.iter().map(|g| g.name.clone()))
            .chain(["DIRECT".to_string(), "REJECT".to_string()]).collect();
        for g in &self.groups {
            if !["select", "url-test", "fallback", "load-balance", "smart"].contains(&g.kind.as_str()) {
                return Err(format!("策略组 {} 类型不支持: {}", g.name, g.kind));
            }
            for m in &g.members {
                if m.starts_with("provider:") { continue; }
                if !names.contains(m) { return Err(format!("策略组 {} 引用了不存在的成员 {m}", g.name)); }
                if m == &g.name { return Err(format!("策略组 {} 不能引用自身", g.name)); }
            }
        }
        for r in &self.rules {
            if r.trim().is_empty() || !r.contains(',') { return Err(format!("规则格式错误: {r}")); }
        }
        for p in &self.profiles {
            if p.name.trim().is_empty() { return Err("YAML 配置文件名称不能为空".into()); }
            if p.content.len() > 8 * 1024 * 1024 { return Err(format!("YAML 文件 {} 超过 8MB", p.name)); }
        }
        if let Some(id) = &self.active_profile_id {
            if !self.profiles.iter().any(|p| &p.id == id) {
                return Err("激活的 YAML 配置文件不存在".into());
            }
        }
        Ok(())
    }
}
