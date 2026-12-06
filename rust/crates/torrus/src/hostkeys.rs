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
        let blob = base64::engine::general_purpose::STANDARD_NO_PAD
            .encode(public.to_bytes().context("encoding server host key")?);
        let fingerprint = public.fingerprint(HashAlg::Sha256).to_string();

        let entries = self.load_entries().await?;
        let matching = matching_entries(&entries, host, port);
        let same_type: Vec<&KnownEntry> = matching
            .iter()
            .copied()
            .filter(|e| e.key_type == key_type)
            .collect();

        if same_type.iter().any(|e| e.revoked) {
            return Ok(VerifyOutcome::Mismatch {
                expected: vec!["revoked by known_hosts marker".to_string()],
                got: fingerprint,
                key_type,
            });
        }
        if same_type.iter().any(|e| e.blob == blob) {
            return Ok(VerifyOutcome::Accepted);
        }
        if !same_type.is_empty() {
            let expected = same_type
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
        tracing::warn!(
            host,
            port,
            key_type,
            fingerprint,
            "recording new SSH host key on first use"
        );
        Ok(VerifyOutcome::Recorded { fingerprint })
    }

    async fn load_entries(&self) -> anyhow::Result<Vec<KnownEntry>> {
        let mut paths: Vec<PathBuf> = system_known_hosts();
        paths.push(self.path.clone());
        let mut entries = Vec::new();
        for path in paths {
            match tokio::fs::read_to_string(&path).await {
                Ok(text) => entries.extend(parse_known_hosts(&text)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    // A malformed or unreadable store must not abort a connect.
                    tracing::warn!(path = %path.display(), error = %err, "could not read known_hosts store");
                }
            }
        }
        Ok(entries)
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

fn describe_entry(key_type: &str, blob: &str) -> String {
    let text = format!("{key_type} {blob}");
    PublicKey::from_openssh(&text)
        .map(|key| key.fingerprint(HashAlg::Sha256).to_string())
        .unwrap_or(text)
}

fn system_known_hosts() -> Vec<PathBuf> {
    let mut paths = vec![
        PathBuf::from("/etc/ssh/ssh_known_hosts"),
        PathBuf::from("/etc/ssh/ssh_known_hosts2"),
    ];
    paths.extend(
        std::env::var_os("HOME")
            .map(|home| {
                let ssh = PathBuf::from(home).join(".ssh");
                vec![ssh.join("known_hosts"), ssh.join("known_hosts2")]
            })
            .into_iter()
            .flatten(),
    );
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
        return hashed_pattern_matches(pattern, host)
            || hashed_pattern_matches(pattern, &bracketed);
    }
    let pattern = pattern.to_ascii_lowercase();
    if pattern.contains('[') {
        return glob_match(&pattern, &bracketed);
    }
    glob_match(&pattern, host)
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

/// Small `*`/`?` glob matcher, sufficient for known_hosts patterns.
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == b'?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            mark = ti;
        } else if let Some(star_pi) = star {
            pi = star_pi + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }
    pi == pattern.len()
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
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_marked_lines() {
        let text = "\
# comment
example.com ssh-ed25519 AAAA
[example.com]:2222 ssh-rsa BBBB
@revoked bad.example ssh-ed25519 CCCC
@cert-authority *.example ssh-ed25519 DDDD
";
        let entries = parse_known_hosts(text);
        assert_eq!(entries.len(), 3);
        assert!(entries[2].revoked);
    }

    #[test]
    fn wildcard_and_negation() {
        assert!(glob_match("*.example.com", "a.example.com"));
        assert!(!glob_match("*.example.com", "a.example.net"));
        assert!(glob_match("host?.example", "host1.example"));
        let entries = parse_known_hosts("*.example.com,!bad.example.com ssh-ed25519 AAAA\n");
        assert_eq!(matching_entries(&entries, "a.example.com", 22).len(), 1);
        assert_eq!(matching_entries(&entries, "bad.example.com", 22).len(), 0);
    }

    #[test]
    fn bracketed_port_matches() {
        let entries = parse_known_hosts("[example.com]:2222 ssh-ed25519 AAAA\n");
        assert_eq!(matching_entries(&entries, "example.com", 2222).len(), 1);
        assert_eq!(matching_entries(&entries, "example.com", 22).len(), 0);
    }

    #[test]
    fn hashed_hosts_match() {
        // |1|salt|HMAC-SHA1(salt, "example.com")
        let salt = b"0123456789abcdef";
        let mut mac = HmacSha1::new_from_slice(salt).unwrap();
        mac.update(b"example.com");
        let digest = mac.finalize().into_bytes();
        let b64 = base64::engine::general_purpose::STANDARD;
        let line = format!(
            "|1|{}|{} ssh-ed25519 AAAA\n",
            b64.encode(salt),
            b64.encode(digest)
        );
        let entries = parse_known_hosts(&line);
        assert_eq!(matching_entries(&entries, "example.com", 22).len(), 1);
        assert_eq!(matching_entries(&entries, "other.com", 22).len(), 0);
    }

    fn random_key() -> PublicKeyOrCertificate {
        use rand010::SeedableRng as _;
        let mut rng = rand010::rngs::StdRng::try_from_rng(&mut rand010::rngs::SysRng).unwrap();
        russh::keys::PrivateKey::random(&mut rng, russh::keys::Algorithm::Ed25519)
            .unwrap()
            .public_key()
            .clone()
            .into()
    }

    #[tokio::test]
    async fn tofu_accepts_then_pins_and_detects_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let store = HostKeyStore::new(path.clone(), false);
        let key = random_key();
        assert!(matches!(
            store.verify("example.test", 22, &key).await.unwrap(),
            VerifyOutcome::Recorded { .. }
        ));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("example.test ssh-ed25519 "));
        assert_eq!(
            store.verify("example.test", 22, &key).await.unwrap(),
            VerifyOutcome::Accepted
        );

        let other = random_key();
        assert!(matches!(
            store.verify("example.test", 22, &other).await.unwrap(),
            VerifyOutcome::Mismatch { .. }
        ));
    }

    #[tokio::test]
    async fn strict_mode_refuses_unknown_but_accepts_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let key = random_key();
        let strict = HostKeyStore::new(path.clone(), true);
        assert!(matches!(
            strict.verify("strict.test", 22, &key).await.unwrap(),
            VerifyOutcome::Unknown { .. }
        ));
        let permissive = HostKeyStore::new(path.clone(), false);
        assert!(matches!(
            permissive.verify("strict.test", 22, &key).await.unwrap(),
            VerifyOutcome::Recorded { .. }
        ));
        assert_eq!(
            strict.verify("strict.test", 22, &key).await.unwrap(),
            VerifyOutcome::Accepted
        );
    }

    #[test]
    fn store_host_uses_openssh_brackets() {
        assert_eq!(store_host("Example.COM", 22), "example.com");
        assert_eq!(store_host("Example.COM", 2222), "[example.com]:2222");
    }

    #[test]
    fn malformed_known_hosts_lines_are_skipped() {
        let entries = parse_known_hosts(
            "\n# comment\n@unknown host key blob\n@revoked\nhost\nhost key\n\
             @cert-authority *.example ssh-ed25519 AAAA\n",
        );
        assert!(entries.is_empty());
    }

    #[test]
    fn malformed_hashed_patterns_are_rejected() {
        assert!(!pattern_matches("|2|salt|hash", "example.com", 22));
        assert!(!pattern_matches("|1|bad|bad", "example.com", 22));
        assert!(!pattern_matches("|1|AAAA|bad", "example.com", 22));
        assert!(!pattern_matches("|1|AAAA|AAAA", "example.com", 22));
        assert!(glob_match("foo*", "foo"));
        assert!(!glob_match("foo", "bar"));
    }

    #[tokio::test]
    async fn revoked_and_unreadable_stores_are_handled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let key = random_key();
        let public = public_key_of(&key);
        let key_type = public.algorithm().as_str().to_string();
        let blob =
            base64::engine::general_purpose::STANDARD_NO_PAD.encode(public.to_bytes().unwrap());
        std::fs::write(&path, format!("@revoked revoked.test {key_type} {blob}\n")).unwrap();
        let store = HostKeyStore::new(path.clone(), false);
        assert!(matches!(
            store.verify("revoked.test", 22, &key).await.unwrap(),
            VerifyOutcome::Mismatch { .. }
        ));
        assert_eq!(store.path(), path.as_path());

        let unreadable = HostKeyStore::new(dir.path().to_path_buf(), true);
        assert!(matches!(
            unreadable
                .verify("unreadable.test", 22, &key)
                .await
                .unwrap(),
            VerifyOutcome::Unknown { .. }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn set_mode_updates_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mode");
        std::fs::write(&path, b"x").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        set_mode(&path, 0o600).await;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        set_mode(&dir.path().join("missing"), 0o600).await;
    }

    #[test]
    fn malformed_hashed_pattern_helper_is_rejected() {
        assert!(!hashed_pattern_matches("|2|salt|hash", "example.com"));
    }

    #[test]
    fn known_fingerprints_handles_missing_and_unmatched_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(known_fingerprints(&dir.path().join("missing"), "host", 22).is_empty());
        let path = dir.path().join("known_hosts");
        std::fs::write(&path, "other.test ssh-ed25519 AAAA\n").unwrap();
        assert!(known_fingerprints(&path, "host.test", 22).is_empty());
    }

    #[test]
    fn certificate_public_keys_are_extracted() {
        use rand010::SeedableRng as _;
        let mut rng = rand010::rngs::StdRng::try_from_rng(&mut rand010::rngs::SysRng).unwrap();
        let private = ssh_key::PrivateKey::random(&mut rng, ssh_key::Algorithm::Ed25519).unwrap();
        let mut builder = ssh_key::certificate::Builder::new(
            [0u8; 16],
            private.public_key().key_data().clone(),
            0,
            u64::MAX,
        )
        .unwrap();
        builder.valid_principal("user").unwrap();
        let cert = builder.sign(&private).unwrap();
        let key = PublicKeyOrCertificate::Certificate(cert);
        assert_eq!(
            public_key_of(&key).algorithm(),
            private.public_key().algorithm()
        );
    }

    #[tokio::test]
    async fn record_creates_nested_parent_directories() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("nested").join("state");
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let store = HostKeyStore::new(parent.join("known_hosts"), false);
        let key = random_key();
        assert!(matches!(
            store.verify("nested.test", 22, &key).await.unwrap(),
            VerifyOutcome::Recorded { .. }
        ));
        assert_eq!(
            std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn known_fingerprints_lists_non_revoked_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        std::fs::write(
            &path,
            "fingerprint.test ssh-ed25519 AAAA\n@revoked fingerprint.test ssh-rsa BBBB\n",
        )
        .unwrap();
        let fingerprints = known_fingerprints(&path, "fingerprint.test", 22);
        assert_eq!(fingerprints.len(), 1);
        assert!(fingerprints.iter().next().unwrap().contains("ssh-ed25519"));
    }
}
