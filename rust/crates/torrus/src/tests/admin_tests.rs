use super::*;
use std::sync::Arc;

const YAML: &str = r#"
ldap:
  url: ldaps://ldap.example.com:636
  bind_dn: cn=svc,dc=example,dc=com
  bind_password: secret
  base_dn: dc=example,dc=com
  user_filter: "(uid={username})"
  allowed_users: [alice]
proxy:
  secret_key: "p8Kq2vN7xR4mT9wY6cJ3hF5sD1aL0zB8"
  secure_cookies: false
  idle_timeout: 900
"#;

fn fixture() -> (tempfile::TempDir, PathBuf, AdminState) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ldapgate.yaml");
    std::fs::write(&path, YAML).unwrap();
    let ldap = ldapgate::Config::from_path(&path).unwrap();
    let auth = ldapgate::AuthState::from_config(ldap).unwrap();
    let config = Config {
        ldap_config: Some(path.clone()),
        admin_users: vec!["alice".to_string()],
        ..Config::default()
    };
    let admin = AdminState::new(&config, Some(auth));
    (dir, path, admin)
}

#[test]
fn snapshot_reads_fingerprint_and_allowed_users() {
    let (_dir, path, admin) = fixture();
    let snapshot = admin.policy_snapshot().unwrap();
    assert_eq!(snapshot.allowed_users, vec!["alice"]);
    assert_eq!(snapshot.fingerprint.len(), 64);
    assert_ne!(snapshot.fingerprint, fingerprint(b"other"));
    assert!(path.exists());
}

#[test]
fn mutate_adds_and_removes_users_and_survives_conflicts() {
    let (_dir, path, admin) = fixture();
    let first = admin.policy_snapshot().unwrap();
    let mutation = admin
        .policy_mutate("bob", true, Some(&first.fingerprint))
        .unwrap();
    assert!(mutation.allowed_users.contains(&"bob".to_string()));
    assert_ne!(mutation.fingerprint, first.fingerprint);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("bob"));
    assert!(text.contains("alice"));
    assert!(!std::fs::metadata(&path).unwrap().permissions().readonly());

    let stale = admin.policy_mutate("carol", true, Some(&first.fingerprint));
    assert!(matches!(stale, Err(PolicyError::Conflict(_))));

    let removed = admin
        .policy_mutate("bob", false, Some(&mutation.fingerprint))
        .unwrap();
    assert!(!removed.allowed_users.iter().any(|user| user == "bob"));
    assert!(admin.disabled_users().contains("bob"));
    let reenabled = admin
        .policy_mutate("bob", true, Some(&removed.fingerprint))
        .unwrap();
    assert!(reenabled.allowed_users.iter().any(|user| user == "bob"));
    assert!(!admin.disabled_users().contains("bob"));
}

#[test]
fn policy_requires_an_allowlist_and_a_real_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ldapgate.yaml");
    std::fs::write(
        &path,
        "ldap:\n  url: ldaps://ldap.example.com:636\n  base_dn: dc=example,dc=com\n  user_filter: \"(uid={username})\"\n  group_dn: CN=app,DC=example,DC=com\nproxy:\n  secret_key: \"p8Kq2vN7xR4mT9wY6cJ3hF5sD1aL0zB8\"\n",
    )
    .unwrap();
    let ldap = ldapgate::Config::from_path(&path).unwrap();
    let auth = ldapgate::AuthState::from_config(ldap).unwrap();
    let config = Config {
        ldap_config: Some(path),
        ..Config::default()
    };
    let admin = AdminState::new(&config, Some(auth));
    assert!(matches!(
        admin.policy_snapshot(),
        Err(PolicyError::Invalid(_))
    ));

    let config = Config {
        ldap_config: None,
        ..Config::default()
    };
    let ldap = ldapgate::Config::from_yaml(YAML).unwrap();
    let auth = ldapgate::AuthState::from_config(ldap).unwrap();
    let admin = AdminState::new(&config, Some(auth));
    assert!(matches!(
        admin.policy_snapshot(),
        Err(PolicyError::Unavailable(_))
    ));
}

#[test]
fn disabled_users_survive_a_restart() {
    let (_dir, path, admin) = fixture();
    let fingerprint = admin.policy_snapshot().unwrap().fingerprint;
    admin
        .policy_mutate("bob", false, Some(&fingerprint))
        .unwrap();
    assert!(admin.disabled_users().contains("bob"));
    assert!(path.with_file_name("ldapgate.yaml.disabled.json").exists());

    let config = Config {
        ldap_config: Some(path.clone()),
        admin_users: vec!["alice".to_string()],
        ..Config::default()
    };
    let ldap = ldapgate::Config::from_path(&path).unwrap();
    let auth = ldapgate::AuthState::from_config(ldap).unwrap();
    let reloaded = AdminState::new(&config, Some(auth));
    assert!(reloaded.disabled_users().contains("bob"));
    assert!(reloaded.is_admin("alice"));
    assert_eq!(reloaded.admin_usernames(), ["alice"]);
}

#[test]
fn csrf_tokens_are_bound_to_the_actor() {
    let (_dir, _path, admin) = fixture();
    let (token, ttl) = admin.csrf_issue("alice");
    assert_eq!(ttl, 3600);
    assert!(admin.csrf_valid("alice", &token));
    assert!(admin.csrf_valid("ALICE", &token));
    assert!(!admin.csrf_valid("bob", &token));
    assert!(!admin.csrf_valid("alice", "wrong"));
    let (other, _) = admin.csrf_issue("bob");
    assert!(admin.csrf_valid("bob", &other));
    assert!(!admin.csrf_valid("alice", &other));
}

#[test]
fn backups_are_pruned_and_admin_identity_is_case_insensitive() {
    let (_dir, path, admin) = fixture();
    let mut current = admin.policy_snapshot().unwrap().fingerprint;
    for index in 0..8 {
        current = admin
            .policy_mutate(&format!("user{index}"), true, Some(&current))
            .unwrap()
            .fingerprint;
    }
    let backups = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("ldapgate.yaml.bak-")
        })
        .count();
    assert!(backups <= BACKUP_RETENTION);
    assert!(admin.is_admin("Alice"));
    assert!(!admin.is_admin("bob"));
    assert!(!admin.is_admin(""));
    assert!(!admin.secure_cookies());
    let _ = Arc::new(());
}
