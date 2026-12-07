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
