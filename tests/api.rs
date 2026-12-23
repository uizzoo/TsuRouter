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
    // Generated Concord YAML contains the tsubasa socks outbound + group.
    let (status, body) = http(port, "GET", "/api/v1/config/concord.yaml", Some(&token), None);
    assert_eq!(status, 200);
    assert!(body.contains("HK-Tsu") && body.contains("socks5"), "{body}");
    // State must not leak hashes/secret.
    let (_, body) = http(port, "GET", "/api/v1/state", Some(&token), None);
    assert!(!body.contains("pbkdf2"), "{body}");
    assert!(!body.contains("concordSecret"), "{body}");
    // Panel HTML is served.
    let (status, body) = http(port, "GET", "/", None, None);
    assert_eq!(status, 200); assert!(body.contains("TsuRouter"));
    let _ = std::fs::remove_dir_all(&dir);
}
