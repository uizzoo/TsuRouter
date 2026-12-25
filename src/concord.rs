use crate::model::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Loopback SOCKS5 endpoint for one tsubasa node inside Concord.
/// Minimal-intrusion design: the user's YAML only gains one socks5 proxy
/// per tsubasa node, named after the node (plus those names in the main
/// group); nothing else in the profile is rewritten for tsubasa. Each
/// node runs its own yamabiko SOCKS process (TCP as streams, UDP via UDP
/// ASSOCIATE), so nodes are selected/delay-tested in zashboard like any
/// other outbound.
#[derive(Debug, Clone, PartialEq)]
pub struct TsubasaEndpoint {
    pub node_id: String,
    pub name: String,
    pub socks_port: u16, // wake listener (Concord-facing)
    pub internal_socks_port: u16, // yamabiko itself
    pub control_port: u16,
    pub metrics_port: u16,
}

pub fn tsubasa_endpoints(state: &AppState) -> Vec<TsubasaEndpoint> {
    let base = state.settings.yamabiko_port_base;
    state.tsubasa_nodes.iter().filter(|n| n.enabled).enumerate().map(|(i, n)| {
        let off = (i as u16).saturating_mul(4);
        TsubasaEndpoint { node_id: n.id.clone(), name: n.name.clone(),
            socks_port: base.saturating_add(off),
            internal_socks_port: base.saturating_add(off).saturating_add(1),
            control_port: base.saturating_add(off).saturating_add(2),
            metrics_port: base.saturating_add(off).saturating_add(3) }
    }).collect()
}

fn yaml_str(s: &str) -> String { serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()) }

pub(crate) fn yaml_value(v: &Value, indent: usize) -> String {
    let pad = " ".repeat(indent);
    match v {
        Value::Object(map) => {
            if map.is_empty() { return "{}".into(); }
            let mut out = String::new();
            for (k, val) in map {
                let nested = match val {
                    Value::Object(m) => !m.is_empty(),
                    Value::Array(a) => a.iter().any(|x| x.is_object() || x.is_array()),
                    _ => false,
                };
                if nested {
                    out.push_str(&format!("\n{pad}{}:{}", yaml_str(k), yaml_value(val, indent + 2)));
                } else {
                    out.push_str(&format!("\n{pad}{}: {}", yaml_str(k), yaml_value(val, indent + 2)));
                }
            }
            out
        }
        Value::Array(arr) => {
            if arr.is_empty() { return "[]".into(); }
            // Short scalar arrays stay on one line.
            if arr.iter().all(|x| !x.is_object() && !x.is_array()) {
                let items: Vec<String> = arr.iter().map(|x| yaml_value(x, 0)).collect();
                return format!("[{}]", items.join(", "));
            }
            let mut out = String::new();
            for item in arr {
                match item {
                    Value::Object(_) => {
                        let body = yaml_value(item, indent + 2);
                        // "- " replaces the first line's indent.
                        let body = body.trim_start_matches('\n');
                        let body = body.strip_prefix(&" ".repeat(indent + 2)).unwrap_or(body);
                        out.push_str(&format!("\n{pad}- {body}"));
                    }
                    _ => out.push_str(&format!("\n{pad}- {}", yaml_value(item, indent + 2))),
                }
            }
            out
        }
        Value::String(s) => yaml_str(s),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Null => "null".into(),
    }
}

/// Default rule set: LAN/private direct, optional CN direct, QUIC handling, MATCH.

/// Resolve a tsubasa server host to IPs for the anti-loop direct rule.
/// Domain names are queried against a public resolver directly, bypassing
/// the system DNS that Concord's fake-ip hijack may answer with 198.18.x.x.
fn resolve_host_ips(host: &str) -> Vec<std::net::IpAddr> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() { return vec![ip]; }
    use std::sync::Mutex;
    static CACHE: Mutex<Option<std::collections::HashMap<String,
        (std::time::Instant, Vec<std::net::IpAddr>)>>> = Mutex::new(None);
    if let Ok(mut cache) = CACHE.lock() {
        let cache = cache.get_or_insert_with(Default::default);
        if let Some((at, ips)) = cache.get(host) {
            // Negative results expire fast: a transient DNS failure
            // must not leave the anti-loop rule missing for 10 minutes.
            let ttl = if ips.is_empty() { 60 } else { 600 };
            if at.elapsed() < std::time::Duration::from_secs(ttl) {
                return ips.clone();
            }
        }
    }
    let mut ips: Vec<std::net::IpAddr> = Vec::new();
    for qtype in [1u16, 28] { // A, AAAA
        for resolver in ["223.5.5.5:53", "119.29.29.29:53", "8.8.8.8:53"] {
            if let Some(found) = dns_query(host, qtype, resolver) {
                for ip in found { if !ips.contains(&ip) { ips.push(ip); } }
                break;
            }
        }
    }
    // Never pin a fake-ip answer as the server address.
    ips.retain(|ip| !matches!(ip, std::net::IpAddr::V4(v4)
        if v4.octets()[0] == 198 && (v4.octets()[1] & 0xfe) == 18));
    if let Ok(mut cache) = CACHE.lock() {
        cache.get_or_insert_with(Default::default)
            .insert(host.to_string(), (std::time::Instant::now(), ips.clone()));
    }
    ips
}

fn dns_query(host: &str, qtype: u16, resolver: &str) -> Option<Vec<std::net::IpAddr>> {
    use std::net::UdpSocket;
    let mut pkt = Vec::new();
    pkt.extend_from_slice(&[0x54, 0x52, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00]);
    for label in host.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 { return None; }
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.push(0);
    pkt.extend_from_slice(&qtype.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes());
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.set_read_timeout(Some(std::time::Duration::from_millis(1500))).ok()?;
    sock.connect(resolver).ok()?;
    sock.send(&pkt).ok()?;
    let mut buf = [0u8; 2048];
    let n = sock.recv(&mut buf).ok()?;
    let buf = &buf[..n];
    if buf.len() < 12 { return None; }
    // Transaction id + QR bit: ignore stray/spoofed datagrams.
    if buf[0] != 0x54 || buf[1] != 0x52 || buf[2] & 0x80 == 0 { return None; }
    let qd = u16::from_be_bytes([buf[4], buf[5]]) as usize;
    let an = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    let mut pos = 12usize;
    let skip_name = |mut pos: usize| -> Option<usize> {
        loop {
            let len = *buf.get(pos)? as usize;
            if len == 0 { return Some(pos + 1); }
            if len & 0xc0 == 0xc0 { return Some(pos + 2); }
            pos += 1 + len;
        }
    };
    for _ in 0..qd { pos = skip_name(pos)? + 4; }
    let mut ips = Vec::new();
    for _ in 0..an {
        pos = skip_name(pos)?;
        if pos + 10 > buf.len() { break; }
        let rtype = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let rdlen = u16::from_be_bytes([buf[pos + 8], buf[pos + 9]]) as usize;
        let rdata = buf.get(pos + 10..pos + 10 + rdlen)?;
        match (rtype, rdlen) {
            (1, 4) => ips.push(std::net::IpAddr::V4(
                std::net::Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]))),
            (28, 16) => {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(rdata);
                ips.push(std::net::IpAddr::V6(std::net::Ipv6Addr::from(octets)));
            }
            _ => {}
        }
        pos += 10 + rdlen;
    }
    Some(ips)
}

/// Anti-loop rules: yamabiko's own UDP to each tsubasa server must go
/// DIRECT, never back into the Concord TUN. Single-IP rules only
/// (/32 and /128), prepended to the profile's rules at render time;
/// the user's YAML file itself is not modified.
pub fn anti_loop_rules(state: &AppState) -> Vec<String> {
    let mut rules: Vec<String> = Vec::new();
    for node in state.tsubasa_nodes.iter().filter(|n| n.enabled) {
        let host = node.server.rsplit_once(':')
            .map(|(h, _)| h.trim_matches(|c| c == '[' || c == ']'))
            .unwrap_or(&node.server);
        for ip in resolve_host_ips(host) {
            let rule = match ip {
                std::net::IpAddr::V4(v4) => format!("IP-CIDR,{v4}/32,DIRECT,no-resolve"),
                std::net::IpAddr::V6(v6) => format!("IP-CIDR6,{v6}/128,DIRECT,no-resolve"),
            };
            if !rules.contains(&rule) { rules.push(rule); }
        }
    }
    rules
}

pub fn effective_rules(state: &AppState) -> Vec<String> {
    let mut rules: Vec<String> = anti_loop_rules(state);
    rules.push("IP-CIDR,127.0.0.0/8,DIRECT,no-resolve".into());
    rules.push("IP-CIDR,10.0.0.0/8,DIRECT,no-resolve".into());
    rules.push("IP-CIDR,172.16.0.0/12,DIRECT,no-resolve".into());
    rules.push("IP-CIDR,192.168.0.0/16,DIRECT,no-resolve".into());
    rules.push("IP-CIDR,100.64.0.0/10,DIRECT,no-resolve".into());
    rules.push("IP-CIDR6,::1/128,DIRECT,no-resolve".into());
    rules.push("IP-CIDR6,fc00::/7,DIRECT,no-resolve".into());
    rules.push("IP-CIDR6,fe80::/10,DIRECT,no-resolve".into());
    rules.push("DOMAIN-SUFFIX,lan,DIRECT".into());
    rules.push("DOMAIN-SUFFIX,local,DIRECT".into());
    if state.settings.block_quic_udp443 {
        rules.push("AND,((NETWORK,UDP),(DST-PORT,443)),REJECT".into());
    }
    rules.extend(state.rules.iter().cloned());
    if state.settings.china_direct {
        rules.push("GEOSITE,cn,DIRECT".into());
        rules.push("GEOIP,CN,DIRECT".into());
    }
    let target = if state.groups.iter().any(|g| g.name == "PROXY") { "PROXY" }
        else { state.groups.first().map(|g| g.name.as_str()).unwrap_or("DIRECT") };
    rules.push(format!("MATCH,{target}"));
    rules
}

/// Render a complete Concord (Clash) profile from TsuRouter state.
pub fn render_concord_yaml(state: &AppState) -> Result<String, String> {
    state.validate()?;
    // An active mihomo/Concord YAML profile file is the base configuration;
    // TsuRouter injects tsubasa outbounds into it (see profile.rs).
    if let Some(id) = &state.active_profile_id {
        if let Some(profile) = state.profiles.iter().find(|p| &p.id == id) {
            return crate::profile::render_with_profile(state, profile);
        }
    }
    let s = &state.settings;
    let endpoints = tsubasa_endpoints(state);
    let mut proxies: Vec<Value> = Vec::new();
    for ep in &endpoints {
        proxies.push(json!({
            "name": ep.name, "type": "socks5", "server": "127.0.0.1", "port": ep.socks_port,
            "udp": true, "udp-over-tcp": false,
            // Loopback adapter must never be routed back into the TUN.
            "interface-name": "lo"
        }));
    }
    for n in state.proxy_nodes.iter().filter(|n| n.enabled) {
        let mut cfg = n.config.clone();
        cfg.insert("name".into(), json!(n.name));
        if !cfg.contains_key("udp") { cfg.insert("udp".into(), json!(true)); }
        proxies.push(Value::Object(cfg));
    }
    // Providers from concord subscriptions.
    let mut providers = serde_json::Map::new();
    for sub in state.subscriptions.iter().filter(|x| x.enabled && x.kind == "concord") {
        providers.insert(sub.name.clone(), json!({
            "type": "http", "url": sub.url, "interval": sub.interval_secs,
            "path": format!("./providers/{}.yaml", sanitize(&sub.name)),
            "health-check": {"enable": true, "url": "https://www.gstatic.com/generate_204", "interval": 300}
        }));
    }
    // Groups: expand provider: members into `use:`. Disabled nodes are
    // filtered out (their proxy does not exist in the rendered config).
    let live: std::collections::HashSet<String> =
        state.outbound_names().into_iter().collect();
    // Auto injection target for nodes with empty inject_groups: the main
    // select group, mirroring profile mode (panel promises "自动").
    let auto_group: Option<String> = ["PROXY", "Proxy", "🚀 节点选择", "节点选择"]
        .iter().find(|c| state.groups.iter().any(|g| &g.name == *c))
        .map(|s| s.to_string())
        .or_else(|| state.groups.iter().find(|g| g.kind == "select")
            .map(|g| g.name.clone()));
    let mut groups: Vec<Value> = Vec::new();
    for g in &state.groups {
        let mut members: Vec<String> = Vec::new();
        let mut use_providers: Vec<String> = Vec::new();
        for m in &g.members {
            if let Some(p) = m.strip_prefix("provider:") { use_providers.push(p.to_string()); }
            else if live.contains(m) && !members.contains(m) { members.push(m.clone()); }
        }
        // Per-node injection: explicit groups, or auto main group when
        // inject_groups is empty.
        for n in state.tsubasa_nodes.iter().filter(|n| n.enabled) {
            let want = if n.inject_groups.is_empty() {
                auto_group.as_deref() == Some(g.name.as_str())
            } else { n.inject_groups.contains(&g.name) };
            if want && !members.contains(&n.name) {
                members.push(n.name.clone());
            }
        }
        if members.is_empty() && use_providers.is_empty() {
            // Empty group: fill with proxy nodes + tsubasa nodes that are
            // not restricted to other groups (respect inject_groups).
            members = state.proxy_nodes.iter().filter(|n| n.enabled)
                .map(|n| n.name.clone())
                .chain(state.tsubasa_nodes.iter().filter(|n| n.enabled
                    && (n.inject_groups.is_empty()
                        || n.inject_groups.contains(&g.name)))
                    .map(|n| n.name.clone()))
                .collect();
            if members.is_empty() { members.push("DIRECT".into()); }
        }
        let mut obj = serde_json::Map::new();
        obj.insert("name".into(), json!(g.name));
        obj.insert("type".into(), json!(g.kind));
        obj.insert("proxies".into(), json!(members));
        if !use_providers.is_empty() { obj.insert("use".into(), json!(use_providers)); }
        if g.kind != "select" {
            obj.insert("url".into(), json!(g.url));
            obj.insert("interval".into(), json!(g.interval_secs));
            obj.insert("tolerance".into(), json!(g.tolerance_ms));
            obj.insert("lazy".into(), json!(true));
        }
        groups.push(Value::Object(obj));
    }
    let dns = &state.dns;
    let mut dns_obj = serde_json::Map::new();
    dns_obj.insert("enable".into(), json!(dns.enable));
    dns_obj.insert("listen".into(), json!(dns.listen));
    dns_obj.insert("ipv6".into(), json!(dns.ipv6));
    dns_obj.insert("enhanced-mode".into(), json!(dns.enhanced_mode));
    dns_obj.insert("fake-ip-range".into(), json!(dns.fake_ip_range));
    dns_obj.insert("fake-ip-filter".into(), json!(dns.fake_ip_filter));
    dns_obj.insert("default-nameserver".into(), json!(dns.default_nameserver));
    // Concord refuses respect-rules without proxy-server-nameserver.
    dns_obj.insert("proxy-server-nameserver".into(), json!(dns.default_nameserver));
    dns_obj.insert("nameserver".into(), json!(dns.nameserver));
    if !dns.fallback.is_empty() { dns_obj.insert("fallback".into(), json!(dns.fallback)); }
    if !dns.nameserver_policy.is_empty() {
        dns_obj.insert("nameserver-policy".into(), json!(dns.nameserver_policy));
    }
    dns_obj.insert("respect-rules".into(), json!(dns.respect_rules));
    dns_obj.insert("prefer-h3".into(), json!(dns.prefer_h3));

    let mut root = serde_json::Map::new();
    root.insert("mixed-port".into(), json!(s.mixed_port));
    root.insert("allow-lan".into(), json!(s.allow_lan));
    root.insert("bind-address".into(), json!(s.bind_address));
    root.insert("mode".into(), json!(s.mode));
    root.insert("log-level".into(), json!(s.log_level));
    root.insert("ipv6".into(), json!(s.ipv6));
    root.insert("unified-delay".into(), json!(s.unified_delay));
    root.insert("tcp-concurrent".into(), json!(s.tcp_concurrent));
    root.insert("geodata-mode".into(), json!(s.geodata_mode));
    root.insert("geo-auto-update".into(), json!(s.geo_auto_update));
    root.insert("external-controller".into(), json!(s.concord_controller));
    root.insert("secret".into(), json!(state.concord_secret));
    root.insert("routing-mark".into(), json!(s.routing_mark));
    root.insert("profile".into(), json!({
        "store-selected": s.profile_store_selected, "store-fake-ip": s.profile_store_fake_ip }));
    root.insert("dns".into(), Value::Object(dns_obj));
    root.insert("tun".into(), json!({
        "enable": s.tun_enable, "device": s.tun_device, "stack": s.tun_stack,
        "mtu": s.tun_mtu, "auto-route": s.tun_auto_route,
        "auto-detect-interface": s.tun_auto_detect_interface,
        "strict-route": s.tun_strict_route, "dns-hijack": s.tun_dns_hijack,
        "route-exclude-address": ["127.0.0.0/8", "::1/128"]
    }));
    root.insert("proxies".into(), json!(proxies));
    if !providers.is_empty() { root.insert("proxy-providers".into(), Value::Object(providers)); }
    root.insert("proxy-groups".into(), json!(groups));
    root.insert("rules".into(), json!(effective_rules(state)));
    Ok(format!("# Generated by TsuRouter — do not edit; edit in the panel.\n{}\n",
        yaml_value(&Value::Object(root), 0).trim_start_matches('\n')))
}

pub fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

/// Render one yamabiko SOCKS-mode config for a tsubasa node.
/// SOCKS mode = no second TUN; Concord's TUN is the only transparent entry.
pub fn render_yamabiko_toml(node: &TsubasaNode, ep: &TsubasaEndpoint) -> String {
    let a = &node.advanced;
    if let Some(raw) = &a.raw_toml {
        if !raw.trim().is_empty() {
            // Advanced escape hatch (like TsuXray's full TOML editor): the panel
            // still owns the listen/control/metrics lines appended at the end.
            return format!("{raw}\n\n# --- managed by TsuRouter ---\nsocks-listen = \"127.0.0.1:{}\"\ncontrol = \"127.0.0.1:{}\"\nmetrics = \"127.0.0.1:{}\"\n",
                ep.internal_socks_port, ep.control_port, ep.metrics_port);
        }
    }
    // yamabiko: several paths (or hop) need the UDP transport, not "auto"
    // ("relay config: several paths need the UDP transport, not \"auto\""
    // and the process exits, so the SOCKS port never opens -> delay 503).
    // Multi-path is the point of tsubasa, so it wins over auto fallback.
    let multi_path = a.paths.map(|p| p > 1).unwrap_or(false) || a.hop.is_some();
    // Only "auto" yields to multi-path; an explicit tcp/faketcp choice
    // stays (paths/hop are then omitted below as UDP-only).
    let transport = if multi_path && node.transport == "auto" {
        "udp"
    } else {
        match node.transport.as_str() {
            "auto" => "faketcp-auto", // UDP first, fake-TCP fallback
            other => other,
        }
    };
    // route.ipv6 = "tunnel" requires an IPv6 inner address after the IPv4
    // one, otherwise yamabiko refuses the config.
    // Some links carry ip=10.9.0.0/24 (the network address); yamabiko
    // needs a usable host address, so nudge network/broadcast to .2.
    fn fix_host_prefix(part: &str) -> String {
        if let Some((addr, prefix)) = part.split_once('/') {
            if let (Ok(v4), Ok(bits)) = (addr.parse::<std::net::Ipv4Addr>(),
                                          prefix.parse::<u32>()) {
                if bits < 32 {
                    let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
                    let host = u32::from(v4) & !mask;
                    if host == 0 || host == !mask {
                        let fixed = std::net::Ipv4Addr::from((u32::from(v4) & mask) | 2);
                        return format!("{fixed}/{bits}");
                    }
                }
            }
        }
        part.to_string()
    }
    let tun_addr = if node.ip.is_empty() { "10.9.0.2/24,fd09::2/64".to_string() }
        else if node.ip.contains(',') {
            node.ip.split(',').map(fix_host_prefix).collect::<Vec<_>>().join(",")
        }
        else if node.ip.contains('/') { format!("{},fd09::2/64", fix_host_prefix(&node.ip)) }
        else { format!("{}/24,fd09::2/64", node.ip) };
    let mut out = String::new();
    out.push_str("# Generated by TsuRouter (yamabiko SOCKS mode, no TUN)\n");
    // SOCKS mode rejects `nodes` ("socks-listen needs exits/server; nodes
    // are not supported in socks mode yet"): use exits + global password.
    // Per-node look/obfs/transport are rendered as globals below, which is
    // exact because each process serves exactly one tsubasa node.
    out.push_str(&format!("password = {}\n", yaml_str(&node.password)));
    // exits labels cannot contain '=' or whitespace (same sanitization as
    // byJoey/tsubasactl); the Concord-side socks name keeps the full name.
    let label: String = node.name.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    let label = if label.is_empty() { "node".to_string() } else { label };
    out.push_str(&format!("exits = [{}]\n",
        yaml_str(&format!("{}={}", label, node.server))));
    out.push_str(&format!("active = {}\n", yaml_str(&label)));
    out.push_str(&format!("tun-addr = {}\n", yaml_str(&tun_addr)));
    out.push_str(&format!("socks-listen = \"127.0.0.1:{}\"\n", ep.internal_socks_port));
    out.push_str(&format!("control = \"127.0.0.1:{}\"\n", ep.control_port));
    out.push_str(&format!("metrics = \"127.0.0.1:{}\"\n", ep.metrics_port));
    out.push_str(&format!("transport = {}\n", yaml_str(transport)));
    if !node.look.is_empty() {
        out.push_str(&format!("look = {}\nlook-name = {}\n", yaml_str(&node.look), yaml_str(&node.sni)));
    }
    if let Some(v) = a.mtu { out.push_str(&format!("mtu = {v}\n")); }
    if let Some(v) = a.tun_mtu { out.push_str(&format!("tun-mtu = {v}\n")); }
    if let Some(v) = &a.max_rate { out.push_str(&format!("max-rate = {}\n", yaml_str(v))); }
    if let Some(v) = &a.conn_window { out.push_str(&format!("conn-window = {}\n", yaml_str(v))); }
    if let Some(v) = &a.keepalive { out.push_str(&format!("keepalive = {}\n", yaml_str(v.trim()))); }
    // paths/hop are UDP-only; yamabiko rejects them in TCP transport mode
    // (byJoey/tsubasactl omits them there too).
    let udp_mode = transport == "udp" || transport == "faketcp-auto";
    if udp_mode { if let Some(v) = &a.hop { out.push_str(&format!("hop = {}\n", yaml_str(v))); } }
    if let Some(v) = &a.window { out.push_str(&format!("window = {}\n", yaml_str(v))); }
    if let Some(v) = &a.policy { out.push_str(&format!("policy = {}\n", yaml_str(v))); }
    out.push_str(&format!("calibrate = {}\npmtu = {}\nreorder = {}\n", a.calibrate, a.pmtu, a.reorder));
    if let Some(v) = &a.reorder_hold { out.push_str(&format!("reorder-hold = {}\n", yaml_str(v))); }
    if udp_mode { if let Some(v) = a.paths { out.push_str(&format!("paths = {v}\n")); } }
    out.push_str(&format!("\n[fec]\nenabled = {}\n", a.fec_enabled));
    if let Some(v) = a.fec_gen { out.push_str(&format!("gen = {v}\n")); }
    if let Some(v) = a.fec_min { out.push_str(&format!("min = {v}\n")); }
    if let Some(v) = a.fec_target { out.push_str(&format!("target = {v}\n")); }
    out.push_str(&format!("harq = {}\n", a.fec_harq));
    out.push_str(&format!("\n[cc]\nenabled = {}\n", a.cc_enabled));
    // look replaces obfs; otherwise honour the node's obfs flag.
    let obfs_on = node.obfs && node.look.is_empty();
    out.push_str(&format!("\n[obfs]\nenabled = {}\nprefix = {}\n", obfs_on,
        yaml_str(if node.obfs_prefix.is_empty() { "tls" } else { &node.obfs_prefix })));
    // Concord decides routing/DNS; yamabiko must not second-guess it.
    out.push_str("\n[route]\ndomestic = \"none\"\ndirect = []\nipv6 = \"tunnel\"\n");
    out.push_str("\n[names]\nenabled = false\nauto = false\n");
    out.push_str(&format!("\n[streams]\ntcp = {}\nudp = {}\n", a.streams_tcp, a.streams_udp));
    out
}

/// nftables + sysctl plan for LAN-gateway mode. Returned as text the installer /
/// panel can show and apply; TsuRouter never applies it silently.
pub fn transparent_plan(state: &AppState) -> BTreeMap<String, String> {
    let s = &state.settings;
    let lan = s.lan_cidrs.join(", ");
    let mut m = BTreeMap::new();
    m.insert("sysctl".into(), "net.ipv4.ip_forward=1\nnet.ipv6.conf.all.forwarding=1\nnet.ipv4.conf.all.rp_filter=2\n".into());
    m.insert("nftables".into(), format!(r#"table inet tsurouter {{
  chain forward {{
    type filter hook forward priority 0; policy accept;
    ct state established,related accept
    ip saddr {{ {lan} }} oifname "{dev}" accept
    iifname "{dev}" ct state established,related accept
  }}
  chain prerouting {{
    type nat hook prerouting priority dstnat; policy accept;
    # DNS anti-leak: LAN DNS (any resolver) is hijacked by Concord TUN dns-hijack;
    # this rule is a belt-and-braces redirect to the local DNS listener.
    ip saddr {{ {lan} }} udp dport 53 redirect to :1053
    ip saddr {{ {lan} }} tcp dport 53 redirect to :1053
  }}
}}
"#, dev = s.tun_device));
    m.insert("anti-loop".into(), format!(
        "1) Single TUN: only Concord creates {dev}; yamabiko runs SOCKS-only.\n\
         2) tsubasa outbounds in Concord bind interface-name=lo to 127.0.0.1.\n\
         3) Concord routing-mark={mark} + strict-route keeps core egress off the TUN.\n\
         4) yamabiko's own UDP/TCP to the tsubasa server must leave via the physical NIC:\n   \
            add a host route / policy rule for each server IP via the LAN gateway if auto-detect picks the TUN.\n\
         5) DNS: TUN dns-hijack any:53 + fake-ip + respect-rules; LAN :53 redirected locally.\n\
         6) IPv6: TUN carries v6 when enabled; otherwise block v6 forwarding to avoid leaks.",
        dev = s.tun_device, mark = s.routing_mark));
    m.insert("pve-lxc".into(),
        "# Proxmox VE, unprivileged LXC (/etc/pve/lxc/<CTID>.conf on the host):\n\
         features: nesting=1\n\
         lxc.cgroup2.devices.allow: c 10:200 rwm\n\
         lxc.mount.entry: /dev/net/tun dev/net/tun none bind,create=file\n\
         # Then inside the CT: ip tuntap add dev test0 mode tun (must succeed)\n".into());
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    fn state_with_tsubasa() -> AppState {
        let mut st = AppState::default();
        st.concord_secret = "test-secret".into();
        let n = crate::tsubasa::parse_tsubasa_uri(
            "tsubasa://pw@main.example:15300?look=quic&sni=www.bing.com&paths=4#HK-Tsu").unwrap();
        crate::tsubasa::import_tsubasa_nodes(&mut st, vec![n], "manual");
        let v = crate::tsubasa::parse_proxy_uri(
            "vless://11111111-2222-3333-4444-555555555555@s.example:443?security=tls&sni=s.example#JP-VLESS").unwrap();
        st.proxy_nodes.push(v);
        st.groups[1].members = vec!["HK-Tsu".into(), "JP-VLESS".into()];
        st
    }
    #[test]
    fn anti_loop_rules_single_ip() {
        let mut st = AppState::default();
        let n = crate::tsubasa::parse_tsubasa_uri(
            "tsubasa://pw@203.0.113.7:15300?look=quic&sni=www.bing.com#HK-Tsu").unwrap();
        crate::tsubasa::import_tsubasa_nodes(&mut st, vec![n], "manual");
        assert_eq!(anti_loop_rules(&st),
            vec!["IP-CIDR,203.0.113.7/32,DIRECT,no-resolve".to_string()]);
        let yaml = render_concord_yaml(&st).unwrap();
        assert!(yaml.contains("IP-CIDR,203.0.113.7/32,DIRECT,no-resolve"), "{yaml}");
    }
    #[test]
    fn tsubasa_appears_in_unified_group() {
        let yaml = render_concord_yaml(&state_with_tsubasa()).unwrap();
        assert!(yaml.contains("\"HK-Tsu\""), "{yaml}");
        assert!(yaml.contains("\"type\": \"socks5\"") || yaml.contains("socks5"));
        assert!(yaml.contains("127.0.0.1"));
        assert!(yaml.contains("\"AUTO\""));
        assert!(yaml.contains("MATCH,PROXY"));
        assert!(yaml.contains("dns-hijack"));
        assert!(yaml.contains("proxy-server-nameserver"));
        // Single TUN entry only.
        assert_eq!(yaml.matches("\"tun\":").count(), 1);
    }
    #[test]
    fn yamabiko_socks_mode_no_tun() {
        let st = state_with_tsubasa();
        let eps = tsubasa_endpoints(&st);
        let toml = render_yamabiko_toml(&st.tsubasa_nodes[0], &eps[0]);
        assert!(toml.contains("socks-listen = \"127.0.0.1:21001\""));
        assert!(toml.contains("look = \"quic\""));
        // SOCKS mode needs exits, not nodes
        assert!(toml.contains("exits = [\"HK-Tsu=main.example:15300\"]"), "{toml}");
        assert!(!toml.contains("nodes ="));
        assert!(toml.contains("[fec]"));
        assert!(toml.contains("domestic = \"none\""));
        assert!(!toml.contains("gateway"));
        // Default paths=4 with transport=auto must render UDP, not auto:
        // yamabiko refuses several paths on the auto transport.
        assert!(toml.contains("transport = \"udp\""), "{toml}");
        assert!(!toml.contains("faketcp-auto"), "{toml}");
    }
    #[test]
    fn rules_private_direct_first() {
        let rules = effective_rules(&state_with_tsubasa());
        assert!(rules[0].contains("127.0.0.0/8"));
        assert_eq!(rules.last().unwrap(), "MATCH,PROXY");
    }
    #[test]
    fn disabling_referenced_node_validates_and_renders() {
        let mut st = state_with_tsubasa();
        st.tsubasa_nodes[0].enabled = false; // AUTO still lists HK-Tsu
        assert!(st.validate().is_ok());
        let yaml = render_concord_yaml(&st).unwrap();
        assert!(!yaml.contains("HK-Tsu"), "{yaml}");
    }
    #[test]
    fn manual_inject_auto_and_empty_group_respects_restriction() {
        let mut st = state_with_tsubasa();
        st.groups[1].members = vec!["JP-VLESS".into()]; // AUTO explicit
        st.groups.push(crate::model::PolicyGroup {
            id: "g-empty".into(), name: "EMPTY".into(), ..Default::default() });
        // Empty inject_groups = auto main group (PROXY).
        let yaml = render_concord_yaml(&st).unwrap();
        let root = crate::profile::parse_profile_yaml(&yaml).unwrap();
        let members = |name: &str| root["proxy-groups"].as_array().unwrap().iter()
            .find(|g| g["name"] == name).unwrap()["proxies"].as_array().unwrap()
            .iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect::<Vec<_>>();
        assert!(members("PROXY").contains(&"HK-Tsu".to_string()), "{yaml}");
        // Restricted to AUTO: must not leak into EMPTY via auto-fill.
        st.tsubasa_nodes[0].inject_groups = vec!["AUTO".into()];
        let yaml = render_concord_yaml(&st).unwrap();
        let root = crate::profile::parse_profile_yaml(&yaml).unwrap();
        let members = |name: &str| root["proxy-groups"].as_array().unwrap().iter()
            .find(|g| g["name"] == name).unwrap()["proxies"].as_array().unwrap()
            .iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect::<Vec<_>>();
        assert!(members("AUTO").contains(&"HK-Tsu".to_string()));
        assert!(!members("EMPTY").contains(&"HK-Tsu".to_string()), "{yaml}");
        assert!(!members("PROXY").contains(&"HK-Tsu".to_string()));
    }
    #[test]
    fn explicit_tcp_transport_not_forced_to_udp_by_paths() {
        let mut st = state_with_tsubasa();
        st.tsubasa_nodes[0].transport = "tcp".into();
        st.tsubasa_nodes[0].advanced.paths = Some(4);
        let eps = tsubasa_endpoints(&st);
        let toml = render_yamabiko_toml(&st.tsubasa_nodes[0], &eps[0]);
        assert!(toml.contains("transport = \"tcp\""), "{toml}");
        assert!(!toml.contains("paths ="), "{toml}");
    }
    #[test]
    fn duplicate_names_rejected() {
        let mut st = state_with_tsubasa();
        st.proxy_nodes[0].name = "HK-Tsu".into();
        assert!(st.validate().is_err());
    }
}
