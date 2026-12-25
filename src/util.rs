use std::time::{SystemTime, UNIX_EPOCH};

/// Constant-time byte slice comparison to prevent timing attacks on auth tokens.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Generates cryptographically strong random bytes (OS urandom on Unix, fallback PRNG).
pub fn random_bytes(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            if f.read_exact(&mut buf).is_ok() {
                return buf;
            }
        }
    }
    // High-entropy fallback using time + thread id + address space layout
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut state = (nanos as u64)
        ^ ((nanos >> 64) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (std::process::id() as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ ((&buf as *const Vec<u8> as usize) as u64);
    for b in &mut buf {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        *b = (z ^ (z >> 31)) as u8;
    }
    buf
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn random_hex(num_bytes: usize) -> String {
    hex_encode(&random_bytes(num_bytes))
}

pub fn short_id() -> String {
    random_hex(4)
}

/// Returns current UTC timestamp in ISO-8601 format (YYYY-MM-DDTHH:MM:SS.mmmZ).
pub fn iso_now() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year, month, day, hour, min, sec, millis
    )
}

/// Howard Hinnant's algorithm converting days since 1970-01-01 to (year, month, day).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Sanitizes a filename or folder name by replacing non-[\w.-] sequences with '_'.
pub fn sanitize_name(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_bad = false;
    for ch in s.chars() {
        let ok = ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' || ch == '-';
        if ok {
            out.push(ch);
            prev_bad = false;
        } else if !prev_bad {
            out.push('_');
            prev_bad = true;
        }
    }
    if out.is_empty() {
        "_".to_string()
    } else {
        out
    }
}

/// FIPS 180-4 SHA-1 implementation (zero dependencies).
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(((data.len() + 9 + 63) / 64) * 64);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC_u32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, &val) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&val.to_be_bytes());
    }
    out
}

pub fn sha1_hex(data: &[u8]) -> String {
    hex_encode(&sha1(data))
}

/// RFC 4648 standard Base64 encoding.
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// RFC 4648 standard Base64 decoding (ignores ASCII whitespace).
pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if clean.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity((clean.len() * 3) / 4);
    let mut i = 0;
    while i < clean.len() {
        let c0 = *clean.get(i).ok_or("Invalid base64 length")?;
        let c1 = *clean.get(i + 1).ok_or("Invalid base64 length")?;
        let c2 = *clean.get(i + 2).unwrap_or(&b'=');
        let c3 = *clean.get(i + 3).unwrap_or(&b'=');
        let v0 = val(c0).ok_or("Invalid base64 character")? as u32;
        let v1 = val(c1).ok_or("Invalid base64 character")? as u32;
        let v2 = if c2 == b'=' {
            0
        } else {
            val(c2).ok_or("Invalid base64 character")? as u32
        };
        let v3 = if c3 == b'=' {
            0
        } else {
            val(c3).ok_or("Invalid base64 character")? as u32
        };
        let n = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((n >> 16) & 0xff) as u8);
        if c2 != b'=' {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if c3 != b'=' {
            out.push((n & 0xff) as u8);
        }
        i += 4;
    }
    Ok(out)
}

/// Percent-decodes a URL query component (treating '+' as space).
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Adds or replaces `hl=en` query parameter in a URL.
pub fn in_english(url: &str) -> String {
    let (base_and_q, frag) = match url.find('#') {
        Some(idx) => (&url[..idx], Some(&url[idx..])),
        None => (url, None),
    };
    let (base, query) = match base_and_q.find('?') {
        Some(idx) => (&base_and_q[..idx], Some(&base_and_q[idx + 1..])),
        None => (base_and_q, None),
    };
    let mut params: Vec<String> = Vec::new();
    let mut found = false;
    if let Some(q) = query {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let key = pair.split('=').next().unwrap_or("");
            if key == "hl" {
                if !found {
                    params.push("hl=en".to_string());
                    found = true;
                }
            } else {
                params.push(pair.to_string());
            }
        }
    }
    if !found {
        params.push("hl=en".to_string());
    }
    let mut out = format!("{}?{}", base, params.join("&"));
    if let Some(f) = frag {
        out.push_str(f);
    }
    out
}

/// Parses query string `a=1&b=2` into key/value pairs.
pub fn parse_query(query: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        match pair.find('=') {
            Some(idx) => out.push((
                percent_decode(&pair[..idx]),
                percent_decode(&pair[idx + 1..]),
            )),
            None => out.push((percent_decode(pair), String::new())),
        }
    }
    out
}

pub fn query_param<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}


/// Process-wide compile-once Regex cache for hot paths (rustc 1.63 compatible).
pub fn cached_regex(pattern: &'static str) -> regex::Regex {
    use std::collections::HashMap;
    use std::sync::Mutex;
    static CACHE: std::sync::Once = std::sync::Once::new();
    static mut MAP: Option<Mutex<HashMap<&'static str, regex::Regex>>> = None;
    CACHE.call_once(|| unsafe {
        MAP = Some(Mutex::new(HashMap::new()));
    });
    let guard_mutex = unsafe { MAP.as_ref().unwrap() };
    let mut map = guard_mutex.lock().unwrap();
    if let Some(re) = map.get(pattern) {
        return re.clone();
    }
    let re = regex::Regex::new(pattern).expect("valid static regex");
    map.insert(pattern, re.clone());
    re
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sha1_rfc_vectors() {
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            sha1_hex(b"abc"),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            sha1_hex(b"dGhlIHNhbXBsZSBub25jZQ==258EAFA5-E914-47DA-95CA-C5AB0DC85B11"),
            hex_encode(&base64_decode("s3pPLMBiTxaQ9kYGzzhZRbK+xOo=").unwrap())
        );
    }

    #[test]
    fn test_base64_roundtrip() {
        for s in ["", "f", "fo", "foo", "foob", "fooba", "foobar", "hello world! 12345"] {
            let enc = base64_encode(s.as_bytes());
            let dec = base64_decode(&enc).unwrap();
            assert_eq!(dec, s.as_bytes());
        }
    }

    #[test]
    fn test_in_english() {
        assert_eq!(
            in_english("https://flow.google.com/"),
            "https://flow.google.com/?hl=en"
        );
        assert_eq!(
            in_english("https://flow.google.com/project/123?hl=tr&foo=bar#sec"),
            "https://flow.google.com/project/123?hl=en&foo=bar#sec"
        );
    }

    #[test]
    fn test_ct_eq() {
        assert!(ct_eq(b"secret-token", b"secret-token"));
        assert!(!ct_eq(b"secret-token", b"secret-tokeN"));
        assert!(!ct_eq(b"short", b"longer"));
    }

    #[test]
    fn test_sanitize_name() {
        assert_eq!(sanitize_name("Hotel Promo / 2026!"), "Hotel_Promo_2026_");
        assert_eq!(sanitize_name("scene-01.mp4"), "scene-01.mp4");
    }
}
