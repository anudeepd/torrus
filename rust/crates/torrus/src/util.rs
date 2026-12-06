//! Shared helpers: IDs, POSIX paths, and wire-value coercion.

use std::net::IpAddr;

use rand::RngCore;
use serde_json::Value;

/// IDs accepted from the browser. Bounded and restricted to a URL-safe
/// alphabet so they can never be interpreted as a path or an option.
pub fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn random_token(bytes: usize) -> String {
    use base64::Engine as _;
    let mut raw = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut raw);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

/// Random 32-character lowercase hex identifier, used for upload sessions.
pub fn random_hex_32() -> String {
    let mut raw = [0u8; 16];
    rand::rng().fill_bytes(&mut raw);
    let mut out = String::with_capacity(32);
    for byte in raw {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn as_u64(value: Option<&Value>, default: u64) -> u64 {
    match value {
        None | Some(Value::Null) => default,
        Some(Value::Number(n)) => n.as_u64().unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        Some(_) => default,
    }
}

pub fn as_u32(value: Option<&Value>, default: u32) -> u32 {
    as_u64(value, default as u64).try_into().unwrap_or(default)
}

pub fn as_str<'a>(value: Option<&'a Value>, default: &'a str) -> &'a str {
    match value {
        Some(Value::String(s)) => s,
        _ => default,
    }
}

pub fn as_bool(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(v)) => *v,
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0) != 0,
        Some(Value::String(s)) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => false,
    }
}

/// Resolve a remote POSIX path:
/// `~` expands to the SFTP home, absolute paths stay absolute, relative paths
/// resolve against the tab's current directory, and `.`/`..` collapse.
pub fn resolve_remote_path(cwd: &str, raw: &str, home: &str) -> String {
    let raw = raw.trim();
    let raw = if raw.is_empty() { "." } else { raw };
    let home_dir = if home.is_empty() { "." } else { home };
    if raw == "~" {
        return normpath(home_dir);
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return normpath(&join(home_dir, rest));
    }
    if raw.starts_with('/') {
        return normpath(raw);
    }
    let base = if cwd.is_empty() || cwd == "." {
        "."
    } else {
        cwd
    };
    normpath(&join(base, raw))
}

pub fn join(base: &str, name: &str) -> String {
    if base.is_empty() || base == "." {
        name.to_string()
    } else if base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

/// POSIX `normpath`: collapse `//`, `.` and resolve `..` without touching the
/// filesystem (the remote side owns the actual symlinks).
pub fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if matches!(parts.last(), Some(last) if *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    match (absolute, joined.is_empty()) {
        (true, true) => "/".to_string(),
        (true, false) => format!("/{joined}"),
        (false, true) => ".".to_string(),
        (false, false) => joined,
    }
}

pub fn basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_string()
}

pub fn dirname(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some(("", _)) => "/".to_string(),
        Some((dir, _)) => dir.to_string(),
        None => ".".to_string(),
    }
}

/// Make archive names unique using the `"name (2).ext"` convention.
pub fn dedupe_arcname(arcname: &str, taken: &mut std::collections::HashSet<String>) -> String {
    if taken.insert(arcname.to_string()) {
        return arcname.to_string();
    }
    let (directory, sep, filename) = match arcname.rfind('/') {
        Some(index) => (&arcname[..index], "/", &arcname[index + 1..]),
        None => ("", "", arcname),
    };
    let (stem, dot, ext) = match filename.rfind('.') {
        Some(index) if index > 0 => (&filename[..index], ".", &filename[index + 1..]),
        _ => (filename, "", ""),
    };
    let mut index = 2u64;
    loop {
        let candidate = if dot.is_empty() {
            format!("{directory}{sep}{stem} ({index})")
        } else {
            format!("{directory}{sep}{stem} ({index}){dot}{ext}")
        };
        if taken.insert(candidate.clone()) {
            return candidate;
        }
        index += 1;
    }
}

/// True when an IP is not reachable from the public internet, including
/// RFC 6598 shared space.
pub fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let bits = u32::from(v4);
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || (bits & 0xff00_0000) == 0x0000_0000 // 0.0.0.0/8
                || (bits & 0xff00_0000) == 0x7f00_0000 // 127.0.0.0/8
                || (bits & 0xffff_0000) == 0xa9fe_0000 // 169.254.0.0/16
                || (bits & 0xf000_0000) == 0xf000_0000 // 240.0.0.0/4
                || (bits & 0xffc0_0000) == 0x6440_0000 // 100.64.0.0/10
                || (bits & 0xffff_ff00) == 0xc000_0000 // 192.0.0.0/24
                || (bits & 0xffff_ff00) == 0xc000_0200 // 192.0.2.0/24
                || (bits & 0xffff_ff00) == 0xc633_6400 // 198.51.100.0/24
                || (bits & 0xffff_ff00) == 0xcb00_7100 // 203.0.113.0/24
                || (bits & 0xfffe_0000) == 0xc612_0000 // 198.18.0.0/15 benchmarking
                || (bits & 0xffff_ff00) == 0xc058_6300 // 192.88.99.0/24 6to4 relay
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segments[0] & 0xfe00) == 0xfc00 // unique local
                || (segments[0] & 0xffc0) == 0xfe80 // link-local
                || (segments[0] & 0xff00) == 0xff00 // multicast
                || (segments[0] & 0xffc0) == 0xfec0 // deprecated site-local
                || (segments[0] == 0x2001 && segments[1] == 0x0db8) // documentation
                || v6.to_ipv4_mapped().is_some_and(|v4| is_non_public_ip(IpAddr::V4(v4)))
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn ids_are_strict() {
        assert!(valid_id("abc-123_X"));
        assert!(!valid_id(""));
        assert!(!valid_id("../../etc/passwd"));
        assert!(!valid_id("a.b"));
        assert!(!valid_id(&"a".repeat(65)));
    }

    #[test]
    fn paths_match_posix_normpath() {
        assert_eq!(resolve_remote_path("/home/me", ".", "/home/me"), "/home/me");
        assert_eq!(
            resolve_remote_path("/home/me", "~/x", "/home/me"),
            "/home/me/x"
        );
        assert_eq!(
            resolve_remote_path("/home/me", "../../etc/passwd", "/home/me"),
            "/etc/passwd"
        );
        assert_eq!(resolve_remote_path(".", "foo", "."), "foo");
        assert_eq!(resolve_remote_path("/", "a/./b/../c", "/"), "/a/c");
        assert_eq!(normpath("//a///b"), "/a/b");
        assert_eq!(basename("/a/b/"), "b");
        assert_eq!(dirname("/a/b"), "/a");
        assert_eq!(dirname("b"), ".");
    }

    #[test]
    fn archive_names_get_stable_suffixes() {
        let mut taken = std::collections::HashSet::new();
        assert_eq!(dedupe_arcname("a.txt", &mut taken), "a.txt");
        assert_eq!(dedupe_arcname("a.txt", &mut taken), "a (2).txt");
        assert_eq!(dedupe_arcname("a.txt", &mut taken), "a (3).txt");
        assert_eq!(dedupe_arcname("Makefile", &mut taken), "Makefile");
        assert_eq!(dedupe_arcname("Makefile", &mut taken), "Makefile (2)");
    }

    #[test]
    fn json_coercions_cover_every_shape() {
        use serde_json::json;
        assert_eq!(as_u64(None, 7), 7);
        assert_eq!(as_u64(Some(&json!(null)), 7), 7);
        assert_eq!(as_u64(Some(&json!(42)), 7), 42);
        assert_eq!(as_u64(Some(&json!("42")), 7), 42);
        assert_eq!(as_u64(Some(&json!("bad")), 7), 7);
        assert_eq!(as_u64(Some(&json!({})), 7), 7);
        assert_eq!(as_u32(Some(&json!(42)), 7), 42);
        assert_eq!(as_u32(Some(&json!(u64::MAX)), 7), 7);
        assert_eq!(as_str(Some(&json!("x")), "d"), "x");
        assert_eq!(as_str(Some(&json!(1)), "d"), "d");
        assert!(as_bool(Some(&json!(true))));
        assert!(!as_bool(Some(&json!(false))));
        assert!(as_bool(Some(&json!(1))));
        assert!(!as_bool(Some(&json!(0))));
        for value in ["1", "true", "YES", " on "] {
            assert!(as_bool(Some(&json!(value))), "{value}");
        }
        for value in ["0", "false", "no", "off", ""] {
            assert!(!as_bool(Some(&json!(value))), "{value}");
        }
        assert!(!as_bool(None));
    }

    #[test]
    fn path_helpers_cover_empty_and_root_inputs() {
        assert_eq!(resolve_remote_path("", "", ""), ".");
        assert_eq!(resolve_remote_path("", "~", ""), ".");
        assert_eq!(resolve_remote_path("", "a", ""), "a");
        assert_eq!(resolve_remote_path("/a", "", "/home"), "/a");
        assert_eq!(resolve_remote_path(".", "/x", "."), "/x");
        assert_eq!(join("", "a"), "a");
        assert_eq!(join(".", "a"), "a");
        assert_eq!(join("/a/", "b"), "/a/b");
        assert_eq!(join("/a", "b"), "/a/b");
        assert_eq!(normpath(""), ".");
        assert_eq!(normpath("/"), "/");
        assert_eq!(normpath(".."), "..");
        assert_eq!(normpath("/.."), "/");
        assert_eq!(normpath("../a"), "../a");
        assert_eq!(normpath("../../a"), "../../a");
        assert_eq!(basename("/"), "/");
        assert_eq!(dirname("/"), ".");
        assert_eq!(dirname("/a"), "/");
        assert_eq!(dirname("a/"), ".");
        let mut taken = std::collections::HashSet::new();
        assert_eq!(dedupe_arcname(".bashrc", &mut taken), ".bashrc");
        assert_eq!(dedupe_arcname(".bashrc", &mut taken), ".bashrc (2)");
        assert_eq!(dedupe_arcname("dir/a", &mut taken), "dir/a");
        assert_eq!(dedupe_arcname("dir/a", &mut taken), "dir/a (2)");
    }

    #[test]
    fn random_identifiers_have_the_expected_shape() {
        let token = random_token(24);
        assert_eq!(token.len(), 32);
        assert!(
            token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
        let hex = random_hex_32();
        assert_eq!(hex.len(), 32);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(random_hex_32(), random_hex_32());
    }

    #[test]
    fn private_ranges_are_blocked() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.5",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "198.18.0.1",
            "192.88.99.1",
            "fec0::1",
        ] {
            assert!(is_non_public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "93.184.216.34", "2606:4700:4700::1111"] {
            assert!(!is_non_public_ip(ip.parse().unwrap()), "{ip}");
        }
    }
}
