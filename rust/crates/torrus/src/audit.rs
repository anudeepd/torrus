//! Persistent terminal and SFTP audit storage for LDAP deployments.
//!
//! Compiled only with the `ldap` feature. Commands are accumulated per tab,
//! sensitive prompts are redacted, and the SQLite database keeps terminal,
//! SFTP, and administrator action records.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use chrono::{SecondsFormat, Utc};
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, params_from_iter};
use serde_json::{Value, json};

const REDACTED_INPUT: &str = "[redacted sensitive input]";
const MAX_INPUT_BUFFER: usize = 8192;
const PROMPT_TAIL_CHARS: usize = 256;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS terminal_input_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    occurred_at TEXT NOT NULL,
    ldap_username TEXT NOT NULL,
    session_id TEXT NOT NULL,
    tab_id TEXT NOT NULL,
    ssh_host TEXT,
    ssh_port INTEGER,
    ssh_username TEXT,
    input_data BLOB NOT NULL,
    event_kind TEXT NOT NULL DEFAULT 'terminal_input'
);
CREATE INDEX IF NOT EXISTS terminal_input_events_lookup
    ON terminal_input_events (ldap_username, occurred_at);
CREATE TABLE IF NOT EXISTS sftp_events (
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
    size INTEGER NOT NULL DEFAULT 0,
    detail TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS sftp_events_lookup
    ON sftp_events (ldap_username, occurred_at);
"#;

#[derive(Default)]
struct TabAudit {
    buffer: Vec<u8>,
    skip_lf: bool,
    escape: bool,
    sensitive: bool,
    prompt: bool,
    tail: String,
}

pub struct AuditStore {
    inner: Arc<Inner>,
}

struct Inner {
    db: Mutex<Connection>,
    tabs: Mutex<HashMap<(String, String), TabAudit>>,
}

#[derive(Debug, Clone, Copy)]
pub struct TerminalMeta<'a> {
    pub owner: &'a str,
    pub session_id: &'a str,
    pub tab_id: &'a str,
    pub host: &'a str,
    pub port: u16,
    pub username: &'a str,
}

#[derive(Debug, Default)]
pub struct AuditFilter {
    pub username: Option<String>,
    pub input: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub host: Option<String>,
    pub kind: Option<String>,
    pub limit: usize,
}

fn common_filters(clauses: &mut Vec<String>, values: &mut Vec<SqlValue>, filter: &AuditFilter) {
    if let Some(username) = &filter.username {
        clauses.push("ldap_username LIKE ? COLLATE NOCASE ESCAPE '\\'".to_string());
        values.push(SqlValue::Text(like(username)));
    }
    if let Some(since) = &filter.since {
        clauses.push("occurred_at >= ?".to_string());
        values.push(SqlValue::Text(since.clone()));
    }
    if let Some(until) = &filter.until {
        clauses.push("occurred_at <= ?".to_string());
        values.push(SqlValue::Text(until.clone()));
    }
    if let Some(host) = &filter.host {
        clauses.push("ssh_host LIKE ? COLLATE NOCASE ESCAPE '\\'".to_string());
        values.push(SqlValue::Text(like(host)));
    }
}

fn sql_where_clause(clauses: &[String]) -> String {
    if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    }
}

impl AuditStore {
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Arc<Self>> {
        let path = path.unwrap_or_else(default_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating audit directory {}", parent.display()))?;
            restrict(parent, 0o700);
        }
        let connection = Connection::open(&path)
            .with_context(|| format!("opening audit database {}", path.display()))?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.busy_timeout(Duration::from_secs(30))?;
        connection.execute_batch(SCHEMA)?;
        migrate_legacy_columns(&connection)?;
        restrict(&path, 0o600);
        Ok(Arc::new(Self {
            inner: Arc::new(Inner {
                db: Mutex::new(connection),
                tabs: Mutex::new(HashMap::new()),
            }),
        }))
    }

    pub fn observe_input(&self, meta: TerminalMeta<'_>, data: &[u8], sensitive_hint: bool) {
        let key = (meta.session_id.to_string(), meta.tab_id.to_string());
        let mut events: Vec<(&'static str, String)> = Vec::new();
        {
            let Ok(mut tabs) = self.inner.tabs.lock() else {
                return;
            };
            let tab = tabs.entry(key).or_default();
            if sensitive_hint {
                tab.sensitive = true;
            }
            for &byte in data {
                if tab.escape {
                    if byte.is_ascii_alphabetic() || byte == b'~' {
                        tab.escape = false;
                    }
                    continue;
                }
                if tab.skip_lf {
                    tab.skip_lf = false;
                    if byte == b'\n' {
                        continue;
                    }
                }
                match byte {
                    0x1b => tab.escape = true,
                    b'\r' | b'\n' => {
                        tab.skip_lf = byte == b'\r';
                        let text = String::from_utf8_lossy(&tab.buffer).trim().to_string();
                        if !text.is_empty() {
                            if tab.sensitive || tab.prompt || is_sensitive_command(&text) {
                                events.push(("sensitive", REDACTED_INPUT.to_string()));
                            } else {
                                events.push(("command", text));
                            }
                        }
                        tab.buffer.clear();
                        tab.sensitive = false;
                        tab.prompt = false;
                    }
                    0x7f | 0x08 => {
                        tab.buffer.pop();
                    }
                    byte if byte >= 0x20 && tab.buffer.len() < MAX_INPUT_BUFFER => {
                        tab.buffer.push(byte);
                    }
                    _ => {}
                }
            }
        }
        for (kind, text) in events {
            let _ = self.insert_terminal(meta, kind, text.as_bytes());
        }
    }

    pub fn observe_output(&self, session_id: &str, tab_id: &str, data: &[u8]) {
        let Ok(mut tabs) = self.inner.tabs.lock() else {
            return;
        };
        let tab = tabs
            .entry((session_id.to_string(), tab_id.to_string()))
            .or_default();
        tab.tail.push_str(&String::from_utf8_lossy(data));
        let chars: Vec<char> = tab.tail.chars().collect();
        if chars.len() > PROMPT_TAIL_CHARS {
            let start = chars.len() - PROMPT_TAIL_CHARS;
            tab.tail = chars[start..].iter().collect();
        }
        let line = tab.tail.rsplit('\n').next().unwrap_or_default().trim_end();
        let lower = line.to_ascii_lowercase();
        let keyword = [
            "password",
            "passphrase",
            "secret",
            "token",
            "api key",
            "api_key",
            "pin",
            "otp",
            "passcode",
            "credential",
        ]
        .iter()
        .any(|keyword| lower.contains(keyword));
        if keyword && (line.ends_with(':') || line.ends_with('?')) {
            tab.prompt = true;
        }
    }

    pub fn forget(&self, session_id: &str, tab_id: &str) {
        if let Ok(mut tabs) = self.inner.tabs.lock() {
            tabs.remove(&(session_id.to_string(), tab_id.to_string()));
        }
    }

    pub fn record_sftp(
        &self,
        meta: TerminalMeta<'_>,
        operation: &str,
        path: &str,
        size: u64,
        detail: &str,
    ) {
        let Ok(db) = self.inner.db.lock() else {
            return;
        };
        let _ = db.execute(
            "INSERT INTO sftp_events \
             (occurred_at, ldap_username, session_id, tab_id, ssh_host, ssh_port, ssh_username, operation, path, size, detail) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![
                now(),
                meta.owner,
                meta.session_id,
                meta.tab_id,
                meta.host,
                meta.port,
                meta.username,
                operation,
                path,
                size.min(i64::MAX as u64) as i64,
                detail,
            ],
        );
    }

    pub fn activity(&self, filter: &AuditFilter) -> anyhow::Result<Vec<Value>> {
        let limit = filter.limit.clamp(1, 100);
        let terminal_kind = match filter.kind.as_deref() {
            Some("command" | "sensitive" | "terminal_input" | "raw_input") => {
                filter.kind.as_deref()
            }
            _ => None,
        };
        let sftp_operation = filter
            .kind
            .as_deref()
            .and_then(|kind| kind.strip_prefix("sftp_"));
        let terminal = if filter.kind.is_none() || terminal_kind.is_some() {
            self.terminal_events(filter, limit)?
        } else {
            Vec::new()
        };
        let sftp = if filter.kind.is_none()
            || filter.kind.as_deref() == Some("sftp")
            || sftp_operation.is_some()
        {
            self.sftp_events(filter, sftp_operation, limit)?
        } else {
            Vec::new()
        };
        let mut items = terminal;
        items.extend(sftp);
        items.sort_by(|left, right| {
            right["occurred_at"]
                .as_str()
                .unwrap_or_default()
                .cmp(left["occurred_at"].as_str().unwrap_or_default())
        });
        items.truncate(limit);
        Ok(items)
    }

    pub fn count_older_than(&self, days: u64) -> anyhow::Result<u64> {
        let cutoff = cutoff(days);
        let db = self
            .inner
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("audit database lock is poisoned"))?;
        let count: i64 = db.query_row(
            "SELECT (SELECT COUNT(*) FROM terminal_input_events WHERE occurred_at < ?1) \
             + (SELECT COUNT(*) FROM sftp_events WHERE occurred_at < ?1)",
            [cutoff],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as u64)
    }

    pub fn purge_older_than(&self, days: u64) -> anyhow::Result<u64> {
        let cutoff = cutoff(days);
        let db = self
            .inner
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("audit database lock is poisoned"))?;
        let mut removed = 0_u64;
        for table in ["terminal_input_events", "sftp_events"] {
            removed += db.execute(
                &format!("DELETE FROM {table} WHERE occurred_at < ?1"),
                [cutoff.clone()],
            )? as u64;
        }
        Ok(removed)
    }

    fn insert_terminal(
        &self,
        meta: TerminalMeta<'_>,
        kind: &str,
        data: &[u8],
    ) -> rusqlite::Result<()> {
        let db = self
            .inner
            .db
            .lock()
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        db.execute(
            "INSERT INTO terminal_input_events \
             (occurred_at, ldap_username, session_id, tab_id, ssh_host, ssh_port, ssh_username, input_data, event_kind) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                now(),
                meta.owner,
                meta.session_id,
                meta.tab_id,
                meta.host,
                meta.port,
                meta.username,
                data,
                kind,
            ],
        )?;
        Ok(())
    }

    fn terminal_events(&self, filter: &AuditFilter, limit: usize) -> anyhow::Result<Vec<Value>> {
        let mut clauses = Vec::new();
        let mut values = Vec::<SqlValue>::new();
        common_filters(&mut clauses, &mut values, filter);
        if let Some(query) = &filter.input {
            clauses.push(
                "(CAST(input_data AS TEXT) LIKE ? COLLATE NOCASE ESCAPE '\\' \
                 OR ldap_username LIKE ? COLLATE NOCASE ESCAPE '\\' \
                 OR ssh_host LIKE ? COLLATE NOCASE ESCAPE '\\' \
                 OR ssh_username LIKE ? COLLATE NOCASE ESCAPE '\\' \
                 OR session_id LIKE ? COLLATE NOCASE ESCAPE '\\' \
                 OR tab_id LIKE ? COLLATE NOCASE ESCAPE '\\')"
                    .to_string(),
            );
            for _ in 0..6 {
                values.push(SqlValue::Text(like(query)));
            }
        }
        if let Some(kind) = &filter.kind
            && matches!(
                kind.as_str(),
                "command" | "sensitive" | "terminal_input" | "raw_input"
            )
        {
            clauses.push("event_kind = ?".to_string());
            values.push(SqlValue::Text(kind.clone()));
        }
        let where_clause = sql_where_clause(&clauses);
        values.push(SqlValue::Integer(limit as i64));
        let db = self
            .inner
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("audit database lock is poisoned"))?;
        let sql = format!(
            "SELECT id, occurred_at, ldap_username, session_id, tab_id, ssh_host, ssh_port, \
             ssh_username, input_data, event_kind FROM terminal_input_events{where_clause} \
             ORDER BY id DESC LIMIT ?"
        );
        let mut statement = db.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(values), |row| {
            let data: Vec<u8> = match row.get_ref(8)? {
                ValueRef::Blob(bytes) => bytes.to_vec(),
                ValueRef::Text(bytes) => bytes.to_vec(),
                _ => Vec::new(),
            };
            let kind: String = row.get(9)?;
            Ok(json!({
                "event_id": row.get::<_, i64>(0)?,
                "occurred_at": row.get::<_, String>(1)?,
                "ldap_username": row.get::<_, String>(2)?,
                "session_id": row.get::<_, String>(3)?,
                "tab_id": row.get::<_, String>(4)?,
                "ssh_host": row.get::<_, Option<String>>(5)?,
                "ssh_port": row.get::<_, Option<i64>>(6)?,
                "ssh_username": row.get::<_, Option<String>>(7)?,
                "kind": kind,
                "input": if kind == "sensitive" { "Sensitive input redacted".to_string() } else { display_input(&data) },
                "bytes": if kind == "sensitive" { 0 } else { data.len() },
            }))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    fn sftp_events(
        &self,
        filter: &AuditFilter,
        operation: Option<&str>,
        limit: usize,
    ) -> anyhow::Result<Vec<Value>> {
        let mut clauses = Vec::new();
        let mut values = Vec::<SqlValue>::new();
        common_filters(&mut clauses, &mut values, filter);
        if let Some(query) = &filter.input {
            clauses.push(
                "(path LIKE ? COLLATE NOCASE ESCAPE '\\' \
                 OR detail LIKE ? COLLATE NOCASE ESCAPE '\\' \
                 OR operation LIKE ? COLLATE NOCASE ESCAPE '\\' \
                 OR ldap_username LIKE ? COLLATE NOCASE ESCAPE '\\' \
                 OR ssh_host LIKE ? COLLATE NOCASE ESCAPE '\\' \
                 OR ssh_username LIKE ? COLLATE NOCASE ESCAPE '\\' \
                 OR session_id LIKE ? COLLATE NOCASE ESCAPE '\\' \
                 OR tab_id LIKE ? COLLATE NOCASE ESCAPE '\\')"
                    .to_string(),
            );
            for _ in 0..8 {
                values.push(SqlValue::Text(like(query)));
            }
        }
        if let Some(operation) = operation {
            clauses.push("operation = ?".to_string());
            values.push(SqlValue::Text(operation.to_string()));
        }
        let where_clause = sql_where_clause(&clauses);
        values.push(SqlValue::Integer(limit as i64));
        let db = self
            .inner
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("audit database lock is poisoned"))?;
        let sql = format!(
            "SELECT id, occurred_at, ldap_username, session_id, tab_id, ssh_host, ssh_port, \
             ssh_username, operation, path, size, detail FROM sftp_events{where_clause} \
             ORDER BY id DESC LIMIT ?"
        );
        let mut statement = db.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(values), |row| {
            let operation: String = row.get(8)?;
            let path: String = row.get(9)?;
            let detail: String = row.get(11)?;
            Ok(json!({
                "event_id": row.get::<_, i64>(0)?,
                "occurred_at": row.get::<_, String>(1)?,
                "ldap_username": row.get::<_, String>(2)?,
                "session_id": row.get::<_, String>(3)?,
                "tab_id": row.get::<_, String>(4)?,
                "ssh_host": row.get::<_, Option<String>>(5)?,
                "ssh_port": row.get::<_, Option<i64>>(6)?,
                "ssh_username": row.get::<_, Option<String>>(7)?,
                "kind": format!("sftp_{operation}"),
                "input": format!("{operation} {path}{}", if detail.is_empty() { String::new() } else { format!(" {detail}") }),
                "bytes": row.get::<_, i64>(10)?,
            }))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }
}

fn migrate_legacy_columns(connection: &Connection) -> anyhow::Result<()> {
    ensure_columns(
        connection,
        "terminal_input_events",
        &[
            ("ssh_host", "TEXT"),
            ("ssh_port", "INTEGER"),
            ("ssh_username", "TEXT"),
            ("event_kind", "TEXT NOT NULL DEFAULT 'terminal_input'"),
        ],
    )?;
    ensure_columns(
        connection,
        "sftp_events",
        &[("detail", "TEXT NOT NULL DEFAULT ''")],
    )?;
    Ok(())
}

fn ensure_columns(
    connection: &Connection,
    table: &str,
    columns: &[(&str, &str)],
) -> anyhow::Result<()> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let existing = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (name, definition) in columns {
        if !existing.iter().any(|column| column == name) {
            connection.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {name} {definition}"),
                [],
            )?;
        }
    }
    Ok(())
}

fn default_path() -> PathBuf {
    if let Some(path) = std::env::var_os("TORRUS_AUDIT_DB") {
        return crate::config::expand_home(PathBuf::from(path));
    }
    crate::config::data_dir().join("torrus").join("audit.db")
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false)
}

fn cutoff(days: u64) -> String {
    let seconds = (days as i64).saturating_mul(86_400);
    (Utc::now() - chrono::Duration::seconds(seconds)).to_rfc3339_opts(SecondsFormat::Micros, false)
}

fn like(value: &str) -> String {
    format!(
        "%{}%",
        value
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

fn is_sensitive_command(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "password=",
        "password:",
        "passphrase=",
        "token=",
        "secret=",
        "api_key=",
        "api-key=",
        "access_key=",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
        || lower.contains(" -p")
        || lower.contains("--password")
}

fn display_input(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data).replace("\r\n", "\n");
    let mut out = String::new();
    let mut escape = false;
    for character in text.chars() {
        if escape {
            if character.is_ascii_alphabetic() || character == '~' {
                escape = false;
            }
            continue;
        }
        match character {
            '\u{1b}' => escape = true,
            '\r' => out.push('\n'),
            '\u{8}' | '\u{7f}' => {
                out.pop();
            }
            '\n' | '\t' => out.push(character),
            character if !character.is_control() => out.push(character),
            _ => {}
        }
    }
    out
}

#[cfg(unix)]
fn restrict(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn restrict(_path: &std::path::Path, _mode: u32) {}

#[cfg(test)]
#[path = "tests/audit_tests.rs"]
mod tests;
