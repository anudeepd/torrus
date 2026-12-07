use super::*;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use base64::Engine as _;
use tower::ServiceExt as _;

const LDAP_YAML: &str = r#"
ldap:
  url: ldaps://ldap.example.com:636
  bind_dn: cn=svc,dc=example,dc=com
  bind_password: secret
  base_dn: dc=example,dc=com
  user_filter: "(uid={username})"
  allowed_users: [alice]
proxy:
  secret_key: "p8Kq2vN7xR4mT9wY6cJ3hF5sD1aL0zB8"
  secure_cookies: false
  idle_timeout: 900
  static_paths: ["/healthz"]
"#;

#[test]
fn augment_adds_torrus_defaults_without_duplicates() {
    let mut config = ldapgate::Config::from_yaml(LDAP_YAML).unwrap();
    augment_ldap_config(&mut config);
    assert_eq!(
        config.proxy.static_paths,
        vec!["/healthz", "/metrics", "/api/v1"]
    );
    assert_eq!(config.proxy.session_cookie_name, "torrus_session");
    assert_eq!(config.proxy.app_name, "Torrus");
}

#[test]
fn augment_preserves_custom_values() {
    let mut config = ldapgate::Config::from_yaml(LDAP_YAML).unwrap();
    config.proxy.app_name = "Custom".to_string();
    config.proxy.session_cookie_name = "custom_session".to_string();
    config.proxy.static_paths = vec!["/healthz".to_string(), "/metrics".to_string()];
    augment_ldap_config(&mut config);
    assert_eq!(config.proxy.app_name, "Custom");
    assert_eq!(config.proxy.session_cookie_name, "custom_session");
    assert_eq!(
        config.proxy.static_paths,
        vec!["/healthz", "/metrics", "/api/v1"]
    );
}

#[test]
fn build_auth_loads_the_config_and_reports_idle_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ldapgate.yaml");
    std::fs::write(&path, LDAP_YAML).unwrap();
    let mut config = Config {
        ldap_config: Some(path),
        ..Config::default()
    };
    let auth = build_auth(&mut config).unwrap();
    assert!(auth.is_some());
    assert!(config.ldap_enabled);
    assert_eq!(config.ldap_idle_timeout, 900);
}

#[test]
fn build_auth_is_optional_and_fails_closed_on_bad_config() {
    let mut config = Config::default();
    assert!(build_auth(&mut config).unwrap().is_none());
    assert!(!config.ldap_enabled);

    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.yaml");
    let mut config = Config {
        ldap_config: Some(missing),
        ..Config::default()
    };
    assert!(build_auth(&mut config).is_err());
    assert!(!config.ldap_enabled);
}

#[tokio::test]
async fn middleware_serves_public_paths_and_requires_auth() {
    let config = ldapgate::Config::from_yaml(LDAP_YAML).unwrap();
    let directory =
        std::sync::Arc::new(ldapgate::StaticDirectory::new().with_user("alice", "secret"));
    let auth = ldapgate::AuthState::new(config, directory).unwrap();
    let app = Router::new()
        .route("/", get(|| async { "protected" }))
        .route("/healthz", get(|| async { "ok" }))
        .layer(axum::middleware::from_fn_with_state(
            auth,
            ldapgate::middleware,
        ));

    let public = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(public.status(), StatusCode::OK);

    let anonymous = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(anonymous.status().is_redirection());

    let credentials = base64::engine::general_purpose::STANDARD.encode("alice:secret");
    let authorized = app
        .oneshot(
            Request::builder()
                .uri("/")
                .header(header::AUTHORIZATION, format!("Basic {credentials}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(authorized.status(), StatusCode::OK);
    let body = to_bytes(authorized.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&body[..], b"protected");
}
