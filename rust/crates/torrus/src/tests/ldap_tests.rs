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
        vec![
            "/healthz",
            "/favicon.svg",
            "/favicon.ico",
            "/apple-touch-icon.png",
            "/manifest.webmanifest",
        ]
    );
    assert_eq!(config.proxy.session_cookie_name, "torrus_session");
    assert_eq!(config.proxy.app_name, "Torrus");
}

#[test]
fn augment_preserves_custom_values() {
    let mut config = ldapgate::Config::from_yaml(LDAP_YAML).unwrap();
    config.proxy.app_name = "Custom".to_string();
    config.proxy.session_cookie_name = "custom_session".to_string();
    config.proxy.static_paths = vec!["/healthz".to_string(), "/favicon.svg".to_string()];
    augment_ldap_config(&mut config);
    assert_eq!(config.proxy.app_name, "Custom");
    assert_eq!(config.proxy.session_cookie_name, "custom_session");
    assert_eq!(
        config.proxy.static_paths,
        vec![
            "/healthz",
            "/favicon.svg",
            "/favicon.ico",
            "/apple-touch-icon.png",
            "/manifest.webmanifest",
        ]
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

#[tokio::test]
async fn api_v1_allows_bearer_auth_and_metrics_require_ldap_session() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        known_hosts: dir.path().join("known_hosts"),
        sessions_file: dir.path().join("sessions.json"),
        api_token: Some("test-token".to_string()),
        ..Config::default()
    };
    let config = std::sync::Arc::new(config);
    let store = std::sync::Arc::new(crate::hostkeys::HostKeyStore::new(
        config.known_hosts.clone(),
        false,
    ));
    let sftp = crate::sftp::SftpManager::new(config.clone());
    let sessions = crate::session::SessionManager::new(config.clone(), store);
    sessions.set_sftp_manager(&sftp);
    let uploads = crate::upload::UploadStore::new(config.clone(), sftp.clone());
    let state = crate::web::AppState::new(config.clone(), sessions, sftp, uploads);
    let (io_layer, _io) = socketioxide::SocketIo::new_layer();

    let mut ldap = ldapgate::Config::from_yaml(LDAP_YAML).unwrap();
    augment_ldap_config(&mut ldap);
    let directory =
        std::sync::Arc::new(ldapgate::StaticDirectory::new().with_user("alice", "secret"));
    let auth = ldapgate::AuthState::new(ldap, directory).unwrap();
    let admin = crate::admin::AdminState::new(&config, Some(auth.clone()));

    let app = crate::web::router_without_api(state.clone(), io_layer)
        .layer(axum::Extension(admin))
        .layer(axum::middleware::from_fn_with_state(
            auth,
            ldapgate::middleware,
        ))
        .layer(axum::middleware::from_fn(
            crate::web::normalize_permissions_policy,
        ))
        .merge(crate::web::api_router(state));
    let app = crate::web::finish_router(app);

    let health = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);

    let metrics_anon = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(metrics_anon.status().is_redirection());

    let api_anon = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(api_anon.status(), StatusCode::UNAUTHORIZED);

    let api_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/sessions")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(api_ok.status(), StatusCode::OK);
    assert!(
        api_ok
            .headers()
            .contains_key(header::CONTENT_SECURITY_POLICY)
    );
}

#[tokio::test]
async fn ldap_router_preserves_shell_csp_nonce_wasm_and_branded_login() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        known_hosts: dir.path().join("known_hosts"),
        sessions_file: dir.path().join("sessions.json"),
        ..Config::default()
    };
    let config = std::sync::Arc::new(config);
    let store = std::sync::Arc::new(crate::hostkeys::HostKeyStore::new(
        config.known_hosts.clone(),
        false,
    ));
    let sftp = crate::sftp::SftpManager::new(config.clone());
    let sessions = crate::session::SessionManager::new(config.clone(), store);
    sessions.set_sftp_manager(&sftp);
    let uploads = crate::upload::UploadStore::new(config.clone(), sftp.clone());
    let state = crate::web::AppState::new(config.clone(), sessions, sftp, uploads);
    let (io_layer, _io) = socketioxide::SocketIo::new_layer();

    let yaml = format!("{LDAP_YAML}  app_name: Internal Apps\n");
    let mut ldap = ldapgate::Config::from_yaml(&yaml).unwrap();
    augment_ldap_config(&mut ldap);
    let directory =
        std::sync::Arc::new(ldapgate::StaticDirectory::new().with_user("alice", "secret"));
    let auth = ldapgate::AuthState::new(ldap, directory)
        .unwrap()
        .with_login_renderer(std::sync::Arc::new(render_login_page));
    let admin = crate::admin::AdminState::new(&config, Some(auth.clone()));

    let app = crate::web::router_without_api(state.clone(), io_layer)
        .layer(axum::Extension(admin))
        .layer(axum::middleware::from_fn_with_state(
            auth,
            ldapgate::middleware,
        ))
        .layer(axum::middleware::from_fn(
            crate::web::normalize_permissions_policy,
        ))
        .merge(crate::web::api_router(state));
    let app = crate::web::finish_router(app);

    let login = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/_auth/login")
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    assert_eq!(
        login.headers()["permissions-policy"],
        crate::web::PERMISSIONS_POLICY
    );
    let login_html = String::from_utf8(
        to_bytes(login.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(login_html.contains("<title>Sign in — Torrus</title>"));
    assert!(login_html.contains("<h1 class=\"logo-text\">Torrus</h1>"));
    assert!(!login_html.contains("Internal Apps"));

    let credentials = base64::engine::general_purpose::STANDARD.encode("alice:secret");
    let shell = app
        .oneshot(
            Request::builder()
                .uri("/")
                .header(header::AUTHORIZATION, format!("Basic {credentials}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(shell.status(), StatusCode::OK);
    assert_eq!(
        shell.headers()["permissions-policy"],
        crate::web::PERMISSIONS_POLICY
    );
    let csp = shell
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let html = String::from_utf8(
        to_bytes(shell.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let marker = "<meta name=\"csp-style-nonce\" content=\"";
    let start = html.find(marker).expect("csp-style-nonce meta tag") + marker.len();
    let end = start + html[start..].find('"').unwrap();
    let nonce = &html[start..end];
    assert!(
        csp.contains(&format!("style-src 'self' 'nonce-{nonce}'")),
        "expected style nonce {nonce} in CSP: {csp}"
    );
    assert!(
        csp.contains("script-src 'self' 'wasm-unsafe-eval'"),
        "expected wasm-unsafe-eval in CSP: {csp}"
    );
    assert!(
        csp.contains("style-src-attr 'unsafe-inline'"),
        "expected style-src-attr 'unsafe-inline' in CSP: {csp}"
    );
}

#[test]
fn render_login_page_renders_theme_and_escapes_fields() {
    let plain = render_login_page(&ldapgate::LoginRender {
        app_name: "Internal Apps",
        action: "/_auth/login",
        csrf: "csrf-token",
        redirect: "",
        error: None,
        nonce: "nonce-1",
    });
    assert!(plain.contains("<title>Sign in — Torrus</title>"));
    assert!(plain.contains("<h1 class=\"logo-text\">Torrus</h1>"));
    assert!(!plain.contains("Internal Apps"));
    assert!(plain.contains("torrus:login:username"));
    assert!(plain.contains("const hasError = false;"));
    assert!(plain.contains("const errorCode = '';"));
    assert!(plain.contains("history.replaceState(null, '', location.pathname"));
    assert!(!plain.contains("__ERROR_CODE__"));
    assert!(plain.contains("autofocus"));
    assert!(!plain.contains("<input type=\"hidden\" name=\"redirect\""));
    assert!(!plain.contains("class=\"error\" id=\"login-error\""));

    let with_error = render_login_page(&ldapgate::LoginRender {
        app_name: "Torrus <Prod>",
        action: "/_auth/login?a=1&b=2",
        csrf: "tok\"'&<>",
        redirect: "/admin?x=\"1\"&y='2'",
        error: Some("Bad <creds> & \"quote\""),
        nonce: "nonce<>",
    });
    assert!(with_error.contains("<title>Sign in — Torrus</title>"));
    assert!(with_error.contains("action=\"/_auth/login?a=1&amp;b=2\""));
    assert!(with_error.contains("Bad &lt;creds&gt; &amp; &quot;quote&quot;"));
    assert!(
        with_error.contains("name=\"redirect\" value=\"/admin?x=&quot;1&quot;&amp;y=&#39;2&#39;\"")
    );
    assert!(with_error.contains("const hasError = true;"));
    assert!(with_error.contains("const errorCode = '';"));
    assert!(with_error.contains("aria-describedby=\"login-error\""));
}

#[test]
fn render_login_page_maps_failures_to_reloadable_query_codes() {
    let render = |error: Option<&str>| {
        render_login_page(&ldapgate::LoginRender {
            app_name: "Torrus",
            action: "/_auth/login",
            csrf: "csrf",
            redirect: "/",
            error,
            nonce: "nonce",
        })
    };
    for (message, code) in [
        ("Invalid username or password.", "invalid"),
        ("Invalid username or password", "invalid"),
        ("Enter a username and password.", "required"),
        ("Username and password required.", "required"),
        ("Too many attempts. Try again later.", "locked"),
        (
            "Too many failed attempts. Please try again later.",
            "locked",
        ),
        ("Invalid form submission", ""),
        ("Something else", ""),
    ] {
        assert!(
            render(Some(message)).contains(&format!("const errorCode = '{code}';")),
            "{message}"
        );
    }
    assert!(render(None).contains("const errorCode = '';"));
}

#[test]
fn render_login_page_replaces_internal_csrf_error_with_retry_message() {
    let page = render_login_page(&ldapgate::LoginRender {
        app_name: "Torrus",
        action: "/_auth/login",
        csrf: "csrf",
        redirect: "/",
        error: Some("Invalid form submission"),
        nonce: "nonce",
    });
    assert!(page.contains("Your sign-in page expired. Please try again."));
    assert!(!page.contains("Invalid form submission"));
    assert!(page.contains("const hasError = true;"));
    assert!(page.contains("const errorCode = '';"));
}
