//! Trust-on-first-use host key store.
//!
//! The store is intentionally compatible with OpenSSH's `known_hosts` format:
//! one `host[,host] key-type base64` line per key, `[host]:port` for
//! non-standard ports, `*`/`?` patterns, negations, and SHA-1 hashed host
//! names (`|1|salt|hash`). Both the torrus-managed file and the system files
//! are consulted on every connection, so deleting an entry to recover from a
//! legitimate host rebuild takes effect without restarting the process.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use russh::keys::PublicKeyOrCertificate;
#[cfg(test)]
use russh::keys::ssh_key;
use russh::keys::{HashAlg, PublicKey};
use sha1::Sha1;
use tokio::io::AsyncWriteExt as _;

use crate::util::glob_match;

type HmacSha1 = Hmac<Sha1>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// Key matched a known entry.
    Accepted,
    /// Unknown host key recorded under accept-new.
    Recorded { fingerprint: String },
    /// A key of the same type is already recorded with a different value.
    Mismatch {
        expected: Vec<String>,
        got: String,
        key_type: String,
    },
    /// Unknown host key refused under strict policy.
    Unknown {
        fingerprint: String,
        key_type: String,
    },
}

#[derive(Debug, Clone)]
struct KnownEntry {
    patterns: Vec<String>,
    key_type: String,
    blob: String,
    revoked: bool,
}

pub struct HostKeyStore {
    path: PathBuf,
    strict: bool,
    write_lock: tokio::sync::Mutex<()>,
}

impl HostKeyStore {
    pub fn new(path: PathBuf, strict: bool) -> Self {
        Self {
            path,
            strict,
            write_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Verify a server key, recording it on first use when allowed.
    pub async fn verify(
        &self,
        host: &str,
        port: u16,
        key: &PublicKeyOrCertificate,
    ) -> anyhow::Result<VerifyOutcome> {
        let public = public_key_of(key);
        let key_type = public.algorithm().as_str().to_string();
        let blob = base64::engine::general_purpose::STANDARD
            .encode(public.to_bytes().context("encoding server host key")?);
        let fingerprint = public.fingerprint(HashAlg::Sha256).to_string();

        let entries = self.load_entries().await?;
        let matching = matching_entries(&entries, host, port);
        let same_type: Vec<&KnownEntry> = matching
            .iter()
            .copied()
            .filter(|e| e.key_type == key_type)
            .collect();

        if same_type
            .iter()
            .any(|e| e.revoked && blobs_match(&e.blob, &blob))
        {
            return Ok(VerifyOutcome::Mismatch {
                expected: vec!["revoked by known_hosts marker".to_string()],
                got: fingerprint,
                key_type,
            });
        }
        let active: Vec<&KnownEntry> = same_type.into_iter().filter(|e| !e.revoked).collect();
        if active.iter().any(|e| blobs_match(&e.blob, &blob)) {
            return Ok(VerifyOutcome::Accepted);
        }
        if !active.is_empty() {
            let expected = active
                .iter()
                .map(|e| describe_entry(&e.key_type, &e.blob))
                .collect();
            return Ok(VerifyOutcome::Mismatch {
                expected,
                got: fingerprint,
                key_type,
            });
        }
        if self.strict {
            return Ok(VerifyOutcome::Unknown {
                fingerprint,
                key_type,
            });
        }

        self.record(host, port, &key_type, &blob).await?;
        Ok(VerifyOutcome::Recorded { fingerprint })
    }

    async fn load_entries(&self) -> anyhow::Result<Vec<KnownEntry>> {
        let mut paths: Vec<PathBuf> = system_known_hosts();
        paths.push(self.path.clone());
        let mut entries = Vec::new();
        for path in paths {
            match tokio::fs::read_to_string(&path).await {
                Ok(text) => {
                    let text = if path == self.path
                        && let Some(repaired) = normalize_known_hosts_padding(&text)
                    {
                        let _guard = self.write_lock.lock().await;
                        let _ = self.rewrite_repaired(&repaired).await;
                        repaired
                    } else {
                        text
                    };
                    entries.extend(parse_known_hosts(&text));
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    // A malformed or unreadable store must not abort a connect.
                    tracing::warn!(path = %path.display(), error = %err, "could not read known_hosts store");
                }
            }
        }
        Ok(entries)
    }

    async fn rewrite_repaired(&self, text: &str) -> anyhow::Result<()> {
        let name = self
            .path
            .file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default();
        let temp = self
            .path
            .with_file_name(format!(".{name}.{}.tmp", std::process::id()));
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&temp)
            .await?;
        file.write_all(text.as_bytes()).await?;
        file.sync_all().await.ok();
        drop(file);
        set_mode(&temp, 0o600).await;
        tokio::fs::rename(&temp, &self.path).await?;
        Ok(())
    }

    async fn record(
        &self,
        host: &str,
        port: u16,
        key_type: &str,
        blob: &str,
    ) -> anyhow::Result<()> {
        let _guard = self.write_lock.lock().await;
        let host_field = store_host(host, port);
        let parent = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("creating {}", parent.display()))?;
        set_mode(parent, 0o700).await;
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .await
            .with_context(|| format!("opening {}", self.path.display()))?;
        file.write_all(format!("{host_field} {key_type} {blob}\n").as_bytes())
            .await
            .context("writing known_hosts entry")?;
        file.sync_all().await.ok();
        set_mode(&self.path, 0o600).await;
        Ok(())
    }
}

#[cfg(unix)]
async fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    if let Ok(metadata) = tokio::fs::metadata(path).await
        && metadata.permissions().mode() & 0o777 != mode
    {
        let _ = tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).await;
    }
}

#[cfg(not(unix))]
async fn set_mode(_path: &Path, _mode: u32) {}

fn public_key_of(key: &PublicKeyOrCertificate) -> PublicKey {
    match key {
        PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
        PublicKeyOrCertificate::Certificate(cert) => {
            PublicKey::new(cert.public_key().clone(), cert.comment())
        }
    }
}

fn blobs_match(left: &str, right: &str) -> bool {
    left.trim_end_matches('=') == right.trim_end_matches('=')
}

fn normalize_known_hosts_padding(text: &str) -> Option<String> {
    let mut changed = false;
    let mut out = String::with_capacity(text.len() + 16);
    for line in text.split_inclusive('\n') {
        let (body, ending) = match line.strip_suffix('\n') {
            Some(stripped) => (stripped, "\n"),
            None => (line, ""),
        };
        let trimmed = body.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            let blob_idx = if parts.first().is_some_and(|first| first.starts_with('@')) {
                3
            } else {
                2
            };
            if let Some(&blob) = parts.get(blob_idx) {
                let padded = pad_base64(blob);
                if padded != blob
                    && base64::engine::general_purpose::STANDARD
                        .decode(&padded)
                        .is_ok()
                {
                    changed = true;
                    let prefix = parts[..blob_idx].join(" ");
                    let suffix = parts[blob_idx + 1..].join(" ");
                    if suffix.is_empty() {
                        out.push_str(&format!("{prefix} {padded}{ending}"));
                    } else {
                        out.push_str(&format!("{prefix} {padded} {suffix}{ending}"));
                    }
                    continue;
                }
            }
        }
        out.push_str(line);
    }
    changed.then_some(out)
}

fn pad_base64(blob: &str) -> String {
    let trimmed = blob.trim_end_matches('=');
    let pad = (4 - (trimmed.len() % 4)) % 4;
    let mut out = String::with_capacity(trimmed.len() + pad);
    out.push_str(trimmed);
    for _ in 0..pad {
        out.push('=');
    }
    out
}

fn describe_entry(key_type: &str, blob: &str) -> String {
    let text = format!("{key_type} {}", pad_base64(blob));
    PublicKey::from_openssh(&text)
        .map(|key| key.fingerprint(HashAlg::Sha256).to_string())
        .unwrap_or(text)
}

fn system_known_hosts() -> Vec<PathBuf> {
    #[cfg(not(target_os = "windows"))]
    let mut paths = vec![
        PathBuf::from("/etc/ssh/ssh_known_hosts"),
        PathBuf::from("/etc/ssh/ssh_known_hosts2"),
    ];
    #[cfg(target_os = "windows")]
    let mut paths = {
        let program_data = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("C:/ProgramData"));
        let ssh = program_data.join("ssh");
        vec![ssh.join("ssh_known_hosts"), ssh.join("ssh_known_hosts2")]
    };
    let ssh = crate::config::home_dir().join(".ssh");
    paths.push(ssh.join("known_hosts"));
    paths.push(ssh.join("known_hosts2"));
    paths
}

fn parse_known_hosts(text: &str) -> Vec<KnownEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let mut first = fields.next().expect("non-empty known_hosts line");
        let mut revoked = false;
        if first.starts_with('@') {
            match first {
                "@revoked" => revoked = true,
                "@cert-authority" => continue,
                _ => continue,
            }
            first = match fields.next() {
                Some(value) => value,
                None => continue,
            };
        }
        let key_type = match fields.next() {
            Some(value) => value.to_string(),
            None => continue,
        };
        let blob = match fields.next() {
            Some(value) => value.to_string(),
            None => continue,
        };
        entries.push(KnownEntry {
            patterns: first.split(',').map(str::to_string).collect(),
            key_type,
            blob,
            revoked,
        });
    }
    entries
}

fn matching_entries<'a>(entries: &'a [KnownEntry], host: &str, port: u16) -> Vec<&'a KnownEntry> {
    let host = host.to_ascii_lowercase();
    entries
        .iter()
        .filter(|entry| {
            let mut matched = false;
            for pattern in &entry.patterns {
                let (negated, pattern) = match pattern.strip_prefix('!') {
                    Some(rest) => (true, rest),
                    None => (false, pattern.as_str()),
                };
                let hit = pattern_matches(pattern, &host, port);
                if hit && negated {
                    return false;
                }
                if hit {
                    matched = true;
                }
            }
            matched
        })
        .collect()
}

fn pattern_matches(pattern: &str, host: &str, port: u16) -> bool {
    let bracketed = format!("[{host}]:{port}");
    if pattern.starts_with("|1|") {
        return if port == 22 {
            hashed_pattern_matches(pattern, host) || hashed_pattern_matches(pattern, &bracketed)
        } else {
            hashed_pattern_matches(pattern, &bracketed)
        };
    }
    let pattern = pattern.to_ascii_lowercase();
    if pattern.contains('[') {
        return glob_match(&pattern, &bracketed);
    }
    port == 22 && glob_match(&pattern, host)
}

fn hashed_pattern_matches(pattern: &str, host: &str) -> bool {
    let mut parts = pattern.split('|');
    // |1|salt|hash
    let (_, version, salt, expected) =
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(""), Some("1"), Some(salt), Some(expected)) => ("", "1", salt, expected),
            _ => return false,
        };
    let _ = version;
    let salt = match base64::engine::general_purpose::STANDARD.decode(salt) {
        Ok(value) => value,
        Err(_) => return false,
    };
    let expected = match base64::engine::general_purpose::STANDARD.decode(expected) {
        Ok(value) => value,
        Err(_) => return false,
    };
    let mut mac = HmacSha1::new_from_slice(&salt).expect("HMAC accepts any key length");
    mac.update(host.as_bytes());
    mac.verify_slice(&expected).is_ok()
}

fn store_host(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_ascii_lowercase()
    } else {
        format!("[{}]:{port}", host.to_ascii_lowercase())
    }
}

/// Read the fingerprints of every key recorded for a host. Used by the admin
/// diagnostics and tests; the connect path only needs [`HostKeyStore::verify`].
pub fn known_fingerprints(path: &Path, host: &str, port: u16) -> BTreeSet<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let entries = parse_known_hosts(&text);
    let matching = matching_entries(&entries, host, port);
    matching
        .iter()
        .filter(|entry| !entry.revoked)
        .map(|entry| describe_entry(&entry.key_type, &entry.blob))
        .collect()
}

#[cfg(test)]
#[path = "tests/hostkeys_tests.rs"]
mod tests;
