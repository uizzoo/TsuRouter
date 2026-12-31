use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;
use tsurouter::server::{serve, App};
use tsurouter::store::Store;

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<&str>)
    -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nX-TsuRouter: 1\r\n");
    if let Some(t) = token { req.push_str(&format!("Authorization: Bearer {t}\r\n")); }
    if let Some(b) = body {
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    if let Some(b) = body { req.push_str(b); }
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let status: u16 = raw.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
    (status, body)
}

#[test]
fn full_panel_flow() {
    let dir = std::env::temp_dir().join(format!("tsurouter-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::open(&dir).unwrap();
    let app = App::new(store);
    // Pick a free port.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    std::thread::spawn(move || { let _ = serve(app, &format!("127.0.0.1:{port}")); });
    std::thread::sleep(Duration::from_millis(300));

    let (status, body) = http(port, "GET", "/api/v1/health", None, None);
    assert_eq!(status, 200); assert!(body.contains("\"setupRequired\":true"), "{body}");
    // Unauthenticated state access is refused.
    assert_eq!(http(port, "GET", "/api/v1/state", None, None).0, 401);
    // Setup + login.
    assert_eq!(http(port, "POST", "/api/v1/auth/setup", None,
        Some(r#"{"password":"test-password-123"}"#)).0, 200);
    assert_eq!(http(port, "POST", "/api/v1/auth/setup", None,
        Some(r#"{"password":"test-password-123"}"#)).0, 409);
    let (status, body) = http(port, "POST", "/api/v1/auth/login", None,
        Some(r#"{"password":"test-password-123"}"#));
    assert_eq!(status, 200, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let token = v["token"].as_str().unwrap().to_string();
    assert_eq!(http(port, "POST", "/api/v1/auth/login", None,
        Some(r#"{"password":"wrong"}"#)).0, 401);
    // Import a tsubasa node + a VLESS node, both land in the unified namespace.
    let (status, body) = http(port, "POST", "/api/v1/tsubasa/import", Some(&token),
        Some(r#"{"text":"tsubasa://pw@main.example:15300?look=quic&sni=www.bing.com#HK-Tsu\nvless://11111111-2222-3333-4444-555555555555@s.example:443?security=tls&sni=s.example#JP"}"#));
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"added\":1"), "{body}");
    // Generated Concord YAML: one socks5 outbound named after the node.
    let (status, body) = http(port, "GET", "/api/v1/config/concord.yaml", Some(&token), None);
    assert_eq!(status, 200);
    assert!(body.contains("HK-Tsu") && body.contains("socks5"), "{body}");
    // A second tsubasa node gets its own named socks5 outbound + port.
    let (status, _) = http(port, "POST", "/api/v1/tsubasa/import", Some(&token),
        Some(r#"{"text":"tsubasa://pw2@other.example:15300?look=quic&sni=www.bing.com#SG-Tsu"}"#));
    assert_eq!(status, 200);
    let (_, body) = http(port, "GET", "/api/v1/config/concord.yaml", Some(&token), None);
    assert!(body.contains("HK-Tsu") && body.contains("SG-Tsu"), "{body}");
    assert!(body.contains("21000") && body.contains("21004"), "{body}");
    // State must not leak hashes/secret.
    let (_, body) = http(port, "GET", "/api/v1/state", Some(&token), None);
    assert!(!body.contains("pbkdf2"), "{body}");
    assert!(!body.contains("concordSecret"), "{body}");
    // Panel HTML is served.
    let (status, body) = http(port, "GET", "/", None, None);
    assert_eq!(status, 200); assert!(body.contains("TsuRouter"));
    // Defaults: panel on, controller LAN-facing for zashboard.
    let (_, body) = http(port, "GET", "/api/v1/state", Some(&token), None);
    let mut v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["settings"]["panelEnabled"], true, "{body}");
    assert_eq!(v["settings"]["concordController"], "0.0.0.0:19090", "{body}");
    // Tsubasa global settings save -> overview metrics effectiveSettings.
    v["settings"]["adaptiveBusySecs"] = serde_json::json!(10);
    v["settings"]["adaptiveBusyConns"] = serde_json::json!(15);
    v["settings"]["adaptiveCooldownSecs"] = serde_json::json!(60);
    v["settings"]["yamabikoIdleSleepMins"] = serde_json::json!(5);
    let settings = v["settings"].to_string();
    assert_eq!(http(port, "PUT", "/api/v1/settings", Some(&token), Some(&settings)).0, 200);
    let (status, body) = http(port, "GET", "/api/v1/metrics", Some(&token), None);
    assert_eq!(status, 200, "{body}");
    let m: serde_json::Value = serde_json::from_str(&body).unwrap();
    let es = &m["cores"]["effectiveSettings"];
    assert_eq!(es["adaptiveBusySecs"], 10, "{body}");
    assert_eq!(es["adaptiveBusyConns"], 15, "{body}");
    assert_eq!(es["adaptiveCooldownSecs"], 60, "{body}");
    assert_eq!(es["yamabikoIdleSleepMins"], 5, "{body}");
    // Turn the panel off -> bare-core mode: static status page + health only.
    v["settings"]["panelEnabled"] = serde_json::json!(false);
    let settings = v["settings"].to_string();
    assert_eq!(http(port, "PUT", "/api/v1/settings", Some(&token), Some(&settings)).0, 200);
    let (status, body) = http(port, "GET", "/", None, None);
    assert_eq!(status, 200); assert!(body.contains("裸核模式"), "{body}");
    let (status, body) = http(port, "GET", "/api/v1/health", None, None);
    assert_eq!(status, 200); assert!(body.contains("\"panel\":false"), "{body}");
    assert_eq!(http(port, "GET", "/api/v1/state", Some(&token), None).0, 404);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn controller_setting_is_never_rewritten() {
    let dir = std::env::temp_dir()
        .join(format!("tsurouter-test-migrate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("state.json"),
        r#"{"settings":{"concordController":"127.0.0.1:19090"}}"#).unwrap();
    let store = Store::open(&dir).unwrap();
    let state = store.snapshot();
    assert_eq!(state.settings.concord_controller, "127.0.0.1:19090");
    assert!(state.settings.panel_enabled);
    assert_eq!(state.settings.controller_dial_addr(), "127.0.0.1:19090");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ssh_menu_imports_node_and_shows_zashboard_info() {
    use std::process::{Command, Stdio};
    let dir = std::env::temp_dir()
        .join(format!("tsurouter-test-menu-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut child = Command::new(env!("CARGO_BIN_EXE_tsurouter"))
        .args(["menu", "--data"]).arg(&dir)
        .stdin(Stdio::piped()).stdout(Stdio::piped())
        .spawn().unwrap();
    child.stdin.take().unwrap()
        .write_all(b"1
tsubasa://pw@main.example:15300?look=quic&sni=www.bing.com#HK-Tsu
5
0
")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("已导入 新增 1"), "{text}");
    assert!(text.contains("zashboard 后端地址: http://<LXC-IP>:19090"), "{text}");
    let state = std::fs::read_to_string(dir.join("state.json")).unwrap();
    assert!(state.contains("HK-Tsu"), "{state}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn settings_empty_tiers_array_keeps_custom_thresholds() {
    // Regression: PUT settings with adaptivePathTiersKbps=[] and
    // no adaptivePathKbps used to persist [] + the serde-default
    // 512 unit, wiping saved per-tier thresholds. Empty means
    // pre-tier/missing and must keep the saved values.
    let dir = std::env::temp_dir()
        .join(format!("tsurouter-test-tiers-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::open(&dir).unwrap();
    let app = App::new(store);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    std::thread::spawn(move || { let _ = serve(app, &format!("127.0.0.1:{port}")); });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(http(port, "POST", "/api/v1/auth/setup", None,
        Some(r#"{"password":"test-password-123"}"#)).0, 200);
    let (_, body) = http(port, "POST", "/api/v1/auth/login", None,
        Some(r#"{"password":"test-password-123"}"#));
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let token = v["token"].as_str().unwrap().to_string();
    let settings = |port| -> serde_json::Value {
        let (_, body) = http(port, "GET", "/api/v1/state", Some(&token), None);
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["settings"].clone()
    };
    let mut s = settings(port);
    s["adaptivePathKbps"] = serde_json::json!(100);
    s["adaptivePathTiersKbps"] = serde_json::json!([100, 200, 300, 400, 500, 600, 700]);
    assert_eq!(http(port, "PUT", "/api/v1/settings", Some(&token),
        Some(&s.to_string())).0, 200);
    // Empty array + no unit: keep custom tiers.
    let mut s = settings(port);
    s["adaptivePathTiersKbps"] = serde_json::json!([]);
    s.as_object_mut().unwrap().remove("adaptivePathKbps");
    assert_eq!(http(port, "PUT", "/api/v1/settings", Some(&token),
        Some(&s.to_string())).0, 200);
    let s = settings(port);
    assert_eq!(s["adaptivePathKbps"], 100, "{s}");
    assert_eq!(s["adaptivePathTiersKbps"],
        serde_json::json!([100, 200, 300, 400, 500, 600, 700]), "{s}");
    // Old cached page shape: no tiers field at all, unit unchanged
    // (it only ever knew the 2-path value) -- keep custom tiers.
    let mut s = settings(port);
    s.as_object_mut().unwrap().remove("adaptivePathTiersKbps");
    assert_eq!(http(port, "PUT", "/api/v1/settings", Some(&token),
        Some(&s.to_string())).0, 200);
    let s = settings(port);
    assert_eq!(s["adaptivePathTiersKbps"],
        serde_json::json!([100, 200, 300, 400, 500, 600, 700]), "{s}");
    // Invalid legacy unit must reject, not clamp-derive: 0 used to
    // become tiers 1/4/10... and pin paths at the cap.
    for unit in [0, 2_000_000] {
        let mut s = settings(port);
        s["adaptivePathTiersKbps"] = serde_json::json!([]);
        s["adaptivePathKbps"] = serde_json::json!(unit);
        assert_eq!(http(port, "PUT", "/api/v1/settings", Some(&token),
            Some(&s.to_string())).0, 400, "unit {unit}");
    }
    let s = settings(port);
    assert_eq!(s["adaptivePathKbps"], 100, "{s}");
    assert_eq!(s["adaptivePathTiersKbps"],
        serde_json::json!([100, 200, 300, 400, 500, 600, 700]), "{s}");
    // Empty array + changed unit: old-page semantics, derive ratios.
    let mut s = settings(port);
    s["adaptivePathTiersKbps"] = serde_json::json!([]);
    s["adaptivePathKbps"] = serde_json::json!(768);
    assert_eq!(http(port, "PUT", "/api/v1/settings", Some(&token),
        Some(&s.to_string())).0, 200);
    let s = settings(port);
    assert_eq!(s["adaptivePathTiersKbps"],
        serde_json::json!([768, 3072, 7680, 15360, 24576, 36864, 49152]), "{s}");
    let _ = std::fs::remove_dir_all(&dir);
}
