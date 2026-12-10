use super::*;
use std::ffi::OsString;

fn with_env(vars: &[(&str, Option<&str>)], f: impl FnOnce()) {
    let _guard = TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let old: Vec<(String, Option<OsString>)> = vars
        .iter()
        .map(|(key, _)| ((*key).to_string(), std::env::var_os(key)))
        .collect();
    for (key, value) in vars {
        match value {
            Some(value) => unsafe { std::env::set_var(key, value) },
            None => unsafe { std::env::remove_var(key) },
        }
    }
    f();
    for (key, value) in old {
        match value {
            Some(value) => unsafe { std::env::set_var(&key, value) },
            None => unsafe { std::env::remove_var(&key) },
        }
    }
}

#[test]
fn origin_maps_wildcard_binds_to_loopback() {
    let mut cfg = Config {
        bind_host: IpAddr::from([0, 0, 0, 0]),
        ..Config::default()
    };
    assert_eq!(cfg.origin(), "http://127.0.0.1:8080");
    cfg.bind_host = "::".parse().unwrap();
    assert_eq!(cfg.origin(), "http://[::1]:8080");
    cfg.tls_cert = Some(PathBuf::from("cert.pem"));
    assert!(cfg.origin().starts_with("https://"));
    cfg.bind_host = "2001:db8::1".parse().unwrap();
    assert_eq!(cfg.origin(), "https://[2001:db8::1]:8080");
    cfg.bind_host = "203.0.113.5".parse().unwrap();
    assert_eq!(cfg.origin(), "https://203.0.113.5:8080");
}

#[test]
fn cli_no_browser_only_disables_an_enabled_browser() {
    let mut cfg = Config::default();
    assert!(cfg.open_browser);
    cfg.apply_cli(None, None, false, None, None, None);
    assert!(cfg.open_browser);
    cfg.apply_cli(None, None, true, None, None, None);
    assert!(!cfg.open_browser);
    cfg.apply_cli(None, None, false, None, None, None);
    assert!(!cfg.open_browser);
}

#[test]
fn cli_overrides_replace_every_optional_field() {
    let mut cfg = Config::default();
    cfg.apply_cli(
        Some("127.0.0.2".parse().unwrap()),
        Some(1234),
        true,
        Some(PathBuf::from("key.pem")),
        Some(PathBuf::from("cert.pem")),
        Some(PathBuf::from("torrus.log")),
    );
    assert_eq!(cfg.bind_host, "127.0.0.2".parse::<IpAddr>().unwrap());
    assert_eq!(cfg.bind_port, 1234);
    assert!(!cfg.open_browser);
    assert_eq!(
        cfg.tls_key.as_deref(),
        Some(std::path::Path::new("key.pem"))
    );
    assert_eq!(
        cfg.tls_cert.as_deref(),
        Some(std::path::Path::new("cert.pem"))
    );
    assert_eq!(
        cfg.log_file.as_deref(),
        Some(std::path::Path::new("torrus.log"))
    );
}

#[test]
fn trusted_auth_env_is_parsed() {
    with_env(
        &[
            (
                "TORRUS_TRUSTED_AUTH_PROXIES",
                Some("127.0.0.1/32, 10.0.0.0/8"),
            ),
            ("TORRUS_AUTH_USER_HEADER", Some("X-Auth-Request-User")),
            ("TORRUS_REQUIRE_AUTH", Some("true")),
            ("TORRUS_ADMIN_USERS", Some("Alice, bob")),
        ],
        || {
            let config = Config::from_env();
            assert_eq!(
                config.trusted_auth_proxies,
                vec!["127.0.0.1/32", "10.0.0.0/8"]
            );
            assert_eq!(config.auth_user_header, "X-Auth-Request-User");
            assert!(config.require_auth);
            assert_eq!(config.admin_users, vec!["alice", "bob"]);
            assert!(config.is_admin("ALICE"));
            assert!(!config.is_admin("carol"));
            assert!(!config.is_admin(""));
        },
    );
}

#[test]
fn public_config_is_stable() {
    let config = Config::default().public_config(false);
    assert!(!config.ldap_enabled);
    assert_eq!(config.ldap_idle_timeout, 0);
    assert!(!config.is_admin);
    assert!(!config.version.is_empty());
}

#[test]
fn home_expansion_covers_tilde_forms() {
    with_env(&[("HOME", Some("/tmp/torrus-home"))], || {
        assert_eq!(
            PathBuf::from("~").expand_home(),
            PathBuf::from("/tmp/torrus-home")
        );
        assert_eq!(
            PathBuf::from("~/keys/id").expand_home(),
            PathBuf::from("/tmp/torrus-home/keys/id")
        );
        assert_eq!(
            PathBuf::from("relative").expand_home(),
            PathBuf::from("relative")
        );
    });
}

#[test]
fn environment_overrides_are_parsed_and_invalid_values_are_ignored() {
    with_env(
        &[
            ("TORRUS_TMUX", Some("off")),
            ("TORRUS_SSH_IDENTITY", Some("~/a, ~/b")),
            ("TORRUS_PORT", Some("not-a-number")),
            ("TORRUS_REPLAY_BYTES", Some("bad")),
            ("TORRUS_SSH_AGENT", Some("0")),
            ("TORRUS_DEV", Some("1")),
            ("TORRUS_SSH_KNOWN_HOSTS", Some("/tmp/kh")),
            ("TORRUS_SESSIONS_FILE", Some("/tmp/sessions")),
            ("TORRUS_SSH_CONFIG", Some("/tmp/ssh_config")),
        ],
        || {
            let cfg = Config::from_env();
            assert_eq!(cfg.tmux, TmuxMode::Off);
            assert_eq!(
                cfg.ssh_identity_files,
                vec![
                    crate::config::home_dir().join("a"),
                    crate::config::home_dir().join("b")
                ]
            );
            assert_eq!(cfg.bind_port, 8080);
            assert_eq!(cfg.replay_bytes, 65536);
            assert!(!cfg.ssh_agent);
            assert!(cfg.dev_mode);
            assert_eq!(cfg.known_hosts, PathBuf::from("/tmp/kh"));
            assert_eq!(cfg.sessions_file, PathBuf::from("/tmp/sessions"));
            assert_eq!(cfg.ssh_config, PathBuf::from("/tmp/ssh_config"));
        },
    );
}

#[test]
fn environment_cleanup_handles_absent_values() {
    with_env(&[("TORRUS_TEST_ABSENT", None)], || {
        assert!(std::env::var_os("TORRUS_TEST_ABSENT").is_none());
    });
}

#[test]
fn state_paths_honour_xdg_state_home() {
    with_env(&[("XDG_STATE_HOME", Some("/tmp/torrus-state"))], || {
        assert_eq!(
            default_sessions_file(),
            PathBuf::from("/tmp/torrus-state/torrus/sessions.json")
        );
        assert_eq!(
            default_known_hosts(),
            PathBuf::from("/tmp/torrus-state/torrus/known_hosts")
        );
    });
}

#[test]
fn defaults_are_bounded() {
    let cfg = Config::default();
    assert!(cfg.input_queue_bytes >= cfg.input_chunk_bytes);
    assert!(cfg.replay_bytes >= 1024);
    assert!(cfg.max_sessions > 0);
}

#[cfg(unix)]
#[test]
fn home_and_data_dir_fallbacks() {
    with_env(
        &[
            ("HOME", None),
            ("USERPROFILE", None),
            ("XDG_DATA_HOME", None),
        ],
        || {
            assert_eq!(home_dir(), PathBuf::from("."));
            assert_eq!(data_dir(), PathBuf::from(".").join(".local").join("share"));
        },
    );
    with_env(&[("XDG_DATA_HOME", Some("/tmp/torrus-data"))], || {
        assert_eq!(data_dir(), PathBuf::from("/tmp/torrus-data"));
    });
}

#[test]
fn environment_parses_host_port_and_host_key_policy() {
    with_env(
        &[
            ("TORRUS_HOST", Some("127.0.0.2")),
            ("TORRUS_PORT", Some("1234")),
            ("TORRUS_SSH_HOST_KEY_POLICY", Some(" strict ")),
        ],
        || {
            let cfg = Config::from_env();
            assert_eq!(
                cfg.bind_host,
                "127.0.0.2".parse::<std::net::IpAddr>().unwrap()
            );
            assert_eq!(cfg.bind_port, 1234);
            assert!(cfg.strict_host_keys);
        },
    );
    with_env(
        &[
            ("TORRUS_HOST", Some("not-an-ip")),
            ("TORRUS_PORT", Some("99999")),
            ("TORRUS_SSH_HOST_KEY_POLICY", Some("accept-new")),
        ],
        || {
            let cfg = Config::from_env();
            assert_eq!(cfg.bind_host, Config::default().bind_host);
            assert_eq!(cfg.bind_port, Config::default().bind_port);
            assert!(!cfg.strict_host_keys);
        },
    );
    with_env(
        &[
            ("TORRUS_HOST", Some("localhost")),
            ("TORRUS_LDAP_CONFIG", Some("~/ldap.yaml")),
            ("TORRUS_LOG_FILE", Some("~/torrus.log")),
            ("TORRUS_SSH_KNOWN_HOSTS", Some("~/kh")),
            ("TORRUS_SESSIONS_FILE", Some("~/sess.json")),
            ("TORRUS_SSH_CONFIG", Some("~/ssh_cfg")),
        ],
        || {
            let cfg = Config::from_env();
            assert!(cfg.bind_host.is_loopback());
            assert_eq!(cfg.ldap_config, Some(home_dir().join("ldap.yaml")));
            assert_eq!(cfg.log_file, Some(home_dir().join("torrus.log")));
            assert_eq!(cfg.known_hosts, home_dir().join("kh"));
            assert_eq!(cfg.sessions_file, home_dir().join("sess.json"));
            assert_eq!(cfg.ssh_config, home_dir().join("ssh_cfg"));
            assert!(resolve_bind_host("   ").is_none());
        },
    );
}
