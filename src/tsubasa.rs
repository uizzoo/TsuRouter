use crate::model::*;
use base64::{engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD}, Engine};
use serde_json::{json, Value};
use url::Url;

pub fn new_id(prefix: &str) -> String {
    let mut buf = [0u8; 8];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read; let _ = f.read_exact(&mut buf);
    } else {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64).unwrap_or(0);
        buf = t.to_le_bytes();
    }
    format!("{prefix}-{}", buf.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// Canonical sni: "" means yamabiko chooses the look site itself
/// (313.33+: look-name left out; each path picks one of sixteen
/// sites and moves on where a network cuts it off). "auto" is
/// accepted as user input everywhere and normalised to "" --
/// yamabiko itself would treat look-name="auto" as a hostname.
pub fn normalize_sni(sni: &mut String) {
    let t = sni.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("auto") {
        sni.clear();
    } else {
        // Hostnames are case-insensitive; store the canonical
        // lowercase form so dedupe/export/render agree.
        *sni = t.to_ascii_lowercase();
    }
}

fn pct(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>()
        .replace('+', "%20")
}

/// Parse an official tsubasa:// link, plus TsuXray extensions
/// (x-transport=auto, x-fec-target, paths, x-paths). Unknown x-* are preserved.
pub fn parse_tsubasa_uri(raw: &str) -> Result<TsubasaNode, String> {
    let text: String = raw.trim().chars().filter(|c| !c.is_whitespace()).collect();
    let u = Url::parse(&text).map_err(|e| format!("链接解析失败: {e}"))?;
    if u.scheme() != "tsubasa" { return Err(format!("不是 tsubasa:// 链接: {}", u.scheme())); }
    let host = u.host_str().ok_or("缺少服务器地址")?.to_string();
    let port = u.port().ok_or("缺少服务器端口")?;
    if port == 0 { return Err("端口无效".into()); }
    let server = if host.starts_with('[') { format!("{host}:{port}") }
        else if host.contains(':') { format!("[{host}]:{port}") }
        else { format!("{host}:{port}") };
    let mut password = urlencoding_decode(u.username());
    if let Some(p) = u.password() { password = format!("{password}:{}", urlencoding_decode(p)); }
    let mut n = TsubasaNode { id: new_id("tsu"), server, password, ..Default::default() };
    n.name = u.fragment().map(urlencoding_decode).unwrap_or_default();
    if n.name.is_empty() { n.name = n.server.clone(); }
    for (k, v) in u.query_pairs() {
        let (k, v) = (k.to_lowercase(), v.to_string());
        match k.as_str() {
            "transport" | "x-transport" => n.transport = v.to_lowercase(),
            "obfs" => { n.obfs_prefix = v.to_lowercase(); }
            "sni" | "tcp-sni" => n.sni = v,
            "look" => n.look = v.to_lowercase(),
            "via" => n.via = v,
            "ip" => n.ip = v,
            "paths" | "x-paths" => n.advanced.paths = Some(v.parse()
                .map_err(|_| format!("paths 不是数字: {v}"))?),
            "x-fec-target" | "fec-target" => n.advanced.fec_target = Some(v.parse()
                .map_err(|_| format!("fec-target 不是数字: {v}"))?),
            "x-fec-min" => n.advanced.fec_min = Some(v.parse()
                .map_err(|_| format!("fec-min 不是数字: {v}"))?),
            "x-fec-gen" => n.advanced.fec_gen = Some(v.parse()
                .map_err(|_| format!("fec-gen 不是数字: {v}"))?),
            "x-keepalive" => n.advanced.keepalive = Some(v),
            "x-fec" => n.advanced.fec_enabled = v != "0" && v.to_lowercase() != "false",
            "max-rate" | "x-max-rate" => n.advanced.max_rate = Some(v),
            "hop" | "x-hop" => n.advanced.hop = Some(v),
            _ => { n.advanced.extra.insert(k, v); }
        }
    }
    // TsuXray legacy conversions: faketcp -> tcp, faketcp-auto -> auto in its UI;
    // official yamabiko understands faketcp/faketcp-auto, so keep official spellings
    // and only normalise the TsuXray "auto" at yamabiko-render time.
    if n.transport.is_empty() { n.transport = "udp".into(); }
    // Some server scripts write obfs=quic for the QUIC look; official
    // spelling is look=quic&sni=<site>. Accept and translate.
    if n.obfs_prefix == "quic" || n.obfs_prefix == "tls-look" {
        if n.look.is_empty() {
            n.look = if n.obfs_prefix == "quic" { "quic".into() } else { "tls".into() };
        }
        n.obfs_prefix = String::new();
        // No sni: yamabiko chooses the look site (313.33+).
    }
    // hop=<port>-<port> is a port-hopping range some scripts emit;
    // yamabiko's hop is a duration ("10m"), so keep the range aside.
    if let Some(hop) = n.advanced.hop.clone() {
        let is_range = hop.split_once('-').is_some_and(|(a, b)|
            a.parse::<u16>().is_ok() && b.parse::<u16>().is_ok());
        if is_range {
            n.advanced.extra.insert("hop-ports".into(), hop);
            n.advanced.hop = None;
        }
    }
    n.obfs = !n.obfs_prefix.is_empty() && n.obfs_prefix != "none";
    normalize_sni(&mut n.sni);
    validate_tsubasa_node(&n)?;
    Ok(n)
}

/// Combination rules yamabiko enforces at spawn time (look x
/// transport compatibility, look x obfs, via x tcp,
/// obfs prefix, advanced ranges). Shared by link parsing, panel
/// POST/PUT and AppState validation so an edit cannot save a node
/// that only fails when yamabiko starts.
pub fn validate_tsubasa_node(n: &TsubasaNode) -> Result<(), String> {
    match n.transport.as_str() {
        "udp" | "tcp" | "faketcp" | "faketcp-auto" | "auto" => {}
        other => return Err(format!("不支持的 transport: {other}")),
    }
    if !n.via.is_empty() && n.transport == "tcp" {
        return Err("via 中继链承载数据报，不能与 transport=tcp 同时使用".into());
    }
    match n.obfs_prefix.as_str() {
        "" | "none" | "tls" => {}
        other => return Err(format!("不支持的 obfs: {other}")),
    }
    match n.look.as_str() {
        "" => {}
        "quic" | "tls" => {
            // sni may be empty/"auto": yamabiko 313.33+ chooses
            // the look site itself. Older kernels need a site;
            // that surfaces as a spawn error, panel hints upgrade.
            let ok = match n.look.as_str() {
                "quic" => ["udp", "faketcp-auto", "auto"]
                    .contains(&n.transport.as_str()),
                _ => ["tcp", "faketcp", "auto"].contains(&n.transport.as_str()),
            };
            if !ok {
                return Err(format!("look={} 与 transport={} 不兼容",
                    n.look, n.transport));
            }
            if n.obfs { return Err("look 与 obfs 互斥（look 替代混淆）".into()); }
        }
        other => return Err(format!("不支持的 look: {other}")),
    }
    let a = &n.advanced;
    if let Some(p) = a.paths { if !(1..=8).contains(&p) {
        return Err("paths 必须在 1-8".into()); } }
    if let Some(t) = a.fec_target { if !(t > 0.0 && t < 1.0) {
        return Err("fec.target 必须在 (0,1)".into()); } }
    if let Some(k) = &a.keepalive { validate_keepalive(k)?; }
    if let Some(g) = a.fec_gen { if !(1..=256).contains(&g) {
        return Err("fec.gen 必须在 1-256".into()); } }
    if let Some(m) = a.fec_min { if m > 64 {
        return Err("fec.min 必须在 0-64（空/0=自适应）".into()); } }
    Ok(())
}

/// keepalive = idle server-probe interval written to yamabiko.toml
/// (e.g. "15s", "1m"). Traffic-time per-path probing (~0.1s) is
/// kernel-internal and not controlled by this setting.
pub fn validate_keepalive(k: &str) -> Result<(), String> {
    let k = k.trim();
    let (num, mult) = if let Some(v) = k.strip_suffix('s') { (v, 1u64) }
        else if let Some(v) = k.strip_suffix('m') { (v, 60) }
        else { return Err(format!("keepalive 格式应为秒/分，如 15s、1m: {k}")); };
    let secs = num.parse::<u64>().ok()
        .and_then(|n| n.checked_mul(mult))
        .ok_or_else(|| format!("keepalive 格式应为秒/分，如 15s、1m: {k}"))?;
    if !(1..=600).contains(&secs) { return Err("keepalive 必须在 1s-10m".into()); }
    Ok(())
}

pub fn urlencoding_decode(s: &str) -> String {
    // Percent-decode only: '+' is a literal plus in userinfo/fragment.
    let bytes = s.as_bytes(); let mut out = Vec::new(); let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v); i += 3; continue;
            }
        }
        out.push(bytes[i]); i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Render the official share link (inverse of parse, extensions included).
pub fn tsubasa_uri(n: &TsubasaNode) -> String {
    let mut q: Vec<(String, String)> = Vec::new();
    if n.transport == "auto" { q.push(("x-transport".into(), "auto".into())); }
    else if n.transport != "udp" { q.push(("transport".into(), n.transport.clone())); }
    if n.obfs { q.push(("obfs".into(), if n.obfs_prefix.is_empty() { "tls".into() } else { n.obfs_prefix.clone() })); }
    // Empty/"auto" sni exports as no sni param (official auto form).
    if !n.sni.trim().is_empty() && !n.sni.trim().eq_ignore_ascii_case("auto") {
        q.push(("sni".into(), n.sni.trim().to_string()));
    }
    if !n.look.is_empty() { q.push(("look".into(), n.look.clone())); }
    if !n.via.is_empty() { q.push(("via".into(), n.via.clone())); }
    if !n.ip.is_empty() { q.push(("ip".into(), n.ip.clone())); }
    if let Some(p) = n.advanced.paths { if p != 1 { q.push(("paths".into(), p.to_string())); } }
    if let Some(t) = n.advanced.fec_target { q.push(("x-fec-target".into(), t.to_string())); }
    if !n.advanced.fec_enabled { q.push(("x-fec".into(), "0".into())); }
    if let Some(m) = n.advanced.fec_min { q.push(("x-fec-min".into(), m.to_string())); }
    if let Some(g) = n.advanced.fec_gen { if g != 16 { q.push(("x-fec-gen".into(), g.to_string())); } }
    if let Some(k) = &n.advanced.keepalive { if k != "15s" { q.push(("x-keepalive".into(), k.clone())); } }
    if let Some(h) = &n.advanced.hop { q.push(("hop".into(), h.clone())); }
    if let Some(r) = &n.advanced.max_rate { q.push(("max-rate".into(), r.clone())); }
    for (k, v) in &n.advanced.extra { q.push((k.clone(), v.clone())); }
    let query = if q.is_empty() { String::new() } else {
        format!("?{}", q.iter().map(|(k, v)| format!("{}={}", pct(k), pct(v))).collect::<Vec<_>>().join("&"))
    };
    let user = if n.password.is_empty() { String::new() } else { format!("{}@", pct(&n.password)) };
    format!("tsubasa://{}{}{}#{}", user, n.server, query, pct(&n.name))
}

/// Parse a subscription body: plain lines or base64-wrapped tsubasa:// list.
pub fn parse_tsubasa_subscription(body: &str) -> Result<Vec<TsubasaNode>, String> {
    let trimmed = body.trim();
    let text = if trimmed.contains("tsubasa://") { trimmed.to_string() } else {
        let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        let decoded = STANDARD.decode(&compact).or_else(|_| URL_SAFE_NO_PAD.decode(&compact))
            .map_err(|_| "订阅内容既不是 tsubasa:// 列表也不是 base64".to_string())?;
        String::from_utf8(decoded).map_err(|_| "订阅 base64 解码后不是 UTF-8".to_string())?
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        if line.starts_with("tsubasa://") { out.push(parse_tsubasa_uri(line)?); }
        if out.len() > 4096 { return Err("订阅节点数超过 4096".into()); }
    }
    if out.is_empty() { return Err("订阅中没有 tsubasa:// 节点".into()); }
    Ok(out)
}

/// Import nodes with dedupe: same server/password/transport updates
/// in place, but only within the same source -- a subscription
/// refresh must not overwrite a manually added node that happens to
/// share server/password (or vice versa), silently changing its
/// source, name and settings.
pub fn import_tsubasa_nodes(state: &mut AppState, incoming: Vec<TsubasaNode>, source: &str) -> (usize, usize) {
    // Every name that must not be reused, including disabled nodes:
    // outbound_names() only lists enabled ones, so a disabled "HK"
    // let an import take "HK" too and enabling both later produced
    // duplicate outbounds.
    fn taken_names(state: &AppState, exclude_id: Option<&str>) -> Vec<String> {
        let mut v = state.outbound_names();
        // outbound_names includes the excluded node's own name;
        // drop one occurrence so keeping its current name is allowed
        // while another node with the same name still blocks.
        if let Some(id) = exclude_id {
            if let Some(me) = state.tsubasa_nodes.iter().find(|n| n.id == id) {
                if let Some(pos) = v.iter().position(|name| name == &me.name) {
                    v.remove(pos);
                }
            }
        }
        for n in &state.tsubasa_nodes {
            if Some(n.id.as_str()) != exclude_id { v.push(n.name.clone()); }
        }
        for n in &state.proxy_nodes { v.push(n.name.clone()); }
        v
    }
    fn unique_name(state: &AppState, base: &str, exclude_id: Option<&str>) -> String {
        let taken = taken_names(state, exclude_id);
        let mut name = base.to_string(); let mut i = 2;
        while taken.contains(&name) { name = format!("{base} ({i})"); i += 1; }
        name
    }
    let (mut added, mut updated) = (0, 0);
    for mut node in incoming {
        node.source = source.to_string();
        let existing_id = state.tsubasa_nodes.iter()
            .find(|n| n.source == source && n.dedupe_key() == node.dedupe_key())
            .map(|n| n.id.clone());
        if let Some(id) = existing_id {
            // Renaming on update must not collide with another
            // (possibly disabled) node either; own current name is
            // excluded so an unchanged name stays unchanged.
            node.name = unique_name(state, &node.name, Some(&id));
            let existing = state.tsubasa_nodes.iter_mut()
                .find(|n| n.id == id).expect("existing id just found");
            let inject = existing.inject_groups.clone();
            let enabled = existing.enabled;
            *existing = node; existing.id = id;
            existing.inject_groups = inject; existing.enabled = enabled; updated += 1;
        } else {
            node.name = unique_name(state, &node.name, None);
            state.tsubasa_nodes.push(node); added += 1;
        }
    }
    (added, updated)
}

// ---------- Concord (Clash) proxy share links ----------

fn host_port(u: &Url) -> Result<(String, u16), String> {
    Ok((u.host_str().ok_or("缺少服务器")?.to_string(), u.port().ok_or("缺少端口")?))
}
fn q(u: &Url, key: &str) -> Option<String> {
    u.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
}

/// Parse vless:// trojan:// ss:// vmess:// socks5:// http:// into a Concord proxy mapping.
pub fn parse_proxy_uri(raw: &str) -> Result<ProxyNode, String> {
    let text = raw.trim();
    let u = Url::parse(text).map_err(|e| format!("链接解析失败: {e}"))?;
    let name = u.fragment().map(urlencoding_decode).filter(|s| !s.is_empty())
        .unwrap_or_else(|| u.host_str().unwrap_or("node").to_string());
    let mut cfg = JsonMap::new();
    let kind = match u.scheme() {
        "vless" => {
            let (server, port) = host_port(&u)?;
            cfg.insert("type".into(), json!("vless"));
            cfg.insert("server".into(), json!(server)); cfg.insert("port".into(), json!(port));
            cfg.insert("uuid".into(), json!(urlencoding_decode(u.username())));
            cfg.insert("udp".into(), json!(true));
            if let Some(v) = q(&u, "flow") { cfg.insert("flow".into(), json!(v)); }
            let security = q(&u, "security").unwrap_or_default();
            if security == "tls" || security == "reality" {
                cfg.insert("tls".into(), json!(true));
                if let Some(v) = q(&u, "sni") { cfg.insert("servername".into(), json!(v)); }
                if let Some(v) = q(&u, "fp") { cfg.insert("client-fingerprint".into(), json!(v)); }
                if security == "reality" {
                    cfg.insert("reality-opts".into(), json!({
                        "public-key": q(&u, "pbk").unwrap_or_default(),
                        "short-id": q(&u, "sid").unwrap_or_default() }));
                }
            }
            match q(&u, "type").as_deref() {
                Some("ws") => { cfg.insert("network".into(), json!("ws"));
                    cfg.insert("ws-opts".into(), json!({"path": q(&u,"path").unwrap_or_else(||"/".into()),
                        "headers": {"Host": q(&u,"host").unwrap_or_default()}})); }
                Some("grpc") => { cfg.insert("network".into(), json!("grpc"));
                    cfg.insert("grpc-opts".into(), json!({"grpc-service-name": q(&u,"serviceName").unwrap_or_default()})); }
                Some("xhttp") => { cfg.insert("network".into(), json!("xhttp"));
                    cfg.insert("xhttp-opts".into(), json!({"path": q(&u,"path").unwrap_or_else(||"/".into()),
                        "host": q(&u,"host").unwrap_or_default(), "mode": q(&u,"mode").unwrap_or_else(||"auto".into())})); }
                _ => {}
            }
            "vless"
        }
        "trojan" => {
            let (server, port) = host_port(&u)?;
            cfg.insert("type".into(), json!("trojan"));
            cfg.insert("server".into(), json!(server)); cfg.insert("port".into(), json!(port));
            cfg.insert("password".into(), json!(urlencoding_decode(u.username())));
            cfg.insert("udp".into(), json!(true));
            if let Some(v) = q(&u, "sni") { cfg.insert("sni".into(), json!(v)); }
            if q(&u, "allowInsecure").as_deref() == Some("1") { cfg.insert("skip-cert-verify".into(), json!(true)); }
            if q(&u, "type").as_deref() == Some("ws") {
                cfg.insert("network".into(), json!("ws"));
                cfg.insert("ws-opts".into(), json!({"path": q(&u,"path").unwrap_or_else(||"/".into()),
                    "headers": {"Host": q(&u,"host").unwrap_or_default()}}));
            }
            "trojan"
        }
        "ss" => {
            // ss://base64(method:password)@host:port  or  ss://method:password@host:port
            let (server, port) = host_port(&u)?;
            let user = urlencoding_decode(u.username());
            let (method, password) = if let Some(p) = u.password() {
                (user, urlencoding_decode(p))
            } else {
                let decoded = STANDARD.decode(user.trim_end_matches('='))
                    .or_else(|_| URL_SAFE_NO_PAD.decode(&user))
                    .map_err(|_| "ss:// 用户信息不是合法 base64".to_string())?;
                let s = String::from_utf8(decoded).map_err(|_| "ss:// 用户信息不是 UTF-8".to_string())?;
                let (m, p) = s.split_once(':').ok_or("ss:// 缺少 method:password")?;
                (m.to_string(), p.to_string())
            };
            cfg.insert("type".into(), json!("ss"));
            cfg.insert("server".into(), json!(server)); cfg.insert("port".into(), json!(port));
            cfg.insert("cipher".into(), json!(method)); cfg.insert("password".into(), json!(password));
            cfg.insert("udp".into(), json!(true));
            if let Some(plugin) = q(&u, "plugin") {
                let mut parts = plugin.split(';');
                if let Some(pname) = parts.next() {
                    cfg.insert("plugin".into(), json!(pname));
                    let opts: serde_json::Map<String, Value> = parts.filter_map(|kv| {
                        kv.split_once('=').map(|(k, v)| (k.to_string(), json!(v)))
                    }).collect();
                    if !opts.is_empty() { cfg.insert("plugin-opts".into(), Value::Object(opts)); }
                }
            }
            "ss"
        }
        "vmess" => {
            let payload = text.trim_start_matches("vmess://");
            let decoded = STANDARD.decode(payload.trim())
                .map_err(|_| "vmess:// 不是合法 base64".to_string())?;
            let v: Value = serde_json::from_slice(&decoded).map_err(|e| format!("vmess JSON 错误: {e}"))?;
            let get = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            cfg.insert("type".into(), json!("vmess"));
            cfg.insert("server".into(), json!(get("add")));
            cfg.insert("port".into(), json!(get("port").parse::<u16>().unwrap_or(443)));
            cfg.insert("uuid".into(), json!(get("id")));
            cfg.insert("alterId".into(), json!(get("aid").parse::<u32>().unwrap_or(0)));
            cfg.insert("cipher".into(), json!(if get("scy").is_empty() { "auto".into() } else { get("scy") }));
            cfg.insert("udp".into(), json!(true));
            if get("tls") == "tls" { cfg.insert("tls".into(), json!(true));
                cfg.insert("servername".into(), json!(get("sni"))); }
            match get("net").as_str() {
                "ws" => { cfg.insert("network".into(), json!("ws"));
                    cfg.insert("ws-opts".into(), json!({"path": get("path"), "headers": {"Host": get("host")}})); }
                "grpc" => { cfg.insert("network".into(), json!("grpc"));
                    cfg.insert("grpc-opts".into(), json!({"grpc-service-name": get("path")})); }
                _ => {}
            }
            return Ok(ProxyNode { id: new_id("px"), name: if get("ps").is_empty() { name } else { get("ps") },
                kind: "vmess".into(), config: cfg, enabled: true, source: "manual".into() });
        }
        "socks5" | "socks" => {
            let (server, port) = host_port(&u)?;
            cfg.insert("type".into(), json!("socks5"));
            cfg.insert("server".into(), json!(server)); cfg.insert("port".into(), json!(port));
            cfg.insert("udp".into(), json!(true));
            if !u.username().is_empty() { cfg.insert("username".into(), json!(urlencoding_decode(u.username()))); }
            if let Some(p) = u.password() { cfg.insert("password".into(), json!(urlencoding_decode(p))); }
            "socks5"
        }
        "http" | "https" => {
            let (server, port) = host_port(&u)?;
            cfg.insert("type".into(), json!("http"));
            cfg.insert("server".into(), json!(server)); cfg.insert("port".into(), json!(port));
            if u.scheme() == "https" { cfg.insert("tls".into(), json!(true)); }
            if !u.username().is_empty() { cfg.insert("username".into(), json!(urlencoding_decode(u.username()))); }
            if let Some(p) = u.password() { cfg.insert("password".into(), json!(urlencoding_decode(p))); }
            "http"
        }
        other => return Err(format!("不支持的节点链接协议: {other}://")),
    };
    Ok(ProxyNode { id: new_id("px"), name, kind: kind.into(), config: cfg, enabled: true, source: "manual".into() })
}

/// Parse a mixed subscription body (tsubasa + proxy links, optionally base64).
pub fn parse_mixed_subscription(body: &str) -> (Vec<TsubasaNode>, Vec<ProxyNode>, Vec<String>) {
    let trimmed = body.trim();
    let text = if trimmed.contains("://") { trimmed.to_string() } else {
        let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        STANDARD.decode(&compact).or_else(|_| URL_SAFE_NO_PAD.decode(&compact))
            .ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_else(|| trimmed.to_string())
    };
    let (mut t, mut p, mut errs) = (Vec::new(), Vec::new(), Vec::new());
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        if line.starts_with("tsubasa://") {
            match parse_tsubasa_uri(line) { Ok(n) => t.push(n), Err(e) => errs.push(e) }
        } else if line.contains("://") {
            match parse_proxy_uri(line) { Ok(n) => p.push(n), Err(e) => errs.push(e) }
        }
    }
    (t, p, errs)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn official_link_roundtrip() {
        let n = parse_tsubasa_uri("tsubasa://p%40ss@main.example:15300?obfs=tls&ip=10.9.0.2/24#Main").unwrap();
        assert_eq!(n.password, "p@ss"); assert_eq!(n.server, "main.example:15300");
        assert!(n.obfs); assert_eq!(n.ip, "10.9.0.2/24");
        let n2 = parse_tsubasa_uri(&tsubasa_uri(&n)).unwrap();
        assert_eq!(n.dedupe_key(), n2.dedupe_key());
    }
    #[test]
    fn obfs_quic_and_hop_range_compat() {
        let n = parse_tsubasa_uri(
            "tsubasa://pw@203.0.113.8:15300?obfs=quic&hop=15000-15999#HK").unwrap();
        assert_eq!(n.look, "quic");
        assert_eq!(n.sni, ""); // auto: yamabiko chooses
        assert!(!n.obfs);
        assert_eq!(n.advanced.hop, None);
        assert_eq!(n.advanced.extra.get("hop-ports").map(|s| s.as_str()),
            Some("15000-15999"));
    }
    #[test]
    fn tsuxray_extensions() {
        let n = parse_tsubasa_uri("tsubasa://pw@s.example:15300?x-transport=auto&look=quic&sni=www.bing.com&paths=6&x-fec-target=0.0005#HK").unwrap();
        assert_eq!(n.transport, "auto"); assert_eq!(n.look, "quic");
        assert_eq!(n.advanced.paths, Some(6)); assert_eq!(n.advanced.fec_target, Some(0.0005));
    }
    #[test]
    fn look_validation() {
        // Empty/auto sni: yamabiko 313.33+ chooses the look site.
        let n = parse_tsubasa_uri("tsubasa://pw@s:1?look=quic#x").unwrap();
        assert_eq!(n.sni, "");
        assert!(!tsubasa_uri(&n).contains("sni="));
        let n = parse_tsubasa_uri("tsubasa://pw@s:1?look=tls&transport=tcp&sni=auto#x").unwrap();
        assert_eq!(n.sni, "");
        assert!(!tsubasa_uri(&n).contains("sni="));
        let n = parse_tsubasa_uri("tsubasa://pw@s:1?look=quic&sni=AUTO#x").unwrap();
        assert_eq!(n.sni, "");
        // SNI hostnames canonicalise to lowercase, and re-import
        // dedupes case/auto variants instead of duplicating.
        let n = parse_tsubasa_uri("tsubasa://pw@s:1?look=quic&sni=WWW.BING.COM#x").unwrap();
        assert_eq!(n.sni, "www.bing.com");
        let mut st = AppState::default();
        assert_eq!(import_tsubasa_nodes(&mut st, vec![n], "manual"), (1, 0));
        let n = parse_tsubasa_uri("tsubasa://pw@s:1?look=quic&sni=Www.Bing.Com#x").unwrap();
        assert_eq!(import_tsubasa_nodes(&mut st, vec![n], "manual"), (0, 1));
        assert_eq!(st.tsubasa_nodes.len(), 1);
        // Stored pre-normalisation "AUTO" dedupes against auto.
        st.tsubasa_nodes[0].sni = "AUTO".into();
        let n = parse_tsubasa_uri("tsubasa://pw@s:1?look=quic#x").unwrap();
        assert_eq!(import_tsubasa_nodes(&mut st, vec![n], "manual"), (0, 1));
        assert_eq!(st.tsubasa_nodes.len(), 1);
        assert!(parse_tsubasa_uri("tsubasa://pw@s:1?look=quic&sni=a.com&obfs=tls#x").is_err());
        assert!(parse_tsubasa_uri("tsubasa://pw@s:1?transport=tcp&look=quic&sni=a.com#x").is_err());
        assert!(parse_tsubasa_uri("tsubasa://pw@s:1?transport=tcp&via=chain#x").is_err());
    }
    #[test]
    fn ipv6_server() {
        let n = parse_tsubasa_uri("tsubasa://pw@[2001:db8::1]:15300#v6").unwrap();
        assert_eq!(n.server, "[2001:db8::1]:15300");
    }
    #[test]
    fn subscription_base64_and_dedupe() {
        let body = STANDARD.encode("tsubasa://pw@a.example:15300#A\ntsubasa://pw@b.example:15300#B\n");
        let nodes = parse_tsubasa_subscription(&body).unwrap();
        assert_eq!(nodes.len(), 2);
        let mut st = AppState::default();
        assert_eq!(import_tsubasa_nodes(&mut st, nodes.clone(), "manual"), (2, 0));
        assert_eq!(import_tsubasa_nodes(&mut st, nodes, "manual"), (0, 2));
        assert_eq!(st.tsubasa_nodes.len(), 2);
    }
    #[test]
    fn proxy_links() {
        let v = parse_proxy_uri("vless://11111111-2222-3333-4444-555555555555@s.example:443?security=reality&sni=www.microsoft.com&pbk=KEY&sid=ab&flow=xtls-rprx-vision&type=tcp#V").unwrap();
        assert_eq!(v.config["type"], "vless"); assert_eq!(v.config["reality-opts"]["public-key"], "KEY");
        let ss = parse_proxy_uri(&format!("ss://{}@s.example:8388#SS",
            STANDARD.encode("aes-256-gcm:secret"))).unwrap();
        assert_eq!(ss.config["cipher"], "aes-256-gcm"); assert_eq!(ss.config["password"], "secret");
        let tr = parse_proxy_uri("trojan://pw@s.example:443?sni=s.example#T").unwrap();
        assert_eq!(tr.config["type"], "trojan");
    }
    #[test]
    fn import_matches_only_same_source() {
        let mut st = AppState::default();
        let manual = parse_tsubasa_uri(
            "tsubasa://pw@a.example:15300#HK").unwrap();
        assert_eq!(import_tsubasa_nodes(&mut st, vec![manual], "manual"), (1, 0));
        st.tsubasa_nodes[0].enabled = false;
        // Same server/password from a subscription must not overwrite
        // the manual node; it is added alongside, renamed to avoid
        // the disabled manual node's name.
        let sub = parse_tsubasa_uri(
            "tsubasa://pw@a.example:15300#HK").unwrap();
        assert_eq!(import_tsubasa_nodes(&mut st, vec![sub], "sub-1"), (1, 0));
        assert_eq!(st.tsubasa_nodes.len(), 2);
        assert_eq!(st.tsubasa_nodes[0].source, "manual");
        assert_eq!(st.tsubasa_nodes[0].name, "HK");
        assert!(!st.tsubasa_nodes[0].enabled);
        assert_eq!(st.tsubasa_nodes[1].source, "sub-1");
        assert_eq!(st.tsubasa_nodes[1].name, "HK (2)");
        // Same source again: updates in place, name stays.
        let sub2 = parse_tsubasa_uri(
            "tsubasa://pw@a.example:15300#HK").unwrap();
        assert_eq!(import_tsubasa_nodes(&mut st, vec![sub2], "sub-1"), (0, 1));
        assert_eq!(st.tsubasa_nodes.len(), 2);
        assert_eq!(st.tsubasa_nodes[1].name, "HK (2)");
    }
    #[test]
    fn import_avoids_disabled_names() {
        let mut st = AppState::default();
        // Disabled tsubasa and proxy nodes still reserve their names.
        let mut disabled = parse_tsubasa_uri(
            "tsubasa://pw@a.example:15300#HK").unwrap();
        disabled.enabled = false;
        st.tsubasa_nodes.push(disabled);
        st.proxy_nodes.push(ProxyNode { id: "px1".into(), name: "JP".into(),
            kind: "ss".into(), config: JsonMap::new(), enabled: false,
            source: "manual".into() });
        let hk = parse_tsubasa_uri("tsubasa://pw@b.example:15300#HK").unwrap();
        let jp = parse_tsubasa_uri("tsubasa://pw@c.example:15300#JP").unwrap();
        assert_eq!(import_tsubasa_nodes(&mut st, vec![hk, jp], "manual"), (2, 0));
        assert_eq!(st.tsubasa_nodes[1].name, "HK (2)");
        assert_eq!(st.tsubasa_nodes[2].name, "JP (2)");
        // Update-in-place rename also avoids a disabled node's name.
        let renamed = parse_tsubasa_uri(
            "tsubasa://pw@b.example:15300#JP").unwrap();
        assert_eq!(import_tsubasa_nodes(&mut st, vec![renamed], "manual"), (0, 1));
        assert_eq!(st.tsubasa_nodes[1].name, "JP (3)");
    }
}
