use super::*;

#[tokio::test]
async fn partial_tls_configuration_is_rejected() {
    let config = Config {
        tls_key: Some(std::path::PathBuf::from("key.pem")),
        ..Config::default()
    };
    assert!(run(config).await.is_err());
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn invalid_tls_files_report_context() {
    let _guard = crate::config::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let old_audit = std::env::var_os("TORRUS_AUDIT_DB");
    unsafe { std::env::set_var("TORRUS_AUDIT_DB", dir.path().join("audit.db")) };
    let config = Config {
        bind_host: "127.0.0.1".parse().unwrap(),
        bind_port: 0,
        known_hosts: dir.path().join("known_hosts"),
        tls_key: Some(dir.path().join("missing.key")),
        tls_cert: Some(dir.path().join("missing.crt")),
        ..Config::default()
    };
    let error = run(config).await.unwrap_err();
    match old_audit {
        Some(value) => unsafe { std::env::set_var("TORRUS_AUDIT_DB", value) },
        None => unsafe { std::env::remove_var("TORRUS_AUDIT_DB") },
    }
    assert!(error.to_string().contains("loading TLS certificate"));
}

#[cfg(unix)]
#[tokio::test]
async fn open_browser_handles_success_and_spawn_failure() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    for name in ["open", "xdg-open"] {
        let path = dir.path().join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let empty = tempfile::tempdir().unwrap();
    {
        let _guard = crate::config::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let old = std::env::var_os("PATH");
        unsafe { std::env::set_var("PATH", dir.path()) };
        open_browser("http://127.0.0.1:1");
        match &old {
            Some(value) => unsafe { std::env::set_var("PATH", value) },
            None => unsafe { std::env::remove_var("PATH") },
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    {
        let _guard = crate::config::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let old = std::env::var_os("PATH");
        unsafe { std::env::set_var("PATH", empty.path()) };
        open_browser("http://127.0.0.1:1");
        match &old {
            Some(value) => unsafe { std::env::set_var("PATH", value) },
            None => unsafe { std::env::remove_var("PATH") },
        }
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Never unset PATH here. execvp falls back to a default path containing
    // /usr/bin, so the production opener would launch a real browser.
}

const LDAP_YAML: &str = r#"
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

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn ldap_and_trusted_startup_layers_are_built() {
    let _guard = crate::config::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let audit_path = dir.path().join("audit.db");
    let known_hosts = dir.path().join("known_hosts");
    let sessions_file = dir.path().join("sessions.json");
    let old_audit = std::env::var_os("TORRUS_AUDIT_DB");
    unsafe { std::env::set_var("TORRUS_AUDIT_DB", &audit_path) };

    let ldap_path = dir.path().join("ldapgate.yaml");
    std::fs::write(&ldap_path, LDAP_YAML).unwrap();
    let ldap_config = Config {
        bind_host: "127.0.0.1".parse().unwrap(),
        bind_port: 0,
        open_browser: false,
        known_hosts: known_hosts.clone(),
        sessions_file: sessions_file.clone(),
        ldap_config: Some(ldap_path),
        trusted_auth_proxies: vec!["127.0.0.1/32".to_string()],
        admin_users: vec!["alice".to_string()],
        ..Config::default()
    };
    let task = tokio::spawn(run(ldap_config));
    tokio::time::sleep(Duration::from_millis(100)).await;
    task.abort();
    let _ = task.await;

    let trusted_config = Config {
        bind_host: "127.0.0.1".parse().unwrap(),
        bind_port: 0,
        open_browser: false,
        known_hosts,
        sessions_file,
        ldap_config: None,
        trusted_auth_proxies: vec!["127.0.0.1/32".to_string()],
        require_auth: true,
        ..Config::default()
    };
    let task = tokio::spawn(run(trusted_config));
    tokio::time::sleep(Duration::from_millis(100)).await;
    task.abort();
    let _ = task.await;

    match old_audit {
        Some(value) => unsafe { std::env::set_var("TORRUS_AUDIT_DB", value) },
        None => unsafe { std::env::remove_var("TORRUS_AUDIT_DB") },
    }
}

const TEST_TLS_CERT: &str = r#"-----BEGIN CERTIFICATE-----
MIIBeDCCAR6gAwIBAgIUdGfpmIftIGDQOpI2z/Pj2tT0UKowCgYIKoZIzj0EAwIw
FDESMBAGA1UEAwwJbG9jYWxob3N0MB4XDTI2MTIwOTA1NTA1NVoXDTM2MTIwNjA1
NTA1NVowFDESMBAGA1UEAwwJbG9jYWxob3N0MFkwEwYHKoZIzj0CAQYIKoZIzj0D
AQcDQgAEF1KZ2R7pyCG2SXkT3WKCW+DkU8+qabH8+nCBTwr0D5c5X60JhmEDggk9
FEoyF0lJM3p2KNPKsSntdlnC2sDMwqNOMEwwHQYDVR0OBBYEFHb0o/+xqqYx8qNR
7tSzV3cxfGcZMA8GA1UdEwEB/wQFMAMBAf8wGgYDVR0RBBMwEYIJbG9jYWxob3N0
hwR/AAABMAoGCCqGSM49BAMCA0gAMEUCIQDVv2Hp3LBbDAlGKTJuRBiMVhU/w60q
Z6ArBOdACE3qDwIgTw/Jn5R+uHhqqiQnO9iamYv7tj2h2nt53jbUXYufDGo=
-----END CERTIFICATE-----
"#;

const TEST_TLS_KEY: &str = r#"-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgrqtYgC20FEPW0W+D
y9JWi7AVPwYIX5CZTi6WsXyjiTahRANCAAQXUpnZHunIIbZJeRPdYoJb4ORTz6pp
sfz6cIFPCvQPlzlfrQmGYQOCCT0USjIXSUkzenYo08qxKe12WcLawMzC
-----END PRIVATE KEY-----
"#;

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn ldap_startup_without_trusted_proxies() {
    let _guard = crate::config::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let audit_path = dir.path().join("audit.db");
    let old_audit = std::env::var_os("TORRUS_AUDIT_DB");
    unsafe { std::env::set_var("TORRUS_AUDIT_DB", &audit_path) };
    let ldap_path = dir.path().join("ldapgate.yaml");
    std::fs::write(&ldap_path, LDAP_YAML).unwrap();
    let config = Config {
        bind_host: "127.0.0.1".parse().unwrap(),
        bind_port: 0,
        open_browser: false,
        known_hosts: dir.path().join("known_hosts"),
        sessions_file: dir.path().join("sessions.json"),
        ldap_config: Some(ldap_path),
        admin_users: vec!["alice".to_string()],
        ..Config::default()
    };
    let result = tokio::time::timeout(Duration::from_millis(700), run(config)).await;
    assert!(result.is_err(), "run returned early: {result:?}");
    match old_audit {
        Some(value) => unsafe { std::env::set_var("TORRUS_AUDIT_DB", value) },
        None => unsafe { std::env::remove_var("TORRUS_AUDIT_DB") },
    }
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn startup_opens_browser_and_serves_tls() {
    let _guard = crate::config::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    for name in ["open", "xdg-open"] {
        let path = bin.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let cert = dir.path().join("cert.pem");
    let key = dir.path().join("key.pem");
    std::fs::write(&cert, TEST_TLS_CERT).unwrap();
    std::fs::write(&key, TEST_TLS_KEY).unwrap();
    let audit_path = dir.path().join("audit.db");
    let old_audit = std::env::var_os("TORRUS_AUDIT_DB");
    let old_path = std::env::var_os("PATH");
    unsafe { std::env::set_var("TORRUS_AUDIT_DB", &audit_path) };
    unsafe { std::env::set_var("PATH", &bin) };
    let config = Config {
        bind_host: "127.0.0.1".parse().unwrap(),
        bind_port: 0,
        open_browser: true,
        known_hosts: dir.path().join("known_hosts"),
        sessions_file: dir.path().join("sessions.json"),
        tls_cert: Some(cert),
        tls_key: Some(key),
        ..Config::default()
    };
    let result = tokio::time::timeout(Duration::from_millis(800), run(config)).await;
    assert!(result.is_err(), "run returned early: {result:?}");
    match old_audit {
        Some(value) => unsafe { std::env::set_var("TORRUS_AUDIT_DB", value) },
        None => unsafe { std::env::remove_var("TORRUS_AUDIT_DB") },
    }
    match old_path {
        Some(value) => unsafe { std::env::set_var("PATH", value) },
        None => unsafe { std::env::remove_var("PATH") },
    }
}
