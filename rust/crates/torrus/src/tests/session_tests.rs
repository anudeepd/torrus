use super::*;
use crate::config::Config;
use crate::hostkeys::HostKeyStore;
use std::sync::Arc;

fn manager() -> (Arc<SessionManager>, tempfile::TempDir) {
    manager_with_private(false)
}

fn manager_with_private(allow_private_hosts: bool) -> (Arc<SessionManager>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        known_hosts: dir.path().join("known_hosts"),
        sessions_file: dir.path().join("sessions.json"),
        allow_private_hosts,
        connect_timeout: std::time::Duration::from_secs(1),
        max_sessions: 2,
        max_sessions_per_sid: 2,
        ..Config::default()
    };
    let config = Arc::new(config);
    let store = Arc::new(HostKeyStore::new(config.known_hosts.clone(), false));
    (SessionManager::new(config, store), dir)
}

fn manager_with_sessions_file(sessions_file: std::path::PathBuf) -> Arc<SessionManager> {
    let config = Config {
        known_hosts: sessions_file.with_extension("known_hosts"),
        sessions_file,
        ..Config::default()
    };
    let config = Arc::new(config);
    let store = Arc::new(HostKeyStore::new(config.known_hosts.clone(), false));
    SessionManager::new(config, store)
}

fn request(key: &str, host: &str) -> ConnectRequest {
    ConnectRequest {
        key: SessionKey::new(key, "tab"),
        host: host.to_string(),
        port: 1,
        username: "alice".to_string(),
        password: zeroize::Zeroizing::new("secret".to_string()),
        cols: 80,
        rows: 24,
        capture: false,
        owner: String::new(),
    }
}

#[test]
fn key_formatting_and_parsing_are_stable() {
    let key = SessionKey::new("s", "t");
    assert_eq!(key.to_string(), "s/t");
    assert_eq!(parse_key("s", "t"), Some(key));
    assert!(parse_key("", "t").is_none());
    assert!(parse_key("s", "../t").is_none());
    let request = request("s", "example.test");
    let debug = format!("{request:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains("secret"));
}

#[tokio::test]
async fn missing_sessions_are_noops() {
    let (manager, _dir) = manager();
    let key = SessionKey::new("missing", "tab");
    assert!(manager.get(&key).is_none());
    assert_eq!(manager.active_count(), 0);
    assert!(manager.list().is_empty());
    assert_eq!(manager.sid_session_count("sid"), 0);
    manager.resize(&key, 80, 24).await;
    assert_eq!(manager.interrupt(&key).await, InterruptResult::Unknown);
    assert!(!manager.input(&key, Bytes::from_static(b"x")).await);
    assert!(!manager.close_session(&key, "test").await);
    manager.unmap_sid("sid");
    manager.shutdown().await;
}

#[tokio::test]
async fn connect_api_rejects_bad_targets() {
    let (manager, _dir) = manager();
    let empty = manager
        .connect_api(request("empty", ""))
        .await
        .err()
        .unwrap();
    assert_eq!(empty.code, "invalid_request");
    let private = manager
        .connect_api(request("private", "127.0.0.1"))
        .await
        .err()
        .unwrap();
    assert_eq!(private.code, "private_host_blocked");

    let (private_manager, _private_dir) = manager_with_private(true);
    let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);
    let mut refused_req = request("unreachable", "127.0.0.1");
    refused_req.port = closed_port;
    let unreachable = private_manager
        .connect_api(refused_req)
        .await
        .err()
        .unwrap();
    assert!(matches!(
        unreachable.code,
        "host_unreachable" | "timeout" | "ssh_error"
    ));
}

#[tokio::test]
async fn restore_persisted_handles_missing_and_malformed_files() {
    let (manager, dir) = manager();
    manager.restore_persisted().await;
    std::fs::write(dir.path().join("sessions.json"), b"not-json").unwrap();
    manager.restore_persisted().await;
    std::fs::write(dir.path().join("sessions.json"), b"[]").unwrap();
    manager.restore_persisted().await;
}

fn descriptor(host: &str) -> PersistedSession {
    PersistedSession {
        session_id: "persisted".to_string(),
        tab_id: "tab".to_string(),
        host: host.to_string(),
        port: 22,
        username: "alice".to_string(),
        cols: 80,
        rows: 24,
        capture: false,
        owner: "ldap-alice".to_string(),
    }
}

#[tokio::test]
async fn persisted_sessions_are_written_and_removed() {
    let (manager, dir) = manager();
    manager.persist_add(descriptor("example.test")).await;
    let text = std::fs::read_to_string(dir.path().join("sessions.json")).unwrap();
    assert!(text.contains("persisted"));
    assert!(text.contains("ldap-alice"));
    manager
        .persist_remove(&SessionKey::new("persisted", "tab"))
        .await;
    manager
        .persist_remove(&SessionKey::new("missing", "tab"))
        .await;
    let text = std::fs::read_to_string(dir.path().join("sessions.json")).unwrap();
    assert!(!text.contains("persisted"));
}

#[tokio::test]
async fn shutdown_keeps_persisted_sessions() {
    let (manager, dir) = manager();
    manager.persist_add(descriptor("example.test")).await;
    manager.shutting_down.store(true, Ordering::Release);
    manager
        .persist_remove(&SessionKey::new("persisted", "tab"))
        .await;
    let text = std::fs::read_to_string(dir.path().join("sessions.json")).unwrap();
    assert!(text.contains("persisted"));
    assert!(text.contains("ldap-alice"));
}

#[tokio::test]
async fn persisted_write_failures_are_logged() {
    let (_manager, dir) = manager();
    let blocked = dir.path().join("blocked");
    std::fs::write(&blocked, b"x").unwrap();
    manager_with_sessions_file(blocked.join("sessions.json"))
        .write_persisted(b"[]")
        .await;
    let target = dir.path().join("directory-target");
    std::fs::create_dir(&target).unwrap();
    manager_with_sessions_file(target)
        .write_persisted(b"[]")
        .await;
}

#[tokio::test]
async fn restore_persisted_attempts_known_descriptors() {
    let (manager, dir) = manager();
    let sessions = serde_json::to_vec(&vec![descriptor("")]).unwrap();
    std::fs::write(dir.path().join("sessions.json"), sessions).unwrap();
    manager.restore_persisted().await;
}

#[tokio::test]
async fn shutdown_rejects_new_connections() {
    let (manager, _dir) = manager();
    manager.shutdown().await;
    let error = manager
        .connect_api(request("after-shutdown", "127.0.0.1"))
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "server_shutting_down");
}

#[tokio::test]
async fn proxy_jump_is_refused_explicitly() {
    let dir = tempfile::tempdir().unwrap();
    let ssh = dir.path().join("ssh_config");
    std::fs::write(&ssh, "Host proxy.test\n  ProxyJump jump.example\n").unwrap();
    let config = Config {
        known_hosts: dir.path().join("known_hosts"),
        sessions_file: dir.path().join("sessions.json"),
        ssh_config: ssh,
        connect_timeout: std::time::Duration::from_secs(1),
        ..Config::default()
    };
    let config = Arc::new(config);
    let store = Arc::new(HostKeyStore::new(config.known_hosts.clone(), false));
    let manager = SessionManager::new(config, store);
    let error = manager
        .connect_api(request("proxy", "proxy.test"))
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "proxy_jump_unsupported");
}

#[tokio::test]
async fn capacity_is_reported_when_no_permits_remain() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        known_hosts: dir.path().join("known_hosts"),
        sessions_file: dir.path().join("sessions.json"),
        max_sessions: 0,
        ..Config::default()
    };
    let config = Arc::new(config);
    let store = Arc::new(HostKeyStore::new(config.known_hosts.clone(), false));
    let manager = SessionManager::new(config, store);
    let error = manager
        .connect_api(request("capacity", "127.0.0.1"))
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "capacity_reached");
}

#[tokio::test]
async fn duplicate_pending_connections_are_rejected() {
    let (manager, _dir) = manager();
    let req = request("pending", "127.0.0.1");
    {
        manager.pending.lock().insert(req.key.clone());
        let _guard = PendingGuard {
            pending: &manager.pending,
            key: req.key.clone(),
        };
        let second = manager.connect_api(req.clone()).await.err().unwrap();
        assert_eq!(second.code, "connect_in_progress");
    }
    assert!(!manager.pending.lock().contains(&req.key));
}

#[tokio::test]
async fn maintenance_stops_on_shutdown() {
    let (manager, _dir) = manager();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(manager.maintenance(rx));
    tx.send(true).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn host_key_failures_have_stable_messages() {
    let mismatch = host_key_failure(HostKeyCheck::Outcome(VerifyOutcome::Mismatch {
        expected: vec!["a".to_string(), "b".to_string()],
        got: "c".to_string(),
        key_type: "ssh-ed25519".to_string(),
    }));
    assert_eq!(mismatch.code, "host_key_mismatch");
    assert!(mismatch.message.contains("a or b"));
    let unknown = host_key_failure(HostKeyCheck::Outcome(VerifyOutcome::Unknown {
        fingerprint: "fp".to_string(),
        key_type: "ssh-ed25519".to_string(),
    }));
    assert!(unknown.message.contains("Unknown host key"));
    let accepted = host_key_failure(HostKeyCheck::Outcome(VerifyOutcome::Accepted));
    assert_eq!(accepted.code, "ssh_error");
    let recorded = host_key_failure(HostKeyCheck::Outcome(VerifyOutcome::Recorded {
        fingerprint: "fp".to_string(),
    }));
    assert_eq!(recorded.code, "ssh_error");
    let error = host_key_failure(HostKeyCheck::Error("boom".to_string()));
    assert_eq!(error.code, "host_key_mismatch");
    assert_eq!(error.message, "boom");
}

#[test]
fn tmux_names_are_bounded_and_sanitized() {
    let name = tmux_name(&SessionKey::new("a-b/c.d", "e f"));
    assert_eq!(name, "sc_abcd_ef");
    let long = tmux_name(&SessionKey::new("x".repeat(80), "y".repeat(80)));
    assert!(long.len() <= 3 + 48 + 1 + 48);
    assert!(long.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
}

#[tokio::test]
async fn wait_for_close_covers_all_states() {
    let closed = AtomicBool::new(true);
    let notify = Notify::new();
    assert!(wait_for_close(&closed, &notify, Duration::from_millis(10)).await);

    let closed = AtomicBool::new(false);
    assert!(!wait_for_close(&closed, &notify, Duration::from_millis(10)).await);

    let closed = Arc::new(AtomicBool::new(false));
    let notify = Arc::new(Notify::new());
    let waiter = {
        let closed = closed.clone();
        let notify = notify.clone();
        tokio::spawn(async move { wait_for_close(&closed, &notify, Duration::from_secs(1)).await })
    };
    notify.notify_one();
    assert!(waiter.await.unwrap());
}

#[test]
fn interrupt_statuses_are_classified() {
    assert_eq!(classify_interrupt(Some("sent")), InterruptResult::Sent);
    assert_eq!(classify_interrupt(Some("unknown")), InterruptResult::Queued);
    assert_eq!(classify_interrupt(None), InterruptResult::Queued);
}

#[test]
fn send_sync_assertion_compiles() {
    _assert_send_sync();
}

#[tokio::test]
async fn relative_sessions_files_use_the_current_directory() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("sessions_test_{}_{}.json", std::process::id(), stamp);
    let manager = manager_with_sessions_file(std::path::PathBuf::from(&name));
    manager.persist_add(descriptor("example.test")).await;
    manager
        .persist_remove(&SessionKey::new("persisted", "tab"))
        .await;
    let _ = std::fs::remove_file(&name);
}

#[tokio::test]
async fn connect_timeout_maps_to_timeout_error() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let config = Arc::new(Config {
        known_hosts: dir.path().join("known_hosts"),
        sessions_file: dir.path().join("sessions.json"),
        allow_private_hosts: true,
        connect_timeout: std::time::Duration::from_millis(20),
        max_sessions: 2,
        max_sessions_per_sid: 2,
        ..Config::default()
    });
    let store = Arc::new(HostKeyStore::new(config.known_hosts.clone(), false));
    let manager = SessionManager::new(config, store);
    let mut req = request("timeout", "127.0.0.1");
    req.port = port;
    let err = manager.connect_api(req).await.err().unwrap();
    assert_eq!(err.code, "timeout");
}
