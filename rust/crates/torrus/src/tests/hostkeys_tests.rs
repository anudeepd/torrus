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
    assert!(!glob_match("ab", "abc"));
    assert!(!glob_match("a?c", "abd"));
}

#[tokio::test]
async fn revoked_and_unreadable_stores_are_handled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("known_hosts");
    let key = random_key();
    let public = public_key_of(&key);
    let key_type = public.algorithm().as_str().to_string();
    let blob = base64::engine::general_purpose::STANDARD_NO_PAD.encode(public.to_bytes().unwrap());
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

#[cfg(unix)]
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

#[tokio::test]
async fn relative_known_hosts_paths_use_the_current_directory() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("known_hosts_test_{}_{}", std::process::id(), stamp);
    let path = std::path::PathBuf::from(&name);
    let store = HostKeyStore::new(path.clone(), false);
    store
        .record("example.test", 22, "ssh-ed25519", "AAAA")
        .await
        .unwrap();
    assert!(path.exists());
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn record_reports_parent_creation_failures() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("blocked");
    std::fs::write(&parent, b"file").unwrap();
    let store = HostKeyStore::new(parent.join("known_hosts"), false);
    assert!(
        store
            .record("example.test", 22, "ssh-ed25519", "AAAA")
            .await
            .is_err()
    );
}

fn random_key_alg(algorithm: ssh_key::Algorithm) -> PublicKeyOrCertificate {
    use rand010::SeedableRng as _;
    let mut rng = rand010::rngs::StdRng::try_from_rng(&mut rand010::rngs::SysRng).unwrap();
    russh::keys::PrivateKey::random(&mut rng, algorithm)
        .unwrap()
        .public_key()
        .clone()
        .into()
}

#[tokio::test]
async fn accepts_openssh_padded_ecdsa_known_hosts_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("known_hosts");
    let p256 = random_key_alg(ssh_key::Algorithm::Ecdsa {
        curve: ssh_key::EcdsaCurve::NistP256,
    });
    let p384 = random_key_alg(ssh_key::Algorithm::Ecdsa {
        curve: ssh_key::EcdsaCurve::NistP384,
    });
    let p256_openssh = public_key_of(&p256).to_openssh().unwrap();
    let p384_openssh = public_key_of(&p384).to_openssh().unwrap();
    assert!(p256_openssh.ends_with('='), "{p256_openssh}");
    assert!(p384_openssh.ends_with("=="), "{p384_openssh}");

    std::fs::write(
        &path,
        format!("p256.test {p256_openssh}\np384.test {p384_openssh}\n"),
    )
    .unwrap();
    let store = HostKeyStore::new(path.clone(), false);
    assert_eq!(
        store.verify("p256.test", 22, &p256).await.unwrap(),
        VerifyOutcome::Accepted
    );
    assert_eq!(
        store.verify("p384.test", 22, &p384).await.unwrap(),
        VerifyOutcome::Accepted
    );

    assert!(matches!(
        store
            .verify("recorded-ecdsa.test", 22, &p256)
            .await
            .unwrap(),
        VerifyOutcome::Recorded { .. }
    ));
    let recorded_text = std::fs::read_to_string(&path).unwrap();
    let recorded_line = recorded_text
        .lines()
        .find(|line| line.starts_with("recorded-ecdsa.test "))
        .unwrap();
    let (_, key_and_blob) = recorded_line.split_once(' ').unwrap();
    assert!(key_and_blob.ends_with('='), "{recorded_line}");
    assert!(PublicKey::from_openssh(key_and_blob).is_ok());
}

#[tokio::test]
async fn accepts_legacy_unpadded_entries_and_formats_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("known_hosts");
    let p256 = random_key_alg(ssh_key::Algorithm::Ecdsa {
        curve: ssh_key::EcdsaCurve::NistP256,
    });
    let other_p256 = random_key_alg(ssh_key::Algorithm::Ecdsa {
        curve: ssh_key::EcdsaCurve::NistP256,
    });
    let pubkey = public_key_of(&p256);
    let unpadded =
        base64::engine::general_purpose::STANDARD_NO_PAD.encode(pubkey.to_bytes().unwrap());
    std::fs::write(
        &path,
        format!(
            "# comment\n\nshort line\nbad.test ssh-ed25519 !!!\nlegacy.test {} {unpadded} # comment\n@revoked rev.test {} {unpadded}",
            pubkey.algorithm().as_str(),
            pubkey.algorithm().as_str()
        ),
    )
    .unwrap();

    let store = HostKeyStore::new(path.clone(), false);
    assert_eq!(
        store.verify("legacy.test", 22, &p256).await.unwrap(),
        VerifyOutcome::Accepted
    );
    let repaired = std::fs::read_to_string(&path).unwrap();
    let legacy_line = repaired
        .lines()
        .find(|line| line.starts_with("legacy.test "))
        .unwrap();
    let blob = legacy_line.split_whitespace().nth(2).unwrap();
    assert!(blob.ends_with('='), "{legacy_line}");
    assert!(repaired.contains("@revoked rev.test "));
    assert!(repaired.contains("bad.test ssh-ed25519 !!!"));
    assert!(repaired.contains("# comment"));
    let outcome = store.verify("legacy.test", 22, &other_p256).await.unwrap();
    match outcome {
        VerifyOutcome::Mismatch { expected, .. } => {
            assert_eq!(expected.len(), 1);
            assert!(expected[0].starts_with("SHA256:"), "{expected:?}");
        }
        other => panic!("expected mismatch, got {other:?}"),
    }
}

#[tokio::test]
async fn non_default_port_ignores_port_22_entry_and_revoked_matches_specific_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("known_hosts");
    let key22 = random_key();
    let key2222 = random_key();
    let revoked_key = random_key();
    let active_key = random_key();

    let pub22 = public_key_of(&key22).to_openssh().unwrap();
    let pub_revoked = public_key_of(&revoked_key).to_openssh().unwrap();
    let pub_active = public_key_of(&active_key).to_openssh().unwrap();
    let salt = b"0123456789abcdef";
    let mut mac = HmacSha1::new_from_slice(salt).unwrap();
    mac.update(b"hashed.test");
    let digest = mac.finalize().into_bytes();
    let b64 = base64::engine::general_purpose::STANDARD;
    let hashed_line = format!("|1|{}|{} {pub22}\n", b64.encode(salt), b64.encode(digest));

    std::fs::write(
        &path,
        format!(
            "example.test {pub22}\n{hashed_line}@revoked rotate.test {pub_revoked}\nrotate.test {pub_active}\n"
        ),
    )
    .unwrap();

    let store = HostKeyStore::new(path, false);
    assert!(matches!(
        store.verify("example.test", 2222, &key2222).await.unwrap(),
        VerifyOutcome::Recorded { .. }
    ));
    assert!(matches!(
        store.verify("hashed.test", 2222, &key2222).await.unwrap(),
        VerifyOutcome::Recorded { .. }
    ));
    assert!(matches!(
        store.verify("rotate.test", 22, &revoked_key).await.unwrap(),
        VerifyOutcome::Mismatch { .. }
    ));
    assert_eq!(
        store.verify("rotate.test", 22, &active_key).await.unwrap(),
        VerifyOutcome::Accepted
    );
}
