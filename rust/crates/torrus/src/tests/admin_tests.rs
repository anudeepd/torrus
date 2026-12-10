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

    // If a user is re-enabled externally (e.g. by python-final), startup reconciles the sidecar.
    std::fs::write(
        &path,
        YAML.replace("allowed_users: [alice]", "allowed_users: [alice, bob]"),
    )
    .unwrap();
    let ldap = ldapgate::Config::from_path(&path).unwrap();
    let auth = ldapgate::AuthState::from_config(ldap).unwrap();
    let reconciled = AdminState::new(&config, Some(auth));
    assert!(!reconciled.is_user_revoked("bob"));
    let sidecar: Vec<String> = serde_json::from_slice(
        &std::fs::read(path.with_file_name("ldapgate.yaml.disabled.json")).unwrap(),
    )
    .unwrap();
    assert!(sidecar.is_empty());

    // Missing or group_dn-only policy files leave disabled entries untouched.
    let mut keep = HashSet::from(["carol".to_string()]);
    let sidecar_path = path.with_file_name("keep.disabled.json");
    reconcile_disabled(
        &path.with_file_name("missing.yaml"),
        &mut keep,
        &sidecar_path,
    );
    assert!(keep.contains("carol"));
    let group_only = path.with_file_name("group-only.yaml");
    std::fs::write(
        &group_only,
        YAML.replace("allowed_users: [alice]", "group_dn: cn=ops"),
    )
    .unwrap();
    reconcile_disabled(&group_only, &mut keep, &sidecar_path);
    assert!(keep.contains("carol"));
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

    for index in 0..MAX_CSRF_TOKENS {
        let _ = admin.csrf_issue(&format!("user-{index}"));
    }
    let count = admin.inner.csrf.lock().unwrap().len();
    assert_eq!(count, MAX_CSRF_TOKENS);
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

#[test]
fn policy_errors_map_and_display() {
    let io = PolicyError::from(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"));
    assert!(io.to_string().contains("cannot be accessed"));
    let yaml =
        PolicyError::from(serde_norway::from_str::<serde_norway::Value>("[bad").unwrap_err());
    assert!(yaml.to_string().contains("not valid YAML"));
    let conflict = PolicyError::Conflict("conflict".to_string());
    assert_eq!(format!("{conflict}"), "conflict");
    assert_eq!(policy_error(&conflict).0, 409);
    assert_eq!(
        policy_error(&PolicyError::Invalid("invalid".to_string())).0,
        400
    );
    assert_eq!(
        policy_error(&PolicyError::Unavailable("unavailable".to_string())).0,
        503
    );
}

#[test]
fn subscribe_receives_published_events() {
    let (_dir, _path, admin) = fixture();
    let mut events = admin.subscribe();
    admin.publish("test", json!({"value": 1}));
    let event = events.try_recv().unwrap();
    assert_eq!(event["kind"], "test");
    assert_eq!(event["data"]["value"], 1);
}

#[test]
fn csrf_issue_handles_a_poisoned_lock() {
    let (_dir, _path, admin) = fixture();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = admin.inner.csrf.lock().unwrap();
        panic!("poison csrf");
    }));
    let (token, ttl) = admin.csrf_issue("alice");
    assert_eq!(ttl, 3600);
    assert!(!admin.csrf_valid("alice", &token));
}

#[test]
fn policy_mutate_requires_auth_and_handles_existing_users() {
    let (_dir, _path, admin) = fixture();
    let mutation = admin.policy_mutate("alice", true, None).unwrap();
    assert_eq!(mutation.allowed_users, vec!["alice"]);

    let config = Config {
        ldap_config: None,
        ..Config::default()
    };
    let admin = AdminState::new(&config, None);
    assert!(matches!(
        admin.policy_mutate("bob", true, None),
        Err(PolicyError::Unavailable(_))
    ));
}

#[test]
fn policy_mutate_reports_a_poisoned_lock() {
    let (_dir, _path, admin) = fixture();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = admin.inner.policy_lock.lock().unwrap();
        panic!("poison policy lock");
    }));
    assert!(matches!(
        admin.policy_mutate("bob", true, None),
        Err(PolicyError::Unavailable(_))
    ));
}

#[test]
fn revoke_restore_and_disabled_sidecar_failures() {
    let (_dir, path, admin) = fixture();
    admin.restore_user("bob");
    assert_eq!(admin.revoke_user("bob"), 0);

    let config = Config {
        ldap_config: None,
        ..Config::default()
    };
    let without_auth = AdminState::new(&config, None);
    without_auth.restore_user("bob");
    assert_eq!(without_auth.revoke_user("bob"), 0);
    without_auth.set_disabled("bob", true);

    assert!(!admin.is_user_revoked("   "));
    std::fs::create_dir(path.with_file_name("ldapgate.yaml.disabled.json")).unwrap();
    admin.set_disabled("bob", true);
    assert!(admin.is_user_revoked("BOB"));
}

#[test]
fn disabled_lock_poisoning_is_ignored() {
    let (_dir, _path, admin) = fixture();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = admin.inner.disabled.lock().unwrap();
        panic!("poison disabled");
    }));
    admin.set_disabled("bob", true);
}

#[cfg(unix)]
#[test]
fn policy_snapshot_rejects_symlinked_configs() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.yaml");
    std::fs::write(&real, YAML).unwrap();
    let link = dir.path().join("link.yaml");
    symlink(&real, &link).unwrap();
    let ldap = ldapgate::Config::from_path(&real).unwrap();
    let auth = ldapgate::AuthState::from_config(ldap).unwrap();
    let config = Config {
        ldap_config: Some(link),
        ..Config::default()
    };
    let admin = AdminState::new(&config, Some(auth));
    assert!(matches!(
        admin.policy_snapshot(),
        Err(PolicyError::Unavailable(_))
    ));
}

#[test]
fn policy_snapshot_rejects_malformed_and_incomplete_documents() {
    let dir = tempfile::tempdir().unwrap();
    let ldap = ldapgate::Config::from_yaml(YAML).unwrap();
    let auth = ldapgate::AuthState::from_config(ldap).unwrap();
    let cases = [
        "not: [valid",
        "proxy:\n  secret_key: \"p8Kq2vN7xR4mT9wY6cJ3hF5sD1aL0zB8\"\n",
        "ldap:\n  url: ldaps://ldap.example.com:636\n  base_dn: dc=example,dc=com\n  user_filter: \"(uid={username})\"\n  group_dn: CN=app,DC=example,DC=com\nproxy:\n  secret_key: \"p8Kq2vN7xR4mT9wY6cJ3hF5sD1aL0zB8\"\n",
        "ldap:\n  allowed_users: alice\nproxy:\n  secret_key: \"p8Kq2vN7xR4mT9wY6cJ3hF5sD1aL0zB8\"\n",
    ];
    for (index, yaml) in cases.iter().enumerate() {
        let path = dir.path().join(format!("case-{index}.yaml"));
        std::fs::write(&path, yaml).unwrap();
        let config = Config {
            ldap_config: Some(path),
            admin_users: vec!["alice".to_string()],
            ..Config::default()
        };
        let admin = AdminState::new(&config, Some(auth.clone()));
        assert!(matches!(
            admin.policy_snapshot(),
            Err(PolicyError::Invalid(_))
        ));
    }
}

#[test]
fn prune_backups_handles_root_paths() {
    prune_backups(Path::new("/"));
    prune_backups(Path::new("/.."));
}

struct FailingDirectory;

#[async_trait::async_trait]
impl ldapgate::Directory for FailingDirectory {
    async fn authenticate(
        &self,
        _username: &str,
        _password: &str,
    ) -> Result<ldapgate::AuthenticatedUser, ldapgate::DirectoryError> {
        Err(ldapgate::DirectoryError::Unavailable("offline".to_string()))
    }

    fn replace_allowed_users(&self, _users: &[String]) -> Result<(), ldapgate::DirectoryError> {
        Err(ldapgate::DirectoryError::Unavailable("offline".to_string()))
    }
}

#[test]
fn policy_mutate_restores_the_file_when_live_apply_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ldapgate.yaml");
    std::fs::write(&path, YAML).unwrap();
    let ldap = ldapgate::Config::from_yaml(YAML).unwrap();
    let auth = ldapgate::AuthState::new(ldap, Arc::new(FailingDirectory)).unwrap();
    let config = Config {
        ldap_config: Some(path.clone()),
        admin_users: vec!["alice".to_string()],
        ..Config::default()
    };
    let admin = AdminState::new(&config, Some(auth));
    let before = std::fs::read_to_string(&path).unwrap();
    assert!(matches!(
        admin.policy_mutate("bob", true, None),
        Err(PolicyError::Unavailable(_))
    ));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
}

#[test]
fn policy_mutate_without_auth_needs_a_configured_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ldapgate.yaml");
    std::fs::write(&path, YAML).unwrap();
    let config = Config {
        ldap_config: Some(path),
        ..Config::default()
    };
    let admin = AdminState::new(&config, None);
    assert!(matches!(
        admin.policy_mutate("bob", true, None),
        Err(PolicyError::Unavailable(_))
    ));
}
