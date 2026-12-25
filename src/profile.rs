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
    if groups.is_empty() { warnings.push("没有 proxy-groups，将自动生成 PROXY/AUTO 放 tsubasa 节点"); }
    if rules == 0 { warnings.push("没有 rules：原样保留，Concord 按其默认行为处理"); }
    if !map.contains_key("external-controller") {
        warnings.push("没有 external-controller：原样保留，zashboard 将无法连接（需要时请在 YAML 里自行添加）");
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

/// Effective Concord controller for the active profile: the YAML's own
/// external-controller/secret, untouched. None when no profile is active
/// (generated config uses panel settings) or the YAML sets no controller.
pub fn profile_controller(state: &AppState) -> Option<(String, String)> {
    let id = state.active_profile_id.as_ref()?;
    let profile = state.profiles.iter().find(|p| &p.id == id)?;
    // Cached: only rescan when the profile actually changes. Key on a
    // content hash: a same-length edit (secret rotated in place) must
    // not serve the stale controller/secret.
    use std::sync::Mutex;
    static CACHE: Mutex<Option<(String, u64, Option<(String, String)>)>> =
        Mutex::new(None);
    let hash = {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut h = DefaultHasher::new();
        profile.content.hash(&mut h);
        h.finish()
    };
    let key = (profile.id.clone(), hash);
    if let Ok(cache) = CACHE.lock() {
        if let Some((cid, hash, val)) = &*cache {
            if *cid == key.0 && *hash == key.1 {
                return val.clone();
            }
        }
    }
    let result = scan_controller(profile);
    if let Ok(mut cache) = CACHE.lock() {
        *cache = Some((key.0, key.1, result.clone()));
    }
    result
}

fn scan_controller(profile: &ProfileFile) -> Option<(String, String)> {
    // Line scan of top-level keys only.
    let mut ctrl = None;
    let mut secret = String::new();
    let clean = |v: &str| -> String {
        let v = v.trim();
        if let Some(q) = v.strip_prefix('"').and_then(|s| s.split('"').next()) {
            return q.to_string();
        }
        if let Some(q) = v.strip_prefix('\'').and_then(|s| s.split('\'').next()) {
            return q.to_string();
        }
        v.split(" #").next().unwrap_or(v).trim().to_string()
    };
    for line in profile.content.lines() {
        if line.starts_with(|c: char| c.is_whitespace()) { continue; }
        if let Some(v) = line.strip_prefix("external-controller:") {
            ctrl = Some(clean(v));
        } else if let Some(v) = line.strip_prefix("secret:") {
            secret = clean(v);
        }
    }
    Some((ctrl?, secret))
}

/// Address to dial for a controller bind value from a YAML profile
/// ("0.0.0.0:9090", ":9090", "127.0.0.1:9090", "[::]:9090").
pub fn controller_dial_addr(bind: &str) -> String {
    let bind = bind.trim();
    if let Some(port) = bind.strip_prefix(':') {
        return format!("127.0.0.1:{port}");
    }
    if let Ok(addr) = bind.parse::<std::net::SocketAddr>() {
        if addr.ip().is_unspecified() {
            let ip: std::net::IpAddr = if addr.is_ipv6() {
                std::net::Ipv6Addr::LOCALHOST.into()
            } else { std::net::Ipv4Addr::LOCALHOST.into() };
            return std::net::SocketAddr::new(ip, addr.port()).to_string();
        }
    }
    bind.to_string()
}

/// Merge the active YAML profile with the tsubasa socks5 outbounds.
/// Zero intrusion beyond the injection itself: every Concord setting in
/// the YAML (external-controller/zashboard port, secret, DNS, TUN, rules,
/// providers, routing-mark, ...) is preserved exactly as written.
/// TsuRouter only adds one socks5 proxy per tsubasa node (named after
/// the node), puts those names in the injection group(s), and prepends
/// single-IP DIRECT rules for the tsubasa servers (anti-loop).

/// Injection targets that don't exist in the active profile (or manual
/// groups when no profile): ignored at render, shown in the panel.
pub fn inject_warnings(state: &AppState) -> Vec<String> {
    let active = state.active_profile_id.as_ref()
        .and_then(|id| state.profiles.iter().find(|p| &p.id == id));
    let group_names: Vec<String> = match active {
        Some(profile) => match parse_profile_yaml(&profile.content) {
            Ok(root) => {
                let mut names = names_of(&root, "proxy-groups");
                if names.is_empty() {
                    // Render synthesizes AUTO/PROXY for group-less YAML.
                    names = vec!["AUTO".into(), "PROXY".into()];
                }
                names
            }
            // Unparseable YAML: render will fail loudly; don't spam
            // misleading "group does not exist" warnings here.
            Err(_) => return Vec::new(),
        },
        None => state.groups.iter().map(|g| g.name.clone()).collect(),
    };
    let mut warnings: Vec<String> = Vec::new();
    let mut check = |owner: &str, groups: &[String]| {
        for g in groups {
            if !group_names.contains(g) {
                let w = format!("{owner} 注入组「{g}」不存在，已忽略");
                if !warnings.contains(&w) { warnings.push(w); }
            }
        }
    };
    for n in state.tsubasa_nodes.iter().filter(|n| n.enabled) {
        check(&format!("节点 {}", n.name), &n.inject_groups);
    }
    // Profile-level groups only matter for nodes without their own.
    if let Some(profile) = active {
        if state.tsubasa_nodes.iter().any(|n| n.enabled && n.inject_groups.is_empty()) {
            check(&format!("配置文件 {}", profile.name), &profile.inject_groups);
        }
    }
    warnings
}

pub fn render_with_profile(state: &AppState, profile: &ProfileFile) -> Result<String, String> {
    let mut root = parse_profile_yaml(&profile.content)?;
    for key in ["proxies", "proxy-groups", "rules"] {
        if let Some(v) = root.get(key) {
            if !v.is_array() && !v.is_null() {
                return Err(format!("YAML {key} 必须是列表"));
            }
        }
    }
    let endpoints = tsubasa_endpoints(state);

    // --- proxies: profile's own, plus one socks5 per tsubasa node ---
    let mut proxies: Vec<Value> = arr(&root, "proxies").into_iter().cloned().collect();
    let mut taken: std::collections::HashSet<String> = proxies.iter()
        .filter_map(|p| p.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
        .collect();
    let mut tsubasa_names: Vec<String> = Vec::new();
    for ep in &endpoints {
        // Keep suffixing until unique: YAML may already contain both
        // "A" and "A (tsubasa)".
        let mut name = ep.name.clone();
        let mut i = 1;
        while taken.contains(&name) {
            name = if i == 1 { format!("{} (tsubasa)", ep.name) }
                   else { format!("{} (tsubasa {i})", ep.name) };
            i += 1;
        }
        taken.insert(name.clone());
        tsubasa_names.push(name.clone());
        proxies.push(json!({
            "name": name, "type": "socks5", "server": "127.0.0.1", "port": ep.socks_port,
            "udp": true, "udp-over-tcp": false, "interface-name": "lo"
        }));
    }
    let profile_proxy_names: Vec<String> = proxies.iter()
        .filter_map(|p| p.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
        .filter(|name| !tsubasa_names.contains(name)).collect();
    root.insert("proxies".into(), Value::Array(proxies));

    // --- groups: profile groups untouched except tsubasa membership ---
    let mut groups: Vec<Value> = arr(&root, "proxy-groups").into_iter().cloned().collect();
    let group_names: Vec<String> = groups.iter()
        .filter_map(|g| g.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
        .collect();
    if groups.is_empty() {
        // Synthesized AUTO gets profile proxies + unrestricted tsubasa
        // nodes; per-node injection below adds restricted ones only
        // where they asked (AUTO/PROXY).
        let mut all: Vec<String> = profile_proxy_names.clone();
        for (ep, rendered) in endpoints.iter().zip(tsubasa_names.iter()) {
            let restricted = state.tsubasa_nodes.iter()
                .find(|n| n.id == ep.node_id)
                .map(|n| !n.inject_groups.is_empty()
                    && !n.inject_groups.iter().any(|g| g == "AUTO" || g == "PROXY"))
                .unwrap_or(false);
            if !restricted { all.push(rendered.clone()); }
        }
        if all.is_empty() { all.push("DIRECT".into()); }
        groups.push(json!({"name": "AUTO", "type": "url-test", "proxies": all,
            "url": "https://www.gstatic.com/generate_204", "interval": 300, "tolerance": 50}));
        groups.push(json!({"name": "PROXY", "type": "select",
            "proxies": ["AUTO", "DIRECT"]}));
    }
    // Decide injection targets per node: node inject_groups wins, then
    // profile inject_groups, then auto main group. Nonexistent groups are
    // ignored here and surfaced via inject_warnings().
    let auto: Vec<String> = if let Some(main) = MAIN_GROUP_CANDIDATES.iter()
        .find(|c| group_names.iter().any(|g| g == *c)) {
        vec![main.to_string()]
    } else {
        groups.iter()
            .find(|g| g.get("type").and_then(|t| t.as_str()) == Some("select"))
            .and_then(|g| g.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
            .into_iter().collect()
    };
    // Map rendered socks name -> target groups.
    let mut targets: std::collections::HashMap<String, Vec<String>> = Default::default();
    for (ep, rendered) in endpoints.iter().zip(tsubasa_names.iter()) {
        let node = state.tsubasa_nodes.iter().find(|n| n.id == ep.node_id);
        let want: Vec<String> = match node {
            Some(n) if !n.inject_groups.is_empty() => n.inject_groups.clone(),
            _ if !profile.inject_groups.is_empty() => profile.inject_groups.clone(),
            _ => auto.clone(),
        };
        targets.insert(rendered.clone(), want);
    }
    for g in groups.iter_mut() {
        let Some(obj) = g.as_object_mut() else { continue };
        let gname = obj.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
        let add: Vec<&String> = tsubasa_names.iter()
            .filter(|name| targets.get(*name).map(|t| t.contains(&gname)).unwrap_or(false))
            .collect();
        if !add.is_empty() {
            let mut members: Vec<Value> = obj.get("proxies")
                .and_then(|v| v.as_array()).cloned().unwrap_or_default();
            for name in add {
                if !members.iter().any(|m| m.as_str() == Some(name.as_str())) {
                    members.push(json!(name));
                }
            }
            obj.insert("proxies".into(), Value::Array(members));
        }
    }
    root.insert("proxy-groups".into(), Value::Array(groups));

    // --- rules: anti-loop direct rules for tsubasa servers first ---
    let anti = crate::concord::anti_loop_rules(state);
    if !anti.is_empty() {
        let mut rules: Vec<Value> = anti.iter().map(|r| json!(r)).collect();
        for r in arr(&root, "rules") {
            if !rules.contains(r) { rules.push(r.clone()); }
        }
        root.insert("rules".into(), Value::Array(rules));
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
external-controller: 0.0.0.0:9090
secret: user-secret
routing-mark: 8230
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
        // Concord settings untouched: user's controller port/secret/mark win
        assert!(yaml.contains("0.0.0.0:9090"), "{yaml}");
        assert!(yaml.contains("user-secret"), "{yaml}");
        assert!(yaml.contains("8230"), "{yaml}");
        assert!(!yaml.contains("19090"), "{yaml}");
        assert!(!yaml.contains("sekret"), "{yaml}");
        // Rendered output is itself valid YAML
        let reparsed = parse_profile_yaml(&yaml).unwrap();
        assert!(reparsed.contains_key("proxy-groups"));
    }

    #[test]
    fn per_node_inject_groups_override_profile() {
        let mut st = AppState::default();
        for (name, server) in [("A-Tsu", "a.example:15300"), ("B-Tsu", "b.example:15300")] {
            let n = crate::tsubasa::parse_tsubasa_uri(
                &format!("tsubasa://pw@{server}#{}", name)).unwrap();
            crate::tsubasa::import_tsubasa_nodes(&mut st, vec![n], "manual");
        }
        // A -> auto-select group only; B -> nonexistent (ignored + warning).
        st.tsubasa_nodes[0].inject_groups = vec!["♻️ 自动选择".into()];
        st.tsubasa_nodes[1].inject_groups = vec!["不存在组".into()];
        let profile = ProfileFile { id: "p1".into(), name: "airport".into(),
            content: SAMPLE.into(), inject_groups: vec!["🚀 节点选择".into()],
            ..Default::default() };
        st.profiles.push(profile.clone());
        st.active_profile_id = Some("p1".into());
        let yaml = render_with_profile(&st, &profile).unwrap();
        let root = parse_profile_yaml(&yaml).unwrap();
        let groups = root["proxy-groups"].as_array().unwrap();
        let members = |name: &str| groups.iter()
            .find(|g| g["name"] == name).unwrap()["proxies"].as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect::<Vec<_>>())
            .unwrap_or_default();
        assert!(members("♻️ 自动选择").contains(&"A-Tsu".to_string()), "{yaml}");
        assert!(!members("🚀 节点选择").contains(&"A-Tsu".to_string()));
        assert!(!members("🚀 节点选择").contains(&"B-Tsu".to_string()));
        let w = inject_warnings(&st);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("不存在组"));
        // Disabled node excluded everywhere.
        st.tsubasa_nodes[0].enabled = false;
        let yaml = render_with_profile(&st, &profile).unwrap();
        assert!(!yaml.contains("A-Tsu"), "{yaml}");
    }
    #[test]
    fn rendered_name_collision_suffixes_until_unique() {
        let mut st = AppState::default();
        for (name, server) in [("A (tsubasa)", "a.example:15300"), ("A", "b.example:15300")] {
            let n = crate::tsubasa::parse_tsubasa_uri(
                &format!("tsubasa://pw@{server}#{}", name.replace(' ', "%20"))).unwrap();
            crate::tsubasa::import_tsubasa_nodes(&mut st, vec![n], "manual");
        }
        let content = "proxies:\n  - {name: A, type: direct}\nproxy-groups:\n  - {name: G1, type: select, proxies: [DIRECT]}\n  - {name: G2, type: select, proxies: [DIRECT]}\nrules: [MATCH,G1]\n";
        st.tsubasa_nodes[0].inject_groups = vec!["G1".into()];
        st.tsubasa_nodes[1].inject_groups = vec!["G2".into()];
        let profile = ProfileFile { id: "p1".into(), name: "x".into(),
            content: content.into(), ..Default::default() };
        let yaml = render_with_profile(&st, &profile).unwrap();
        let root = parse_profile_yaml(&yaml).unwrap();
        let proxy_names: Vec<&str> = root["proxies"].as_array().unwrap().iter()
            .filter_map(|p| p["name"].as_str()).collect();
        let mut uniq = proxy_names.clone(); uniq.sort(); uniq.dedup();
        assert_eq!(proxy_names.len(), uniq.len(), "{yaml}");
        let groups = root["proxy-groups"].as_array().unwrap();
        let members = |name: &str| groups.iter().find(|g| g["name"] == name).unwrap()
            ["proxies"].as_array().unwrap().iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string())).collect::<Vec<_>>();
        assert!(members("G1").contains(&"A (tsubasa)".to_string()), "{yaml}");
        assert!(members("G2").iter().any(|m| m.starts_with("A (tsubasa")), "{yaml}");
        assert!(!members("G1").contains(&members("G2")[1].clone()), "{yaml}");
    }
    #[test]
    fn invalid_yaml_rejected() {
        assert!(parse_profile_yaml("proxies: [unclosed").is_err());
        assert!(parse_profile_yaml("- just\n- a\n- list\n").is_err());
        assert!(parse_profile_yaml("").is_err());
    }
}
