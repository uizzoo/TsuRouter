use crate::concord::{tsubasa_endpoints, yaml_value};
use crate::model::*;
use serde_json::{json, Map, Value};

fn yaml_to_json(v: serde_yaml::Value) -> Result<Value, String> {
    Ok(match v {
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
            Value::Array(seq.into_iter().map(yaml_to_json)
                .collect::<Result<Vec<_>, _>>()?)
        }
        serde_yaml::Value::Mapping(map) => {
            let mut out = Map::new();
            for (k, val) in map {
                // Non-string scalar keys render as their plain scalar
                // (443 -> "443"), not the old Debug form "Number(443)".
                // Complex keys have no Concord meaning: reject loudly.
                let key = match k {
                    serde_yaml::Value::String(s) => s,
                    serde_yaml::Value::Number(n) => n.to_string(),
                    serde_yaml::Value::Bool(b) => b.to_string(),
                    serde_yaml::Value::Null => "null".to_string(),
                    serde_yaml::Value::Tagged(t) => match yaml_to_json(t.value)? {
                        Value::String(s) => s,
                        Value::Number(n) => n.to_string(),
                        Value::Bool(b) => b.to_string(),
                        _ => return Err("YAML 映射键必须是标量（字符串/数字/布尔）".into()),
                    },
                    _ => return Err("YAML 映射键必须是标量（字符串/数字/布尔）".into()),
                };
                out.insert(key, yaml_to_json(val)?);
            }
            Value::Object(out)
        }
        serde_yaml::Value::Tagged(t) => {
            // Standard YAML tags carry type intent: !!str 123 must stay
            // the string "123". Custom tags are dropped, matching
            // Concord's Go YAML decoder, which ignores unknown tags
            // when decoding into structs (zero-intrusion: do not reject
            // a profile Concord itself accepts).
            let tag = t.tag.to_string();
            let value = yaml_to_json(t.value)?;
            if tag.ends_with(":str") || tag == "!str" {
                match value {
                    Value::String(_) => value,
                    Value::Null => json!("null"),
                    other => json!(other.to_string()),
                }
            } else if tag.ends_with(":int") || tag == "!int" {
                match &value {
                    Value::String(s) => s.parse::<i64>().map(|i| json!(i))
                        .unwrap_or(value),
                    _ => value,
                }
            } else {
                value
            }
        }
    })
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
    match yaml_to_json(value)? {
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

/// Structural problems Concord itself would reject (duplicate/missing
/// names or types, group members that exist nowhere), plus comma group
/// names that break rule targets. Shown as warnings in the summary and
/// enforced at render. Members of groups fed by providers
/// (use/include-all/filter) cannot be checked and are skipped; rule
/// targets are not judged (zero intrusion into the user's YAML).
/// `injected` names the enabled tsubasa nodes that will be injected
/// as socks5 outbounds: a group may legitimately pre-reference one
/// before injection, so it counts as known.
fn profile_issues(map: &Map<String, Value>, injected: &[String]) -> Vec<String> {
    let mut issues = Vec::new();
    let mut proxy_names: Vec<String> = Vec::new();
    for (i, p) in arr(map, "proxies").iter().enumerate() {
        let Some(obj) = p.as_object() else {
            issues.push(format!("proxies 第 {} 项不是映射", i + 1));
            continue;
        };
        match obj.get("name").and_then(|n| n.as_str()) {
            Some(name) if !name.is_empty() => {
                if proxy_names.contains(&name.to_string()) {
                    issues.push(format!("proxies 节点重名: {name}"));
                } else { proxy_names.push(name.to_string()); }
            }
            _ => issues.push(format!("proxies 第 {} 项缺少 name", i + 1)),
        }
        if obj.get("type").and_then(|t| t.as_str()).unwrap_or("").is_empty() {
            issues.push(format!("proxies 第 {} 项缺少 type", i + 1));
        }
    }
    let mut group_names: Vec<String> = Vec::new();
    for (i, g) in arr(map, "proxy-groups").iter().enumerate() {
        let Some(obj) = g.as_object() else {
            issues.push(format!("proxy-groups 第 {} 项不是映射", i + 1));
            continue;
        };
        match obj.get("name").and_then(|n| n.as_str()) {
            Some(name) if !name.is_empty() => {
                if group_names.contains(&name.to_string()) {
                    issues.push(format!("proxy-groups 策略组重名: {name}"));
                } else { group_names.push(name.to_string()); }
                if name.contains(',') {
                    issues.push(format!("策略组名称含逗号，规则目标会被拆坏: {name}"));
                }
            }
            _ => issues.push(format!("proxy-groups 第 {} 项缺少 name", i + 1)),
        }
        if obj.get("type").and_then(|t| t.as_str()).unwrap_or("").is_empty() {
            issues.push(format!("proxy-groups 第 {} 项缺少 type", i + 1));
        }
    }
    let known: std::collections::HashSet<&str> = proxy_names.iter()
        .chain(group_names.iter()).chain(injected.iter()).map(|s| s.as_str())
        .chain(BUILTIN_OUTBOUNDS.iter().copied())
        .collect();
    for g in arr(map, "proxy-groups") {
        let Some(obj) = g.as_object() else { continue };
        let provider_fed = ["use", "include-all", "include-all-proxies",
            "include-all-groups", "include-all-providers", "filter"]
            .iter().any(|k| obj.contains_key(*k));
        if provider_fed { continue; }
        let gname = obj.get("name").and_then(|n| n.as_str()).unwrap_or("?");
        if let Some(members) = obj.get("proxies").and_then(|v| v.as_array()) {
            for m in members {
                match m.as_str() {
                    Some(name) if !known.contains(name) => issues.push(
                        format!("策略组 {gname} 引用了不存在的成员 {name}（拼写错误？）")),
                    None => issues.push(
                        format!("策略组 {gname} 的成员必须是字符串: {m}")),
                    _ => {}
                }
            }
        }
    }
    issues
}

fn is_select_group(g: &Value) -> bool {
    g.get("type").and_then(|t| t.as_str())
        .map(|t| t.trim().eq_ignore_ascii_case("select")).unwrap_or(false)
}
fn has_select_group(map: &Map<String, Value>) -> bool {
    arr(map, "proxy-groups").iter().any(|g| is_select_group(g))
}

/// Summary shown in the panel after upload/validation.
pub fn profile_summary(content: &str) -> Result<Value, String> {
    profile_summary_with_injected(content, &[])
}
/// Summary with the state's enabled tsubasa nodes counted as known
/// group members (they will be injected at render).
pub fn profile_summary_with_state(content: &str, state: &AppState)
    -> Result<Value, String>
{
    let injected: Vec<String> = state.tsubasa_nodes.iter()
        .filter(|n| n.enabled).map(|n| n.name.clone()).collect();
    profile_summary_with_injected(content, &injected)
}
fn profile_summary_with_injected(content: &str, injected: &[String])
    -> Result<Value, String>
{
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
    else if !has_select_group(&map) {
        warnings.push("没有 select 策略组，tsubasa 节点不会自动注入（自动注入只进 select 组；可在节点或配置文件里指定注入组）");
    }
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
    let mut warnings: Vec<String> = warnings.into_iter().map(|w| w.to_string()).collect();
    warnings.extend(profile_issues(&map, injected));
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
    // Parse the YAML properly (cached by content hash in the caller):
    // a line scan misread escaped quotes, anchors/merge keys and
    // flow-style top levels. Fall back to the line scan only when the
    // YAML does not parse at all (render will fail loudly elsewhere,
    // but the panel should still show the controller if it can).
    if let Ok(root) = parse_profile_yaml(&profile.content) {
        let scalar = |key: &str| -> Option<String> {
            match root.get(key) {
                Some(Value::String(s)) => Some(s.clone()),
                Some(Value::Number(n)) => Some(n.to_string()),
                Some(Value::Bool(b)) => Some(b.to_string()),
                _ => None,
            }
        };
        return Some((scalar("external-controller")?,
                     scalar("secret").unwrap_or_default()));
    }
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
    let mut no_select_auto = false;
    let group_names: Vec<String> = match active {
        Some(profile) => match parse_profile_yaml(&profile.content) {
            Ok(root) => {
                let mut names = names_of(&root, "proxy-groups");
                if names.is_empty() {
                    // Render synthesizes AUTO/PROXY for group-less YAML.
                    names = vec!["AUTO".into(), "PROXY".into()];
                } else if !has_select_group(&root) {
                    // Auto injection only targets select groups; nodes
                    // relying on it (no node/profile inject_groups)
                    // are not injected anywhere.
                    no_select_auto = profile.inject_groups.is_empty()
                        && state.tsubasa_nodes.iter()
                            .any(|n| n.enabled && n.inject_groups.is_empty());
                }
                names
            }
            // Unparseable YAML: render will fail loudly; don't spam
            // misleading "group does not exist" warnings here.
            Err(_) => return Vec::new(),
        },
        None => {
            // Manual groups: same select-only auto injection. Empty
            // group list synthesizes a PROXY select at render, so
            // only warn when groups exist but none is select.
            no_select_auto = !state.groups.is_empty()
                && !state.groups.iter().any(|g| g.kind == "select")
                && state.tsubasa_nodes.iter()
                    .any(|n| n.enabled && n.inject_groups.is_empty());
            state.groups.iter().map(|g| g.name.clone()).collect()
        }
    };
    let mut warnings: Vec<String> = Vec::new();
    if no_select_auto {
        warnings.push("没有 select 策略组，tsubasa 节点未自动注入\
            （自动注入只进 select 组，避免测速组唤醒睡眠节点；\
            可在节点里指定注入组）".into());
    }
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
    // Hard-fail what Concord would reject anyway, with a readable
    // message instead of a concord -t dump. Comma group names stay a
    // summary warning: the profile may still work if no rule targets
    // that group. Enabled tsubasa nodes count as known members: they
    // are injected below, so a group may pre-reference them by name.
    let injected: Vec<String> = endpoints.iter().map(|e| e.name.clone()).collect();
    for issue in profile_issues(&root, &injected) {
        if !issue.contains("含逗号") {
            return Err(format!("YAML 配置有问题: {issue}"));
        }
    }

    // --- proxies: profile's own, plus one socks5 per tsubasa node ---
    let mut proxies: Vec<Value> = arr(&root, "proxies").into_iter().cloned().collect();
    // The injected socks5 name must avoid not just existing proxies but
    // also group names, provider names and builtins: all share the
    // outbound namespace a group member resolves against.
    let mut taken: std::collections::HashSet<String> = proxies.iter()
        .filter_map(|p| p.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
        .chain(names_of(&root, "proxy-groups"))
        .chain(root.get("proxy-providers").and_then(|v| v.as_object())
            .map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default())
        .chain(BUILTIN_OUTBOUNDS.iter().map(|s| s.to_string()))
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
    if groups.is_empty() {
        // Synthesized AUTO (url-test) gets only the profile's own
        // proxies; tsubasa nodes are auto-injected into the PROXY
        // select group below, never into a probing group (url-test
        // would wake sleeping yamabiko nodes on every interval and
        // the user could not pick a node manually). Explicit
        // inject_groups naming AUTO still land there via targets.
        let mut all: Vec<String> = profile_proxy_names.clone();
        if all.is_empty() { all.push("DIRECT".into()); }
        groups.push(json!({"name": "AUTO", "type": "url-test", "proxies": all,
            "url": "https://www.gstatic.com/generate_204", "interval": 300, "tolerance": 50}));
        groups.push(json!({"name": "PROXY", "type": "select",
            "proxies": ["AUTO", "DIRECT"]}));
    }
    // Decide injection targets per node: node inject_groups wins, then
    // profile inject_groups, then auto main group. Nonexistent groups are
    // ignored here and surfaced via inject_warnings().
    // Auto injection only ever targets a select group: a main-group
    // name on a url-test/fallback group does not qualify, and with no
    // select group at all the node is not auto-injected (warned via
    // inject_warnings / profile summary) instead of being dropped
    // into the first probing group.
    let auto: Vec<String> = if let Some(main) = MAIN_GROUP_CANDIDATES.iter()
        .find(|c| groups.iter().any(|g| is_select_group(g)
            && g.get("name").and_then(|n| n.as_str()) == Some(*c))) {
        vec![main.to_string()]
    } else if let Some(select) = groups.iter()
        .find(|g| is_select_group(g))
        .and_then(|g| g.get("name").and_then(|n| n.as_str()).map(|s| s.to_string())) {
        vec![select]
    } else {
        Vec::new()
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
    fn structure_issues_warn_and_block_render() {
        let bad = "proxies:\n  - {name: A, type: direct}\n  - {name: A, type: direct}\n  - {name: B}\nproxy-groups:\n  - {name: G, proxies: [A, 拼错]}\nrules: ['MATCH,G']\n";
        let s = profile_summary(bad).unwrap();
        let w = s["warnings"].to_string();
        assert!(w.contains("重名"), "{w}");
        assert!(w.contains("缺少 type"), "{w}");
        assert!(w.contains("不存在的成员"), "{w}");
        let st = AppState::default();
        let profile = ProfileFile { id: "p1".into(), name: "x".into(),
            content: bad.into(), ..Default::default() };
        assert!(render_with_profile(&st, &profile).is_err());
        // Provider-fed group members are not judged.
        let ok = "proxy-providers: {airport: {type: http, url: 'https://e.example/s'}}\nproxy-groups:\n  - {name: G, type: select, use: [airport], proxies: [provider-node]}\nrules: ['MATCH,G']\n";
        let s = profile_summary(ok).unwrap();
        assert!(!s["warnings"].to_string().contains("不存在的成员"), "{}", s["warnings"]);
        assert!(render_with_profile(&st, &ProfileFile { id: "p2".into(),
            name: "y".into(), content: ok.into(), ..Default::default() }).is_ok());
    }
    #[test]
    fn non_string_keys_and_tags() {
        let root = parse_profile_yaml(
            "ports:\n  443: https\n  true: yes\nsecret: !!str 12345\nother: !custom abc\n").unwrap();
        assert_eq!(root["ports"]["443"], "https");
        assert_eq!(root["ports"]["true"], "yes");
        assert_eq!(root["secret"], "12345");
        assert_eq!(root["other"], "abc");
        assert!(parse_profile_yaml("? [a, b]\n: 1\n").is_err());
    }
    #[test]
    fn scan_controller_escapes_flow_and_anchor() {
        let p = |content: &str| ProfileFile { content: content.into(),
            ..Default::default() };
        let (ctrl, secret) = scan_controller(
            &p("external-controller: \"127.0.0.1:9090\"\nsecret: \"a\\\"b\\\\c\"\n")).unwrap();
        assert_eq!(ctrl, "127.0.0.1:9090");
        assert_eq!(secret, "a\"b\\c");
        let (ctrl, secret) = scan_controller(
            &p("{external-controller: '0.0.0.0:9091', secret: s3cr3t}\n")).unwrap();
        assert_eq!((ctrl.as_str(), secret.as_str()), ("0.0.0.0:9091", "s3cr3t"));
        let (ctrl, _) = scan_controller(
            &p("base: &b {external-controller: '127.0.0.1:9092'}\n<<: *b\nsecret: x\n")).unwrap();
        assert_eq!(ctrl, "127.0.0.1:9092");
    }
    #[test]
    fn socks_name_avoids_group_and_no_select_no_auto_inject() {
        let mut st = AppState::default();
        let n = crate::tsubasa::parse_tsubasa_uri(
            "tsubasa://pw@a.example:15300#G1").unwrap();
        crate::tsubasa::import_tsubasa_nodes(&mut st, vec![n], "manual");
        // Only a url-test group, named like the node: rename the socks
        // outbound, but do NOT auto-inject into a probing group.
        let content = "proxies: []\nproxy-groups:\n  - {name: G1, type: url-test, proxies: [DIRECT], url: 'https://www.gstatic.com/generate_204', interval: 300}\nrules: ['MATCH,G1']\n";
        let profile = ProfileFile { id: "p1".into(), name: "x".into(),
            content: content.into(), ..Default::default() };
        st.profiles.push(profile.clone());
        st.active_profile_id = Some("p1".into());
        let yaml = render_with_profile(&st, &profile).unwrap();
        let root = parse_profile_yaml(&yaml).unwrap();
        let names: Vec<&str> = root["proxies"].as_array().unwrap().iter()
            .filter_map(|p| p["name"].as_str()).collect();
        assert_eq!(names, vec!["G1 (tsubasa)"], "{yaml}");
        let members = root["proxy-groups"][0]["proxies"].as_array().unwrap();
        assert!(!members.iter().any(|m| m == "G1 (tsubasa)"), "{yaml}");
        // ... and the user is told why, in both warning surfaces.
        let w = inject_warnings(&st);
        assert!(w.iter().any(|x| x.contains("没有 select")), "{w:?}");
        let s = profile_summary_with_state(content, &st).unwrap();
        assert!(s["warnings"].to_string().contains("没有 select"),
            "{}", s["warnings"]);
        // Explicit injection into the url-test group still works.
        st.tsubasa_nodes[0].inject_groups = vec!["G1".into()];
        let yaml = render_with_profile(&st, &profile).unwrap();
        let root = parse_profile_yaml(&yaml).unwrap();
        let members = root["proxy-groups"][0]["proxies"].as_array().unwrap();
        assert!(members.iter().any(|m| m == "G1 (tsubasa)"), "{yaml}");
        assert!(inject_warnings(&st).is_empty());
    }
    #[test]
    fn group_may_pre_reference_injected_node_and_builtins() {
        let mut st = AppState::default();
        let n = crate::tsubasa::parse_tsubasa_uri(
            "tsubasa://pw@a.example:15300#HK-Tsu").unwrap();
        crate::tsubasa::import_tsubasa_nodes(&mut st, vec![n], "manual");
        // Group pre-references the tsubasa node plus every builtin.
        let content = "proxies: []\nproxy-groups:\n  - {name: G, type: select, proxies: [HK-Tsu, DIRECT, REJECT, REJECT-DROP, PASS, COMPATIBLE, GLOBAL]}\nrules: ['MATCH,G']\n";
        let profile = ProfileFile { id: "p1".into(), name: "x".into(),
            content: content.into(), ..Default::default() };
        let yaml = render_with_profile(&st, &profile).unwrap();
        assert!(yaml.contains("HK-Tsu"), "{yaml}");
        let s = profile_summary_with_state(content, &st).unwrap();
        assert!(!s["warnings"].to_string().contains("不存在的成员"),
            "{}", s["warnings"]);
        // Disabled node is not injected, so the reference dangles again.
        st.tsubasa_nodes[0].enabled = false;
        assert!(render_with_profile(&st, &profile).is_err());
    }
    #[test]
    fn builtin_named_node_renamed_on_inject() {
        let mut st = AppState::default();
        // Constructed directly (legacy state): import would already
        // rename these, render must still avoid the builtin names.
        for (i, (name, server)) in [("PASS", "a.example:15300"),
                               ("COMPATIBLE", "b.example:15300"),
                               ("REJECT-DROP", "c.example:15300")]
                               .iter().enumerate() {
            st.tsubasa_nodes.push(TsubasaNode { id: format!("n{i}"),
                name: name.to_string(), server: server.to_string(),
                password: "pw".into(), ..Default::default() });
        }
        let content = "proxies: []\nproxy-groups:\n  - {name: G, type: select, proxies: [DIRECT]}\nrules: ['MATCH,G']\n";
        let profile = ProfileFile { id: "p1".into(), name: "x".into(),
            content: content.into(), ..Default::default() };
        let yaml = render_with_profile(&st, &profile).unwrap();
        let root = parse_profile_yaml(&yaml).unwrap();
        let names: Vec<&str> = root["proxies"].as_array().unwrap().iter()
            .filter_map(|p| p["name"].as_str()).collect();
        assert_eq!(names, vec!["PASS (tsubasa)", "COMPATIBLE (tsubasa)",
                               "REJECT-DROP (tsubasa)"], "{yaml}");
        let members = root["proxy-groups"][0]["proxies"].as_array().unwrap();
        for name in names { assert!(members.iter().any(|m| m == name), "{yaml}"); }
    }
    #[test]
    fn auto_inject_skips_non_select_main_group() {
        let mut st = AppState::default();
        let n = crate::tsubasa::parse_tsubasa_uri(
            "tsubasa://pw@a.example:15300#HK-Tsu").unwrap();
        crate::tsubasa::import_tsubasa_nodes(&mut st, vec![n], "manual");
        // PROXY exists but is url-test; the select group is elsewhere.
        let content = "proxies: []\nproxy-groups:\n  - {name: PROXY, type: url-test, proxies: [DIRECT], url: 'https://www.gstatic.com/generate_204', interval: 300}\n  - {name: 手动, type: select, proxies: [DIRECT]}\nrules: ['MATCH,手动']\n";
        let profile = ProfileFile { id: "p1".into(), name: "x".into(),
            content: content.into(), ..Default::default() };
        let yaml = render_with_profile(&st, &profile).unwrap();
        let root = parse_profile_yaml(&yaml).unwrap();
        let groups = root["proxy-groups"].as_array().unwrap();
        let members = |name: &str| groups.iter().find(|g| g["name"] == name).unwrap()
            ["proxies"].as_array().unwrap().iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string())).collect::<Vec<_>>();
        assert!(!members("PROXY").contains(&"HK-Tsu".to_string()), "{yaml}");
        assert!(members("手动").contains(&"HK-Tsu".to_string()), "{yaml}");
    }
    #[test]
    fn synthesized_groups_inject_into_select_only() {
        let mut st = AppState::default();
        let n = crate::tsubasa::parse_tsubasa_uri(
            "tsubasa://pw@a.example:15300#HK-Tsu").unwrap();
        crate::tsubasa::import_tsubasa_nodes(&mut st, vec![n], "manual");
        let content = "proxies:\n  - {name: HK-01, type: direct}\nrules: ['MATCH,PROXY']\n";
        let profile = ProfileFile { id: "p1".into(), name: "x".into(),
            content: content.into(), ..Default::default() };
        let yaml = render_with_profile(&st, &profile).unwrap();
        let root = parse_profile_yaml(&yaml).unwrap();
        let groups = root["proxy-groups"].as_array().unwrap();
        let members = |name: &str| groups.iter().find(|g| g["name"] == name).unwrap()
            ["proxies"].as_array().unwrap().iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string())).collect::<Vec<_>>();
        assert_eq!(members("AUTO"), vec!["HK-01".to_string()], "{yaml}");
        assert!(members("PROXY").contains(&"HK-Tsu".to_string()), "{yaml}");
    }
    #[test]
    fn invalid_yaml_rejected() {
        assert!(parse_profile_yaml("proxies: [unclosed").is_err());
        assert!(parse_profile_yaml("- just\n- a\n- list\n").is_err());
        assert!(parse_profile_yaml("").is_err());
    }
}
