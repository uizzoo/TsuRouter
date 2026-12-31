use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub type JsonMap = Map<String, Value>;

/// Outbound names Concord/mihomo provides itself. They resolve as
/// group members and rule targets without any proxy definition, and
/// an injected proxy must never take one of these names.
pub const BUILTIN_OUTBOUNDS: &[&str] = &[
    "DIRECT", "REJECT", "REJECT-DROP", "PASS", "COMPATIBLE", "GLOBAL",
];

/// Legacy state / hand-edited JSON may carry enum values in any case
/// ("RULE", "Select", "UDP"). Normalize at deserialize time so the
/// stored value, validation and the rendered config all agree on the
/// lowercase form instead of validate() rejecting (and freezing every
/// panel write over) a value Concord itself would accept.
fn de_lowercase<'de, D>(d: D) -> Result<String, D::Error>
where D: serde::Deserializer<'de> {
    let s = String::deserialize(d)?;
    Ok(s.trim().to_ascii_lowercase())
}

/// URL schemes are case-insensitive ("HTTPS://…"); the rest of the URL
/// is not. Lowercase only the scheme so fetch/validate prefix checks
/// do not reject a working subscription URL.
pub fn normalize_url_scheme(url: &str) -> String {
    let url = url.trim();
    match url.split_once("://") {
        Some((scheme, rest)) => format!("{}://{rest}", scheme.to_ascii_lowercase()),
        None => url.to_string(),
    }
}
fn de_url_scheme<'de, D>(d: D) -> Result<String, D::Error>
where D: serde::Deserializer<'de> {
    let s = String::deserialize(d)?;
    Ok(normalize_url_scheme(&s))
}
/// Case-insensitive enum membership for values constructed in code
/// (bypassing deserialize normalization).
fn enum_is(value: &str, allowed: &[&str]) -> bool {
    allowed.iter().any(|a| value.trim().eq_ignore_ascii_case(a))
}
fn url_scheme_ok(url: &str) -> bool {
    match url.trim().split_once("://") {
        Some((scheme, _)) => scheme.eq_ignore_ascii_case("http")
            || scheme.eq_ignore_ascii_case("https"),
        None => false,
    }
}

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
    #[serde(deserialize_with = "de_lowercase")]
    pub transport: String,
    pub obfs: bool,
    #[serde(deserialize_with = "de_lowercase")]
    pub obfs_prefix: String, // tls | none | ""
    pub sni: String,
    #[serde(deserialize_with = "de_lowercase")]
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
        // Canonical sni: stored nodes may predate normalisation
        // (disabled drafts, restored backups), so "AUTO" /
        // "WWW.BING.COM" must dedupe against "" / "www.bing.com"
        // instead of importing as a duplicate node.
        let sni = self.sni.trim();
        let sni = if sni.eq_ignore_ascii_case("auto") {
            String::new()
        } else {
            sni.to_ascii_lowercase()
        };
        format!("{}|{}|{}|{}|{}|{}|{}", self.server.to_lowercase(), self.password,
            self.transport, self.look, sni, self.via, self.ip)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ProxyNode {
    pub id: String,
    pub name: String,
    #[serde(deserialize_with = "de_lowercase")]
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
    #[serde(deserialize_with = "de_url_scheme")]
    pub url: String,
    /// concord = Clash proxy-provider; tsubasa = tsubasa:// list
    #[serde(deserialize_with = "de_lowercase")]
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
    #[serde(deserialize_with = "de_lowercase")]
    pub source: String,
    #[serde(deserialize_with = "de_url_scheme")]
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
    #[serde(deserialize_with = "de_lowercase")]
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
    #[serde(deserialize_with = "de_lowercase")]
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
    #[serde(deserialize_with = "de_lowercase")]
    pub mode: String, // rule|global|direct
    pub mixed_port: u16,
    pub allow_lan: bool,
    pub bind_address: String,
    pub ipv6: bool,
    #[serde(deserialize_with = "de_lowercase")]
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
    #[serde(deserialize_with = "de_lowercase")]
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
    pub adaptive_busy_kbps: u32,      // legacy busy threshold (kept for old state/pages)
    pub adaptive_busy_conns: u32,     // legacy busy conns (no longer decides tiers)
    /// Legacy mirror of the first entry in
    /// `adaptive_path_tiers_kbps`, kept so old cached pages and
    /// old state files keep working.
    pub adaptive_path_kbps: u32,
    /// Per-tier sustained-bandwidth thresholds in KiB/s for using
    /// 2, 3, 4, 5, 6, 7 and 8 paths respectively. Each entry is
    /// independently editable; entries must strictly increase.
    /// Empty in pre-tier state files: sanitize derives them from
    /// `adaptive_path_kbps` at the original fixed ratios. The
    /// field-level default must stay empty (not the struct
    /// default) so migration can tell old state from new.
    #[serde(default)]
    pub adaptive_path_tiers_kbps: Vec<u32>,
    pub adaptive_cooldown_secs: u32,  // min seconds between switches
}
pub const DEFAULT_ADAPTIVE_PATH_TIERS_KBPS: [u32; 7] =
    [512, 2048, 5120, 10240, 16384, 24576, 32768];
/// Original fixed ratios relative to the 2-path threshold, used
/// only to migrate state files that predate per-tier thresholds.
pub const ADAPTIVE_PATH_TIER_RATIOS: [u32; 7] = [1, 4, 10, 20, 32, 48, 64];
pub fn derive_adaptive_path_tiers_kbps(base_kbps: u32) -> Vec<u32> {
    let base = base_kbps.clamp(1, 1_000_000) as u64;
    ADAPTIVE_PATH_TIER_RATIOS.iter()
        .map(|r| (base * *r as u64).min(u32::MAX as u64) as u32)
        .collect()
}
pub fn valid_adaptive_path_tiers_kbps(tiers: &[u32]) -> bool {
    tiers.len() == 7
        && tiers.iter().all(|v| (1..=100_000_000).contains(v))
        && tiers.windows(2).all(|w| w[0] < w[1])
}
impl RouterSettings {
    /// Effective per-tier thresholds: the saved list when valid,
    /// otherwise derived from the legacy 2-path value (pre-tier
    /// state that has not been through sanitize yet).
    pub fn adaptive_tiers_kbps(&self) -> Vec<u32> {
        if valid_adaptive_path_tiers_kbps(&self.adaptive_path_tiers_kbps) {
            self.adaptive_path_tiers_kbps.clone()
        } else {
            derive_adaptive_path_tiers_kbps(self.adaptive_path_kbps)
        }
    }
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
        adaptive_idle_mins: 2, adaptive_busy_secs: 15, adaptive_busy_kbps: 256,
        adaptive_busy_conns: 4, adaptive_path_kbps: 512,
        adaptive_path_tiers_kbps: DEFAULT_ADAPTIVE_PATH_TIERS_KBPS.to_vec(),
        adaptive_cooldown_secs: 30,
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
        v.extend(BUILTIN_OUTBOUNDS.iter().map(|s| s.to_string()));
        v
    }
    pub fn validate(&self) -> Result<(), String> {
        // With a YAML profile active, the profile is the rendered
        // config: manual groups/rules/dns/subscriptions/proxy nodes
        // and the manual-mode settings below (mode, TUN, log level,
        // controller, mixed-port, LAN CIDRs) are not rendered at all.
        // Validating them anyway freezes every panel write over a
        // stale legacy typo the user may not even be looking at, so
        // they are exempt here and checked again the moment the
        // profile is deactivated (deactivation itself validates, and
        // the settings can be fixed while the profile is still on).
        // What stays checked in both modes is what the profile render
        // and yamabiko actually consume: tsubasa nodes, adaptive
        // paths, yamabiko ports/threads, and the profile list.
        let profile_active = self.active_profile_id.is_some();
        if let Some(id) = &self.active_profile_id {
            if !self.profiles.iter().any(|p| &p.id == id) {
                return Err("激活的 YAML 配置文件不存在".into());
            }
        }
        let controller: Option<std::net::SocketAddr> = if profile_active {
            None // the YAML's own external-controller wins, untouched
        } else {
            let addr: std::net::SocketAddr = self.settings.concord_controller.parse()
                .map_err(|_| format!("Concord controller 地址无效: {}（应为 IP:端口，如 0.0.0.0:19090）",
                    self.settings.concord_controller))?;
            if addr.port() == 0 {
                return Err("Concord controller 端口不能为 0".into());
            }
            Some(addr)
        };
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
            || st.adaptive_busy_kbps == 0 || st.adaptive_busy_conns == 0
            || st.adaptive_path_kbps == 0 || st.adaptive_path_kbps > 1_000_000 {
            return Err("自适应 paths 参数超出范围（其余参数不能为 0）".into());
        }
        // Empty = pre-tier state, derived from adaptive_path_kbps
        // by sanitize; a non-empty list must be complete/increasing.
        if !st.adaptive_path_tiers_kbps.is_empty()
            && !valid_adaptive_path_tiers_kbps(&st.adaptive_path_tiers_kbps) {
            return Err("自适应 paths 升档阈值须为 7 档（升 2-8 条）、每档 1-100000000 KiB/s 且严格递增".into());
        }
        if st.yamabiko_idle_sleep_mins > 1440 {
            return Err("空闲回收分钟必须在 0-1440（0=永不休眠）".into());
        }
        if st.yamabiko_threads > 64 {
            return Err("yamabiko 线程数必须在 0-64（0=不限制）".into());
        }
        if !profile_active {
            if !enum_is(&st.mode, &["rule", "global", "direct"]) {
                return Err(format!("运行模式不支持: {}（应为 rule/global/direct）", st.mode));
            }
            if !enum_is(&st.tun_stack, &["mixed", "system", "gvisor"]) {
                return Err(format!("TUN stack 不支持: {}（应为 mixed/system/gvisor）", st.tun_stack));
            }
            if !enum_is(&st.log_level, &["debug", "info", "warning", "error", "silent"]) {
                return Err(format!("日志级别不支持: {}", st.log_level));
            }
            // Device name lands in nftables text and the TUN config; keep it
            // to the kernel's IFNAMSIZ-safe charset.
            if st.tun_device.is_empty() || st.tun_device.len() > 15
                || !st.tun_device.chars().all(|c| c.is_ascii_alphanumeric()
                    || matches!(c, '-' | '_' | '.')) {
                return Err(format!("TUN 设备名无效: {}（1-15 位字母/数字/-/_/.）", st.tun_device));
            }
            for cidr in &st.lan_cidrs {
                if !valid_cidr(cidr) {
                    return Err(format!("局域网网段无效: {cidr}（应为 CIDR，如 192.168.0.0/16）"));
                }
            }
            self.validate_manual_sections()?;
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
            // Controller/mixed-port are the YAML's own in profile
            // mode; only the manual-mode values can collide here.
            if !profile_active {
                for (what, port) in [("Concord controller",
                                      controller.map(|c| c.port()).unwrap_or(0)),
                                     ("mixed-port", st.mixed_port)] {
                    if port != 0 && (lo..=hi).contains(&(port as u32)) {
                        return Err(format!("yamabiko 端口段 {lo}-{hi} 与 {what} 端口 {port} 冲突"));
                    }
                }
            }
        }
        for n in &self.tsubasa_nodes {
            // Only enabled nodes are rendered; a disabled draft may be
            // incomplete, but an enabled one must be dialable.
            if n.enabled {
                // A raw-TOML node carries its credentials inside the
                // TOML the panel renders verbatim; the structured
                // password field is legitimately empty there.
                let has_raw_toml = n.advanced.raw_toml.as_deref()
                    .map(|r| !r.trim().is_empty()).unwrap_or(false);
                if n.password.is_empty() && !has_raw_toml {
                    return Err(format!("节点 {} 密码不能为空", n.name));
                }
                if !valid_host_port(&n.server) {
                    return Err(format!("节点 {} 服务器地址无效: {}（应为 主机:端口，IPv6 用 [地址]:端口）",
                        n.name, n.server));
                }
                if !enum_is(&n.transport,
                            &["udp", "tcp", "faketcp", "faketcp-auto", "auto"]) {
                    return Err(format!("节点 {} transport 不支持: {}（应为 udp/tcp/faketcp/faketcp-auto/auto）",
                        n.name, n.transport));
                }
                if !enum_is(&n.look, &["", "quic", "tls"]) {
                    return Err(format!("节点 {} look 不支持: {}（应为空/quic/tls）", n.name, n.look));
                }
                // Combination rules (look/sni/transport/obfs/via):
                // same check as link parse and panel PUT, so a saved
                // enabled node is actually spawnable.
                crate::tsubasa::validate_tsubasa_node(n)
                    .map_err(|e| format!("节点 {} {e}", n.name))?;
            } else {
                // Disabled draft: advanced values are not rendered
                // either; they are checked again on enable. (Legacy
                // out-of-range values on a disabled node must not
                // freeze unrelated writes.)
                continue;
            }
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
        if profile_active {
            // Only tsubasa names reach the rendered profile (injected
            // socks5 outbounds, renamed on collision with the YAML /
            // builtins), so only their emptiness is structural here.
            // Manual proxy/group names, duplicates and reserved words
            // are manual-mode concerns, rechecked on deactivation.
            for n in &self.tsubasa_nodes {
                if n.name.trim().is_empty() {
                    return Err("节点/策略组名称不能为空".into());
                }
            }
        } else {
            let mut seen = std::collections::HashSet::new();
            for name in self.tsubasa_nodes.iter().map(|n| &n.name)
                .chain(self.proxy_nodes.iter().map(|n| &n.name))
                .chain(self.groups.iter().map(|g| &g.name)) {
                if name.trim().is_empty() { return Err("节点/策略组名称不能为空".into()); }
                // All builtins are reserved in manual mode (the
                // rendered proxy would collide with Concord's own);
                // in profile mode injection renames instead (above).
                if BUILTIN_OUTBOUNDS.contains(&name.as_str()) {
                    return Err(format!("名称 {name} 为保留字"));
                }
                if !seen.insert(name.clone()) { return Err(format!("名称重复: {name}（统一策略组要求全局唯一）")); }
            }
            for g in &self.groups {
                // A comma in a group name splits MATCH,<group> and every
                // rule targeting it into bogus fields.
                if g.name.contains(',') {
                    return Err(format!("策略组名称不能包含逗号: {}", g.name));
                }
            }
            // Disabled nodes still exist as group members (they are filtered
            // at render); validating against enabled-only names would make
            // disabling a referenced node impossible.
            let names: std::collections::HashSet<String> = self.tsubasa_nodes.iter()
                .map(|n| n.name.clone())
                .chain(self.proxy_nodes.iter().map(|n| n.name.clone()))
                .chain(self.groups.iter().map(|g| g.name.clone()))
                .chain(BUILTIN_OUTBOUNDS.iter().map(|s| s.to_string())).collect();
            for g in &self.groups {
                if !enum_is(&g.kind,
                            &["select", "url-test", "fallback", "load-balance", "smart"]) {
                    return Err(format!("策略组 {} 类型不支持: {}", g.name, g.kind));
                }
                for m in &g.members {
                    if let Some(p) = m.strip_prefix("provider:") {
                        // Catch typos; a disabled subscription is fine (it is
                        // filtered out of `use:` at render).
                        if !self.subscriptions.iter()
                            .any(|s| enum_is(&s.kind, &["concord"]) && s.name == p) {
                            return Err(format!("策略组 {} 引用的订阅 provider 不存在: {p}", g.name));
                        }
                        continue;
                    }
                    if !names.contains(m) { return Err(format!("策略组 {} 引用了不存在的成员 {m}", g.name)); }
                    if m == &g.name { return Err(format!("策略组 {} 不能引用自身", g.name)); }
                }
            }
            // A rule may target a node that only exists inside a
            // subscription provider's fetched list; those names are
            // unknowable here and Concord resolves them at runtime.
            // With an enabled Concord provider present, an unknown
            // target is therefore allowed (a typo then surfaces as a
            // Concord reload error, not a frozen panel); with no
            // provider it can only be a typo and is rejected.
            let has_provider = self.subscriptions.iter()
                .any(|s| s.enabled && enum_is(&s.kind, &["concord"]));
            for r in &self.rules {
                if r.trim().is_empty() || !r.contains(',') {
                    return Err(format!("规则格式错误: {r}"));
                }
                // Unparseable shapes are left for Concord to judge.
                if let Some(target) = rule_target(r) {
                    if !names.contains(target) && !has_provider {
                        return Err(format!("规则 {r} 的目标不存在: {target}（应为策略组/节点名或 DIRECT/REJECT）"));
                    }
                }
            }
        }
        for p in &self.profiles {
            if p.name.trim().is_empty() { return Err("YAML 配置文件名称不能为空".into()); }
            if p.content.len() > 8 * 1024 * 1024 { return Err(format!("YAML 文件 {} 超过 8MB", p.name)); }
        }
        Ok(())
    }

    /// DNS / subscriptions / manual proxy nodes: only rendered when no
    /// YAML profile is active (see validate()).
    fn validate_manual_sections(&self) -> Result<(), String> {
        let dns = &self.dns;
        // DNS content is only judged while DNS is enabled; a disabled
        // section may hold stale/half-edited values.
        if dns.enable {
            if !enum_is(&dns.enhanced_mode, &["fake-ip", "redir-host"]) {
                return Err(format!("DNS enhanced-mode 不支持: {}（应为 fake-ip 或 redir-host）",
                    dns.enhanced_mode));
            }
            if enum_is(&dns.enhanced_mode, &["fake-ip"])
                && !valid_cidr(&dns.fake_ip_range) {
                return Err(format!("DNS fake-ip-range 无效: {}（应为 CIDR，如 198.18.0.1/16）",
                    dns.fake_ip_range));
            }
            let listen_ok = dns.listen.parse::<std::net::SocketAddr>()
                .map(|a| a.port() != 0).unwrap_or(false)
                || dns.listen.strip_prefix(':')
                    .and_then(|p| p.parse::<u16>().ok())
                    .map(|p| p != 0).unwrap_or(false);
            if !listen_ok {
                return Err(format!("DNS listen 地址无效: {}（应为 IP:端口，如 0.0.0.0:1053）",
                    dns.listen));
            }
            // respect-rules makes Concord require proxy-server-nameserver,
            // which we render from default_nameserver.
            if dns.respect_rules && dns.default_nameserver.is_empty() {
                return Err("DNS 开启 respect-rules 时 default-nameserver 不能为空（用作 proxy-server-nameserver）".into());
            }
            for (what, list) in [("default-nameserver", &dns.default_nameserver),
                                 ("nameserver", &dns.nameserver),
                                 ("fallback", &dns.fallback)] {
                for entry in list {
                    if entry.trim().is_empty() || entry.contains(char::is_whitespace) {
                        return Err(format!("DNS {what} 条目无效: {entry:?}"));
                    }
                }
            }
        }
        // Subscriptions: duplicate names, or names that sanitize to the
        // same provider file, would overwrite each other on disk.
        let mut sub_names = std::collections::HashSet::new();
        let mut provider_files = std::collections::HashMap::new();
        for sub in &self.subscriptions {
            // Structural identity (name present + unique) is always
            // checked; a disabled subscription's kind/URL/file
            // collision are not rendered and are only judged when it
            // is enabled again.
            if sub.name.trim().is_empty() { return Err("订阅名称不能为空".into()); }
            if !sub_names.insert(sub.name.clone()) {
                return Err(format!("订阅名称重复: {}", sub.name));
            }
            if sub.enabled {
                if !enum_is(&sub.kind, &["concord", "tsubasa"]) {
                    return Err(format!("订阅 {} 类型不支持: {}", sub.name, sub.kind));
                }
                if !url_scheme_ok(&sub.url) {
                    return Err(format!("订阅 {} URL 无效（应以 http:// 或 https:// 开头）", sub.name));
                }
                if enum_is(&sub.kind, &["concord"]) {
                    let file = crate::concord::sanitize(&sub.name);
                    if let Some(other) = provider_files.insert(file.clone(), sub.name.clone()) {
                        return Err(format!("订阅 {other} 与 {} 清洗后同名（provider 文件 {file}.yaml 会互相覆盖），请改名",
                            sub.name));
                    }
                }
            }
        }
        for n in self.proxy_nodes.iter().filter(|n| n.enabled) {
            let ty = n.config.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if ty.is_empty() {
                return Err(format!("节点 {} 缺少 type", n.name));
            }
            if !enum_is(ty, &["direct", "reject", "dns", "pass", "compatible"]) {
                let server = n.config.get("server").and_then(|v| v.as_str()).unwrap_or("");
                if server.trim().is_empty() {
                    return Err(format!("节点 {} 缺少 server", n.name));
                }
                let port_ok = n.config.get("port")
                    .and_then(|v| v.as_u64()).map(|p| (1..=65535).contains(&p))
                    .unwrap_or(false);
                if !port_ok {
                    return Err(format!("节点 {} port 无效（应为 1-65535）", n.name));
                }
            }
        }
        Ok(())
    }
}

fn valid_cidr(s: &str) -> bool {
    let Some((addr, prefix)) = s.trim().split_once('/') else { return false };
    let Ok(ip) = addr.parse::<std::net::IpAddr>() else { return false };
    let Ok(bits) = prefix.parse::<u32>() else { return false };
    bits <= if ip.is_ipv4() { 32 } else { 128 }
}

/// host:port with bracketed IPv6; host may be a domain or IP literal.
pub(crate) fn valid_host_port(s: &str) -> bool {
    let s = s.trim();
    if s.is_empty() || s.contains(char::is_whitespace) || s.contains("://") {
        return false;
    }
    let Some((host, port)) = s.rsplit_once(':') else { return false };
    if port.parse::<u16>().map(|p| p == 0).unwrap_or(true) { return false; }
    let host = host.trim_matches(|c| c == '[' || c == ']');
    !host.is_empty() && !host.contains('/') && !host.contains('@')
}

/// Outbound target of a Clash rule, or None for shapes we do not judge.
/// Fields are split at parenthesis depth 0 so AND,((...),(...)),TARGET
/// works; trailing params (no-resolve/src) are skipped.
pub(crate) fn rule_target(rule: &str) -> Option<&str> {
    let mut fields: Vec<&str> = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, c) in rule.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => { fields.push(&rule[start..i]); start = i + 1; }
            _ => {}
        }
    }
    fields.push(&rule[start..]);
    if fields.len() < 2 { return None; }
    let mut idx = fields.len() - 1;
    while idx > 1 && ["no-resolve", "src"].contains(&fields[idx].trim()) {
        idx -= 1;
    }
    let target = fields[idx].trim();
    if target.is_empty() || target.contains('(') || target.contains(')') {
        return None;
    }
    Some(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dns_and_subscription_validation() {
        let mut st = AppState::default();
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        st.dns.enhanced_mode = "fakeip".into();
        assert!(st.validate().unwrap_err().contains("enhanced-mode"));
        st.dns.enhanced_mode = "fake-ip".into();
        st.dns.fake_ip_range = "198.18.0.1".into();
        assert!(st.validate().unwrap_err().contains("fake-ip-range"));
        st.dns.fake_ip_range = "198.18.0.1/16".into();
        st.dns.default_nameserver.clear(); // respect-rules on by default
        assert!(st.validate().unwrap_err().contains("respect-rules"));
        st.dns.default_nameserver = vec!["223.5.5.5".into()];
        // Sanitize-colliding subscription names.
        for name in ["a/b", "a_b"] {
            st.subscriptions.push(Subscription {
                id: name.into(), name: name.into(),
                url: "https://example.com/sub".into(), ..Default::default() });
        }
        assert!(st.validate().unwrap_err().contains("互相覆盖"));
        // Same state is fine while a profile is active (not rendered).
        st.profiles.push(ProfileFile { id: "p1".into(), name: "x".into(),
            content: "proxies: []".into(), ..Default::default() });
        st.active_profile_id = Some("p1".into());
        assert!(st.validate().is_ok(), "{:?}", st.validate());
    }
    #[test]
    fn node_group_rule_validation() {
        let mut st = AppState::default();
        st.tsubasa_nodes.push(TsubasaNode { id: "n1".into(), name: "N1".into(),
            server: "host-without-port".into(), password: "pw".into(),
            ..Default::default() });
        assert!(st.validate().unwrap_err().contains("服务器地址无效"));
        st.tsubasa_nodes[0].server = "h.example:15300".into();
        st.tsubasa_nodes[0].transport = "quic".into();
        assert!(st.validate().unwrap_err().contains("transport"));
        st.tsubasa_nodes[0].transport = "udp".into();
        st.tsubasa_nodes[0].look = "wireguard".into();
        assert!(st.validate().unwrap_err().contains("look"));
        st.tsubasa_nodes[0].look = String::new();
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        st.groups[0].name = "A,B".into();
        assert!(st.validate().unwrap_err().contains("逗号"));
        st.groups[0].name = "PROXY".into();
        st.groups[0].members.push("provider:不存在".into());
        assert!(st.validate().unwrap_err().contains("provider 不存在"));
        st.groups[0].members.pop();
        st.rules.push("DOMAIN-SUFFIX,example.com,不存在组".into());
        assert!(st.validate().unwrap_err().contains("目标不存在"));
        st.rules[0] = "AND,((NETWORK,UDP),(DST-PORT,443)),REJECT".into();
        st.rules.push("IP-CIDR,1.2.3.0/24,PROXY,no-resolve".into());
        assert!(st.validate().is_ok(), "{:?}", st.validate());
    }
    #[test]
    fn profile_active_exempts_manual_sections_and_settings() {
        let mut st = AppState::default();
        // Garbage in every manual-mode-only corner at once.
        st.settings.mode = "bogus".into();
        st.settings.tun_stack = "bogus".into();
        st.settings.log_level = "bogus".into();
        st.settings.tun_device = "way-too-long-device!".into();
        st.settings.lan_cidrs = vec!["not-a-cidr".into()];
        st.settings.concord_controller = "not-an-addr".into();
        st.settings.mixed_port = 21000; // would collide with yamabiko
        st.dns.enhanced_mode = "bogus".into();
        st.groups[0].name = "A,B".into();
        st.groups[0].kind = "bogus".into();
        st.groups[0].members = vec!["不存在成员".into(), "provider:不存在".into()];
        st.groups.push(PolicyGroup { id: "g2".into(), name: "A,B".into(),
            ..Default::default() }); // duplicate manual group name
        st.rules = vec!["no-commas-here".into(),
                        "DOMAIN-SUFFIX,example.com,不存在组".into()];
        st.proxy_nodes.push(ProxyNode { id: "px".into(), name: "PROXY".into(),
            ..Default::default() }); // dup name + missing type/server
        st.tsubasa_nodes.push(TsubasaNode { id: "n1".into(), name: "HK-Tsu".into(),
            server: "h.example:15300".into(), password: "pw".into(),
            ..Default::default() });
        assert!(st.validate().is_err());
        st.profiles.push(ProfileFile { id: "p1".into(), name: "x".into(),
            content: "proxies: []".into(), ..Default::default() });
        st.active_profile_id = Some("p1".into());
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        // Yamabiko-consumed settings are still checked in profile mode.
        st.settings.yamabiko_threads = 65;
        assert!(st.validate().is_err());
        st.settings.yamabiko_threads = 2;
        st.tsubasa_nodes[0].password.clear();
        assert!(st.validate().is_err());
        st.tsubasa_nodes[0].password = "pw".into();
        // Dangling active profile is still an error, not an exemption.
        st.active_profile_id = Some("missing".into());
        assert!(st.validate().unwrap_err().contains("不存在"));
    }
    #[test]
    fn adaptive_path_tiers_derive_and_validate() {
        // Pre-tier state: only the 2-path value, tiers derive at
        // the original ratios (768 -> 768/3072/7680/...).
        let st: AppState = serde_json::from_value(serde_json::json!({
            "settings": {"adaptivePathKbps": 768},
        })).unwrap();
        assert!(st.settings.adaptive_path_tiers_kbps.is_empty());
        assert_eq!(st.settings.adaptive_tiers_kbps(),
            vec![768, 3072, 7680, 15360, 24576, 36864, 49152]);
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        // Custom tiers must strictly increase.
        let mut st = AppState::default();
        st.settings.adaptive_path_tiers_kbps =
            vec![512, 2048, 2048, 10240, 16384, 24576, 32768];
        assert!(st.validate().unwrap_err().contains("严格递增"));
        st.settings.adaptive_path_tiers_kbps =
            vec![100, 200, 300, 400, 500, 600, 700];
        assert!(st.validate().is_ok(), "{:?}", st.validate());
    }
    #[test]
    fn legacy_enum_case_and_url_scheme_normalized() {
        let st: AppState = serde_json::from_value(serde_json::json!({
            "settings": {"mode": "RULE", "tunStack": "Mixed", "logLevel": "INFO"},
            "dns": {"enhancedMode": "Fake-IP"},
            "groups": [{"id": "g", "name": "PROXY", "kind": "SELECT",
                        "members": ["DIRECT"]}],
            "subscriptions": [{"id": "s", "name": "airport", "kind": "Concord",
                               "url": "HTTPS://Example.COM/Sub?Token=AbC"}],
            "profiles": [{"id": "p", "name": "x", "source": "URL",
                          "url": "Http://example.com/p.yaml"}],
            "tsubasaNodes": [{"id": "n", "name": "N", "server": "h.example:1",
                              "password": "pw", "transport": "UDP", "look": "QUIC", "sni": "www.bing.com"}],
        })).unwrap();
        assert_eq!(st.settings.mode, "rule");
        assert_eq!(st.settings.tun_stack, "mixed");
        assert_eq!(st.dns.enhanced_mode, "fake-ip");
        assert_eq!(st.groups[0].kind, "select");
        assert_eq!(st.subscriptions[0].kind, "concord");
        // Only the scheme is lowercased; path/query keep their case.
        assert_eq!(st.subscriptions[0].url, "https://Example.COM/Sub?Token=AbC");
        assert_eq!(st.profiles[0].url, "http://example.com/p.yaml");
        assert_eq!(st.tsubasa_nodes[0].transport, "udp");
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        // Values constructed in code (no deserialize) are also accepted.
        let mut st = AppState::default();
        st.settings.mode = "GLOBAL".into();
        st.subscriptions.push(Subscription { id: "s".into(), name: "a".into(),
            kind: "CONCORD".into(), url: "HTTPS://example.com/sub".into(),
            ..Default::default() });
        assert!(st.validate().is_ok(), "{:?}", st.validate());
    }
    #[test]
    fn disabled_and_raw_toml_and_dns_off_not_frozen() {
        let mut st = AppState::default();
        // Disabled subscription: only name identity is structural.
        st.subscriptions.push(Subscription { id: "s".into(), name: "old".into(),
            kind: "clash-legacy".into(), url: "ftp://example.com/x".into(),
            enabled: false, ..Default::default() });
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        st.subscriptions[0].enabled = true;
        assert!(st.validate().unwrap_err().contains("类型不支持"));
        st.subscriptions[0].enabled = false;
        // DNS off: content not judged.
        st.dns.enable = false;
        st.dns.enhanced_mode = "bogus".into();
        st.dns.fake_ip_range = "bogus".into();
        st.dns.listen = "bogus".into();
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        st.dns.enable = true;
        assert!(st.validate().is_err());
        st.dns.enable = false;
        // rawToml node: empty structured password is fine.
        let mut node = TsubasaNode { id: "n".into(), name: "Raw".into(),
            server: "h.example:15300".into(), password: String::new(),
            ..Default::default() };
        node.advanced.raw_toml = Some("password = \"in-toml\"".into());
        st.tsubasa_nodes.push(node);
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        st.tsubasa_nodes[0].advanced.raw_toml = Some("  ".into());
        assert!(st.validate().unwrap_err().contains("密码不能为空"));
        // Disabled node with legacy out-of-range advanced values.
        st.tsubasa_nodes[0].enabled = false;
        st.tsubasa_nodes[0].advanced.paths = Some(12);
        st.tsubasa_nodes[0].advanced.keepalive = Some("1h".into());
        assert!(st.validate().is_ok(), "{:?}", st.validate());
    }
    #[test]
    fn rule_target_provider_node_and_builtins_allowed() {
        let mut st = AppState::default();
        st.groups[0].members.extend(
            ["COMPATIBLE", "PASS", "REJECT-DROP", "GLOBAL"].map(|s| s.to_string()));
        st.rules.push("DOMAIN-SUFFIX,example.com,COMPATIBLE".into());
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        // Unknown target with no provider: typo, rejected.
        st.rules.push("DOMAIN-SUFFIX,example.org,机场节点-01".into());
        assert!(st.validate().unwrap_err().contains("目标不存在"));
        // With an enabled Concord provider it may be a provider node.
        st.subscriptions.push(Subscription { id: "s".into(), name: "airport".into(),
            url: "https://example.com/sub".into(), ..Default::default() });
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        // A disabled provider renders nothing, so the typo check returns.
        st.subscriptions[0].enabled = false;
        assert!(st.validate().unwrap_err().contains("目标不存在"));
        // Builtin names are reserved for manual nodes/groups...
        st.rules.clear();
        st.tsubasa_nodes.push(TsubasaNode { id: "n".into(), name: "PASS".into(),
            server: "h.example:15300".into(), password: "pw".into(),
            ..Default::default() });
        assert!(st.validate().unwrap_err().contains("保留字"));
        // ...but exempt while a profile is active (injection renames).
        st.profiles.push(ProfileFile { id: "p1".into(), name: "x".into(),
            content: "proxies: []".into(), ..Default::default() });
        st.active_profile_id = Some("p1".into());
        assert!(st.validate().is_ok(), "{:?}", st.validate());
    }
}
