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
    args.host = Some("127.0.0.2".parse().unwrap());
    args.port = Some(1234);
    args.no_browser = true;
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
    assert_eq!(config.trusted_auth_proxies, ["127.0.0.1/32"]);
    assert_eq!(config.auth_user_header, "X-User");
    assert!(config.require_auth);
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
