use super::*;

#[test]
fn resolves_first_matching_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config");
    std::fs::write(
        &path,
        "\
Host prod
  HostName prod.example.com
  User deploy
  Port 2222
  IdentityFile ~/.ssh/prod

Host *.internal
  User internal

Host *
  User fallback
  IdentityFile relative-key
",
    )
    .unwrap();
    let resolved = resolve(&path, "prod");
    assert_eq!(resolved.hostname.as_deref(), Some("prod.example.com"));
    assert_eq!(resolved.user.as_deref(), Some("deploy"));
    assert_eq!(resolved.port, Some(2222));
    assert_eq!(resolved.identity_files[0], home_dir().join(".ssh/prod"));
    let wildcard = resolve(&path, "db.internal");
    assert_eq!(wildcard.user.as_deref(), Some("internal"));
    assert_eq!(wildcard.identity_files[0], dir.path().join("relative-key"));
}

#[test]
fn negation_wins() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config");
    std::fs::write(&path, "Host *.example.com !bad.example.com\n  User x\n").unwrap();
    assert_eq!(
        resolve(&path, "good.example.com").user.as_deref(),
        Some("x")
    );
    assert!(resolve(&path, "bad.example.com").user.is_none());
}

#[test]
fn parser_covers_ignored_and_duplicate_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config");
    std::fs::write(
        &path,
        "BareKeyword\nHostName ignored-before-host\n\
             Host prod\n  HostName first.example\n  HostName second.example\n\
             User first\n  User second\n  Port 2222\n  Port 2223\n\
             ProxyJump jump.example\n  ProxyJump other.example\n\
             IdentityFile ~\n  IdentityFile ~/key\n  IdentityFile = /abs/key\n\
             BadKey value\nHost *\n  User fallback\n",
    )
    .unwrap();
    let resolved = resolve(&path, "prod");
    assert_eq!(resolved.hostname.as_deref(), Some("first.example"));
    assert_eq!(resolved.user.as_deref(), Some("first"));
    assert_eq!(resolved.port, Some(2222));
    assert_eq!(resolved.proxy_jump.as_deref(), Some("jump.example"));
    assert_eq!(resolved.identity_files[0], home_dir());
    assert_eq!(resolved.identity_files[1], home_dir().join("key"));
    assert_eq!(resolved.identity_files[2], PathBuf::from("/abs/key"));
}

#[test]
fn keyword_and_glob_edge_cases() {
    assert!(split_keyword("BareKeyword").is_none());
    assert!(split_keyword("Key = ").is_none());
    assert!(split_keyword("= value").is_none());
    assert_eq!(split_keyword("Key=value"), Some(("Key", "value")));
    assert!(glob_match("foo*", "foo"));
    assert!(glob_match("f?o", "foo"));
    assert!(!glob_match("foo", "bar"));
    assert!(!block_matches(&["!bad".to_string()], "bad"));
}

#[test]
fn missing_config_is_empty() {
    let resolved = resolve(Path::new("/does/not/exist"), "host");
    assert!(resolved.hostname.is_none());
    assert!(resolved.identity_files.is_empty());
}
