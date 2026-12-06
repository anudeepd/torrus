use super::*;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

#[tokio::test]
async fn partial_tls_configuration_is_rejected() {
    let config = Config {
        tls_key: Some(std::path::PathBuf::from("key.pem")),
        ..Config::default()
    };
    assert!(run(config).await.is_err());
}

#[tokio::test]
async fn invalid_tls_files_report_context() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        bind_host: "127.0.0.1".parse().unwrap(),
        bind_port: 0,
        known_hosts: dir.path().join("known_hosts"),
        tls_key: Some(dir.path().join("missing.key")),
        tls_cert: Some(dir.path().join("missing.crt")),
        ..Config::default()
    };
    let error = run(config).await.unwrap_err();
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
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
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
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let old = std::env::var_os("PATH");
        unsafe { std::env::set_var("PATH", empty.path()) };
        open_browser("http://127.0.0.1:1");
        match &old {
            Some(value) => unsafe { std::env::set_var("PATH", value) },
            None => unsafe { std::env::remove_var("PATH") },
        }
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let old = std::env::var_os("PATH");
        unsafe { std::env::remove_var("PATH") };
        open_browser("http://127.0.0.1:1");
        if let Some(value) = old {
            unsafe { std::env::set_var("PATH", value) }
        } else {
            unsafe { std::env::remove_var("PATH") }
        }
    }
}
