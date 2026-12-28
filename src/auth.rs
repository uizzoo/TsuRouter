use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 { k[..32].copy_from_slice(&Sha256::digest(key)); }
    else { k[..key.len()].copy_from_slice(key); }
    let ipad: Vec<u8> = k.iter().map(|b| b ^ 0x36).collect();
    let opad: Vec<u8> = k.iter().map(|b| b ^ 0x5c).collect();
    let inner = Sha256::digest([ipad.as_slice(), msg].concat());
    Sha256::digest([opad.as_slice(), inner.as_slice()].concat()).into()
}

pub fn random_bytes(n: usize) -> Vec<u8> {
    // Fail closed: silently returning zero bytes would mint a predictable
    // all-zero session token / password salt. A panic only kills the
    // request thread; a zero token compromises the panel.
    use std::io::Read;
    let mut buf = vec![0u8; n];
    let mut f = std::fs::File::open("/dev/urandom")
        .expect("/dev/urandom unavailable; refusing to generate weak randomness");
    f.read_exact(&mut buf)
        .expect("/dev/urandom read failed; refusing to generate weak randomness");
    buf
}
pub fn random_token() -> String {
    random_bytes(32).iter().map(|b| format!("{b:02x}")).collect()
}

/// Iterations written by hash_password. verify_password accepts a
/// window around it (see below), never an arbitrary count from the
/// stored record.
const PBKDF2_ITERATIONS: u32 = 210_000;

/// PBKDF2-HMAC-SHA256, 210k iterations (OWASP 2023 guidance for SHA-256).
pub fn hash_password(password: &str) -> String {
    let salt = random_bytes(16);
    let hash = pbkdf2(password.as_bytes(), &salt, PBKDF2_ITERATIONS);
    format!("pbkdf2-sha256${PBKDF2_ITERATIONS}${}${}",
        STANDARD.encode(&salt), STANDARD.encode(hash))
}
fn pbkdf2(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut block = salt.to_vec(); block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &block);
    let mut out = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for i in 0..32 { out[i] ^= u[i]; }
    }
    out
}
pub fn verify_password(password: &str, record: &str) -> bool {
    let parts: Vec<&str> = record.split('$').collect();
    if parts.len() != 4 || parts[0] != "pbkdf2-sha256" { return false; }
    let Ok(iter) = parts[1].parse::<u32>() else { return false };
    // A tampered record must not turn login into a CPU DoS (huge iter)
    // or a trivially-brute-forced hash (tiny iter). hash_password has
    // only ever written 210k; 100k..=600k leaves room to raise the
    // count later (600k is the current OWASP ceiling for SHA-256)
    // without locking out records written by a newer build, while
    // rejecting anything outside a sane band before doing any work.
    if !(100_000..=600_000).contains(&iter) { return false; }
    let (Ok(salt), Ok(expected)) = (STANDARD.decode(parts[2]), STANDARD.decode(parts[3]))
        else { return false };
    // Likewise bound the decoded fields before hashing: our records
    // carry a 16-byte salt and a 32-byte hash.
    if !(8..=64).contains(&salt.len()) || expected.len() != 32 { return false; }
    let got = pbkdf2(password.as_bytes(), &salt, iter);
    constant_time_eq(&got, &expected)
}
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() { return false; }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn password_roundtrip() {
        let rec = hash_password("correct horse battery staple");
        assert!(verify_password("correct horse battery staple", &rec));
        assert!(!verify_password("wrong", &rec));
        assert!(!verify_password("x", "garbage"));
    }
    #[test]
    fn iteration_window_rejects_tampered_records() {
        // Out-of-window counts are rejected before any PBKDF2 work,
        // even with otherwise well-formed salt/hash fields.
        let salt = STANDARD.encode([7u8; 16]);
        let hash = STANDARD.encode([9u8; 32]);
        for iter in [0, 1, 99_999, 600_001, 2_000_000, u32::MAX] {
            let rec = format!("pbkdf2-sha256${iter}${salt}${hash}");
            assert!(!verify_password("x", &rec), "iter={iter}");
        }
        // In-window counts still verify (lower bound record).
        let salt_bytes = [3u8; 16];
        let got = pbkdf2(b"pw", &salt_bytes, 100_000);
        let rec = format!("pbkdf2-sha256$100000${}${}",
            STANDARD.encode(salt_bytes), STANDARD.encode(got));
        assert!(verify_password("pw", &rec));
        assert!(!verify_password("nope", &rec));
        // Oversized salt / wrong hash length rejected up front.
        let big_salt = STANDARD.encode([1u8; 256]);
        let rec = format!("pbkdf2-sha256$210000${big_salt}${hash}");
        assert!(!verify_password("x", &rec));
        let short_hash = STANDARD.encode([9u8; 16]);
        let rec = format!("pbkdf2-sha256$210000${salt}${short_hash}");
        assert!(!verify_password("x", &rec));
    }
}
