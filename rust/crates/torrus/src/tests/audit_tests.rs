use super::*;
use std::sync::Arc;

fn store() -> (tempfile::TempDir, Arc<AuditStore>) {
    let dir = tempfile::tempdir().unwrap();
    let audit = AuditStore::open(Some(dir.path().join("audit.db"))).unwrap();
    (dir, audit)
}

fn meta<'a>(owner: &'a str, session: &'a str, tab: &'a str) -> TerminalMeta<'a> {
    TerminalMeta {
        owner,
        session_id: session,
        tab_id: tab,
        host: "db01",
        port: 22,
        username: "tester",
    }
}

fn all(audit: &AuditStore) -> Vec<Value> {
    audit
        .activity(&AuditFilter {
            limit: 100,
            ..AuditFilter::default()
        })
        .unwrap()
}

#[test]
fn commands_sftp_events_and_filters_round_trip() {
    let (_dir, audit) = store();
    let meta = meta("alice", "session", "tab");
    audit.observe_input(meta, b"ls -la\r", false);
    audit.observe_input(meta, b"echo hello\n", false);
    audit.record_sftp(meta, "upload", "/data/report.txt", 42, "renamed");

    let items = all(&audit);
    assert!(items.iter().any(|item| {
        item["kind"] == "command" && item["input"] == "ls -la" && item["bytes"] == 6
    }));
    assert!(
        items
            .iter()
            .any(|item| { item["kind"] == "command" && item["input"] == "echo hello" })
    );
    assert!(items.iter().any(|item| {
        item["kind"] == "sftp_upload"
            && item["input"] == "upload /data/report.txt renamed"
            && item["bytes"] == 42
    }));

    let filtered = audit
        .activity(&AuditFilter {
            kind: Some("sftp_upload".to_string()),
            limit: 100,
            ..AuditFilter::default()
        })
        .unwrap();
    assert_eq!(filtered.len(), 1);
    let filtered = audit
        .activity(&AuditFilter {
            username: Some("ali".to_string()),
            input: Some("report".to_string()),
            host: Some("db".to_string()),
            limit: 100,
            ..AuditFilter::default()
        })
        .unwrap();
    assert_eq!(filtered.len(), 1);
    let none = audit
        .activity(&AuditFilter {
            username: Some("bob".to_string()),
            limit: 100,
            ..AuditFilter::default()
        })
        .unwrap();
    assert!(none.is_empty());
}

#[test]
fn sensitive_hints_prompts_and_inline_credentials_are_redacted() {
    let (_dir, audit) = store();
    let meta = meta("alice", "session", "tab");
    audit.observe_input(meta, b"secret", true);
    audit.observe_input(meta, b"\r", true);
    let items = all(&audit);
    assert!(items.iter().any(|item| {
        item["kind"] == "sensitive"
            && item["input"] == "Sensitive input redacted"
            && item["bytes"] == 0
    }));

    audit.observe_output("session", "tab", b"Password: ");
    audit.observe_input(meta, b"hunter2\r", false);
    let items = all(&audit);
    assert_eq!(
        items
            .iter()
            .filter(|item| item["kind"] == "sensitive")
            .count(),
        2
    );

    audit.observe_input(meta, b"mysql --password=hunter2\r", false);
    let items = all(&audit);
    assert_eq!(
        items
            .iter()
            .filter(|item| item["kind"] == "sensitive")
            .count(),
        3
    );
}

#[test]
fn backspace_crlf_and_escape_sequences_are_handled() {
    let (_dir, audit) = store();
    let meta = meta("alice", "session", "tab");
    audit.observe_input(meta, b"lx\x7fs\r\n", false);
    audit.observe_input(meta, b"\x1b[A\n", false);
    let items = all(&audit);
    assert!(items.iter().any(|item| item["input"] == "ls"));
    assert_eq!(
        items
            .iter()
            .filter(|item| item["kind"] == "command")
            .count(),
        1
    );
    assert_eq!(display_input(b"a\r\nb"), "a\nb");
    assert_eq!(display_input(b"a\x7fb"), "b");
}

#[test]
fn retention_counts_and_purges_only_old_rows() {
    let (_dir, audit) = store();
    let meta = meta("alice", "session", "tab");
    audit.observe_input(meta, b"one\r", false);
    audit.record_sftp(meta, "delete", "/data/x", 1, "");
    {
        let db = audit.inner.db.lock().unwrap();
        db.execute(
            "UPDATE terminal_input_events SET occurred_at = '2000-01-01T00:00:00.000Z'",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE sftp_events SET occurred_at = '2000-01-01T00:00:00.000Z'",
            [],
        )
        .unwrap();
    }
    assert_eq!(audit.count_older_than(7).unwrap(), 2);
    assert_eq!(audit.purge_older_than(7).unwrap(), 2);
    assert_eq!(audit.count_older_than(7).unwrap(), 0);
    assert!(all(&audit).is_empty());
}

#[test]
fn forgetting_a_tab_drops_its_buffer() {
    let (_dir, audit) = store();
    let meta = meta("alice", "session", "tab");
    audit.observe_input(meta, b"partial", false);
    audit.forget("session", "tab");
    audit.observe_input(meta, b"\r", false);
    assert!(all(&audit).is_empty());
}

#[test]
fn filters_cover_since_until_host_and_empty_sftp_details() {
    let (_dir, audit) = store();
    let meta = meta("alice", "session", "tab");
    audit.observe_input(meta, b"ls\r", false);
    audit.record_sftp(meta, "upload", "/data/report.txt", 42, "");
    let filtered = audit
        .activity(&AuditFilter {
            username: Some("alice".to_string()),
            since: Some("2000-01-01T00:00:00.000Z".to_string()),
            until: Some("2999-01-01T00:00:00.000Z".to_string()),
            host: Some("db".to_string()),
            limit: 100,
            ..AuditFilter::default()
        })
        .unwrap();
    assert_eq!(filtered.len(), 2);

    let sftp = audit
        .activity(&AuditFilter {
            input: Some("report".to_string()),
            host: Some("db".to_string()),
            kind: Some("sftp".to_string()),
            limit: 100,
            ..AuditFilter::default()
        })
        .unwrap();
    assert_eq!(sftp.len(), 1);
    assert_eq!(sftp[0]["input"], "upload /data/report.txt");

    for kind in ["command", "sensitive", "terminal_input"] {
        let _ = audit
            .activity(&AuditFilter {
                kind: Some(kind.to_string()),
                limit: 100,
                ..AuditFilter::default()
            })
            .unwrap();
    }
}

#[test]
fn input_parsing_covers_control_escape_and_full_buffers() {
    let (_dir, audit) = store();
    let meta = meta("alice", "session", "tab");
    audit.observe_input(meta, b"\r", false);
    audit.observe_input(meta, b"\x1b~", false);
    audit.observe_input(meta, b"\x1bA", false);
    audit.observe_input(meta, b"\x01", false);
    audit.observe_input(meta, b"\rX", false);
    let mut full = vec![b'a'; MAX_INPUT_BUFFER + 1];
    full.push(b'\r');
    audit.observe_input(meta, &full, false);
    let items = all(&audit);
    assert!(items.iter().any(|item| {
        item["input"]
            .as_str()
            .is_some_and(|input| input.len() == MAX_INPUT_BUFFER)
    }));
}

#[test]
fn output_prompts_cover_keywords_and_tail_trimming() {
    let (_dir, audit) = store();
    let first = meta("alice", "session", "tab");
    audit.observe_output("session", "tab", b"api_key:");
    audit.observe_input(first, b"secret\r", false);
    audit.observe_output("session", "other", b"password reset\nlogin:");
    audit.observe_input(meta("alice", "session", "other"), b"value\r", false);
    audit.observe_output("session", "question", b"password?");
    audit.observe_input(meta("alice", "session", "question"), b"value\r", false);
    audit.observe_output("session", "neither", b"password reset");
    audit.observe_input(meta("alice", "session", "neither"), b"value\r", false);
    let long = format!("{}\npassword:", "x".repeat(PROMPT_TAIL_CHARS + 10));
    audit.observe_output("session", "long", long.as_bytes());
    audit.observe_input(meta("alice", "session", "long"), b"value\r", false);
    let items = all(&audit);
    assert!(
        items
            .iter()
            .filter(|item| item["kind"] == "sensitive")
            .count()
            >= 2
    );
}

#[test]
fn poisoned_locks_are_ignored() {
    let (_dir, audit) = store();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = audit.inner.tabs.lock().unwrap();
        panic!("poison tabs");
    }));
    let meta = meta("alice", "session", "tab");
    audit.observe_input(meta, b"ls\r", false);
    audit.observe_output("session", "tab", b"password:");
    audit.forget("session", "tab");

    let (_dir, audit) = store();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = audit.inner.db.lock().unwrap();
        panic!("poison db");
    }));
    audit.record_sftp(meta, "upload", "/data/x", 1, "");
    audit.observe_input(meta, b"ls\r", false);
    assert!(audit.activity(&AuditFilter::default()).is_err());
    assert!(audit.count_older_than(7).is_err());
    assert!(audit.purge_older_than(7).is_err());
}

#[test]
fn default_path_uses_the_environment_override() {
    let _guard = crate::config::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("override.db");
    let old = std::env::var_os("TORRUS_AUDIT_DB");
    unsafe { std::env::remove_var("TORRUS_AUDIT_DB") };
    assert_eq!(
        default_path(),
        crate::config::data_dir().join("torrus").join("audit.db")
    );
    unsafe { std::env::set_var("TORRUS_AUDIT_DB", "~/override.db") };
    assert_eq!(
        default_path(),
        crate::config::home_dir().join("override.db")
    );
    unsafe { std::env::set_var("TORRUS_AUDIT_DB", &path) };
    assert_eq!(default_path(), path);
    let _audit = AuditStore::open(None).unwrap();
    assert!(path.exists());
    match old {
        Some(value) => unsafe { std::env::set_var("TORRUS_AUDIT_DB", value) },
        None => unsafe { std::env::remove_var("TORRUS_AUDIT_DB") },
    }
}

#[test]
fn opening_a_directory_fails() {
    let dir = tempfile::tempdir().unwrap();
    assert!(AuditStore::open(Some(dir.path().to_path_buf())).is_err());
}

#[test]
fn cutoff_sensitive_commands_and_display_are_stable() {
    assert!(now().ends_with("+00:00"));
    assert!(!cutoff(u64::MAX).is_empty());
    assert!(cutoff(7).ends_with("+00:00"));
    assert!(is_sensitive_command("mysql -p secret"));
    assert!(is_sensitive_command("mysql --password=secret"));
    assert!(is_sensitive_command("api-key=secret"));
    assert!(!is_sensitive_command("ls"));
    assert_eq!(display_input(b"\x1b[31mred\x1b[0m"), "red");
    assert_eq!(display_input(b"\x1b~x"), "x");
    assert_eq!(display_input(b"a\tb\nc"), "a\tb\nc");
    assert_eq!(display_input(b"a\x01b"), "ab");
}

#[test]
fn open_reports_parent_creation_failures() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("not-a-directory");
    std::fs::write(&parent, b"file").unwrap();
    assert!(AuditStore::open(Some(parent.join("audit.db"))).is_err());
    assert!(AuditStore::open(Some(std::path::PathBuf::from("/"))).is_err());
}

#[test]
fn sftp_filters_report_a_poisoned_database() {
    let (_dir, audit) = store();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = audit.inner.db.lock().unwrap();
        panic!("poison db");
    }));
    assert!(
        audit
            .activity(&AuditFilter {
                kind: Some("sftp".to_string()),
                ..AuditFilter::default()
            })
            .is_err()
    );
}

#[test]
fn display_input_handles_bare_carriage_returns() {
    assert_eq!(display_input(b"a\rb"), "a\nb");
    assert_eq!(display_input(b"a\r\nb"), "a\nb");
}

#[test]
fn full_input_buffer_drops_extra_printable_bytes() {
    let (_dir, audit) = store();
    let meta = meta("alice", "session", "tab");
    let mut input = vec![b'a'; MAX_INPUT_BUFFER];
    input.push(b'b');
    input.push(b'\r');
    audit.observe_input(meta, &input, false);
    let items = all(&audit);
    let command = items.iter().find(|item| item["kind"] == "command").unwrap();
    assert_eq!(command["input"].as_str().unwrap().len(), MAX_INPUT_BUFFER);
}

#[test]
fn opens_legacy_python_audit_db_and_reads_raw_input() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit.db");
    {
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE terminal_input_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                occurred_at TEXT NOT NULL,
                ldap_username TEXT NOT NULL,
                session_id TEXT NOT NULL,
                tab_id TEXT NOT NULL,
                input_data BLOB NOT NULL
            );
            CREATE TABLE sftp_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                occurred_at TEXT NOT NULL,
                ldap_username TEXT NOT NULL,
                session_id TEXT NOT NULL,
                tab_id TEXT NOT NULL,
                ssh_host TEXT,
                ssh_port INTEGER,
                ssh_username TEXT,
                operation TEXT NOT NULL,
                path TEXT NOT NULL,
                size INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO terminal_input_events (occurred_at, ldap_username, session_id, tab_id, input_data)
            VALUES ('2026-01-01T00:00:00Z', 'alice', 's1', 't1', 'uptime');
            INSERT INTO sftp_events (occurred_at, ldap_username, session_id, tab_id, ssh_host, ssh_port, ssh_username, operation, path, size)
            VALUES ('2026-01-01T00:01:00Z', 'alice', 's1', 't1', 'db01', 22, 'tester', 'download', '/etc/hosts', 12);",
        )
        .unwrap();
    }

    let audit = AuditStore::open(Some(path)).unwrap();
    {
        let db = audit.inner.db.lock().unwrap();
        db.execute(
            "INSERT INTO terminal_input_events
             (occurred_at, ldap_username, session_id, tab_id, ssh_host, ssh_port, ssh_username, input_data, event_kind)
             VALUES ('2026-01-01T00:02:00Z', 'alice', 's1', 't1', 'db01', 22, 'tester', X'69640a', 'raw_input')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO terminal_input_events
             (occurred_at, ldap_username, session_id, tab_id, ssh_host, ssh_port, ssh_username, input_data, event_kind)
             VALUES ('2026-01-01T00:03:00Z', 'alice', 's1', 't1', 'db01', 22, 'tester', 42, 'command')",
            [],
        )
        .unwrap();
    }

    let items = all(&audit);
    assert_eq!(items.len(), 4);
    assert!(items.iter().any(|item| item["input"] == "uptime"));
    assert!(items.iter().any(|item| item["input"] == ""));
    assert!(
        items
            .iter()
            .any(|item| item["kind"] == "raw_input" && item["input"] == "id\n")
    );
    let raw_only = audit
        .activity(&AuditFilter {
            kind: Some("raw_input".to_string()),
            limit: 100,
            ..AuditFilter::default()
        })
        .unwrap();
    assert_eq!(raw_only.len(), 1);
}
