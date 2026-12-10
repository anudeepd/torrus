//! Admin console support: LDAP allowlist policy, admin identity, and CSRF.
//!
//! Compiled only with the `ldap` feature. The audit store is a separate
//! module; this file owns the durable policy file and the admin guard.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::broadcast;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::Config;

const CSRF_TTL: Duration = Duration::from_secs(3600);
const BACKUP_RETENTION: usize = 5;
const MAX_CSRF_TOKENS: usize = 4096;

#[derive(Clone)]
pub struct AdminState {
    inner: Arc<Inner>,
}

struct Inner {
    policy_path: Option<PathBuf>,
    admin_users: Vec<String>,
    auth: Option<ldapgate::AuthState>,
    tls: bool,
    policy_lock: Mutex<()>,
    csrf: Mutex<HashMap<String, (String, Instant)>>,
    disabled: Mutex<HashSet<String>>,
    disabled_path: Option<PathBuf>,
    events: broadcast::Sender<Value>,
    sequence: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct PolicySnapshot {
    pub fingerprint: String,
    pub allowed_users: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PolicyMutation {
    pub fingerprint: String,
    pub backup_id: String,
    pub allowed_users: Vec<String>,
}

#[derive(Debug)]
pub enum PolicyError {
    Unavailable(String),
    Conflict(String),
    Invalid(String),
}

impl PolicyError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "policy_unavailable",
            Self::Conflict(_) => "policy_conflict",
            Self::Invalid(_) => "invalid_request",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Unavailable(message) | Self::Conflict(message) | Self::Invalid(message) => {
                message
            }
        }
    }
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for PolicyError {}

impl From<std::io::Error> for PolicyError {
    fn from(error: std::io::Error) -> Self {
        Self::Unavailable(format!("LDAP configuration cannot be accessed: {error}"))
    }
}

impl From<serde_norway::Error> for PolicyError {
    fn from(error: serde_norway::Error) -> Self {
        Self::Invalid(format!("LDAP configuration is not valid YAML: {error}"))
    }
}

impl AdminState {
    pub fn new(config: &Config, auth: Option<ldapgate::AuthState>) -> Self {
        let (events, _) = broadcast::channel(256);
        let disabled_path = config.ldap_config.as_deref().map(sidecar_path);
        let mut disabled = load_disabled(disabled_path.as_deref());
        if let Some(policy_path) = config.ldap_config.as_deref() {
            reconcile_disabled(
                policy_path,
                &mut disabled,
                disabled_path.as_deref().expect("sidecar path"),
            );
        }
        Self {
            inner: Arc::new(Inner {
                policy_path: config.ldap_config.clone(),
                admin_users: config.admin_users.clone(),
                auth,
                tls: config.tls_cert.is_some(),
                policy_lock: Mutex::new(()),
                csrf: Mutex::new(HashMap::new()),
                disabled: Mutex::new(disabled),
                disabled_path,
                events,
                sequence: AtomicU64::new(0),
            }),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.inner.events.subscribe()
    }

    pub fn publish(&self, kind: &str, data: Value) {
        let sequence = self.inner.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.inner.events.send(json!({
            "epoch": "torrus",
            "sequence": sequence,
            "kind": kind,
            "data": data,
            "observed_at": unix_now(),
        }));
    }

    pub fn is_admin(&self, username: &str) -> bool {
        let username = username.trim().to_ascii_lowercase();
        !username.is_empty() && self.inner.admin_users.iter().any(|user| user == &username)
    }

    pub fn policy_snapshot(&self) -> Result<PolicySnapshot, PolicyError> {
        let path = self.policy_path()?;
        let (raw, document) = read_policy(path)?;
        Ok(PolicySnapshot {
            fingerprint: fingerprint(&raw),
            allowed_users: allowed_users(&document)?,
        })
    }

    pub fn policy_mutate(
        &self,
        username: &str,
        enabled: bool,
        expected_fingerprint: Option<&str>,
    ) -> Result<PolicyMutation, PolicyError> {
        let path = self.policy_path()?;
        let Some(auth) = self.inner.auth.as_ref() else {
            return Err(PolicyError::Unavailable(
                "LDAP policy mutation requires --ldap-config".to_string(),
            ));
        };
        let _guard =
            self.inner.policy_lock.lock().map_err(|_| {
                PolicyError::Unavailable("LDAP policy lock is poisoned".to_string())
            })?;
        let (raw, mut document) = read_policy(path)?;
        let current = fingerprint(&raw);
        if let Some(expected) = expected_fingerprint
            && expected != current
        {
            return Err(PolicyError::Conflict(
                "LDAP configuration changed; reload policy before retrying".to_string(),
            ));
        }
        let mut allowed = allowed_users(&document)?;
        let folded = username.trim().to_ascii_lowercase();
        if enabled {
            if !allowed
                .iter()
                .any(|user| user.to_ascii_lowercase() == folded)
            {
                allowed.push(username.trim().to_string());
            }
        } else {
            allowed.retain(|user| user.to_ascii_lowercase() != folded);
        }
        set_allowed_users(&mut document, &allowed);
        let rendered =
            serde_norway::to_string(&document).expect("policy documents always serialize");
        let backup_id = backup_name(path, &current);
        let backup = path.with_file_name(&backup_id);
        write_private_file(&backup, &raw)?;
        write_temp_and_rename(path, rendered.as_bytes())?;
        prune_backups(path);
        if let Err(error) = auth.replace_allowed_users(&allowed) {
            let _ = write_temp_and_rename(path, &raw);
            return Err(PolicyError::Unavailable(format!(
                "LDAP configuration could not be applied live: {error}"
            )));
        }
        self.set_disabled(&folded, !enabled);
        Ok(PolicyMutation {
            fingerprint: fingerprint(rendered.as_bytes()),
            backup_id,
            allowed_users: allowed,
        })
    }

    pub fn csrf_issue(&self, actor: &str) -> (String, u64) {
        let token = crate::util::random_token(32);
        let expires = Instant::now() + CSRF_TTL;
        if let Ok(mut tokens) = self.inner.csrf.lock() {
            let now = Instant::now();
            tokens.retain(|_, (_, expiry)| *expiry > now);
            while tokens.len() >= MAX_CSRF_TOKENS {
                let oldest = tokens
                    .iter()
                    .min_by_key(|(_, (_, expiry))| *expiry)
                    .map(|(key, _)| key.clone())
                    .expect("non-empty token map has minimum expiry");
                tokens.remove(&oldest);
            }
            tokens.insert(token.clone(), (actor.to_ascii_lowercase(), expires));
        }
        (token, CSRF_TTL.as_secs())
    }

    pub fn csrf_valid(&self, actor: &str, token: &str) -> bool {
        let actor = actor.to_ascii_lowercase();
        self.inner
            .csrf
            .lock()
            .map(|tokens| {
                tokens
                    .get(token)
                    .is_some_and(|(owner, expiry)| owner == &actor && *expiry > Instant::now())
            })
            .unwrap_or(false)
    }

    pub fn secure_cookies(&self) -> bool {
        self.inner
            .auth
            .as_ref()
            .map(|auth| auth.config().proxy.secure_cookies)
            .unwrap_or(self.inner.tls)
    }

    /// Revoke every LDAP session for a disabled identity. Returns the number of
    /// tracked sessions that were invalidated.
    pub fn revoke_user(&self, username: &str) -> usize {
        self.inner
            .auth
            .as_ref()
            .map(|auth| auth.revoke_user(username))
            .unwrap_or(0)
    }

    /// Clear a pending user-wide revocation after re-enabling an identity.
    pub fn restore_user(&self, username: &str) {
        if let Some(auth) = &self.inner.auth {
            auth.sessions().clear_user_revocation(username);
        }
    }

    pub fn admin_usernames(&self) -> &[String] {
        &self.inner.admin_users
    }

    fn set_disabled(&self, username: &str, disabled: bool) {
        let Ok(mut users) = self.inner.disabled.lock() else {
            return;
        };
        if disabled {
            users.insert(username.to_string());
        } else {
            users.remove(username);
        }
        if let Some(path) = &self.inner.disabled_path
            && let Err(error) = save_disabled(path, &users)
        {
            tracing::warn!(%error, "persisting disabled LDAP users failed");
        }
    }

    pub fn disabled_users(&self) -> HashSet<String> {
        self.inner
            .disabled
            .lock()
            .map(|users| users.clone())
            .unwrap_or_default()
    }

    pub fn is_user_revoked(&self, username: &str) -> bool {
        let folded = username.trim().to_ascii_lowercase();
        !folded.is_empty()
            && self
                .inner
                .disabled
                .lock()
                .map(|users| users.contains(&folded))
                .unwrap_or(false)
    }

    fn policy_path(&self) -> Result<&Path, PolicyError> {
        self.inner.policy_path.as_deref().ok_or_else(|| {
            PolicyError::Unavailable("LDAP configuration path is not configured".to_string())
        })
    }
}

fn sidecar_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    path.with_file_name(format!("{name}.disabled.json"))
}

fn load_disabled(path: Option<&Path>) -> HashSet<String> {
    let Some(path) = path else {
        return HashSet::new();
    };
    let Ok(raw) = std::fs::read(path) else {
        return HashSet::new();
    };
    serde_json::from_slice::<Vec<String>>(&raw)
        .map(|users| {
            users
                .into_iter()
                .map(|user| user.trim().to_ascii_lowercase())
                .filter(|user| !user.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn save_disabled(path: &Path, users: &HashSet<String>) -> std::io::Result<()> {
    let mut list: Vec<&String> = users.iter().collect();
    list.sort();
    let json = serde_json::to_vec(&list).map_err(std::io::Error::other)?;
    write_temp_and_rename(path, &json)
}

fn reconcile_disabled(policy_path: &Path, disabled: &mut HashSet<String>, sidecar: &Path) {
    if disabled.is_empty() {
        return;
    }
    let Ok((_, document)) = read_policy(policy_path) else {
        return;
    };
    let Ok(allowed) = allowed_users(&document) else {
        return;
    };
    let before = disabled.len();
    for user in allowed {
        disabled.remove(&user.to_ascii_lowercase());
    }
    if disabled.len() != before {
        let _ = save_disabled(sidecar, disabled);
    }
}

fn read_policy(path: &Path) -> Result<(Vec<u8>, serde_norway::Value), PolicyError> {
    if path.is_symlink() {
        return Err(PolicyError::Unavailable(
            "LDAP configuration symlinks are not supported".to_string(),
        ));
    }
    let raw = std::fs::read(path)?;
    let document: serde_norway::Value = serde_norway::from_slice(&raw)?;
    Ok((raw, document))
}

fn allowed_users(document: &serde_norway::Value) -> Result<Vec<String>, PolicyError> {
    let ldap = document
        .get("ldap")
        .ok_or_else(|| PolicyError::Invalid("LDAP configuration must contain ldap".to_string()))?;
    let allowed = ldap.get("allowed_users").ok_or_else(|| {
        PolicyError::Invalid("LDAP allowlist mutation requires ldap.allowed_users".to_string())
    })?;
    let sequence = allowed.as_sequence().ok_or_else(|| {
        PolicyError::Invalid("LDAP allowlist mutation requires ldap.allowed_users".to_string())
    })?;
    Ok(sequence
        .iter()
        .filter_map(serde_norway::Value::as_str)
        .map(str::trim)
        .filter(|user| !user.is_empty())
        .map(str::to_string)
        .collect())
}

fn set_allowed_users(document: &mut serde_norway::Value, allowed: &[String]) {
    let ldap = document
        .get_mut("ldap")
        .and_then(serde_norway::Value::as_mapping_mut)
        .expect("allowed_users validated the ldap mapping");
    ldap.insert(
        serde_norway::Value::String("allowed_users".to_string()),
        serde_norway::Value::Sequence(
            allowed
                .iter()
                .map(|user| serde_norway::Value::String(user.clone()))
                .collect(),
        ),
    );
}

fn fingerprint(raw: &[u8]) -> String {
    let digest = Sha256::digest(raw);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn backup_name(path: &Path, current: &str) -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    format!("{name}.bak-{seconds}-{}", &current[..12.min(current.len())])
}

fn prune_backups(path: &Path) {
    let Some(parent) = path.parent() else { return };
    let Some(name) = path.file_name().map(|name| name.to_string_lossy()) else {
        return;
    };
    let mut backups: Vec<PathBuf> = std::fs::read_dir(parent)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|candidate| {
                    candidate.file_name().is_some_and(|file| {
                        file.to_string_lossy().starts_with(&format!("{name}.bak-"))
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    backups.sort_by_key(|backup| {
        backup
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
    });
    for stale in backups.iter().rev().skip(BACKUP_RETENTION) {
        let _ = std::fs::remove_file(stale);
    }
}

#[cfg(unix)]
fn open_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut file = open_private_file(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn write_temp_and_rename(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let temp = path.with_file_name(format!(".{name}.{}", std::process::id()));
    write_private_file(&temp, bytes)?;
    std::fs::rename(&temp, path)
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

pub fn admin_error(code: &str, message: impl Into<String>) -> Value {
    json!({"ok": false, "code": code, "message": message.into()})
}

pub fn policy_error(error: &PolicyError) -> (u16, Value) {
    let status = match error {
        PolicyError::Conflict(_) => 409,
        PolicyError::Invalid(_) => 400,
        PolicyError::Unavailable(_) => 503,
    };
    (status, admin_error(error.code(), error.message()))
}

#[cfg(test)]
#[path = "tests/admin_tests.rs"]
mod tests;
