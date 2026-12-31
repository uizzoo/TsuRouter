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

/// Fake-ip CIDR (v4 or v6) answers must never be pinned as a server
/// address. The effective range comes from the active profile's
/// dns.fake-ip-range when there is one, else the panel DNS config;
/// the mihomo default 198.18.0.0/15 is always included as a backstop
/// (a profile that omits the range still hijacks into it).
#[derive(Debug, Clone, PartialEq, Eq)]
struct FakeRange { v6: bool, network: u128, prefix: u32 }

fn parse_fake_range(s: &str) -> Option<FakeRange> {
    let (addr, prefix) = s.trim().split_once('/')?;
    let ip: std::net::IpAddr = addr.trim().parse().ok()?;
    let prefix: u32 = prefix.trim().parse().ok()?;
    let (v6, bits, max) = match ip {
        std::net::IpAddr::V4(v4) => (false, u32::from(v4) as u128, 32),
        std::net::IpAddr::V6(v6) => (true, u128::from(v6), 128),
    };
    if prefix > max { return None; }
    // Host bits may be set (198.18.0.1/16): mask them off.
    Some(FakeRange { v6, network: bits & fake_mask(v6, prefix), prefix })
}

/// Prefix mask in the same bit position as the address value
/// (v4 values live in the low 32 bits of the u128).
fn fake_mask(v6: bool, prefix: u32) -> u128 {
    if prefix == 0 { 0 }
    else if v6 { u128::MAX << (128 - prefix) }
    else { (u32::MAX << (32 - prefix)) as u128 }
}

fn is_fake_ip_in(ip: &std::net::IpAddr, ranges: &[FakeRange]) -> bool {
    ranges.iter().any(|r| {
        let (v6, bits) = match ip {
            std::net::IpAddr::V4(v4) => (false, u32::from(*v4) as u128),
            std::net::IpAddr::V6(v6) => (true, u128::from(*v6)),
        };
        v6 == r.v6 && bits & fake_mask(v6, r.prefix) == r.network
    })
}

/// (TUN interface to exclude, effective fake-ip ranges) for anti-loop
/// resolution. With an active profile the YAML's own tun.device /
/// dns.fake-ip-range(-range6) are the effective values (zero-intrusion:
/// panel settings do not describe that config); otherwise panel DNS.
fn anti_loop_context(state: &AppState) -> (String, Vec<FakeRange>) {
    let mut ranges = vec![parse_fake_range("198.18.0.0/15").unwrap()];
    let push = |ranges: &mut Vec<FakeRange>, v: Option<&str>| {
        if let Some(r) = v.and_then(parse_fake_range) {
            if !ranges.contains(&r) { ranges.push(r); }
        }
    };
    if let Some(profile) = state.active_profile_id.as_ref()
        .and_then(|id| state.profiles.iter().find(|p| &p.id == id)) {
        if let Ok(root) = crate::profile::parse_profile_yaml(&profile.content) {
            let dns = root.get("dns");
            push(&mut ranges, dns.and_then(|d| d.get("fake-ip-range"))
                .and_then(|v| v.as_str()));
            push(&mut ranges, dns.and_then(|d| d.get("fake-ip-range6"))
                .and_then(|v| v.as_str()));
            let tun = root.get("tun").and_then(|t| t.get("device"))
                .and_then(|v| v.as_str()).filter(|d| !d.is_empty());
            return (tun.unwrap_or(&state.settings.tun_device).to_string(), ranges);
        }
    }
    push(&mut ranges, Some(&state.dns.fake_ip_range));
    (state.settings.tun_device.clone(), ranges)
}

/// Resolve a tsubasa server host to IPs for the anti-loop direct rule.
/// Domain names are queried against a public resolver directly, bypassing
/// the system DNS that Concord's fake-ip hijack may answer with 198.18.x.x.
///
/// The catch: with TUN auto-route + dns-hijack any:53, a plain UDP query to
/// 223.5.5.5:53 enters our own TUN and is answered with a fake-ip, which
/// the fake-ip filter then drops, leaving the anti-loop rule empty and
/// yamabiko's traffic looping into the TUN. So the query socket is bound
/// to the physical default-route interface (SO_BINDTODEVICE, best effort)
/// so it egresses the LAN NIC and never enters the TUN; unbound UDP and
/// TCP DNS are fallbacks. A stale non-empty cache is served rather than
/// nothing, partial (one-family) results merge with the stale other
/// family, and only a complete result earns the full 600s TTL.
struct AntiLoopCacheEntry {
    ips: Vec<std::net::IpAddr>,
    /// Both families answered authoritatively. A partial entry must
    /// keep reporting the node as missing (one family's direct rule
    /// may be absent) even while it is served from cache.
    complete: bool,
    /// Explicit next-retry instant. (Backdating `now - 540s` broke on
    /// hosts up <540s: checked_sub failed and the entry looked fresh
    /// for a full 600s.)
    retry_at: std::time::Instant,
}

/// How long a resolution result may be served before re-querying.
/// Complete+non-empty: 600s. Partial or stale-merged: short, so the
/// missing family is retried soon instead of being pinned missing for
/// 10 minutes. Empty (negative): 20-30s, so frequent renders during a
/// DNS outage do not amplify into a query flood, yet recovery is fast.
fn anti_loop_retry_delay(complete: bool, ips_empty: bool)
    -> std::time::Duration
{
    use std::time::Duration;
    match (complete, ips_empty) {
        (true, false) => Duration::from_secs(600),
        (true, true) => Duration::from_secs(30),
        (false, false) => Duration::from_secs(60),
        (false, true) => Duration::from_secs(20),
    }
}

/// Merge per-family results with the stale cache: a family that
/// answered (Some, possibly NODATA-empty) replaces its stale half; a
/// family that failed (None) keeps its stale half rather than losing
/// e.g. the IPv6 anti-loop rule because AAAA timed out once.
fn merge_family_results(stale: &[std::net::IpAddr],
                        a: Option<Vec<std::net::IpAddr>>,
                        aaaa: Option<Vec<std::net::IpAddr>>)
    -> (Vec<std::net::IpAddr>, bool)
{
    let complete = a.is_some() && aaaa.is_some();
    let mut ips: Vec<std::net::IpAddr> = Vec::new();
    let add = |ips: &mut Vec<std::net::IpAddr>, ip: std::net::IpAddr| {
        if !ips.contains(&ip) { ips.push(ip); }
    };
    match a {
        Some(fresh) => for ip in fresh { add(&mut ips, ip); },
        None => for ip in stale.iter().filter(|i| i.is_ipv4()) { add(&mut ips, *ip); },
    }
    match aaaa {
        Some(fresh) => for ip in fresh { add(&mut ips, ip); },
        None => for ip in stale.iter().filter(|i| i.is_ipv6()) { add(&mut ips, *ip); },
    }
    (ips, complete)
}

/// (ips, complete): complete=false means one family failed outright
/// (the other may still have answered, or stale addresses were
/// merged in), so the caller must surface the node as missing a
/// direct rule for the failed family instead of silently assuming
/// the surviving family's rules are the whole set.
fn resolve_host_ips(host: &str, exclude_iface: &str, fake_ranges: &[FakeRange])
    -> (Vec<std::net::IpAddr>, bool)
{
    if let Ok(ip) = host.parse::<std::net::IpAddr>() { return (vec![ip], true); }
    use std::sync::Mutex;
    static CACHE: Mutex<Option<std::collections::HashMap<String,
        AntiLoopCacheEntry>>> = Mutex::new(None);
    // Poison-tolerant: a panicked render must not wedge every later one.
    fn lock_cache() -> std::sync::MutexGuard<'static,
        Option<std::collections::HashMap<String, AntiLoopCacheEntry>>>
    {
        CACHE.lock().unwrap_or_else(|e| e.into_inner())
    }
    // Range/exclude changes must not serve answers filtered under the
    // old context.
    let key = format!("{host}|{exclude_iface}|{fake_ranges:?}");
    let mut stale: Vec<std::net::IpAddr> = Vec::new();
    {
        let mut cache = lock_cache();
        let cache = cache.get_or_insert_with(|| Default::default());
        if let Some(entry) = cache.get(&key) {
            if std::time::Instant::now() < entry.retry_at {
                // fresh, partial, or negative; partial stays partial
                return (entry.ips.clone(), entry.complete);
            }
            stale = entry.ips.clone();
        }
    }
    // A and AAAA in parallel under one total deadline; each family
    // walks bound-UDP -> unbound-UDP -> TCP within its budget.
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_millis(4500);
    let (tx, rx) = std::sync::mpsc::channel::<(u16, Option<Vec<std::net::IpAddr>>)>();
    for qtype in [1u16, 28] { // A, AAAA
        let tx_family = tx.clone();
        let host = host.to_string();
        let exclude_iface = exclude_iface.to_string();
        let fake_ranges = fake_ranges.to_vec();
        let spawned = std::thread::Builder::new().spawn(move || {
            let found = resolve_family(&host, qtype, &exclude_iface,
                                       &fake_ranges, deadline);
            let _ = tx_family.send((qtype, found));
        });
        if spawned.is_err() { let _ = tx.send((qtype, None)); }
    }
    drop(tx);
    let (mut a, mut aaaa) = (None, None);
    for _ in 0..2 {
        let Some(left) = deadline.checked_duration_since(std::time::Instant::now())
            else { break };
        match rx.recv_timeout(left) {
            Ok((1, found)) => a = found,
            Ok((_, found)) => aaaa = found,
            Err(_) => break,
        }
    }
    let (mut ips, complete) = merge_family_results(&stale, a, aaaa);
    // DNS answer rotation must not look like an address change:
    // canonical order everywhere downstream (cache, rules, render).
    ips.sort();
    ips.dedup();
    if ips.is_empty() {
        eprintln!("tsurouter: 警告：tsubasa 服务器域名解析失败，防回环直连规则可能缺失（TUN 开启时流量可能自环），负缓存 {} 秒后重试",
            anti_loop_retry_delay(complete, true).as_secs());
    }
    let retry_at = std::time::Instant::now()
        + anti_loop_retry_delay(complete, ips.is_empty());
    lock_cache().get_or_insert_with(|| Default::default())
        .insert(key, AntiLoopCacheEntry { ips: ips.clone(), complete, retry_at });
    (ips, complete)
}

/// One address family: device-bound UDP first (escapes TUN hijack),
/// then unbound UDP if binding actually happened but every bound query
/// failed (bound to a dead/wrong NIC must not be worse than unbound),
/// then TCP (escapes a UDP-only hijack). Some = authoritative answer
/// (empty = NODATA); None = every attempt failed/rejected.
fn resolve_family(host: &str, qtype: u16, exclude_iface: &str,
                  fake_ranges: &[FakeRange], deadline: std::time::Instant)
    -> Option<Vec<std::net::IpAddr>>
{
    #[derive(PartialEq, Clone, Copy)]
    enum Mode { BoundUdp, UnboundUdp, Tcp }
    let phases: [(Mode, &[&str]); 3] = [
        (Mode::BoundUdp, &["223.5.5.5:53", "119.29.29.29:53", "8.8.8.8:53"]),
        (Mode::UnboundUdp, &["223.5.5.5:53", "119.29.29.29:53"]),
        (Mode::Tcp, &["223.5.5.5:53", "119.29.29.29:53"]),
    ];
    let mut any_bound = false;
    let mut truncated = false;
    for (mode, resolvers) in phases {
        // Bound attempts that never actually bound were already
        // unbound queries; repeating them only amplifies. A truncated
        // UDP answer will truncate unbound too: skip to TCP.
        if mode == Mode::UnboundUdp && (!any_bound || truncated) { continue; }
        for resolver in resolvers {
            let left = deadline.checked_duration_since(std::time::Instant::now())?;
            if left < std::time::Duration::from_millis(50) { return None; }
            let timeout = left.min(std::time::Duration::from_millis(600));
            let attempt = dns_query(host, qtype, resolver, mode == Mode::Tcp,
                                    mode == Mode::BoundUdp, exclude_iface,
                                    fake_ranges, timeout);
            any_bound |= attempt.bound;
            match attempt.outcome {
                DnsOutcome::Ips(ips) => return Some(ips),
                DnsOutcome::NoData => return Some(Vec::new()),
                DnsOutcome::Truncated if mode != Mode::Tcp => {
                    truncated = true;
                    break;
                }
                DnsOutcome::Truncated | DnsOutcome::Fail => {}
            }
        }
    }
    None
}

/// Known tunnel interface names: a default route via one of these is
/// not the physical NIC even when it is not our own TUN device (other
/// cores' TUNs, WireGuard, Tailscale...). Binding DNS there would
/// re-enter a tunnel/hijack instead of escaping it.
fn is_known_tun_iface(name: &str, exclude: &str) -> bool {
    let n = name.to_ascii_lowercase();
    if n == exclude.to_ascii_lowercase() { return true; }
    ["tun", "tap", "utun", "wg", "tailscale", "tsurouter", "mihomo",
     "clash", "sing-box", "singbox", "meta", "zt"]
        .iter().any(|p| n.starts_with(p))
}

/// Physical default-route interface from /proc/net/route text.
/// Mihomo TUN auto-route installs policy rules and a separate table,
/// so the main table's default route still points at the LAN NIC even
/// while the TUN is up. Only a true default counts: Destination AND
/// Mask both 0.0.0.0 (TUN split-defaults are 0.0.0.0/1 + 128.0.0.0/1,
/// Mask 0x80000000, and must not win on metric).
fn parse_physical_default_iface(text: &str, exclude: &str,
                                fake_ranges: &[FakeRange]) -> Option<String>
{
    let mut best: Option<(u32, String)> = None;
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        // Iface Destination Gateway Flags RefCnt Use Metric Mask ...
        if f.len() < 8 || f[1] != "00000000" || f[7] != "00000000" { continue; }
        if is_known_tun_iface(f[0], exclude) { continue; }
        let flags = u32::from_str_radix(f[3], 16).unwrap_or(0);
        if flags & 0x1 == 0 { continue; } // RTF_UP
        // Gateway is little-endian hex; a fake-ip gateway means this
        // "default" is the TUN itself, not the physical NIC.
        if let Ok(gw) = u32::from_str_radix(f[2], 16) {
            let ip = std::net::Ipv4Addr::from(gw.to_le_bytes());
            if is_fake_ip_in(&ip.into(), fake_ranges) { continue; }
        }
        let metric: u32 = f[6].parse().unwrap_or(u32::MAX);
        if best.as_ref().map(|(m, _)| metric < *m).unwrap_or(true) {
            best = Some((metric, f[0].to_string()));
        }
    }
    best.map(|(_, iface)| iface)
}

#[cfg(target_os = "linux")]
fn physical_default_iface(exclude: &str, fake_ranges: &[FakeRange])
    -> Option<String>
{
    parse_physical_default_iface(
        &std::fs::read_to_string("/proc/net/route").ok()?, exclude, fake_ranges)
}

/// Rate-limited (1/min) bind-failure log: bind is attempted per query,
/// an unthrottled eprintln would flood the journal during an outage.
fn log_bind_failure(msg: String) {
    use std::sync::Mutex;
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.map(|t| t.elapsed() >= std::time::Duration::from_secs(60))
        .unwrap_or(true) {
        *last = Some(std::time::Instant::now());
        eprintln!("tsurouter: 警告：防回环 DNS 绑物理网卡失败（{msg}），将回退未绑定查询，TUN 开启时可能拿到 fake-ip");
    }
}

/// Best-effort SO_BINDTODEVICE so the DNS query egresses the physical NIC
/// and is not captured by our own TUN / dns-hijack. Needs CAP_NET_RAW
/// (normally held by root in the LXC). Returns whether the socket is
/// actually bound, so the caller can supplement with unbound queries
/// when every bound attempt fails.
#[cfg(target_os = "linux")]
fn bind_to_physical_iface(fd: std::os::unix::io::RawFd, exclude: &str,
                          fake_ranges: &[FakeRange]) -> bool
{
    let Some(iface) = physical_default_iface(exclude, fake_ranges) else {
        log_bind_failure("未找到物理默认路由网卡".into());
        return false;
    };
    if iface.len() >= 16 {
        log_bind_failure(format!("网卡名过长: {iface}"));
        return false;
    }
    extern "C" {
        fn setsockopt(fd: i32, level: i32, name: i32,
                      val: *const std::ffi::c_void, len: u32) -> i32;
    }
    let mut name = [0u8; 16];
    name[..iface.len()].copy_from_slice(iface.as_bytes());
    // SOL_SOCKET=1, SO_BINDTODEVICE=25
    let rc = unsafe {
        setsockopt(fd, 1, 25, name.as_ptr() as *const std::ffi::c_void,
                   name.len() as u32)
    };
    if rc != 0 {
        log_bind_failure(format!("{iface}: {}", std::io::Error::last_os_error()));
        return false;
    }
    true
}

#[derive(Debug, PartialEq)]
enum DnsOutcome {
    Ips(Vec<std::net::IpAddr>),
    /// Authoritative empty answer (NODATA): family has no addresses.
    NoData,
    /// TC bit set: answer truncated, retry over TCP.
    Truncated,
    /// Rejected/failed: RCODE!=0, fake-ip-only, malformed, timeout...
    Fail,
}
struct DnsAttempt { outcome: DnsOutcome, bound: bool }

#[allow(clippy::too_many_arguments)]
fn dns_query(host: &str, qtype: u16, resolver: &str, tcp: bool, bind: bool,
             exclude_iface: &str, fake_ranges: &[FakeRange],
             timeout: std::time::Duration) -> DnsAttempt
{
    let fail = DnsAttempt { outcome: DnsOutcome::Fail, bound: false };
    let _ = (exclude_iface, bind); // only used on Linux (SO_BINDTODEVICE)
    // Random transaction id (time + pid + address entropy); the reply's
    // id AND question are validated, stray datagrams are skipped until
    // the deadline instead of failing the query.
    let txid: u16 = {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        let mut h = RandomState::new().build_hasher();
        h.write_u64(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64).unwrap_or(0));
        h.write_u32(std::process::id());
        (h.finish() & 0xffff) as u16
    };
    let mut pkt = Vec::new();
    pkt.extend_from_slice(&txid.to_be_bytes());
    pkt.extend_from_slice(&[0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    for label in host.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 { return fail; }
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.push(0);
    pkt.extend_from_slice(&qtype.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes());
    let mut bound = false;
    let buf: Vec<u8> = if tcp {
        use std::io::{Read, Write};
        let Some(addr) = resolver.parse::<std::net::SocketAddr>().ok()
            else { return fail };
        // std has no pre-connect bind for TCP, so this path cannot be
        // pinned to the physical NIC; it only escapes a UDP-only
        // dns-hijack. The device-bound UDP query above is primary.
        let Ok(sock) = std::net::TcpStream::connect_timeout(&addr, timeout)
            else { return fail };
        if sock.set_read_timeout(Some(timeout)).is_err() { return fail; }
        let mut sock = sock;
        if sock.write_all(&(pkt.len() as u16).to_be_bytes()).is_err()
            || sock.write_all(&pkt).is_err() { return fail; }
        let mut len = [0u8; 2];
        if sock.read_exact(&mut len).is_err() { return fail; }
        let n = u16::from_be_bytes(len) as usize;
        if n == 0 || n > 8192 { return fail; }
        let mut buf = vec![0u8; n];
        if sock.read_exact(&mut buf).is_err() { return fail; }
        buf
    } else {
        use std::net::UdpSocket;
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else { return fail };
        #[cfg(target_os = "linux")]
        if bind {
            use std::os::unix::io::AsRawFd;
            bound = bind_to_physical_iface(sock.as_raw_fd(), exclude_iface,
                                           fake_ranges);
        }
        if sock.set_read_timeout(Some(timeout)).is_err()
            || sock.connect(resolver).is_err()
            || sock.send(&pkt).is_err() {
            return DnsAttempt { outcome: DnsOutcome::Fail, bound };
        }
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let mut buf = [0u8; 2048];
            let Ok(n) = sock.recv(&mut buf) else {
                return DnsAttempt { outcome: DnsOutcome::Fail, bound };
            };
            let candidate = &buf[..n];
            if dns_reply_matches(candidate, txid, host, qtype) {
                break candidate.to_vec();
            }
            if std::time::Instant::now() >= deadline {
                return DnsAttempt { outcome: DnsOutcome::Fail, bound };
            }
            // Stray/spoofed datagram: keep waiting for the real reply.
            let left = deadline - std::time::Instant::now();
            if sock.set_read_timeout(Some(left)).is_err() {
                return DnsAttempt { outcome: DnsOutcome::Fail, bound };
            }
        }
    };
    DnsAttempt { outcome: parse_dns_reply(&buf, txid, host, qtype, fake_ranges),
                 bound }
}

/// Validate + extract addresses from a DNS reply. RCODE!=0 (SERVFAIL,
/// NXDOMAIN, REFUSED...) and TC (truncated) are rejected, never read
/// as "no addresses"; fake-ip answers are dropped, and an all-fake or
/// CNAME-only reply counts as failure so the caller tries elsewhere.
fn parse_dns_reply(buf: &[u8], txid: u16, host: &str, qtype: u16,
                   fake_ranges: &[FakeRange]) -> DnsOutcome
{
    if !dns_reply_matches(buf, txid, host, qtype) { return DnsOutcome::Fail; }
    if buf[3] & 0x0f != 0 { return DnsOutcome::Fail; } // RCODE
    if buf[2] & 0x02 != 0 { return DnsOutcome::Truncated; } // TC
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
    for _ in 0..qd {
        let Some(next) = skip_name(pos) else { return DnsOutcome::Fail };
        pos = next + 4;
    }
    let mut ips = Vec::new();
    let mut saw_fake = false;
    for _ in 0..an {
        let Some(next) = skip_name(pos) else { return DnsOutcome::Fail };
        pos = next;
        if pos + 10 > buf.len() { return DnsOutcome::Fail; }
        let rtype = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let rdlen = u16::from_be_bytes([buf[pos + 8], buf[pos + 9]]) as usize;
        let Some(rdata) = buf.get(pos + 10..pos + 10 + rdlen)
            else { return DnsOutcome::Fail };
        let ip = match (rtype, rdlen) {
            (1, 4) => Some(std::net::IpAddr::V4(
                std::net::Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]))),
            (28, 16) => {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(rdata);
                Some(std::net::IpAddr::V6(std::net::Ipv6Addr::from(octets)))
            }
            _ => None,
        };
        if let Some(ip) = ip {
            if is_fake_ip_in(&ip, fake_ranges) { saw_fake = true; }
            else if !ips.contains(&ip) { ips.push(ip); }
        }
        pos += 10 + rdlen;
    }
    if !ips.is_empty() { return DnsOutcome::Ips(ips); }
    if an == 0 && !saw_fake { return DnsOutcome::NoData; }
    DnsOutcome::Fail
}

/// Reply must carry our transaction id, QR=1, opcode=0, and echo the
/// exact question (qname case-insensitively, qtype, qclass=IN).
fn dns_reply_matches(buf: &[u8], txid: u16, host: &str, qtype: u16) -> bool {
    if buf.len() < 12 { return false; }
    if u16::from_be_bytes([buf[0], buf[1]]) != txid || buf[2] & 0x80 == 0
        || buf[2] & 0x78 != 0 {
        return false;
    }
    if u16::from_be_bytes([buf[4], buf[5]]) != 1 { return false; }
    let mut pos = 12usize;
    let mut labels: Vec<String> = Vec::new();
    loop {
        let Some(&len) = buf.get(pos) else { return false };
        if len == 0 { pos += 1; break; }
        if len & 0xc0 != 0 { return false; } // question name is never compressed
        let start = pos + 1;
        let Some(bytes) = buf.get(start..start + len as usize) else { return false };
        labels.push(String::from_utf8_lossy(bytes).to_lowercase());
        pos = start + len as usize;
    }
    if labels.join(".") != host.trim_end_matches('.').to_lowercase() { return false; }
    match buf.get(pos..pos + 4) {
        Some(q) => u16::from_be_bytes([q[0], q[1]]) == qtype
            && u16::from_be_bytes([q[2], q[3]]) == 1,
        None => false,
    }
}

/// Anti-loop rules: yamabiko's own UDP to each tsubasa server must go
/// DIRECT, never back into the Concord TUN. Single-IP rules only
/// (/32 and /128), prepended to the profile's rules at render time;
/// the user's YAML file itself is not modified.
pub fn anti_loop_rules(state: &AppState) -> Vec<String> {
    anti_loop_status(state).0
}

/// (rules, node names whose anti-loop coverage is incomplete).
/// Missing = the host resolved to nothing, or one address family
/// failed while the other answered (that family's direct rule may
/// be absent); the watchdog re-checks periodically and reloads when
/// the rule set changes (DNS recovery, server IP change), and the
/// panel surfaces missing names instead of silently looping
/// traffic. Rules are sorted: DNS rotation of the same address set
/// must compare equal, or every cache expiry would reload cores.
pub fn anti_loop_status(state: &AppState) -> (Vec<String>, Vec<String>) {
    let (exclude_iface, fake_ranges) = anti_loop_context(state);
    anti_loop_status_with(state, |host| {
        resolve_host_ips(host, &exclude_iface, &fake_ranges)
    })
}

fn anti_loop_status_with<F>(state: &AppState, mut resolve: F)
    -> (Vec<String>, Vec<String>)
where F: FnMut(&str) -> (Vec<std::net::IpAddr>, bool)
{
    let mut rules: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for node in state.tsubasa_nodes.iter().filter(|n| n.enabled) {
        let host = node.server.rsplit_once(':')
            .map(|(h, _)| h.trim_matches(|c| c == '[' || c == ']'))
            .unwrap_or(&node.server);
        let (ips, complete) = resolve(host);
        if ips.is_empty() || !complete { missing.push(node.name.clone()); }
        for ip in ips {
            rules.push(match ip {
                std::net::IpAddr::V4(v4) => format!("IP-CIDR,{v4}/32,DIRECT,no-resolve"),
                std::net::IpAddr::V6(v6) => format!("IP-CIDR6,{v6}/128,DIRECT,no-resolve"),
            });
        }
    }
    rules.sort();
    rules.dedup();
    missing.sort();
    missing.dedup();
    (rules, missing)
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
    // No groups at all: render synthesizes a PROXY select group, so MATCH
    // must point at it instead of silently bypassing every node.
    let target = if state.groups.iter().any(|g| g.name == "PROXY") || state.groups.is_empty() {
        "PROXY"
    } else { state.groups.first().map(|g| g.name.as_str()).unwrap_or("DIRECT") };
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
    // Select only, by name and by fallback: auto-injecting into a
    // url-test/fallback group (even one named PROXY) makes its health
    // checks wake sleeping yamabiko every interval. No select group =
    // no auto injection (inject_warnings tells the user); explicit
    // inject_groups still land anywhere deliberately.
    let auto_group: Option<String> = ["PROXY", "Proxy", "🚀 节点选择", "节点选择"]
        .iter().find(|c| state.groups.iter()
            .any(|g| &g.name == *c && g.kind == "select"))
        .map(|s| s.to_string())
        .or_else(|| state.groups.iter().find(|g| g.kind == "select")
            .map(|g| g.name.clone()));
    let mut groups: Vec<Value> = Vec::new();
    for g in &state.groups {
        let mut members: Vec<String> = Vec::new();
        let mut use_providers: Vec<String> = Vec::new();
        for m in &g.members {
            if let Some(p) = m.strip_prefix("provider:") {
                // A disabled/deleted subscription renders no provider;
                // keeping it in `use:` would make Concord reject the
                // whole config. (validate() rejects unknown names.)
                if providers.contains_key(p) && !use_providers.contains(&p.to_string()) {
                    use_providers.push(p.to_string());
                }
            }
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
            // Tsubasa nodes only auto-fill select groups: filling a
            // url-test/fallback group would wake sleeping yamabiko
            // on every health-check interval. Explicit inject_groups
            // naming the group (handled above) still lands there --
            // that is the user's deliberate choice.
            members = state.proxy_nodes.iter().filter(|n| n.enabled)
                .map(|n| n.name.clone())
                .chain(state.tsubasa_nodes.iter().filter(|n| n.enabled
                    && g.kind == "select"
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
    if groups.is_empty() {
        // All groups deleted: synthesize PROXY (MATCH already targets it)
        // so nodes stay selectable instead of vanishing from the config.
        let mut members: Vec<String> = state.proxy_nodes.iter().filter(|n| n.enabled)
            .map(|n| n.name.clone())
            .chain(state.tsubasa_nodes.iter().filter(|n| n.enabled
                && n.inject_groups.is_empty()).map(|n| n.name.clone()))
            .collect();
        members.push("DIRECT".into());
        groups.push(json!({"name": "PROXY", "type": "select", "proxies": members}));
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
            // Advanced escape hatch (like TsuXray's full TOML editor): the
            // panel still owns socks-listen/control/metrics. They are
            // PREPENDED (top-level keys must precede any [section]; the
            // old append landed them inside the raw file's last section)
            // and the raw file's own top-level copies are stripped, or
            // TOML would reject the duplicate keys.
            let mut body = String::new();
            let mut in_section = false;
            for line in raw.lines() {
                let t = line.trim();
                if t.starts_with('[') { in_section = true; }
                if !in_section {
                    let key = t.split('=').next().unwrap_or("")
                        .trim().trim_matches('"').trim_matches('\'');
                    if ["socks-listen", "control", "metrics"].contains(&key)
                        && t.contains('=') {
                        continue;
                    }
                }
                body.push_str(line);
                body.push('\n');
            }
            return format!("# --- managed by TsuRouter ---\nsocks-listen = \"127.0.0.1:{}\"\ncontrol = \"127.0.0.1:{}\"\nmetrics = \"127.0.0.1:{}\"\n\n{body}",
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
        out.push_str(&format!("look = {}\n", yaml_str(&node.look)));
        // Empty/"auto" sni: omit look-name, yamabiko 313.33+
        // chooses the site (writing "auto" would be a hostname).
        let sni = node.sni.trim();
        if !sni.is_empty() && !sni.eq_ignore_ascii_case("auto") {
            out.push_str(&format!("look-name = {}\n", yaml_str(sni)));
        }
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
/// Generated from the *effective* config: with a YAML profile active
/// the profile's tun/dns/routing-mark are what Concord runs (read
/// only, never rewritten); panel settings describe manual mode only.
pub fn transparent_plan(state: &AppState) -> BTreeMap<String, String> {
    let s = &state.settings;
    let mut notes: Vec<String> = Vec::new();
    let (mut dev, mut mark, mut dns_enabled, mut dns_listen) = (
        s.tun_device.clone(), s.routing_mark.to_string(),
        state.dns.enable, state.dns.listen.clone());
    if let Some(profile) = state.active_profile_id.as_ref()
        .and_then(|id| state.profiles.iter().find(|p| &p.id == id)) {
        notes.push(format!(
            "当前激活 YAML 配置 {:?}：以下按 YAML 的 tun/dns/routing-mark 生成（只读，不改 YAML）",
            profile.name));
        match crate::profile::parse_profile_yaml(&profile.content) {
            Ok(root) => {
                if let Some(d) = root.get("tun").and_then(|t| t.get("device"))
                    .and_then(|v| v.as_str()).filter(|d| !d.is_empty()) {
                    dev = d.to_string();
                } else {
                    notes.push("YAML 未写 tun.device，计划暂用面板设备名，请以实际 TUN 名为准".into());
                }
                if root.get("tun").and_then(|t| t.get("enable"))
                    .and_then(|v| v.as_bool()) == Some(false) {
                    notes.push("YAML tun.enable=false：网关转发规则不会生效".into());
                }
                match root.get("dns") {
                    Some(dns) => {
                        dns_enabled = dns.get("enable")
                            .and_then(|v| v.as_bool()).unwrap_or(false);
                        if let Some(l) = dns.get("listen").and_then(|v| v.as_str()) {
                            dns_listen = l.to_string();
                        }
                    }
                    None => {
                        dns_enabled = false;
                        notes.push("YAML 无 dns 段：不生成 DNS 重定向".into());
                    }
                }
                if let Some(m) = root.get("routing-mark") {
                    mark = match m {
                        Value::Number(n) => n.to_string(),
                        Value::String(v) => v.clone(),
                        _ => mark,
                    };
                }
            }
            Err(e) => notes.push(format!("YAML 解析失败（{e}），计划按面板设置生成，仅供参考")),
        }
    }
    let dns_port = dns_listen.rsplit(':').next()
        .and_then(|p| p.trim().parse::<u16>().ok())
        .filter(|p| *p != 0).unwrap_or(1053);
    // Split LAN CIDRs by family: nftables `ip saddr` rejects IPv6
    // addresses (whole table fails to load), `ip6 saddr` likewise.
    let (mut lan4, mut lan6): (Vec<&str>, Vec<&str>) = (Vec::new(), Vec::new());
    for c in &s.lan_cidrs {
        if c.contains(':') { lan6.push(c); } else { lan4.push(c); }
    }
    let mut lan_rules = String::new();
    let mut dns_rules = String::new();
    if s.lan_cidrs.is_empty() {
        // Empty lan_cidrs must not render the illegal `ip saddr { }`.
        lan_rules.push_str(
            "    # lan_cidrs 为空：已省略 LAN 转发/DNS 重定向规则，请先在面板填写局域网网段\n");
    }
    for (fam, cidrs) in [("ip", &lan4), ("ip6", &lan6)] {
        if cidrs.is_empty() { continue; }
        let lan = cidrs.join(", ");
        lan_rules.push_str(&format!(
            "    {fam} saddr {{ {lan} }} oifname \"{dev}\" accept\n"));
        if dns_enabled {
            dns_rules.push_str(&format!(
                "    {fam} saddr {{ {lan} }} udp dport 53 redirect to :{dns_port}\n    {fam} saddr {{ {lan} }} tcp dport 53 redirect to :{dns_port}\n"));
        }
    }
    if !dns_enabled && !s.lan_cidrs.is_empty() {
        dns_rules.push_str(
            "    # DNS 未启用：已省略 LAN DNS 重定向（重定向到无人监听的端口会断 DNS）\n");
    }
    let note_text = if notes.is_empty() { String::new() }
        else { format!("# {}\n", notes.join("\n# ")) };
    let mut m = BTreeMap::new();
    m.insert("sysctl".into(), "net.ipv4.ip_forward=1\nnet.ipv6.conf.all.forwarding=1\nnet.ipv6.conf.all.accept_ra=2\nnet.ipv6.conf.default.accept_ra=2\nnet.ipv4.conf.all.rp_filter=2\n".into());
    m.insert("nftables".into(), format!(r#"{note_text}table inet tsurouter {{
  chain forward {{
    type filter hook forward priority 0; policy accept;
    ct state established,related accept
{lan_rules}    iifname "{dev}" ct state established,related accept
  }}
  chain prerouting {{
    type nat hook prerouting priority dstnat; policy accept;
    # DNS anti-leak: LAN DNS (any resolver) is hijacked by Concord TUN dns-hijack;
    # this rule is a belt-and-braces redirect to the local DNS listener.
{dns_rules}  }}
}}
"#));
    m.insert("anti-loop".into(), format!(
        "1) Single TUN: only Concord creates {dev}; yamabiko runs SOCKS-only.\n\
         2) tsubasa outbounds in Concord bind interface-name=lo to 127.0.0.1.\n\
         3) Concord routing-mark={mark} + strict-route keeps core egress off the TUN.\n\
         4) yamabiko's own UDP/TCP to the tsubasa server must leave via the physical NIC:\n   \
            add a host route / policy rule for each server IP via the LAN gateway if auto-detect picks the TUN.\n\
         5) DNS: TUN dns-hijack any:53 + fake-ip + respect-rules; LAN :53 redirected locally.\n\
         6) IPv6: TUN carries v6 when enabled; otherwise block v6 forwarding to avoid leaks."));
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
    fn yamabiko_auto_sni_omits_look_name() {
        // Empty and "auto" sni both render without look-name
        // (yamabiko 313.33+ chooses); a real site is written.
        let st = state_with_tsubasa();
        let eps = tsubasa_endpoints(&st);
        let mut n = st.tsubasa_nodes[0].clone();
        assert!(render_yamabiko_toml(&n, &eps[0])
            .contains("look-name = \"www.bing.com\""));
        for sni in ["", "auto", "AUTO"] {
            n.sni = sni.into();
            let toml = render_yamabiko_toml(&n, &eps[0]);
            assert!(toml.contains("look = \"quic\""), "{toml}");
            assert!(!toml.contains("look-name"), "{toml}");
        }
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
        // Empty url-test group must not auto-fill tsubasa nodes
        // (health checks would wake sleeping yamabiko); explicit
        // inject_groups above still lands in AUTO deliberately.
        st.tsubasa_nodes[0].inject_groups = vec![];
        st.groups.push(crate::model::PolicyGroup {
            id: "g-probe".into(), name: "PROBE".into(),
            kind: "url-test".into(), ..Default::default() });
        let yaml = render_concord_yaml(&st).unwrap();
        let root = crate::profile::parse_profile_yaml(&yaml).unwrap();
        let probe = root["proxy-groups"].as_array().unwrap().iter()
            .find(|g| g["name"] == "PROBE").unwrap()["proxies"]
            .as_array().unwrap().iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect::<Vec<_>>();
        assert!(!probe.contains(&"HK-Tsu".to_string()), "{yaml}");
        // Auto injection itself is select-only too: a main group
        // NAMED PROXY but kind=url-test must not receive the node
        // (its health checks would wake sleeping yamabiko); the
        // first select group does. No select group at all = no
        // auto injection anywhere.
        let members_of = |st: &AppState, name: &str| {
            let yaml = render_concord_yaml(st).unwrap();
            let root = crate::profile::parse_profile_yaml(&yaml).unwrap();
            root["proxy-groups"].as_array().unwrap().iter()
                .find(|g| g["name"] == name).unwrap()["proxies"]
                .as_array().unwrap().iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect::<Vec<_>>()
        };
        st.groups[0].kind = "url-test".into(); // PROXY, non-select
        st.groups.push(crate::model::PolicyGroup {
            id: "g-manual".into(), name: "MANUAL".into(),
            ..Default::default() });
        assert!(!members_of(&st, "PROXY").contains(&"HK-Tsu".to_string()));
        assert!(members_of(&st, "MANUAL").contains(&"HK-Tsu".to_string()));
        st.groups.retain(|g| g.kind != "select");
        assert!(!members_of(&st, "PROXY").contains(&"HK-Tsu".to_string()));
        assert!(!members_of(&st, "PROBE").contains(&"HK-Tsu".to_string()));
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
    fn dns_reply_validation() {
        // Build a reply echoing question a.example A.
        let mut pkt = vec![0x12, 0x34, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];
        pkt.extend_from_slice(b"\x01a\x07example\x00\x00\x01\x00\x01");
        pkt.extend_from_slice(b"\xc0\x0c\x00\x01\x00\x01\x00\x00\x00\x3c\x00\x04\xcb\x00\x71\x07");
        assert!(dns_reply_matches(&pkt, 0x1234, "a.example", 1));
        assert!(!dns_reply_matches(&pkt, 0x9999, "a.example", 1));
        assert!(!dns_reply_matches(&pkt, 0x1234, "b.example", 1));
        assert!(!dns_reply_matches(&pkt, 0x1234, "a.example", 28));
        let def = [parse_fake_range("198.18.0.0/15").unwrap()];
        assert!(is_fake_ip_in(&"198.18.0.5".parse().unwrap(), &def));
        assert!(!is_fake_ip_in(&"203.0.113.7".parse().unwrap(), &def));
    }
    #[test]
    fn raw_toml_managed_keys_win_and_stay_top_level() {
        let mut st = state_with_tsubasa();
        st.tsubasa_nodes[0].advanced.raw_toml = Some(
            "password = \"x\"\nsocks-listen = \"127.0.0.1:1\"\ncontrol = \"127.0.0.1:2\"\n\n[fec]\nenabled = true\nsocks-listen = \"keep-in-section\"\n".into());
        let eps = tsubasa_endpoints(&st);
        let toml = render_yamabiko_toml(&st.tsubasa_nodes[0], &eps[0]);
        assert_eq!(toml.matches("socks-listen = \"127.0.0.1:21001\"").count(), 1, "{toml}");
        assert!(!toml.contains("127.0.0.1:1\""), "{toml}");
        assert!(toml.contains("keep-in-section"), "{toml}");
        // Managed keys precede the first section header.
        assert!(toml.find("socks-listen").unwrap() < toml.find("[fec]").unwrap(), "{toml}");
    }
    #[test]
    fn transparent_plan_dns_port_and_empty_lan() {
        let mut st = AppState::default();
        st.dns.listen = "0.0.0.0:5353".into();
        let plan = transparent_plan(&st);
        assert!(plan["nftables"].contains("redirect to :5353"), "{}", plan["nftables"]);
        st.settings.lan_cidrs.clear();
        let plan = transparent_plan(&st);
        assert!(!plan["nftables"].contains("{ }"), "{}", plan["nftables"]);
        assert!(plan["nftables"].contains("lan_cidrs 为空"));
        // DNS disabled: no redirect to a dead port.
        st.settings.lan_cidrs = vec!["192.168.0.0/16".into(), "fd00::/8".into()];
        st.dns.enable = false;
        let plan = transparent_plan(&st);
        assert!(!plan["nftables"].contains("redirect to :"), "{}", plan["nftables"]);
        assert!(plan["nftables"].contains("DNS 未启用"));
        // IPv6 CIDR goes to ip6 saddr, never inside ip saddr.
        assert!(plan["nftables"].contains("ip6 saddr { fd00::/8 }"), "{}", plan["nftables"]);
        assert!(plan["nftables"].contains("ip saddr { 192.168.0.0/16 }"), "{}", plan["nftables"]);
        // Profile active: YAML tun/dns win over panel settings.
        st.dns.enable = true;
        st.profiles.push(crate::model::ProfileFile {
            id: "p1".into(), name: "yaml".into(),
            content: "tun:\n  enable: true\n  device: mytun0\ndns:\n  enable: true\n  listen: 0.0.0.0:5354\nrouting-mark: 9999\n".into(),
            ..Default::default() });
        st.active_profile_id = Some("p1".into());
        let plan = transparent_plan(&st);
        assert!(plan["nftables"].contains("mytun0"), "{}", plan["nftables"]);
        assert!(plan["nftables"].contains("redirect to :5354"), "{}", plan["nftables"]);
        assert!(plan["anti-loop"].contains("routing-mark=9999"), "{}", plan["anti-loop"]);
    }
    #[test]
    fn dns_rcode_tc_and_fake_rejected() {
        let ranges = vec![parse_fake_range("198.18.0.0/15").unwrap(),
                          parse_fake_range("28.0.0.0/8").unwrap()];
        let build = |flags: [u8; 2], an: u16, answer: &[u8]| {
            let mut pkt = vec![0x12, 0x34, flags[0], flags[1], 0, 1,
                               (an >> 8) as u8, an as u8, 0, 0, 0, 0];
            pkt.extend_from_slice(b"\x01a\x07example\x00\x00\x01\x00\x01");
            pkt.extend_from_slice(answer);
            pkt
        };
        let a_rec = |ip: [u8; 4]| {
            let mut r = vec![0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4];
            r.extend_from_slice(&ip); r
        };
        // Normal answer.
        let ok = build([0x81, 0x80], 1, &a_rec([203, 0, 113, 7]));
        assert_eq!(parse_dns_reply(&ok, 0x1234, "a.example", 1, &ranges),
            DnsOutcome::Ips(vec!["203.0.113.7".parse().unwrap()]));
        // RCODE SERVFAIL / NXDOMAIN rejected, not read as NODATA.
        for rcode in [2u8, 3, 5] {
            let p = build([0x81, 0x80 | rcode], 0, &[]);
            assert_eq!(parse_dns_reply(&p, 0x1234, "a.example", 1, &ranges),
                DnsOutcome::Fail, "rcode {rcode}");
        }
        // TC bit -> truncated (caller retries TCP), answers ignored.
        let tc = build([0x83, 0x80], 1, &a_rec([203, 0, 113, 7]));
        assert_eq!(parse_dns_reply(&tc, 0x1234, "a.example", 1, &ranges),
            DnsOutcome::Truncated);
        // NODATA is authoritative-empty; fake-only (default and custom
        // range) is failure.
        let nodata = build([0x81, 0x80], 0, &[]);
        assert_eq!(parse_dns_reply(&nodata, 0x1234, "a.example", 1, &ranges),
            DnsOutcome::NoData);
        for fake in [[198, 18, 0, 5], [28, 1, 2, 3]] {
            let p = build([0x81, 0x80], 1, &a_rec(fake));
            assert_eq!(parse_dns_reply(&p, 0x1234, "a.example", 1, &ranges),
                DnsOutcome::Fail, "fake {fake:?}");
        }
        // Custom v6 fake range + host-bits-set v4 range parsing.
        let r6 = parse_fake_range("fd12:3456::1/32").unwrap();
        assert!(is_fake_ip_in(&"fd12:3456::9".parse().unwrap(), &[r6]));
        assert!(!is_fake_ip_in(&"fd12:3457::9".parse().unwrap(),
            &[parse_fake_range("fd12:3456::1/32").unwrap()]));
        assert!(is_fake_ip_in(&"198.18.9.9".parse().unwrap(),
            &[parse_fake_range("198.18.0.1/16").unwrap()]));
        assert!(parse_fake_range("198.18.0.1/33").is_none());
        assert!(parse_fake_range("nonsense").is_none());
    }
    #[test]
    fn anti_loop_partial_merge_and_ttls() {
        use std::time::Duration;
        let stale: Vec<std::net::IpAddr> =
            vec!["203.0.113.7".parse().unwrap(), "2001:db8::1".parse().unwrap()];
        // AAAA failed: keep stale v6, take fresh v4, not complete.
        let (ips, complete) = merge_family_results(&stale,
            Some(vec!["203.0.113.9".parse().unwrap()]), None);
        assert!(!complete);
        assert!(ips.contains(&"203.0.113.9".parse().unwrap()));
        assert!(ips.contains(&"2001:db8::1".parse().unwrap()));
        assert!(!ips.contains(&"203.0.113.7".parse().unwrap()));
        // Authoritative NODATA replaces its stale half.
        let (ips, complete) = merge_family_results(&stale,
            Some(vec![]), Some(vec!["2001:db8::2".parse().unwrap()]));
        assert!(complete);
        assert_eq!(ips, vec!["2001:db8::2".parse::<std::net::IpAddr>().unwrap()]);
        // Both failed: stale served whole.
        let (ips, complete) = merge_family_results(&stale, None, None);
        assert!(!complete && ips.len() == 2);
        // TTLs: only complete+non-empty earns 600s; partial short;
        // negative 20-30s anti-amplification.
        assert_eq!(anti_loop_retry_delay(true, false), Duration::from_secs(600));
        assert_eq!(anti_loop_retry_delay(false, false), Duration::from_secs(60));
        assert_eq!(anti_loop_retry_delay(false, true), Duration::from_secs(20));
        assert_eq!(anti_loop_retry_delay(true, true), Duration::from_secs(30));
    }
    #[test]
    fn anti_loop_rules_sorted_and_partial_family_is_missing() {
        let mut st = AppState::default();
        for (id, name, server) in [
            ("a", "Partial", "partial.example:15300"),
            ("b", "Full", "full.example:15300"),
            ("c", "Empty", "empty.example:15300"),
        ] {
            st.tsubasa_nodes.push(crate::model::TsubasaNode {
                id: id.into(), name: name.into(), server: server.into(),
                password: "pw".into(), ..Default::default() });
        }
        // Same address set in rotated order must produce the same
        // sorted rule list (no spurious reload on DNS rotation), and
        // a one-family failure counts as missing even though the
        // surviving family produced a rule.
        let (rules, missing) = anti_loop_status_with(&st, |host| match host {
            "partial.example" => (vec!["203.0.113.9".parse().unwrap()], false),
            "full.example" => (vec!["2001:db8::2".parse().unwrap(),
                                     "203.0.113.7".parse().unwrap(),
                                     "203.0.113.7".parse().unwrap()], true),
            _ => (Vec::new(), true),
        });
        assert_eq!(rules, vec![
            "IP-CIDR,203.0.113.7/32,DIRECT,no-resolve".to_string(),
            "IP-CIDR,203.0.113.9/32,DIRECT,no-resolve".to_string(),
            "IP-CIDR6,2001:db8::2/128,DIRECT,no-resolve".to_string()]);
        assert_eq!(missing, vec!["Empty".to_string(), "Partial".to_string()]);
        let (rules2, _) = anti_loop_status_with(&st, |host| match host {
            "partial.example" => (vec!["203.0.113.9".parse().unwrap()], false),
            "full.example" => (vec!["203.0.113.7".parse().unwrap(),
                                     "2001:db8::2".parse().unwrap()], true),
            _ => (Vec::new(), true),
        });
        assert_eq!(rules, rules2);
    }
    #[test]
    fn physical_iface_mask_and_tun_exclusions() {
        let ranges = vec![parse_fake_range("198.18.0.0/15").unwrap()];
        // Header + TUN split-default (/1, mask 00000080 LE) with best
        // metric, a tun0 true default, Meta default, fake-gateway
        // default, and the real eth0 default: eth0 must win.
        let text = "Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\n\
            Meta 00000000 010012C6 0003 0 0 0 00000080 0 0 0\n\
            tun0 00000000 0100A8C0 0003 0 0 0 00000000 0 0 0\n\
            wg0 00000000 0100A8C0 0003 0 0 1 00000000 0 0 0\n\
            eth1 00000000 010012C6 0003 0 0 1 00000000 0 0 0\n\
            eth0 00000000 0102A8C0 0003 0 0 100 00000000 0 0 0\n";
        // eth1 gateway 198.18.0.1 (LE hex 010012C6) is fake -> skipped.
        assert_eq!(parse_physical_default_iface(text, "tsurouter0", &ranges),
            Some("eth0".to_string()));
        // Excluded device name and down flag.
        let text2 = "Iface Destination Gateway Flags RefCnt Use Metric Mask\n\
            tsurouter0 00000000 0102A8C0 0003 0 0 0 00000000\n\
            eth0 00000000 0102A8C0 0002 0 0 0 00000000\n";
        assert_eq!(parse_physical_default_iface(text2, "tsurouter0", &ranges), None);
        assert!(is_known_tun_iface("utun3", ""));
        assert!(is_known_tun_iface("Meta", ""));
        assert!(!is_known_tun_iface("enp3s0", "tsurouter0"));
        assert!(!is_known_tun_iface("eth0", "tsurouter0"));
    }
    #[test]
    fn anti_loop_context_profile_ranges() {
        let mut st = AppState::default();
        st.dns.fake_ip_range = "10.99.0.1/16".into();
        let (tun, ranges) = anti_loop_context(&st);
        assert_eq!(tun, st.settings.tun_device);
        assert!(is_fake_ip_in(&"10.99.1.2".parse().unwrap(), &ranges));
        assert!(is_fake_ip_in(&"198.19.0.1".parse().unwrap(), &ranges));
        // Active profile: its tun.device + fake-ip-range win.
        st.profiles.push(crate::model::ProfileFile {
            id: "p1".into(), name: "x".into(),
            content: "tun:\n  device: mytun9\ndns:\n  fake-ip-range: 28.0.0.1/8\nproxies: []\n".into(),
            ..Default::default() });
        st.active_profile_id = Some("p1".into());
        let (tun, ranges) = anti_loop_context(&st);
        assert_eq!(tun, "mytun9");
        assert!(is_fake_ip_in(&"28.5.5.5".parse().unwrap(), &ranges));
        assert!(!is_fake_ip_in(&"10.99.1.2".parse().unwrap(), &ranges));
    }
    #[test]
    fn no_groups_synthesizes_proxy() {
        let mut st = state_with_tsubasa();
        st.groups.clear();
        let yaml = render_concord_yaml(&st).unwrap();
        assert!(yaml.contains("\"PROXY\""), "{yaml}");
        assert!(yaml.contains("MATCH,PROXY"), "{yaml}");
        assert!(yaml.contains("\"HK-Tsu\""), "{yaml}");
    }
    #[test]
    fn duplicate_names_rejected() {
        let mut st = state_with_tsubasa();
        st.proxy_nodes[0].name = "HK-Tsu".into();
        assert!(st.validate().is_err());
    }
}
