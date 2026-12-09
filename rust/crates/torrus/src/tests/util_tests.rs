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
        "0.1.2.3",
        "255.255.255.255",
        "224.0.0.1",
        "240.0.0.1",
        "198.18.0.1",
        "192.88.99.1",
        "192.0.0.1",
        "192.0.2.1",
        "198.51.100.1",
        "203.0.113.1",
        "::",
        "::1",
        "ff02::1",
        "fc00::1",
        "fe80::1",
        "fec0::1",
        "2001:db8::1",
        "::ffff:10.0.0.1",
    ] {
        assert!(is_non_public_ip(ip.parse().unwrap()), "{ip}");
    }
    for ip in [
        "1.1.1.1",
        "93.184.216.34",
        "2001:470::1",
        "2606:4700:4700::1111",
    ] {
        assert!(!is_non_public_ip(ip.parse().unwrap()), "{ip}");
    }
}

#[test]
fn owner_matches_enforces_exact_ownership() {
    assert!(owner_matches("", ""));
    assert!(owner_matches("", "  "));
    assert!(!owner_matches("alice", ""));
    assert!(!owner_matches("", "alice"));
    assert!(owner_matches("Alice", "alice"));
    assert!(!owner_matches("alice", "bob"));
}
