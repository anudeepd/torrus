//! Admin console support: LDAP allowlist policy, admin identity, and CSRF.
//!
//! Compiled only with the `ldap` feature. The audit store is a separate
//! module; this file owns the durable policy file and the admin guard.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::Config;

const CSRF_TTL: Duration = Duration::from_secs(3600);
const BACKUP_RETENTION: usize = 5;

#[derive(Clone)]
pub struct AdminState {
    inner: Arc<Inner>,
}

struct Inner {
    policy_path: Option<PathBuf>,
    admin_users: Vec<String>,
    auth: ldapgate::AuthState,
    policy_lock: Mutex<()>,
    csrf: Mutex<HashMap<String, (String, Instant)>>,
    disabled: Mutex<HashSet<String>>,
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

impl From<serde_yaml::Error> for PolicyError {
    fn from(error: serde_yaml::Error) -> Self {
        Self::Invalid(format!("LDAP configuration is not valid YAML: {error}"))
    }
}

impl AdminState {
    pub fn new(config: &Config, auth: ldapgate::AuthState) -> Self {
        Self {
            inner: Arc::new(Inner {
                policy_path: config.ldap_config.clone(),
                admin_users: config.admin_users.clone(),
                auth,
                policy_lock: Mutex::new(()),
                csrf: Mutex::new(HashMap::new()),
                disabled: Mutex::new(HashSet::new()),
            }),
        }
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
            self.inner
                .disabled
                .lock()
                .map_err(|_| PolicyError::Unavailable("LDAP policy lock is poisoned".to_string()))?
                .remove(&folded);
        } else {
            allowed.retain(|user| user.to_ascii_lowercase() != folded);
            self.inner
                .disabled
                .lock()
                .map_err(|_| PolicyError::Unavailable("LDAP policy lock is poisoned".to_string()))?
                .insert(folded.clone());
        }
        set_allowed_users(&mut document, &allowed)?;
        let rendered = serde_yaml::to_string(&document).map_err(|error| {
            PolicyError::Invalid(format!("LDAP configuration could not be rendered: {error}"))
        })?;
        let backup_id = backup_name(path, &current);
        let backup = path.with_file_name(&backup_id);
        std::fs::copy(path, &backup)?;
        restrict_permissions(&backup)?;
        let temp = path.with_file_name(format!(
            ".{}.{}",
            path.file_name()
                .map(|name| name.to_string_lossy())
                .unwrap_or_default(),
            std::process::id()
        ));
        std::fs::write(&temp, rendered.as_bytes())?;
        restrict_permissions(&temp)?;
        std::fs::rename(&temp, path)?;
        prune_backups(path);
        if let Err(error) = self.inner.auth.replace_allowed_users(&allowed) {
            std::fs::write(path, &raw)?;
            return Err(PolicyError::Unavailable(format!(
                "LDAP configuration could not be applied live: {error}"
            )));
        }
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
            tokens.retain(|_, (_, expiry)| *expiry > Instant::now());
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
        self.inner.auth.config().proxy.secure_cookies
    }

    pub fn disabled_users(&self) -> HashSet<String> {
        self.inner
            .disabled
            .lock()
            .map(|users| users.clone())
            .unwrap_or_default()
    }

    fn policy_path(&self) -> Result<&Path, PolicyError> {
        self.inner.policy_path.as_deref().ok_or_else(|| {
            PolicyError::Unavailable("LDAP configuration path is not configured".to_string())
        })
    }
}

fn read_policy(path: &Path) -> Result<(Vec<u8>, serde_yaml::Value), PolicyError> {
    if path.is_symlink() {
        return Err(PolicyError::Unavailable(
            "LDAP configuration symlinks are not supported".to_string(),
        ));
    }
    let raw = std::fs::read(path)?;
    let document: serde_yaml::Value = serde_yaml::from_slice(&raw)?;
    Ok((raw, document))
}

fn allowed_users(document: &serde_yaml::Value) -> Result<Vec<String>, PolicyError> {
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
        .filter_map(serde_yaml::Value::as_str)
        .map(str::trim)
        .filter(|user| !user.is_empty())
        .map(str::to_string)
        .collect())
}

fn set_allowed_users(
    document: &mut serde_yaml::Value,
    allowed: &[String],
) -> Result<(), PolicyError> {
    let ldap = document
        .get_mut("ldap")
        .and_then(serde_yaml::Value::as_mapping_mut)
        .ok_or_else(|| PolicyError::Invalid("LDAP configuration must contain ldap".to_string()))?;
    ldap.insert(
        serde_yaml::Value::String("allowed_users".to_string()),
        serde_yaml::Value::Sequence(
            allowed
                .iter()
                .map(|user| serde_yaml::Value::String(user.clone()))
                .collect(),
        ),
    );
    Ok(())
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
fn restrict_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) -> std::io::Result<()> {
    Ok(())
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
