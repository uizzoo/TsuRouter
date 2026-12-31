use crate::model::AppState;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

/// Older versions accepted values the new validation rejects (paths>8,
/// fec.gen>256, keepalive "1h", port base that only fit the old 3-port
/// stride). Clamp on load so one legacy field cannot freeze every
/// subsequent panel write.
fn sanitize_legacy(state: &mut AppState) {
    sanitize_legacy_mode(state, true);
}

/// `repair_manual=false` defers the manual-section repairs (see
/// Store::update): whether they run is decided by the state *after*
/// the pending mutation, not the state that happened to be on disk.
fn sanitize_legacy_mode(state: &mut AppState, repair_manual: bool) {
    for n in &mut state.tsubasa_nodes {
        // Disabled draft: validation exempts its advanced values,
        // so repair must not silently rewrite the draft either.
        if !n.enabled { continue; }
        let a = &mut n.advanced;
        if let Some(p) = a.paths { a.paths = Some(p.clamp(1, 8)); }
        if let Some(g) = a.fec_gen { a.fec_gen = Some(g.clamp(1, 256)); }
        if let Some(m) = a.fec_min { a.fec_min = Some(m.min(64).min(a.fec_gen.unwrap_or(64))); }
        if let Some(t) = a.fec_target {
            if !(t > 0.0 && t < 1.0) { a.fec_target = Some(0.001); }
        }
        if let Some(k) = &a.keepalive {
            if crate::tsubasa::validate_keepalive(k).is_err() {
                a.keepalive = Some("15s".into());
            } else {
                a.keepalive = Some(k.trim().to_string());
            }
        }
    }
    let st = &mut state.settings;
    st.adaptive_idle_paths = st.adaptive_idle_paths.clamp(1, 8);
    if st.adaptive_busy_paths > 8 { st.adaptive_busy_paths = 8; }
    // busy=1 can never satisfy idle<busy (idle is at least 1), so it
    // would fail validation forever. Raise it to the smallest usable
    // busy value instead of silently dropping the cap to 0 (=node paths).
    if st.adaptive_busy_paths == 1 { st.adaptive_busy_paths = 2; }
    if st.adaptive_busy_paths > 0 && st.adaptive_idle_paths >= st.adaptive_busy_paths {
        st.adaptive_idle_paths = st.adaptive_busy_paths.saturating_sub(1).max(1);
    }
    st.adaptive_idle_mins = st.adaptive_idle_mins.clamp(1, 1440);
    st.adaptive_busy_secs = st.adaptive_busy_secs.clamp(1, 3600);
    st.adaptive_cooldown_secs = st.adaptive_cooldown_secs.min(86400);
    if st.adaptive_busy_kbps == 0 { st.adaptive_busy_kbps = 256; }
    st.adaptive_busy_kbps = st.adaptive_busy_kbps.min(10_000_000);
    if st.adaptive_busy_conns == 0 { st.adaptive_busy_conns = 4; }
    st.adaptive_busy_conns = st.adaptive_busy_conns.min(1_000_000);
    if st.adaptive_path_kbps == 0 { st.adaptive_path_kbps = 512; }
    st.adaptive_path_kbps = st.adaptive_path_kbps.min(1_000_000);
    // Pre-tier state: derive every tier from the saved 2-path
    // threshold at the original ratios, then persist on next save.
    // A malformed/hand-edited tier list is repaired the same way
    // rather than freezing every panel write.
    if !crate::model::valid_adaptive_path_tiers_kbps(
        &st.adaptive_path_tiers_kbps) {
        st.adaptive_path_tiers_kbps =
            crate::model::derive_adaptive_path_tiers_kbps(
                st.adaptive_path_kbps);
    }
    st.adaptive_path_kbps = st.adaptive_path_tiers_kbps[0].min(1_000_000);
    st.yamabiko_idle_sleep_mins = st.yamabiko_idle_sleep_mins.min(1440);
    // 0 = unlimited is a deliberate setting; only clamp above the cap.
    st.yamabiko_threads = st.yamabiko_threads.min(64);
    if !["rule", "global", "direct"].contains(&st.mode.as_str()) {
        st.mode = "rule".into();
    }
    if !["mixed", "system", "gvisor"].contains(&st.tun_stack.as_str()) {
        st.tun_stack = "mixed".into();
    }
    if !["debug", "info", "warning", "error", "silent"].contains(&st.log_level.as_str()) {
        st.log_level = "info".into();
    }
    if st.tun_device.is_empty() || st.tun_device.len() > 15
        || !st.tun_device.chars().all(|c| c.is_ascii_alphanumeric()
            || matches!(c, '-' | '_' | '.')) {
        st.tun_device = "tsurouter0".into();
    }
    st.lan_cidrs.retain(|c| valid_cidr(c));
    let controller_port = match st.concord_controller.parse::<std::net::SocketAddr>() {
        Ok(a) if a.port() != 0 => a.port(),
        _ => {
            st.concord_controller = "0.0.0.0:19090".into();
            19090
        }
    };
    let enabled = state.tsubasa_nodes.iter().filter(|n| n.enabled).count() as u32;
    let range_conflicts = |base: u16| -> bool {
        if base == 0 { return true; }
        if enabled == 0 { return false; }
        let lo = base as u32;
        let hi = lo + enabled * 4 - 1;
        hi > 65535
            || (lo..=hi).contains(&(controller_port as u32))
            || (st.mixed_port != 0 && (lo..=hi).contains(&(st.mixed_port as u32)))
    };
    if range_conflicts(st.yamabiko_port_base) && !range_conflicts(21000) {
        st.yamabiko_port_base = 21000;
    }
    repair_legacy_refs(state, repair_manual);
}

/// Repair (not just clamp) legacy combinations current validation
/// rejects, so an old state.json cannot freeze every panel write:
/// look without sni, look/obfs/via conflicts, duplicate names,
/// dangling group/rule/provider references, unusable enabled
/// nodes, broken DNS fields. Repairs are conservative (disable
/// unusable nodes, drop dangling
/// references) and idempotent. Manual-section repairs only run
/// when no profile is active (dormant manual config is untouched
/// while a YAML profile renders).
fn repair_legacy_refs(state: &mut AppState, repair_manual: bool) {
    for n in &mut state.tsubasa_nodes {
        // Disabled draft: leave transport/look/obfs/via exactly as
        // saved; they are judged (and can be fixed) on enable.
        if !n.enabled { continue; }
        if !["udp", "tcp", "faketcp", "faketcp-auto", "auto"]
            .contains(&n.transport.to_lowercase().as_str()) {
            n.transport = "udp".into();
        } else {
            n.transport = n.transport.to_lowercase();
        }
        n.look = n.look.to_lowercase();
        if !["", "quic", "tls"].contains(&n.look.as_str()) { n.look.clear(); }
        // Empty sni is valid now (yamabiko chooses); "auto" is
        // normalised to empty so render omits look-name.
        crate::tsubasa::normalize_sni(&mut n.sni);
        if !n.look.is_empty() && n.obfs {
            n.obfs = false; n.obfs_prefix.clear();
        }
        if !["", "none", "tls"].contains(&n.obfs_prefix.to_lowercase().as_str()) {
            n.obfs_prefix.clear(); n.obfs = false;
        }
        if n.look == "quic"
            && !["udp", "faketcp-auto", "auto"].contains(&n.transport.as_str()) {
            n.transport = "udp".into();
        }
        if n.look == "tls"
            && !["tcp", "faketcp", "auto"].contains(&n.transport.as_str()) {
            n.transport = "tcp".into();
        }
        if !n.via.is_empty() && n.transport == "tcp" {
            n.transport = "udp".into();
        }
        let has_raw = n.advanced.raw_toml.as_deref()
            .map(|r| !r.trim().is_empty()).unwrap_or(false);
        if n.enabled && ((n.password.is_empty() && !has_raw)
            || !crate::model::valid_host_port(&n.server)) {
            n.enabled = false;
        }
    }
    if !repair_manual || state.active_profile_id.is_some() { return; }
    repair_manual_refs(state);
}

/// Manual-section repairs only (DNS, names, groups, subscriptions,
/// dangling references). Split out so Store::update can run them
/// after a mutation that deactivates a profile, without also
/// re-repairing tsubasa nodes the mutation itself just edited.
fn repair_manual_refs(state: &mut AppState) {
    // DNS fields.
    let dns = &mut state.dns;
    if dns.enable {
        if !["fake-ip", "redir-host"].contains(&dns.enhanced_mode.to_lowercase().as_str()) {
            dns.enhanced_mode = "fake-ip".into();
        }
        if dns.enhanced_mode.eq_ignore_ascii_case("fake-ip")
            && !valid_cidr(&dns.fake_ip_range) {
            dns.fake_ip_range = "198.18.0.1/16".into();
        }
        if !valid_dns_listen(&dns.listen) { dns.listen = "0.0.0.0:1053".into(); }
        if dns.respect_rules && dns.default_nameserver.is_empty() {
            dns.default_nameserver = vec!["223.5.5.5".into(), "119.29.29.29".into()];
        }
    }
    // Duplicate outbound names: first wins references, later renamed.
    let mut seen = std::collections::HashSet::new();
    let mut dedupe = |name: &mut String| {
        if name.trim().is_empty() { *name = "未命名".into(); }
        if seen.insert(name.clone()) { return; }
        let base = name.clone();
        let mut i = 2;
        loop {
            let cand = format!("{base} ({i})");
            if seen.insert(cand.clone()) { *name = cand; return; }
            i += 1;
        }
    };
    // Old-name occurrence counts, for reference sync below: a
    // rename may only take references with it when the old name
    // was unique (duplicates keep references on the first holder).
    let mut old_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for name in state.tsubasa_nodes.iter().map(|n| &n.name)
        .chain(state.proxy_nodes.iter().map(|n| &n.name))
        .chain(state.groups.iter().map(|g| &g.name)) {
        *old_counts.entry(name.clone()).or_default() += 1;
    }
    for n in &mut state.tsubasa_nodes { dedupe(&mut n.name); }
    for n in &mut state.proxy_nodes { dedupe(&mut n.name); }
    let mut group_renames: Vec<(String, String)> = Vec::new();
    for g in &mut state.groups {
        let old = g.name.clone();
        // Normalize commas BEFORE dedupe: "A,B" -> "A B" can
        // collide with an existing "A B" (or a generated
        // "A B (2)"), and dedupe must see the final shape or the
        // repair itself creates a duplicate. One pass converges:
        // normalized names have no commas and dedupe suffixes
        // introduce none.
        if g.name.contains(',') { g.name = g.name.replace(',', " "); }
        dedupe(&mut g.name);
        if g.name != old { group_renames.push((old, g.name.clone())); }
        if !["select", "url-test", "fallback", "load-balance", "smart"]
            .contains(&g.kind.to_lowercase().as_str()) {
            g.kind = "select".into();
        }
    }
    // Member/selected/inject references follow a unique rename
    // (rule targets cannot contain the comma form, and a dedupe
    // rename implies the old name was not unique). Apply the map
    // simultaneously on original values: sequential renames chain
    // ("A,B"->"A B (2)" then the pre-existing "A B (2)" group's
    // rename would steal the just-synced reference).
    let group_rename_map: std::collections::HashMap<&str, &str> =
        group_renames.iter()
            .filter(|(old, _)| !old.trim().is_empty()
                && old_counts.get(old).copied().unwrap_or(0) == 1)
            .map(|(old, new)| (old.as_str(), new.as_str())).collect();
    if !group_rename_map.is_empty() {
        for g in &mut state.groups {
            for m in &mut g.members {
                if let Some(new) = group_rename_map.get(m.as_str()) {
                    *m = new.to_string();
                }
            }
            if let Some(sel) = &g.selected {
                if let Some(new) = group_rename_map.get(sel.as_str()) {
                    g.selected = Some(new.to_string());
                }
            }
        }
        for n in &mut state.tsubasa_nodes {
            for x in &mut n.inject_groups {
                if let Some(new) = group_rename_map.get(x.as_str()) {
                    *x = new.to_string();
                }
            }
        }
    }
    // Unusable enabled proxy nodes: disable rather than freeze.
    for n in &mut state.proxy_nodes {
        if !n.enabled { continue; }
        let ty = n.config.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let builtin = ["direct", "reject", "dns", "pass", "compatible"]
            .contains(&ty.to_lowercase().as_str());
        let server_ok = n.config.get("server").and_then(|v| v.as_str())
            .map(|v| !v.trim().is_empty()).unwrap_or(false);
        let port_ok = n.config.get("port").and_then(|v| v.as_u64())
            .map(|p| (1..=65535).contains(&p)).unwrap_or(false);
        if ty.is_empty() || (!builtin && (!server_ok || !port_ok)) {
            n.enabled = false;
        }
    }
    // Subscription name / provider-file collisions: rename later ones.
    let mut sub_old_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for sub in &state.subscriptions {
        *sub_old_counts.entry(sub.name.clone()).or_default() += 1;
    }
    let mut sub_seen = std::collections::HashSet::new();
    let mut file_seen = std::collections::HashSet::new();
    let mut sub_renames: Vec<(String, String)> = Vec::new();
    for sub in &mut state.subscriptions {
        let old = sub.name.clone();
        if sub.name.trim().is_empty() { sub.name = "订阅".into(); }
        let base = sub.name.clone();
        let mut i = 2;
        while !sub_seen.insert(sub.name.clone())
            || (sub.enabled && sub.kind.eq_ignore_ascii_case("concord")
                && !file_seen.insert(crate::concord::sanitize(&sub.name))) {
            sub.name = format!("{base} ({i})"); i += 1;
        }
        if sub.name != old { sub_renames.push((old, sub.name.clone())); }
        if sub.enabled && !["concord", "tsubasa"]
            .contains(&sub.kind.to_lowercase().as_str()) {
            sub.enabled = false;
        }
    }
    // provider:<name> group references follow a rename when the
    // old name was unique (e.g. a sanitized-file collision rename);
    // with duplicate old names the first holder keeps references.
    let sub_rename_map: std::collections::HashMap<String, String> =
        sub_renames.iter()
            .filter(|(old, _)| sub_old_counts.get(old).copied().unwrap_or(0) == 1)
            .map(|(old, new)| (format!("provider:{old}"),
                               format!("provider:{new}"))).collect();
    if !sub_rename_map.is_empty() {
        for g in &mut state.groups {
            for m in &mut g.members {
                if let Some(new) = sub_rename_map.get(m.as_str()) {
                    *m = new.clone();
                }
            }
        }
    }
    // Dangling group members / selected / rule targets.
    let names: std::collections::HashSet<String> = state.tsubasa_nodes.iter()
        .map(|n| n.name.clone())
        .chain(state.proxy_nodes.iter().map(|n| n.name.clone()))
        .chain(state.groups.iter().map(|g| g.name.clone()))
        .chain(crate::model::BUILTIN_OUTBOUNDS.iter().map(|s| s.to_string()))
        .collect();
    let providers: std::collections::HashSet<String> = state.subscriptions.iter()
        .filter(|s| s.kind.eq_ignore_ascii_case("concord"))
        .map(|s| format!("provider:{}", s.name)).collect();
    for g in &mut state.groups {
        let gname = g.name.clone();
        g.members.retain(|m| m != &gname
            && (names.contains(m) || providers.contains(m)));
        if g.selected.as_ref().map(|sel| !names.contains(sel)).unwrap_or(false) {
            g.selected = None;
        }
    }
    let has_provider = state.subscriptions.iter()
        .any(|s| s.enabled && s.kind.eq_ignore_ascii_case("concord"));
    if !has_provider {
        state.rules.retain(|r| {
            crate::model::rule_target(r)
                .map(|t| names.contains(t)).unwrap_or(true)
        });
    }
}

/// Same shapes validate() accepts: "IP:port" and the mihomo-style
/// ":port" (bind all). Repair must not rewrite the latter.
fn valid_dns_listen(s: &str) -> bool {
    s.parse::<std::net::SocketAddr>().map(|a| a.port() != 0).unwrap_or(false)
        || s.strip_prefix(':').and_then(|p| p.parse::<u16>().ok())
            .map(|p| p != 0).unwrap_or(false)
}

fn valid_cidr(s: &str) -> bool {
    let Some((ip, prefix)) = s.split_once('/') else { return false };
    let Ok(addr) = ip.parse::<std::net::IpAddr>() else { return false };
    let Ok(prefix) = prefix.parse::<u32>() else { return false };
    prefix <= if addr.is_ipv6() { 128 } else { 32 }
}

fn enum_is_store(value: &str, allowed: &[&str]) -> bool {
    allowed.iter().any(|a| value.trim().eq_ignore_ascii_case(a))
}

/// Collect *all* validation errors as stable keys, mirroring
/// AppState::validate (which returns only the first error as a
/// String). The grandfather rule compares error sets: a write may
/// save when the post-mutation set is a subset of the pre-existing
/// set, so fixing one of several legacy errors (which merely
/// reveals the next) is not rejected, while introducing any new
/// error is. Keys use entity ids where possible so a rename does
/// not manufacture a "new" error. validate() stays authoritative
/// for the error message and for success.
fn collect_validation_errors(state: &AppState)
    -> std::collections::HashSet<String>
{
    let mut errs = std::collections::HashSet::new();
    let profile_active = state.active_profile_id.is_some();
    if let Some(id) = &state.active_profile_id {
        if !state.profiles.iter().any(|p| &p.id == id) {
            errs.insert("active-profile-missing".into());
        }
    }
    let st = &state.settings;
    let controller_port = if profile_active { 0 } else {
        match st.concord_controller.parse::<std::net::SocketAddr>() {
            Ok(a) if a.port() != 0 => a.port(),
            _ => { errs.insert(format!("controller:{}", st.concord_controller)); 0 }
        }
    };
    if !(1..=8).contains(&st.adaptive_idle_paths) || st.adaptive_busy_paths > 8 {
        errs.insert("adaptive-paths-range".into());
    }
    if st.adaptive_busy_paths > 0 && st.adaptive_idle_paths >= st.adaptive_busy_paths {
        errs.insert("adaptive-idle-lt-busy".into());
    }
    if st.adaptive_idle_mins == 0 || st.adaptive_idle_mins > 1440
        || st.adaptive_busy_secs == 0 || st.adaptive_busy_secs > 3600
        || st.adaptive_cooldown_secs > 86400
        || st.adaptive_busy_kbps == 0 || st.adaptive_busy_conns == 0
        || st.adaptive_path_kbps == 0 || st.adaptive_path_kbps > 1_000_000 {
        errs.insert("adaptive-params".into());
    }
    if !st.adaptive_path_tiers_kbps.is_empty()
        && !crate::model::valid_adaptive_path_tiers_kbps(
            &st.adaptive_path_tiers_kbps) {
        errs.insert("adaptive-path-tiers".into());
    }
    if st.yamabiko_idle_sleep_mins > 1440 { errs.insert("idle-sleep".into()); }
    if st.yamabiko_threads > 64 { errs.insert("threads".into()); }
    if !profile_active {
        if !enum_is_store(&st.mode, &["rule", "global", "direct"]) {
            errs.insert(format!("mode:{}", st.mode));
        }
        if !enum_is_store(&st.tun_stack, &["mixed", "system", "gvisor"]) {
            errs.insert(format!("tun-stack:{}", st.tun_stack));
        }
        if !enum_is_store(&st.log_level,
                          &["debug", "info", "warning", "error", "silent"]) {
            errs.insert(format!("log-level:{}", st.log_level));
        }
        if st.tun_device.is_empty() || st.tun_device.len() > 15
            || !st.tun_device.chars().all(|c| c.is_ascii_alphanumeric()
                || matches!(c, '-' | '_' | '.')) {
            errs.insert(format!("tun-device:{}", st.tun_device));
        }
        for cidr in &st.lan_cidrs {
            if !valid_cidr(cidr) { errs.insert(format!("lan-cidr:{cidr}")); }
        }
        collect_manual_section_errors(state, &mut errs);
    }
    let enabled = state.tsubasa_nodes.iter().filter(|n| n.enabled).count() as u32;
    if st.yamabiko_port_base == 0 { errs.insert("port-base-zero".into()); }
    if enabled > 0 && st.yamabiko_port_base != 0 {
        let lo = st.yamabiko_port_base as u32;
        let hi = lo + enabled * 4 - 1;
        if hi > 65535 { errs.insert("port-range".into()); }
        if !profile_active {
            for (what, port) in [("controller", controller_port),
                                 ("mixed", st.mixed_port)] {
                if port != 0 && (lo..=hi).contains(&(port as u32)) {
                    errs.insert(format!("port-conflict:{what}"));
                }
            }
        }
    }
    for n in &state.tsubasa_nodes {
        if !n.enabled { continue; } // disabled draft exempt, as in validate
        let has_raw = n.advanced.raw_toml.as_deref()
            .map(|r| !r.trim().is_empty()).unwrap_or(false);
        if n.password.is_empty() && !has_raw {
            errs.insert(format!("tsu-password:{}", n.id));
        }
        if !crate::model::valid_host_port(&n.server) {
            errs.insert(format!("tsu-server:{}:{}", n.id, n.server));
        }
        if !enum_is_store(&n.transport,
                          &["udp", "tcp", "faketcp", "faketcp-auto", "auto"]) {
            errs.insert(format!("tsu-transport:{}:{}", n.id, n.transport));
        }
        if !enum_is_store(&n.look, &["", "quic", "tls"]) {
            errs.insert(format!("tsu-look:{}:{}", n.id, n.look));
        }
        if crate::tsubasa::validate_tsubasa_node(n).is_err() {
            errs.insert(format!("tsu-combo:{}", n.id));
        }
        let a = &n.advanced;
        if let Some(p) = a.paths {
            if !(1..=8).contains(&p) { errs.insert(format!("tsu-paths:{}", n.id)); }
        }
        if let Some(t) = a.fec_target {
            if !(t > 0.0 && t < 1.0) { errs.insert(format!("tsu-fec-target:{}", n.id)); }
        }
        if let Some(g) = a.fec_gen {
            if !(1..=256).contains(&g) { errs.insert(format!("tsu-fec-gen:{}", n.id)); }
        }
        if let Some(m) = a.fec_min {
            if m > 64 { errs.insert(format!("tsu-fec-min:{}", n.id)); }
        }
        if let (Some(m), Some(g)) = (a.fec_min, a.fec_gen) {
            if m > g { errs.insert(format!("tsu-fec-min-gt-gen:{}", n.id)); }
        }
        if let Some(k) = &a.keepalive {
            let k = k.trim();
            let secs = k.strip_suffix('s').and_then(|v| v.parse::<u64>().ok())
                .or_else(|| k.strip_suffix('m')
                    .and_then(|v| v.parse::<u64>().ok())
                    .and_then(|v| v.checked_mul(60)));
            if !matches!(secs, Some(1..=600)) {
                errs.insert(format!("tsu-keepalive:{}", n.id));
            }
        }
    }
    if profile_active {
        for n in &state.tsubasa_nodes {
            if n.name.trim().is_empty() {
                errs.insert(format!("name-empty:tsu:{}", n.id));
            }
        }
    } else {
        let mut seen = std::collections::HashSet::new();
        for (kind, id, name) in state.tsubasa_nodes.iter()
                .map(|n| ("tsu", &n.id, &n.name))
            .chain(state.proxy_nodes.iter().map(|n| ("proxy", &n.id, &n.name)))
            .chain(state.groups.iter().map(|g| ("group", &g.id, &g.name))) {
            if name.trim().is_empty() {
                errs.insert(format!("name-empty:{kind}:{id}"));
            }
            if crate::model::BUILTIN_OUTBOUNDS.contains(&name.as_str()) {
                errs.insert(format!("name-reserved:{name}"));
            }
            if !seen.insert(name.clone()) {
                errs.insert(format!("name-duplicate:{name}"));
            }
        }
        let names: std::collections::HashSet<String> = state.tsubasa_nodes.iter()
            .map(|n| n.name.clone())
            .chain(state.proxy_nodes.iter().map(|n| n.name.clone()))
            .chain(state.groups.iter().map(|g| g.name.clone()))
            .chain(crate::model::BUILTIN_OUTBOUNDS.iter().map(|s| s.to_string()))
            .collect();
        for g in &state.groups {
            if g.name.contains(',') { errs.insert(format!("group-comma:{}", g.id)); }
            if !enum_is_store(&g.kind,
                              &["select", "url-test", "fallback",
                                "load-balance", "smart"]) {
                errs.insert(format!("group-kind:{}", g.id));
            }
            for m in &g.members {
                if let Some(p) = m.strip_prefix("provider:") {
                    if !state.subscriptions.iter()
                        .any(|s| enum_is_store(&s.kind, &["concord"])
                             && s.name == p) {
                        errs.insert(format!("group-provider:{}:{m}", g.id));
                    }
                    continue;
                }
                if !names.contains(m) {
                    errs.insert(format!("group-member:{}:{m}", g.id));
                }
                if m == &g.name { errs.insert(format!("group-self:{}", g.id)); }
            }
        }
        let has_provider = state.subscriptions.iter()
            .any(|s| s.enabled && enum_is_store(&s.kind, &["concord"]));
        for r in &state.rules {
            if r.trim().is_empty() || !r.contains(',') {
                errs.insert(format!("rule-format:{r}"));
                continue;
            }
            if let Some(target) = crate::model::rule_target(r) {
                if !names.contains(target) && !has_provider {
                    errs.insert(format!("rule-target:{r}"));
                }
            }
        }
    }
    for p in &state.profiles {
        if p.name.trim().is_empty() {
            errs.insert(format!("profile-name-empty:{}", p.id));
        }
        if p.content.len() > 8 * 1024 * 1024 {
            errs.insert(format!("profile-too-large:{}", p.id));
        }
    }
    errs
}

/// DNS / subscriptions / enabled proxy nodes (manual mode only),
/// mirroring validate_manual_sections in model.rs.
fn collect_manual_section_errors(state: &AppState,
                                 errs: &mut std::collections::HashSet<String>)
{
    let dns = &state.dns;
    if dns.enable {
        if !enum_is_store(&dns.enhanced_mode, &["fake-ip", "redir-host"]) {
            errs.insert(format!("dns-enhanced-mode:{}", dns.enhanced_mode));
        }
        if enum_is_store(&dns.enhanced_mode, &["fake-ip"])
            && !valid_cidr(&dns.fake_ip_range) {
            errs.insert(format!("dns-fake-ip-range:{}", dns.fake_ip_range));
        }
        if !valid_dns_listen(&dns.listen) {
            errs.insert(format!("dns-listen:{}", dns.listen));
        }
        if dns.respect_rules && dns.default_nameserver.is_empty() {
            errs.insert("dns-respect-rules".into());
        }
        for (what, list) in [("default-nameserver", &dns.default_nameserver),
                             ("nameserver", &dns.nameserver),
                             ("fallback", &dns.fallback)] {
            for entry in list {
                if entry.trim().is_empty()
                    || entry.contains(char::is_whitespace) {
                    errs.insert(format!("dns-entry:{what}:{entry}"));
                }
            }
        }
    }
    let mut sub_names = std::collections::HashSet::new();
    let mut provider_files = std::collections::HashSet::new();
    for sub in &state.subscriptions {
        if sub.name.trim().is_empty() {
            errs.insert(format!("sub-name-empty:{}", sub.id));
        }
        if !sub_names.insert(sub.name.clone()) {
            errs.insert(format!("sub-name-duplicate:{}", sub.name));
        }
        if sub.enabled {
            if !enum_is_store(&sub.kind, &["concord", "tsubasa"]) {
                errs.insert(format!("sub-kind:{}:{}", sub.id, sub.kind));
            }
            let url_ok = match sub.url.trim().split_once("://") {
                Some((scheme, _)) => scheme.eq_ignore_ascii_case("http")
                    || scheme.eq_ignore_ascii_case("https"),
                None => false,
            };
            if !url_ok { errs.insert(format!("sub-url:{}:{}", sub.id, sub.url)); }
            if enum_is_store(&sub.kind, &["concord"]) {
                let file = crate::concord::sanitize(&sub.name);
                if !provider_files.insert(file.clone()) {
                    errs.insert(format!("sub-provider-file:{file}"));
                }
            }
        }
    }
    for n in state.proxy_nodes.iter().filter(|n| n.enabled) {
        let ty = n.config.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if ty.is_empty() {
            errs.insert(format!("proxy-type:{}", n.id));
        } else if !enum_is_store(ty, &["direct", "reject", "dns", "pass",
                                       "compatible"]) {
            let server = n.config.get("server")
                .and_then(|v| v.as_str()).unwrap_or("");
            if server.trim().is_empty() {
                errs.insert(format!("proxy-server:{}", n.id));
            }
            let port_ok = n.config.get("port").and_then(|v| v.as_u64())
                .map(|p| (1..=65535).contains(&p)).unwrap_or(false);
            if !port_ok { errs.insert(format!("proxy-port:{}", n.id)); }
        }
    }
}

/// Fingerprint of the manual section, to tell a legacy-damage
/// repair (manual section untouched by the mutation) from a user
/// edit of the manual section itself (validated strictly).
fn manual_fingerprint(state: &AppState) -> String {
    let tsu_names: Vec<&str> = state.tsubasa_nodes.iter()
        .map(|n| n.name.as_str()).collect();
    serde_json::to_string(&(&state.dns, &state.groups, &state.rules,
                            &state.subscriptions, &state.proxy_nodes,
                            tsu_names)).unwrap_or_default()
}

/// Cross-process write lock via flock(2) on a persistent lockfile.
/// The previous O_EXCL + mtime-staleness scheme could steal a live
/// lock (holder descheduled >10s, or clock/mtime in the future making
/// a crashed holder's lock look fresh forever) and its Drop unlinked
/// whatever file sat at the path — possibly another process's fresh
/// lock. flock is released by the kernel on crash/exit, needs no
/// staleness heuristic, and the file is never unlinked (unlinking a
/// flock file lets a second process create a new inode and lock that
/// instead, defeating the lock).
struct SaveLock { _file: std::fs::File }
impl SaveLock {
    fn acquire(dir: &Path) -> Result<Self, String> {
        Self::acquire_timeout(dir, std::time::Duration::from_secs(3))
    }
    fn acquire_timeout(dir: &Path, timeout: std::time::Duration) -> Result<Self, String> {
        let path = dir.join("state.json.lock");
        let file = open_lockfile(dir, &path)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            extern "C" { fn flock(fd: i32, operation: i32) -> i32; }
            const LOCK_EX: i32 = 2;
            const LOCK_NB: i32 = 4;
            let deadline = std::time::Instant::now() + timeout;
            loop {
                if unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0 {
                    return Ok(Self { _file: file });
                }
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::WouldBlock {
                    return Err(format!("锁定 state.json 写锁失败: {err}"));
                }
                if std::time::Instant::now() >= deadline {
                    return Err("state.json 正被其他进程写入，请稍后重试".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        #[cfg(not(unix))]
        {
            let _ = timeout;
            Ok(Self { _file: file })
        }
    }
}

fn open_lockfile(dir: &Path, path: &Path) -> Result<std::fs::File, String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // The data dir itself is 0700; a permissive lockfile mode lets
        // both the service user and a root-run menu open it regardless
        // of who created it first (a root-created 0600 file would lock
        // the service out of its own state).
        opts.mode(0o666);
    }
    match opts.open(path) {
        Ok(f) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                // Repair a lockfile created by an older version (0600,
                // possibly root-owned) when we are able to: chmod if we
                // own it, chown to the data-dir owner if we are root.
                let _ = f.set_permissions(std::fs::Permissions::from_mode(0o666));
                if let (Ok(fm), Ok(dm)) = (f.metadata(), std::fs::metadata(dir)) {
                    if fm.uid() != dm.uid() || fm.gid() != dm.gid() {
                        let owner = format!("{}:{}", dm.uid(), dm.gid());
                        match std::process::Command::new("chown")
                            .arg(&owner).arg(path).status() {
                            Ok(st) if st.success() => {}
                            _ => eprintln!(
                                "warning: chown {} 为 {owner} 失败，服务用户可能无法写 state.json",
                                path.display()),
                        }
                    }
                }
            }
            Ok(f)
        }
        // Not writable (e.g. root-created 0644): flock(LOCK_EX) works
        // on a read-only fd, so fall back to that instead of failing.
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            std::fs::File::open(path)
                .map_err(|e| format!("打开 state.json 写锁失败: {e}"))
        }
        Err(e) => Err(format!("创建 state.json 写锁失败: {e}")),
    }
}

fn vanished_error() -> String {
    "state.json 已消失：已保留内存状态，未采用默认配置；请恢复该文件后重试".into()
}

fn fixup(state: &mut AppState) {
    fixup_mode(state, true);
}
fn fixup_mode(state: &mut AppState, repair_manual: bool) {
    if state.concord_secret.is_empty() {
        state.concord_secret = crate::auth::random_token();
    }
    sanitize_legacy_mode(state, repair_manual);
}

/// state.json fingerprint. mtime+len alone miss a replacement that
/// preserves both (cp -p / touch -r / same-size edit within one
/// mtime tick); inode catches rename-replacement and ctime catches
/// any metadata/content change even when mtime is reset.
#[derive(Clone, PartialEq)]
struct FileStamp {
    modified: std::time::SystemTime,
    len: u64,
    ino: u64,
    ctime: i64,
    ctime_nsec: i64,
}
type Stamp = Option<FileStamp>;
fn file_stamp(dir: &Path) -> Stamp {
    let m = std::fs::metadata(dir.join("state.json")).ok()?;
    let modified = m.modified().ok()?;
    #[cfg(unix)]
    let (ino, ctime, ctime_nsec) = {
        use std::os::unix::fs::MetadataExt;
        (m.ino(), m.ctime(), m.ctime_nsec())
    };
    #[cfg(not(unix))]
    let (ino, ctime, ctime_nsec) = (0, 0, 0);
    Some(FileStamp { modified, len: m.len(), ino, ctime, ctime_nsec })
}

#[derive(Clone)]
pub struct Store {
    pub dir: PathBuf,
    pub state: Arc<RwLock<AppState>>,
    /// state.json stamp last seen/written by this process; snapshot
    /// re-reads when another process (SSH menu, install script)
    /// changed the file, instead of serving a stale snapshot that
    /// the next panel write would roll back over their edit.
    stamp: Arc<Mutex<Stamp>>,
    /// state.json existed when loaded and has since disappeared.
    /// Memory is kept and writes error instead of adopting (and
    /// then persisting) a default state over the loss.
    file_vanished: Arc<Mutex<bool>>,
}
impl Store {
    fn load(dir: &Path) -> Result<(AppState, Option<String>), String> {
        let path = dir.join("state.json");
        if path.exists() {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("读取 state.json 失败: {e}"))?;
            let state = serde_json::from_str(&text)
                .map_err(|e| format!("state.json 解析失败: {e}"))?;
            Ok((state, Some(text)))
        } else {
            Ok((AppState::default(), None))
        }
    }

    /// Writable open (serve / menu / import): persists load-time
    /// fixups, but re-reads under the write lock first so a fixup save
    /// can never clobber a concurrent panel/menu write that landed
    /// after our initial read.
    pub fn open(dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建数据目录失败: {e}"))?;
        let (mut state, original) = Self::load(dir)?;
        let before = serde_json::to_string(&state).unwrap_or_default();
        fixup(&mut state);
        let changed = original.is_none()
            || serde_json::to_string(&state).unwrap_or_default() != before;
        let store = Self { dir: dir.to_path_buf(),
            state: Arc::new(RwLock::new(state)),
            stamp: Arc::new(Mutex::new(file_stamp(dir))),
            file_vanished: Arc::new(Mutex::new(false)) };
        if changed {
            store.persist_fixup(original.as_deref())?;
        }
        Ok(store)
    }

    /// Read-only open (check / render / diagnostics / list / backup):
    /// never creates the data dir and never writes fixups back, so a
    /// read-only CLI invocation cannot rewrite state.json at all.
    /// Fixups still apply in memory for this process's view.
    pub fn open_readonly(dir: &Path) -> Result<Self, String> {
        let (mut state, _) = Self::load(dir)?;
        fixup(&mut state);
        Ok(Self { dir: dir.to_path_buf(), state: Arc::new(RwLock::new(state)),
            stamp: Arc::new(Mutex::new(file_stamp(dir))),
            file_vanished: Arc::new(Mutex::new(false)) })
    }

    fn persist_fixup(&self, original: Option<&str>) -> Result<(), String> {
        let _lock = SaveLock::acquire(&self.dir)?;
        let path = self.dir.join("state.json");
        let current = match std::fs::read_to_string(&path) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("读取 state.json 失败: {e}")),
        };
        if original.is_some() && current.is_none() {
            // Loaded a real file and it vanished under us: error,
            // keep memory, never adopt/persist a default state.
            *self.file_vanished.lock().unwrap() = true;
            return Err(vanished_error());
        }
        if current.as_deref() == original {
            // Nobody else wrote since our read: persist our fixups.
            let state = self.state.read().unwrap().clone();
            return self.write_state_locked(&state);
        }
        // Someone else wrote in between. Their version wins: re-parse,
        // re-apply fixups to *that*, adopt it in memory, and only
        // write if fixups still change something.
        let mut fresh: AppState = match &current {
            Some(t) => serde_json::from_str(t)
                .map_err(|e| format!("state.json 解析失败: {e}"))?,
            None => AppState::default(),
        };
        let before = serde_json::to_string(&fresh).unwrap_or_default();
        fixup(&mut fresh);
        let changed = current.is_none()
            || serde_json::to_string(&fresh).unwrap_or_default() != before;
        *self.state.write().unwrap() = fresh.clone();
        if changed {
            self.write_state_locked(&fresh)?;
        }
        Ok(())
    }

    pub fn save(&self) -> Result<(), String> {
        let state = self.state.read().unwrap().clone();
        self.save_state(&state)
    }
    fn save_state(&self, state: &AppState) -> Result<(), String> {
        // Cross-process write lock (panel service vs SSH menu/CLI):
        // serializes the tmp-write+rename so two processes cannot
        // interleave replacements. This does not merge divergent
        // in-memory snapshots (menu edits still need a service
        // restart, as the menu itself says), it only prevents torn
        // or reordered file replacement.
        let _lock = SaveLock::acquire(&self.dir)?;
        self.write_state_locked(state)
    }
    /// Caller must hold SaveLock.
    fn write_state_locked(&self, state: &AppState) -> Result<(), String> {
        let text = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;
        // Random create_new tmp at 0600 from birth: state.json holds
        // secrets, so it must never exist world-readable (the old code
        // created with the umask default and chmodded afterwards),
        // and a predictable name would let a local user pre-plant a
        // symlink for root's menu to write through.
        let mut tmp = None;
        let mut file = None;
        for _ in 0..16 {
            let cand = self.dir.join(format!(
                "state.json.tmp.{}-{}", std::process::id(),
                &crate::auth::random_token()[..16]));
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&cand) {
                Ok(f) => { tmp = Some(cand); file = Some(f); break; }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("创建 state.json 临时文件失败: {e}")),
            }
        }
        let (Some(tmp), Some(mut f)) = (tmp, file) else {
            return Err("创建 state.json 临时文件失败: 随机名反复冲突".into());
        };
        let result = (|| -> Result<(), String> {
            use std::io::Write;
            f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                f.set_permissions(std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| e.to_string())?;
                // The SSH menu/CLI is often run as root while the service
                // runs as the tsurouter user. Preserve the data
                // directory's ownership so a root-run menu cannot lock
                // the service out of its own state.
                if let (Ok(tmp_meta), Ok(dir_meta)) =
                    (f.metadata(), std::fs::metadata(&self.dir)) {
                    if tmp_meta.uid() != dir_meta.uid()
                        || tmp_meta.gid() != dir_meta.gid() {
                        let owner = format!("{}:{}", dir_meta.uid(), dir_meta.gid());
                        let status = std::process::Command::new("chown")
                            .arg(&owner).arg(&tmp).status()
                            .map_err(|e| format!("chown state.json 失败: {e}"))?;
                        if !status.success() {
                            return Err(format!("chown state.json 为 {owner} 失败"));
                        }
                    }
                }
            }
            // Flush data + metadata (mode/owner) to disk before the
            // rename so a power loss cannot leave state.json pointing
            // at a zero-length/partial or wrongly-permissioned file.
            f.sync_all().map_err(|e| e.to_string())?;
            drop(f);
            std::fs::rename(&tmp, self.dir.join("state.json"))
                .map_err(|e| e.to_string())?;
            // fsync the directory so the rename itself is durable.
            #[cfg(unix)]
            if let Ok(d) = std::fs::File::open(&self.dir) { let _ = d.sync_all(); }
            Ok(())
        })();
        if result.is_err() {
            // Never leave a secret-bearing tmp behind on failure.
            let _ = std::fs::remove_file(&tmp);
        } else {
            *self.stamp.lock().unwrap() = file_stamp(&self.dir);
            *self.file_vanished.lock().unwrap() = false;
        }
        result
    }
    /// Re-read state.json under the write lock (caller holds it).
    /// Returns the freshest state with fixups applied. A file that
    /// existed at load and has since disappeared is an error, not
    /// a default state: adopting default would wipe memory and the
    /// next write would persist the wipe.
    fn load_fresh_locked(&self) -> Result<AppState, String> {
        self.load_fresh_locked_mode(true)
    }
    fn load_fresh_locked_mode(&self, repair_manual: bool)
        -> Result<AppState, String>
    {
        let (mut fresh, original) = Self::load(&self.dir)?;
        if original.is_none()
            && (self.stamp.lock().unwrap().is_some()
                || *self.file_vanished.lock().unwrap()) {
            *self.file_vanished.lock().unwrap() = true;
            return Err(vanished_error());
        }
        fixup_mode(&mut fresh, repair_manual);
        Ok(fresh)
    }
    pub fn snapshot(&self) -> AppState {
        let current = file_stamp(&self.dir);
        if current.is_none()
            && (self.stamp.lock().unwrap().is_some()
                || *self.file_vanished.lock().unwrap()) {
            // Disappeared after load: keep serving memory, log once,
            // and do not adopt a default state.
            let mut vanished = self.file_vanished.lock().unwrap();
            if !*vanished {
                *vanished = true;
                eprintln!("tsurouter: 警告：{}", vanished_error());
            }
            return self.state.read().unwrap().clone();
        }
        if current != *self.stamp.lock().unwrap() {
            // Another process wrote state.json. Adopt it (brief
            // flock so we never read mid-rename); on lock timeout
            // serve memory rather than stall the panel.
            if let Ok(_lock) = SaveLock::acquire_timeout(
                &self.dir, std::time::Duration::from_millis(200)) {
                if file_stamp(&self.dir) != *self.stamp.lock().unwrap() {
                    match self.load_fresh_locked() {
                        Ok(fresh) => {
                            *self.state.write().unwrap() = fresh;
                            *self.stamp.lock().unwrap() = file_stamp(&self.dir);
                            *self.file_vanished.lock().unwrap() = false;
                        }
                        Err(e) => eprintln!("tsurouter: 警告：{e}"),
                    }
                }
            }
        }
        self.state.read().unwrap().clone()
    }
    /// Mutate + validate + persist atomically; rolls back on
    /// validation failure. The mutation is applied to the freshest
    /// on-disk state re-read under the cross-process flock, so a
    /// panel write cannot roll back an SSH-menu edit (and vice
    /// versa) just because this process's snapshot was stale.
    /// Grandfather rule (error-set subset): a write may save when
    /// every post-mutation validation error already existed before
    /// it (legacy damage must not freeze writes, and fixing one of
    /// several errors merely reveals the next); introducing any
    /// *new* error does not save.
    ///
    /// Manual-section legacy repair is decided by the state after
    /// the mutation: deactivating/deleting the active profile
    /// repairs the manual section before validating it, activating
    /// a profile does not touch the now-dormant manual section,
    /// and an unrelated edit in manual mode still repairs legacy
    /// damage it did not touch (a manual-section edit itself is
    /// validated strictly, subject to the grandfather rule).
    pub fn update<F: FnOnce(&mut AppState) -> Result<(), String>>(
        &self, f: F) -> Result<AppState, String>
    {
        let _lock = SaveLock::acquire(&self.dir)?;
        let mut guard = self.state.write().unwrap();
        // Defer manual repair until the post-mutation state is known.
        let fresh = self.load_fresh_locked_mode(false)?;
        *guard = fresh;
        let backup = guard.clone();
        let active_before = backup.active_profile_id.clone();
        let manual_before = manual_fingerprint(&backup);
        let before_errors = collect_validation_errors(&backup);
        let before_err = backup.validate().err();
        let applied = f(&mut guard);
        let result = applied.and_then(|_| {
            if guard.active_profile_id.is_none()
                && (active_before.is_some()
                    || manual_fingerprint(&guard) == manual_before) {
                repair_manual_refs(&mut guard);
            }
            match guard.validate() {
                Ok(()) => Ok(()),
                Err(e) => {
                    let post_errors = collect_validation_errors(&guard);
                    if !post_errors.is_empty()
                        && post_errors.is_subset(&before_errors) {
                        Ok(())
                    } else if post_errors.is_empty()
                        && before_err.as_deref() == Some(e.as_str()) {
                        // Error category the collector does not
                        // mirror: fall back to exact grandfathering.
                        Ok(())
                    } else {
                        Err(e)
                    }
                }
            }
        });
        if let Err(e) = result {
            *guard = backup;
            // Memory view follows load-time repair for the mode it
            // is in (the file itself is untouched either way).
            if guard.active_profile_id.is_none() {
                repair_manual_refs(&mut guard);
            }
            return Err(e);
        }
        if let Err(e) = self.write_state_locked(&guard) {
            *guard = backup;
            if guard.active_profile_id.is_none() {
                repair_manual_refs(&mut guard);
            }
            return Err(e);
        }
        Ok(guard.clone())
    }
    pub fn backup_json(&self) -> Result<String, String> {
        serde_json::to_string_pretty(&self.snapshot()).map_err(|e| e.to_string())
    }
    pub fn restore_json(&self, text: &str) -> Result<AppState, String> {
        let mut incoming: AppState = serde_json::from_str(text)
            .map_err(|e| format!("备份解析失败: {e}"))?;
        // Sanitize BEFORE validating: a backup from an older version
        // may carry values the current validation rejects (paths>8,
        // busy_paths=1, threads>64…); clamping first is the whole
        // point of sanitize_legacy, validating first made restore of
        // such backups impossible.
        sanitize_legacy(&mut incoming);
        let _lock = SaveLock::acquire(&self.dir)?;
        let mut guard = self.state.write().unwrap();
        // Fill empty credentials from the freshest on-disk state,
        // re-read inside the lock: a password changed after this
        // process's snapshot must not be rolled back to the stale
        // hash by a backup that carries no credentials. If the
        // file vanished/went corrupt, restore is the explicit
        // recovery path, so fall back to memory credentials.
        let current = self.load_fresh_locked()
            .unwrap_or_else(|_| guard.clone());
        if incoming.admin_password_hash.is_empty() {
            incoming.admin_password_hash = current.admin_password_hash;
        }
        if incoming.concord_secret.is_empty() { incoming.concord_secret = current.concord_secret; }
        if incoming.viewer_password_hash.is_empty() {
            incoming.viewer_password_hash = current.viewer_password_hash;
        }
        if incoming.concord_secret.is_empty() {
            incoming.concord_secret = crate::auth::random_token();
        }
        incoming.validate()?;
        let backup = guard.clone();
        *guard = incoming;
        if let Err(e) = self.write_state_locked(&guard) {
            *guard = backup;
            return Err(e);
        }
        Ok(guard.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("tsurouter-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    #[test]
    fn legacy_values_sanitized_not_frozen() {
        let dir = temp_dir("legacy");
        std::fs::write(dir.join("state.json"), r#"{
          "settings": {"yamabikoPortBase": 65530},
          "tsubasaNodes": [
            {"id":"a","name":"A","server":"a.example:1","password":"pw",
             "advanced":{"paths":12,"fecGen":512,"fecMin":99,"fecTarget":0,"keepalive":"1h"}},
            {"id":"b","name":"B","server":"b.example:1","password":"pw"}
          ]}"#).unwrap();
        let store = Store::open(&dir).unwrap();
        let st = store.snapshot();
        assert_eq!(st.settings.yamabiko_port_base, 21000);
        assert_eq!(st.tsubasa_nodes[0].advanced.paths, Some(8));
        assert_eq!(st.tsubasa_nodes[0].advanced.keepalive.as_deref(), Some("15s"));
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        // Unrelated write works again.
        assert!(store.update(|s| { s.settings.mode = "global".into(); Ok(()) }).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn sanitize_busy_paths_one_and_threads() {
        let dir = temp_dir("busy1");
        std::fs::write(dir.join("state.json"), r#"{
          "settings": {"adaptiveIdlePaths": 1, "adaptiveBusyPaths": 1,
                       "yamabikoThreads": 999}}"#).unwrap();
        let store = Store::open(&dir).unwrap();
        let st = store.snapshot();
        assert_eq!(st.settings.adaptive_busy_paths, 2);
        assert_eq!(st.settings.yamabiko_threads, 64);
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn readonly_open_never_writes() {
        let dir = temp_dir("readonly");
        let legacy = r#"{"settings": {"adaptiveBusyPaths": 1}}"#;
        std::fs::write(dir.join("state.json"), legacy).unwrap();
        let store = Store::open_readonly(&dir).unwrap();
        // Fixup visible in memory, file untouched on disk.
        assert_eq!(store.snapshot().settings.adaptive_busy_paths, 2);
        assert_eq!(std::fs::read_to_string(dir.join("state.json")).unwrap(), legacy);
        // Missing dir: no creation either.
        let missing = dir.join("nope");
        let _ = Store::open_readonly(&missing).unwrap();
        assert!(!missing.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn restore_legacy_backup_sanitizes_before_validate() {
        let dir = temp_dir("restore");
        let store = Store::open(&dir).unwrap();
        let restored = store.restore_json(r#"{
          "settings": {"adaptiveBusyPaths": 1, "yamabikoThreads": 999},
          "tsubasaNodes": [
            {"id":"a","name":"A","server":"a.example:1","password":"pw",
             "advanced":{"paths":12,"keepalive":"1h"}}
          ]}"#).unwrap();
        assert_eq!(restored.settings.adaptive_busy_paths, 2);
        assert_eq!(restored.settings.yamabiko_threads, 64);
        assert_eq!(restored.tsubasa_nodes[0].advanced.paths, Some(8));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn two_processes_merge_via_reread() {
        let dir = temp_dir("merge");
        let a = Store::open(&dir).unwrap();
        let b = Store::open(&dir).unwrap();
        a.update(|s| { s.settings.mode = "global".into(); Ok(()) }).unwrap();
        // B's in-memory snapshot predates A's write; its update must
        // apply on top of A's, not roll mode back.
        b.update(|s| { s.settings.log_level = "debug".into(); Ok(()) }).unwrap();
        let st = a.snapshot();
        assert_eq!(st.settings.mode, "global");
        assert_eq!(st.settings.log_level, "debug");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn legacy_damage_repaired_not_frozen() {
        let dir = temp_dir("repair");
        std::fs::write(dir.join("state.json"), r#"{
          "tsubasaNodes": [
            {"id":"a","name":"A","server":"a.example:1","password":"pw",
             "transport":"tcp","look":"quic"},
            {"id":"b","name":"A","server":"bad","password":""}],
          "groups": [{"id":"g","name":"PROXY","kind":"select",
                      "members":["A","Ghost","provider:nope"]}],
          "rules": ["DOMAIN,x.example,Ghost", "MATCH,PROXY"]
        }"#).unwrap();
        let store = Store::open(&dir).unwrap();
        let st = store.snapshot();
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        assert_eq!(st.tsubasa_nodes[0].sni, ""); // auto, not filled
        assert_eq!(st.tsubasa_nodes[0].transport, "udp");
        assert!(!st.tsubasa_nodes[1].enabled);
        // Unrelated write works.
        assert!(store.update(|s| { s.settings.mode = "direct".into(); Ok(()) }).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn stamp_detects_same_mtime_same_len_replacement() {
        let dir = temp_dir("stamp");
        let store = Store::open(&dir).unwrap();
        store.update(|s| { s.settings.mode = "global".into(); Ok(()) }).unwrap();
        let path = dir.join("state.json");
        // Pin mtime to a fixed epoch and let the store adopt it.
        assert!(std::process::Command::new("touch")
            .args(["-d", "@1700000000"]).arg(&path).status().unwrap().success());
        assert_eq!(store.snapshot().settings.mode, "global");
        // Replace via rename with same-length content ("global" ->
        // "direct") and reset mtime to the same epoch: only inode /
        // ctime differ, and the snapshot must still adopt it.
        let text = std::fs::read_to_string(&path).unwrap()
            .replace("\"global\"", "\"direct\"");
        let tmp = dir.join("replacement.json");
        std::fs::write(&tmp, &text).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        assert!(std::process::Command::new("touch")
            .args(["-d", "@1700000000"]).arg(&path).status().unwrap().success());
        assert_eq!(store.snapshot().settings.mode, "direct");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn vanished_state_file_keeps_memory_and_errors() {
        let dir = temp_dir("vanished");
        let store = Store::open(&dir).unwrap();
        store.update(|s| { s.settings.mode = "global".into(); Ok(()) }).unwrap();
        std::fs::remove_file(dir.join("state.json")).unwrap();
        // Not default ("rule"): memory is retained.
        assert_eq!(store.snapshot().settings.mode, "global");
        let err = store.update(|s| { s.settings.mode = "direct".into(); Ok(()) })
            .unwrap_err();
        assert!(err.contains("已消失"), "{err}");
        assert_eq!(store.snapshot().settings.mode, "global");
        assert!(!dir.join("state.json").exists());
        // File reappears: adopted again, writes work.
        std::fs::write(dir.join("state.json"),
            r#"{"settings": {"mode": "direct"}}"#).unwrap();
        assert_eq!(store.snapshot().settings.mode, "direct");
        assert!(store.update(|s| { s.settings.mode = "global".into(); Ok(()) }).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn restore_fills_credentials_from_fresh_disk_state() {
        let dir = temp_dir("restore-fresh");
        let store = Store::open(&dir).unwrap();
        store.update(|s| {
            s.admin_password_hash = "stale-hash".into();
            s.viewer_password_hash = "stale-viewer".into();
            s.concord_secret = "stale-secret".into();
            Ok(())
        }).unwrap();
        // Another process rotates credentials on disk; no snapshot
        // in between, so memory still holds the stale ones.
        std::fs::write(dir.join("state.json"), r#"{
          "adminPasswordHash": "fresh-hash",
          "viewerPasswordHash": "fresh-viewer",
          "concordSecret": "fresh-secret"}"#).unwrap();
        let restored = store.restore_json("{}").unwrap();
        assert_eq!(restored.admin_password_hash, "fresh-hash");
        assert_eq!(restored.viewer_password_hash, "fresh-viewer");
        assert_eq!(restored.concord_secret, "fresh-secret");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn profile_transition_decides_manual_repair() {
        // Deactivate: manual damage repaired before validating.
        let dir = temp_dir("deactivate-repair");
        let store = Store::open(&dir).unwrap();
        std::fs::write(dir.join("state.json"), r#"{
          "profiles": [{"id":"p1","name":"x","content":"proxies: []"}],
          "activeProfileId": "p1",
          "groups": [{"id":"g1","name":"PROXY","kind":"select","members":["Ghost"]},
                     {"id":"g2","name":"PROXY","kind":"select","members":[]}],
          "dns": {"listen": "bogus"}}"#).unwrap();
        let st = store.update(|s| { s.active_profile_id = None; Ok(()) }).unwrap();
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        assert_eq!(st.groups[1].name, "PROXY (2)");
        assert!(st.groups[0].members.is_empty());
        assert_eq!(st.dns.listen, "0.0.0.0:1053");
        // Delete active profile: same repair.
        std::fs::write(dir.join("state.json"), r#"{
          "profiles": [{"id":"p1","name":"x","content":"proxies: []"}],
          "activeProfileId": "p1",
          "groups": [{"id":"g1","name":"PROXY","kind":"select","members":["Ghost"]}]}"#)
            .unwrap();
        let st = store.update(|s| {
            s.profiles.retain(|p| p.id != "p1");
            if s.active_profile_id.as_deref() == Some("p1") {
                s.active_profile_id = None;
            }
            Ok(())
        }).unwrap();
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        assert!(st.groups[0].members.is_empty());
        // Activate: dormant manual section is NOT repaired.
        std::fs::write(dir.join("state.json"), r#"{
          "profiles": [{"id":"p1","name":"x","content":"proxies: []"}],
          "groups": [{"id":"g1","name":"PROXY","kind":"select","members":["Ghost"]},
                     {"id":"g2","name":"PROXY","kind":"select","members":[]}],
          "dns": {"listen": "bogus"}}"#).unwrap();
        let st = store.update(|s| {
            s.active_profile_id = Some("p1".into()); Ok(())
        }).unwrap();
        assert_eq!(st.groups[1].name, "PROXY"); // duplicate left dormant
        assert_eq!(st.groups[0].members, vec!["Ghost".to_string()]);
        assert_eq!(st.dns.listen, "bogus");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn legacy_repair_draft_dns_listen_comma_and_provider_refs() {
        let dir = temp_dir("repair-details");
        std::fs::write(dir.join("state.json"), r#"{
          "dns": {"listen": ":1053"},
          "tsubasaNodes": [
            {"id":"d","name":"Draft","server":"h.example:1","password":"pw",
             "enabled": false, "transport": "tcp", "look": "quic",
             "advanced": {"paths": 12, "keepalive": "1h"}}],
          "groups": [
            {"id":"g0","name":"PROXY","kind":"select","members":["A B","A,B","provider:a_b"]},
            {"id":"g1","name":"A B","kind":"select","members":[]},
            {"id":"g2","name":"A,B","kind":"select","members":[]},
            {"id":"g3","name":"A B (2)","kind":"select","members":[]}],
          "subscriptions": [
            {"id":"s1","name":"a/b","kind":"concord","url":"https://example.com/a"},
            {"id":"s2","name":"a_b","kind":"concord","url":"https://example.com/b"}]
        }"#).unwrap();
        let store = Store::open(&dir).unwrap();
        let st = store.snapshot();
        // Disabled draft untouched; ":1053" is a legal listen form.
        let draft = &st.tsubasa_nodes[0];
        assert_eq!(draft.transport, "tcp");
        assert_eq!(draft.look, "quic");
        assert!(draft.sni.is_empty());
        assert_eq!(draft.advanced.paths, Some(12));
        assert_eq!(draft.advanced.keepalive.as_deref(), Some("1h"));
        assert_eq!(st.dns.listen, ":1053");
        // Comma normalization + dedupe converges to unique names,
        // and the unique old name's member reference follows.
        let group_names: Vec<&str> =
            st.groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(group_names, vec!["PROXY", "A B", "A B (2)", "A B (2) (2)"]);
        assert!(st.groups[0].members.contains(&"A B (2)".to_string()),
            "{:?}", st.groups[0].members);
        // Subscription renamed for provider-file collision; the
        // provider reference follows the unique old name.
        assert_eq!(st.subscriptions[1].name, "a_b (2)");
        assert!(st.groups[0].members.contains(&"provider:a_b (2)".to_string()),
            "{:?}", st.groups[0].members);
        assert!(st.validate().is_ok(), "{:?}", st.validate());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn grandfather_error_set_subset() {
        let dir = temp_dir("grandfather");
        // Two legacy errors repair does not fix: a DNS entry with
        // whitespace and a subscription with a bad URL scheme.
        std::fs::write(dir.join("state.json"), r#"{
          "dns": {"nameserver": ["bad entry"]},
          "subscriptions": [
            {"id":"s1","name":"airport","kind":"concord","url":"ftp://example.com/x"}]
        }"#).unwrap();
        let store = Store::open(&dir).unwrap();
        assert!(store.snapshot().validate().is_err());
        // Fixing one of the two saves (the other merely surfaces).
        let st = store.update(|s| {
            s.dns.nameserver = vec!["223.5.5.5".into()]; Ok(())
        }).unwrap();
        assert!(st.validate().unwrap_err().contains("URL"));
        // An unrelated edit also saves under the remaining error.
        assert!(store.update(|s| { s.settings.mode = "global".into(); Ok(()) }).is_ok());
        // Introducing a new error does not save.
        let err = store.update(|s| { s.settings.mode = "bogus".into(); Ok(()) })
            .unwrap_err();
        assert!(err.contains("运行模式"), "{err}");
        assert_eq!(store.snapshot().settings.mode, "global");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[cfg(unix)]
    #[test]
    fn flock_excludes_second_holder_and_file_persists() {
        let dir = temp_dir("flock");
        let lock = SaveLock::acquire(&dir).unwrap();
        // A second holder must time out, not steal the lock — even
        // though the lockfile's mtime is fresh/stale/future.
        assert!(SaveLock::acquire_timeout(
            &dir, std::time::Duration::from_millis(100)).is_err());
        drop(lock);
        // Drop must not unlink: the file stays for the next holder
        // (same inode), and re-acquiring works immediately.
        assert!(dir.join("state.json.lock").exists());
        let _lock2 = SaveLock::acquire_timeout(
            &dir, std::time::Duration::from_millis(100)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
