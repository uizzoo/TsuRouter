use crate::concord::{tsubasa_endpoints, yaml_value};
use crate::model::*;
use serde_json::{json, Map, Value};

fn yaml_to_json(v: serde_yaml::Value) -> Value {
    match v {
        serde_yaml::Value::Null => Value::Null,
        serde_yaml::Value::Bool(b) => json!(b),
        serde_yaml::Value::Number(n) => {
            if let Some(i) = n.as_i64() { json!(i) }
            else if let Some(u) = n.as_u64() { json!(u) }
            else if let Some(f) = n.as_f64() { json!(f) }
            else { json!(n.to_string()) }
        }
        serde_yaml::Value::String(s) => json!(s),
        serde_yaml::Value::Sequence(seq) => {
            Value::Array(seq.into_iter().map(yaml_to_json).collect())
        }
        serde_yaml::Value::Mapping(map) => {
            let mut out = Map::new();
            for (k, val) in map {
                let key = match k {
                    serde_yaml::Value::String(s) => s,
                    other => format!("{other:?}"),
                };
                out.insert(key, yaml_to_json(val));
            }
            Value::Object(out)
        }
        serde_yaml::Value::Tagged(t) => yaml_to_json(t.value),
    }
}

/// Parse a mihomo/Concord YAML profile into a JSON object (YAML is the input
/// format; rendering back to YAML is done by the Concord renderer).
pub fn parse_profile_yaml(content: &str) -> Result<Map<String, Value>, String> {
    if content.len() > 8 * 1024 * 1024 { return Err("YAML 文件超过 8MB".into()); }
    let mut value: serde_yaml::Value = serde_yaml::from_str(content)
        .map_err(|e| format!("YAML 解析失败: {e}"))?;
    // Expand YAML anchors/merge keys (<<: *classical_text): mihomo profiles
    // commonly template rule-providers this way, and Concord only sees the
    // rendered file, so type/behavior/format must be materialized here.
    value.apply_merge()
        .map_err(|e| format!("YAML 锚点展开失败: {e}"))?;
    match yaml_to_json(value) {
        Value::Object(map) => {
            if map.is_empty() { return Err("YAML 配置为空".into()); }
            Ok(map)
        }
        _ => Err("YAML 顶层必须是映射（proxies/proxy-groups/rules…）".into()),
    }
}

fn arr<'a>(map: &'a Map<String, Value>, key: &str) -> Vec<&'a Value> {
    map.get(key).and_then(|v| v.as_array()).map(|a| a.iter().collect()).unwrap_or_default()
}
fn names_of(map: &Map<String, Value>, key: &str) -> Vec<String> {
    arr(map, key).iter()
        .filter_map(|v| v.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
        .collect()
}

/// Summary shown in the panel after upload/validation.
pub fn profile_summary(content: &str) -> Result<Value, String> {
    let map = parse_profile_yaml(content)?;
    let proxies = names_of(&map, "proxies");
    let groups = names_of(&map, "proxy-groups");
    let providers: Vec<String> = map.get("proxy-providers")
        .and_then(|v| v.as_object()).map(|o| o.keys().cloned().collect()).unwrap_or_default();
    let rule_providers: Vec<String> = map.get("rule-providers")
        .and_then(|v| v.as_object()).map(|o| o.keys().cloned().collect()).unwrap_or_default();
    let rules = arr(&map, "rules").len();
    let mut warnings = Vec::new();
    if proxies.is_empty() && providers.is_empty() {
        warnings.push("没有 proxies 也没有 proxy-providers，节点只能来自订阅 provider 或手动节点");
    }
    if groups.is_empty() { warnings.push("没有 proxy-groups，将自动生成 PROXY/AUTO/TSUBASA"); }
    if rules == 0 { warnings.push("没有 rules，将自动生成 MATCH 规则"); }
    if map.contains_key("external-controller") {
        warnings.push("external-controller 将被 TsuRouter 接管（局域网开放供 zashboard 使用，secret 由 TsuRouter 管理）");
    }
    if map.get("tun").and_then(|t| t.get("enable")).and_then(|v| v.as_bool()) == Some(true) {
        warnings.push("文件自带 TUN：将保留并补 dns-hijack；请确认与 LXC 网关设置一致");
    }
    // tsubasa:// entries inside a Clash YAML are not understood by Concord;
    // point the user at the importer instead of silently dropping them.
    let tsubasa_in_yaml = arr(&map, "proxies").iter().any(|p| {
        p.get("type").and_then(|t| t.as_str()) == Some("tsubasa")
    });
    if tsubasa_in_yaml {
        warnings.push("YAML 中有 type: tsubasa 节点，Concord 不认识；请在面板单独导入 tsubasa:// 链接，TsuRouter 会注入策略组");
    }
    Ok(json!({
        "proxies": proxies, "proxyCount": proxies.len(),
        "groups": groups, "providers": providers, "ruleProviders": rule_providers,
        "ruleCount": rules, "hasDns": map.contains_key("dns"),
        "hasTun": map.contains_key("tun"), "warnings": warnings,
        "topLevelKeys": map.keys().collect::<Vec<_>>(),
    }))
}

const MAIN_GROUP_CANDIDATES: &[&str] = &[
    "PROXY", "Proxy", "🚀 节点选择", "节点选择", "🚀 手动切换", "手动切换",
    "GLOBAL", "🔰 选择节点", "Select", "select",
];

/// Merge the active YAML profile with the tsubasa socks5 outbounds.
/// Minimal intrusion for compatibility: profile content wins for
/// rules/DNS/TUN/groups/providers; TsuRouter only adds one socks5 proxy
/// per tsubasa node (named after the node), puts those names in the
/// injection group(s), and takes over the controller (LAN-facing for
/// zashboard, secret managed here).
pub fn render_with_profile(state: &AppState, profile: &ProfileFile) -> Result<String, String> {
    let mut root = parse_profile_yaml(&profile.content)?;
    let s = &state.settings;
    let endpoints = tsubasa_endpoints(state);

    // --- proxies: profile first, then tsubasa socks adapters, then manual ---
    let mut proxies: Vec<Value> = arr(&root, "proxies").into_iter().cloned().collect();
    let mut taken: std::collections::HashSet<String> = proxies.iter()
        .filter_map(|p| p.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
        .collect();
    let mut tsubasa_names: Vec<String> = Vec::new();
    for ep in &endpoints {
        let mut name = ep.name.clone();
        if taken.contains(&name) { name = format!("{name} (tsubasa)"); }
        taken.insert(name.clone());
        tsubasa_names.push(name.clone());
        proxies.push(json!({
            "name": name, "type": "socks5", "server": "127.0.0.1", "port": ep.socks_port,
            "udp": true, "udp-over-tcp": false, "interface-name": "lo"
        }));
    }
    for n in state.proxy_nodes.iter().filter(|n| n.enabled) {
        if taken.contains(&n.name) { continue; }
        taken.insert(n.name.clone());
        let mut cfg = n.config.clone();
        cfg.insert("name".into(), json!(n.name));
        if !cfg.contains_key("udp") { cfg.insert("udp".into(), json!(true)); }
        proxies.push(Value::Object(cfg));
    }
    root.insert("proxies".into(), Value::Array(proxies));

    // --- groups: profile groups untouched except TSUBASA membership ---
    let mut groups: Vec<Value> = arr(&root, "proxy-groups").into_iter().cloned().collect();
    let group_names: Vec<String> = groups.iter()
        .filter_map(|g| g.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
        .collect();
    if groups.is_empty() {
        let all: Vec<String> = taken.iter().cloned().collect();
        groups.push(json!({"name": "AUTO", "type": "url-test", "proxies": all,
            "url": "https://www.gstatic.com/generate_204", "interval": 300, "tolerance": 50}));
        groups.push(json!({"name": "PROXY", "type": "select",
            "proxies": ["AUTO", "DIRECT"]}));
    }
    // Decide injection targets.
    let inject: Vec<String> = if !profile.inject_groups.is_empty() {
        profile.inject_groups.clone()
    } else if let Some(main) = MAIN_GROUP_CANDIDATES.iter()
        .find(|c| group_names.iter().any(|g| g == *c)) {
        vec![main.to_string()]
    } else {
        // First select group in the file.
        groups.iter()
            .find(|g| g.get("type").and_then(|t| t.as_str()) == Some("select"))
            .and_then(|g| g.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
            .into_iter().collect()
    };
    for g in groups.iter_mut() {
        let Some(obj) = g.as_object_mut() else { continue };
        let gname = obj.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
        if inject.contains(&gname) && !tsubasa_names.is_empty() {
            let mut members: Vec<Value> = obj.get("proxies")
                .and_then(|v| v.as_array()).cloned().unwrap_or_default();
            for name in &tsubasa_names {
                if !members.iter().any(|m| m.as_str() == Some(name.as_str())) {
                    members.push(json!(name));
                }
            }
            obj.insert("proxies".into(), Value::Array(members));
        }
    }
    root.insert("proxy-groups".into(), Value::Array(groups));

    // --- providers: mihomo infers a missing vehicle type from url/path/
    // payload; Concord requires it explicitly ("unsupported vehicle type: ").
    for key in ["rule-providers", "proxy-providers"] {
        if let Some(providers) = root.get_mut(key).and_then(|v| v.as_object_mut()) {
            for (_, provider) in providers.iter_mut() {
                let Some(obj) = provider.as_object_mut() else { continue };
                let missing = obj.get("type")
                    .and_then(|t| t.as_str()).map(|t| t.is_empty()).unwrap_or(true);
                if missing {
                    let inferred = if obj.contains_key("url") { Some("http") }
                        else if obj.contains_key("payload") { Some("inline") }
                        else if obj.contains_key("path") { Some("file") }
                        else { None };
                    if let Some(t) = inferred {
                        obj.insert("type".into(), json!(t));
                    }
                }
            }
        }
    }

    // --- rules: preserve the file's rules verbatim ---
    let mut rules: Vec<Value> = arr(&root, "rules").into_iter().cloned().collect();
    if rules.is_empty() {
        rules.push(json!("GEOIP,CN,DIRECT"));
        rules.push(json!("MATCH,PROXY"));
    } else if !rules.iter().any(|r| r.as_str().map(|s| s.starts_with("MATCH")).unwrap_or(false)) {
        let target = MAIN_GROUP_CANDIDATES.iter()
            .find(|c| group_names.iter().any(|g| g == *c)).copied().unwrap_or("DIRECT");
        rules.push(json!(format!("MATCH,{target}")));
    }
    root.insert("rules".into(), Value::Array(rules));

    // --- ownership overrides: controller, secret, routing mark ---
    root.insert("external-controller".into(), json!(s.concord_controller));
    root.insert("secret".into(), json!(state.concord_secret));
    // Concord refuses a routing-mark that is neither 0 nor the
    // auto-redirect output mark when TUN route address sets are used
    // (every core connection then carries the output mark). Align it.
    let tun = root.get("tun");
    let auto_redirect = tun.and_then(|t| t.get("auto-redirect"))
        .and_then(|v| v.as_bool()).unwrap_or(false);
    let has_addr_sets = tun.map(|t| t.get("route-address-set").is_some()
        || t.get("route-exclude-address-set").is_some()).unwrap_or(false);
    if auto_redirect && has_addr_sets {
        let output_mark = tun.and_then(|t| t.get("auto-redirect-output-mark"))
            .cloned().unwrap_or_else(|| json!(0x2024));
        root.insert("routing-mark".into(), output_mark);
    } else {
        root.entry("routing-mark".to_string())
            .or_insert_with(|| json!(s.routing_mark));
    }
    root.entry("mixed-port".to_string()).or_insert_with(|| json!(s.mixed_port));
    root.entry("allow-lan".to_string()).or_insert_with(|| json!(s.allow_lan));
    root.entry("mode".to_string()).or_insert_with(|| json!(s.mode));
    root.entry("log-level".to_string()).or_insert_with(|| json!(s.log_level));
    root.entry("ipv6".to_string()).or_insert_with(|| json!(s.ipv6));
    if !root.contains_key("profile") {
        root.insert("profile".into(), json!({
            "store-selected": s.profile_store_selected,
            "store-fake-ip": s.profile_store_fake_ip }));
    }
    // DNS: keep the file's; fill from panel settings only when absent.
    if !root.contains_key("dns") && state.dns.enable {
        root.insert("dns".into(), json!({
            "enable": true, "listen": state.dns.listen, "ipv6": state.dns.ipv6,
            "enhanced-mode": state.dns.enhanced_mode,
            "fake-ip-range": state.dns.fake_ip_range,
            "fake-ip-filter": state.dns.fake_ip_filter,
            "default-nameserver": state.dns.default_nameserver,
            "proxy-server-nameserver": state.dns.default_nameserver,
            "nameserver": state.dns.nameserver, "fallback": state.dns.fallback,
            "respect-rules": state.dns.respect_rules,
        }));
    }
    // Concord refuses respect-rules without proxy-server-nameserver:
    // fill it from the profile's own default-nameserver when missing.
    if let Some(dns) = root.get_mut("dns").and_then(|d| d.as_object_mut()) {
        let respect = dns.get("respect-rules").and_then(|v| v.as_bool()).unwrap_or(false);
        let missing = dns.get("proxy-server-nameserver")
            .map(|v| v.as_array().map(|a| a.is_empty()).unwrap_or(true))
            .unwrap_or(true);
        if respect && missing {
            let fill = dns.get("default-nameserver").cloned()
                .unwrap_or_else(|| json!(state.dns.default_nameserver));
            dns.insert("proxy-server-nameserver".into(), fill);
        }
    }
    // TUN: the file's own tun block is left exactly as written; only a
    // profile without one gets the single-entry default.
    if s.tun_enable && !root.contains_key("tun") {
        match root.get_mut("tun").and_then(|t| t.as_object_mut()) {
            Some(_) => {}
            None => {
                root.insert("tun".into(), json!({
                    "enable": true, "device": s.tun_device, "stack": s.tun_stack,
                    "mtu": s.tun_mtu, "auto-route": s.tun_auto_route,
                    "auto-detect-interface": s.tun_auto_detect_interface,
                    "strict-route": s.tun_strict_route, "dns-hijack": s.tun_dns_hijack,
                    "route-exclude-address": ["127.0.0.0/8", "::1/128"]
                }));
            }
        }
    }
    Ok(format!("# Generated by TsuRouter from profile {:?} — do not edit; edit the profile in the panel.\n{}\n",
        profile.name, yaml_value(&Value::Object(root), 0).trim_start_matches('\n')))
}

#[cfg(test)]
mod tests {
    use super::*;
    const SAMPLE: &str = r#"
mixed-port: 7890
mode: rule
domain_text: &domain_text {type: http, behavior: domain, format: text, interval: 86400}
dns:
  enable: true
  enhanced-mode: fake-ip
  nameserver: [223.5.5.5]
proxies:
  - name: HK-01
    type: vless
    server: hk.example
    port: 443
    uuid: 11111111-2222-3333-4444-555555555555
    tls: true
proxy-providers:
  airport:
    type: http
    url: "https://example.com/sub.yaml"
    interval: 86400
    path: ./providers/airport.yaml
    health-check: {enable: true, url: "https://www.gstatic.com/generate_204", interval: 300}
proxy-groups:
  - name: 🚀 节点选择
    type: select
    proxies: [HK-01, DIRECT]
    use: [airport]
  - name: ♻️ 自动选择
    type: url-test
    use: [airport]
    url: "https://www.gstatic.com/generate_204"
    interval: 300
rule-providers:
  cn-domain: {<<: *domain_text, url: "https://example.com/cn.yaml"}
rules:
  - RULE-SET,cn-domain,DIRECT
  - GEOIP,CN,DIRECT
  - MATCH,🚀 节点选择
"#;
    #[test]
    fn summary_counts() {
        let s = profile_summary(SAMPLE).unwrap();
        assert_eq!(s["proxyCount"], 1);
        assert_eq!(s["ruleCount"], 3);
        assert_eq!(s["providers"][0], "airport");
        assert_eq!(s["ruleProviders"][0], "cn-domain");
    }
    #[test]
    fn merge_injects_tsubasa_and_preserves_profile() {
        let mut st = AppState::default();
        st.concord_secret = "sekret".into();
        let n = crate::tsubasa::parse_tsubasa_uri(
            "tsubasa://pw@main.example:15300?look=quic&sni=www.bing.com#HK-Tsu").unwrap();
        crate::tsubasa::import_tsubasa_nodes(&mut st, vec![n], "manual");
        let profile = ProfileFile { id: "p1".into(), name: "airport".into(),
            content: SAMPLE.into(), ..Default::default() };
        let yaml = render_with_profile(&st, &profile).unwrap();
        // One socks5 outbound named after the node, in the main group.
        assert_eq!(yaml.matches("\"HK-Tsu\"").count(), 2, "{yaml}");
        assert!(!yaml.contains("TSUBASA"), "{yaml}");
        assert!(yaml.contains("socks5"));
        // Profile rules/providers preserved verbatim
        assert!(yaml.contains("RULE-SET,cn-domain,DIRECT"));
        assert!(yaml.contains("airport"));
        // Anchor merge keys expanded: provider type/behavior materialized
        assert!(yaml.contains("\"behavior\": \"domain\""), "{yaml}");
        assert!(!yaml.contains("<<"), "{yaml}");
        assert!(yaml.contains("MATCH,🚀 节点选择"));
        // Controller taken over: LAN-facing for zashboard, TsuRouter secret
        assert!(yaml.contains("0.0.0.0:19090"));
        assert!(yaml.contains("sekret"));
        // Rendered output is itself valid YAML
        let reparsed = parse_profile_yaml(&yaml).unwrap();
        assert!(reparsed.contains_key("proxy-groups"));
    }
    #[test]
    fn invalid_yaml_rejected() {
        assert!(parse_profile_yaml("proxies: [unclosed").is_err());
        assert!(parse_profile_yaml("- just\n- a\n- list\n").is_err());
        assert!(parse_profile_yaml("").is_err());
    }
}
