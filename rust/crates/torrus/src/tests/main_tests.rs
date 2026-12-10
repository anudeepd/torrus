use super::*;

#[test]
fn logging_initializes_without_a_file() {
    assert!(init_logging(None).is_ok());
}

fn args() -> ServeArgs {
    ServeArgs {
        host: None,
        port: None,
        no_browser: false,
        ssl_keyfile: None,
        ssl_certfile: None,
        log_file: None,
        ldap_config: None,
        trusted_auth_proxies: Vec::new(),
        user_header: None,
        require_auth: false,
    }
}

#[cfg(feature = "ldap")]
#[test]
fn serve_args_apply_overrides() {
    let mut config = Config::default();
    let mut args = args();
    args.host = Some("127.0.0.2".to_string());
    args.port = Some(1234);
    args.no_browser = true;
    args.log_file = Some(std::path::PathBuf::from("~/torrus.log"));
    args.ldap_config = Some(std::path::PathBuf::from("~/ldap.yaml"));
    args.trusted_auth_proxies = vec!["127.0.0.1/32".to_string()];
    args.user_header = Some("X-User".to_string());
    args.require_auth = true;
    apply_serve_args(&mut config, args).unwrap();
    assert_eq!(
        config.bind_host,
        "127.0.0.2".parse::<std::net::IpAddr>().unwrap()
    );
    assert_eq!(config.bind_port, 1234);
    assert!(!config.open_browser);
    assert_eq!(
        config.log_file,
        Some(torrus::config::home_dir().join("torrus.log"))
    );
    assert_eq!(
        config.ldap_config,
        Some(torrus::config::home_dir().join("ldap.yaml"))
    );
    assert_eq!(config.trusted_auth_proxies, ["127.0.0.1/32"]);
    assert_eq!(config.auth_user_header, "X-User");
    assert!(config.require_auth);

    let mut local_args = self::args();
    local_args.host = Some("localhost".to_string());
    apply_serve_args(&mut config, local_args).unwrap();
    assert!(config.bind_host.is_loopback());

    let mut bad_args = self::args();
    bad_args.host = Some("invalid host name".to_string());
    assert!(apply_serve_args(&mut config, bad_args).is_err());
}

#[cfg(not(feature = "ldap"))]
#[test]
fn serve_args_reject_unbuilt_auth_layers() {
    let mut config = Config::default();
    let mut ldap_args = args();
    ldap_args.ldap_config = Some(std::path::PathBuf::from("ldapgate.yaml"));
    let error = apply_serve_args(&mut config, ldap_args).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("LDAP authentication is not built in")
    );

    let mut config = Config::default();
    let mut trusted_args = args();
    trusted_args.trusted_auth_proxies = vec!["127.0.0.1/32".to_string()];
    let error = apply_serve_args(&mut config, trusted_args).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Trusted-proxy authentication is not built in")
    );

    let mut config = Config::default();
    let mut auth_args = args();
    auth_args.require_auth = true;
    let error = apply_serve_args(&mut config, auth_args).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Trusted-proxy authentication is not built in")
    );
}

#[test]
fn logging_reports_parent_creation_failures() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("blocked");
    std::fs::write(&parent, b"file").unwrap();
    assert!(init_logging(Some(&parent.join("torrus.log"))).is_err());
}

#[cfg(feature = "ldap")]
#[test]
fn audit_subcommands_query_and_purge() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("audit.db");
    let old = std::env::var_os("TORRUS_AUDIT_DB");
    unsafe { std::env::set_var("TORRUS_AUDIT_DB", &db) };
    {
        let store = torrus::audit::AuditStore::open(None).unwrap();
        store.observe_input(
            torrus::audit::TerminalMeta {
                owner: "alice",
                session_id: "s",
                tab_id: "t",
                host: "db01",
                port: 22,
                username: "tester",
            },
            b"ls\r",
            false,
        );
    }
    let show_cli = Cli::parse_from(["torrus", "audit", "--user", "alice", "--limit", "10"]);
    let Command::Audit(args) = show_cli.command else {
        panic!("expected audit command");
    };
    let mut buf = Vec::new();
    run_audit(args, &mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf).contains("alice"));

    let sub_cli = Cli::parse_from(["torrus", "audit", "show"]);
    let Command::Audit(args) = sub_cli.command else {
        panic!("expected audit command");
    };
    let mut buf = Vec::new();
    run_audit(args, &mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf).contains("ls"));

    let purge_cli = Cli::parse_from(["torrus", "audit", "purge", "--older-than", "7"]);
    let Command::Audit(args) = purge_cli.command else {
        panic!("expected audit command");
    };
    let mut buf = Vec::new();
    run_audit(args, &mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf).contains("Purged 0 audit events"));

    match old {
        Some(value) => unsafe { std::env::set_var("TORRUS_AUDIT_DB", value) },
        None => unsafe { std::env::remove_var("TORRUS_AUDIT_DB") },
    }
}

#[cfg(not(feature = "ldap"))]
#[test]
fn audit_subcommand_reports_missing_ldap_feature() {
    let cli = Cli::parse_from(["torrus", "audit"]);
    let Command::Audit(args) = cli.command else {
        panic!("expected audit command");
    };
    let mut buf = Vec::new();
    let error = run_audit(args, &mut buf).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Audit commands require the ldap feature")
    );
}
