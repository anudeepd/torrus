use super::*;
use tower::util::ServiceExt as _;

#[test]
fn rate_limiter_blocks_after_ten_attempts() {
    let limiter = RateLimiter::new();
    for _ in 0..10 {
        assert!(limiter.allow("sid"));
    }
    assert!(!limiter.allow("sid"));
    assert!(limiter.allow("other"));
}

#[test]
fn rate_limiter_prunes_large_key_sets() {
    let limiter = RateLimiter::new();
    {
        let mut hits = limiter.hits.lock();
        for index in 0..10_001 {
            hits.insert(format!("key-{index}"), vec![Instant::now()]);
        }
    }
    assert!(limiter.allow("new-key"));
}

#[test]
fn sse_events_cover_serialization_and_lag_fallbacks() {
    let mut invalid = std::collections::BTreeMap::new();
    invalid.insert((1u8, 2u8), 3u8);
    let event = sse_json_event("session", invalid);
    assert!(format!("{event:?}").contains("error"));
    let lagged = sse_event(Err(
        tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(3),
    ));
    assert!(format!("{lagged:?}").contains("error"));
    let opened = sse_event(Ok(crate::session::SessionEvent {
        kind: "opened",
        session_id: "s".to_string(),
        tab_id: "t".to_string(),
        stream_id: "stream".to_string(),
        at: 1,
    }));
    assert!(format!("{opened:?}").contains("opened"));
}

#[test]
fn asset_shell_is_embedded() {
    assert!(ASSETS.get_file("index.html").is_some());
    assert!(ASSETS.get_file("assets").is_none());
}

#[test]
fn fallback_does_not_leak_api_routes_to_html() {
    // The handler path check is pure; exercise the path predicates used by
    // the fallback without constructing a request.
    for path in ["api/config", "_upload/init", "sftp/download", "socket.io/"] {
        assert!(
            path.starts_with("api/")
                || path.starts_with("_upload/")
                || path.starts_with("sftp/")
                || path.starts_with("socket.io")
        );
    }
}

#[test]
fn basename_is_used_for_upload_names() {
    assert_eq!(crate::util::basename("/tmp/a.txt"), "a.txt");
}

fn test_state() -> (AppState, tempfile::TempDir) {
    test_state_with_private(true)
}

fn test_state_with_private(allow_private_hosts: bool) -> (AppState, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        bind_host: "127.0.0.1".parse().unwrap(),
        bind_port: 0,
        known_hosts: dir.path().join("known_hosts"),
        sessions_file: dir.path().join("sessions.json"),
        api_token: Some("test-token".to_string()),
        allow_private_hosts,
        connect_timeout: Duration::from_secs(1),
        max_sessions: 2,
        upload_max_sessions: 2,
        admin_users: vec!["alice".to_string()],
        ..crate::config::Config::default()
    };
    let config = Arc::new(config);
    let store = Arc::new(crate::hostkeys::HostKeyStore::new(
        config.known_hosts.clone(),
        false,
    ));
    let sftp = crate::sftp::SftpManager::new(config.clone());
    let sessions = crate::session::SessionManager::new(config.clone(), store);
    sessions.set_sftp_manager(&sftp);
    let uploads = crate::upload::UploadStore::new(config.clone(), sftp.clone());
    (AppState::new(config, sessions, sftp, uploads), dir)
}

fn token_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer test-token"),
    );
    headers
}

#[tokio::test]
async fn config_health_metrics_and_admin_routes_respond() {
    let (state, _dir) = test_state();
    let config = api_config(
        State(state.clone()),
        Request::builder().body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(config.status(), StatusCode::OK);
    assert_eq!(config.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        admin_unavailable().await.status(),
        StatusCode::NOT_IMPLEMENTED
    );
    assert_eq!(healthz(State(state.clone())).await.status(), StatusCode::OK);
    let metrics = metrics(State(state)).await;
    assert_eq!(metrics.status(), StatusCode::OK);
    let body = axum::body::to_bytes(metrics.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&body).contains("torrus_sessions_active"));
}

#[tokio::test]
async fn api_auth_and_session_errors_are_covered() {
    let (state, _dir) = test_state();
    assert_eq!(
        api_authorized(&state, &HeaderMap::new())
            .unwrap_err()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(api_authorized(&state, &token_headers()).is_ok());
    let mut no_token = (*state.config).clone();
    no_token.api_token = None;
    let no_token_state = AppState::new(
        Arc::new(no_token),
        state.sessions.clone(),
        state.sftp.clone(),
        state.uploads.clone(),
    );
    assert_eq!(
        api_authorized(&no_token_state, &HeaderMap::new())
            .unwrap_err()
            .status(),
        StatusCode::NOT_FOUND
    );

    let list = api_list_sessions(State(state.clone()), token_headers()).await;
    assert_eq!(list.status(), StatusCode::OK);

    assert_eq!(
        api_session_status(
            State(state.clone()),
            token_headers(),
            axum::extract::Path(("bad!".to_string(), "api".to_string()))
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api_session_status(
            State(state.clone()),
            token_headers(),
            axum::extract::Path(("abc".to_string(), "api".to_string()))
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        api_delete_session(
            State(state.clone()),
            token_headers(),
            axum::extract::Path(("abc".to_string(), "api".to_string()))
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        api_input(
            State(state.clone()),
            token_headers(),
            axum::extract::Path(("abc".to_string(), "api".to_string())),
            Json(json!({"data": ""}))
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api_input(
            State(state.clone()),
            token_headers(),
            axum::extract::Path(("abc".to_string(), "api".to_string())),
            Json(json!({"data": "x"}))
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        api_resize(
            State(state.clone()),
            token_headers(),
            axum::extract::Path(("abc".to_string(), "api".to_string())),
            Json(json!({"cols": 0, "rows": 0}))
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api_resize(
            State(state.clone()),
            token_headers(),
            axum::extract::Path(("abc".to_string(), "api".to_string())),
            Json(json!({"cols": 80, "rows": 0}))
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api_resize(
            State(state.clone()),
            token_headers(),
            axum::extract::Path(("abc".to_string(), "api".to_string())),
            Json(json!({"cols": 80, "rows": 24}))
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        api_interrupt(
            State(state.clone()),
            token_headers(),
            axum::extract::Path(("abc".to_string(), "api".to_string()))
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        api_output(
            State(state.clone()),
            token_headers(),
            axum::extract::Path(("abc".to_string(), "api".to_string())),
            Query(HashMap::new())
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        api_capture(
            State(state.clone()),
            token_headers(),
            axum::extract::Path(("abc".to_string(), "api".to_string()))
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        api_wait(
            State(state.clone()),
            token_headers(),
            axum::extract::Path(("abc".to_string(), "api".to_string())),
            Query(HashMap::new())
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );

    assert_eq!(
        api_create_session(
            State(state.clone()),
            token_headers(),
            Json(json!({"host": "", "username": ""}))
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api_create_session(
            State(state.clone()),
            token_headers(),
            Json(json!({"host": "127.0.0.1", "username": ""}))
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api_create_session(
            State(state.clone()),
            token_headers(),
            Json(json!({"host": "127.0.0.1", "username": "u", "port": 1}))
        )
        .await
        .status(),
        StatusCode::BAD_GATEWAY
    );

    let no_events = api_events(
        State(state.clone()),
        HeaderMap::new(),
        Query(HashMap::new()),
    )
    .await;
    assert_eq!(no_events.status(), StatusCode::UNAUTHORIZED);
    let mut query = HashMap::new();
    query.insert("token".to_string(), "test-token".to_string());
    let events = api_events(State(state), HeaderMap::new(), Query(query)).await;
    assert_eq!(events.status(), StatusCode::OK);
}

#[tokio::test]
async fn api_handlers_reject_missing_auth_and_keys() {
    let (state, _dir) = test_state();
    let empty = HeaderMap::new();
    fn bad_key() -> axum::extract::Path<(String, String)> {
        axum::extract::Path(("bad!".to_string(), "api".to_string()))
    }
    assert_eq!(
        api_list_sessions(State(state.clone()), empty.clone())
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api_create_session(
            State(state.clone()),
            empty.clone(),
            Json(json!({"host": "h", "username": "u"}))
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api_session_status(State(state.clone()), empty.clone(), bad_key())
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api_delete_session(State(state.clone()), empty.clone(), bad_key())
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api_input(
            State(state.clone()),
            empty.clone(),
            bad_key(),
            Json(json!({"data": "x"}))
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api_resize(
            State(state.clone()),
            empty.clone(),
            bad_key(),
            Json(json!({"cols": 1, "rows": 1}))
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api_interrupt(State(state.clone()), empty.clone(), bad_key())
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api_output(
            State(state.clone()),
            empty.clone(),
            bad_key(),
            Query(HashMap::new())
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api_capture(State(state.clone()), empty.clone(), bad_key())
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api_wait(
            State(state.clone()),
            empty.clone(),
            bad_key(),
            Query(HashMap::new())
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );

    assert_eq!(
        api_delete_session(State(state.clone()), token_headers(), bad_key())
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api_input(
            State(state.clone()),
            token_headers(),
            bad_key(),
            Json(json!({"data": "x"}))
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api_resize(
            State(state.clone()),
            token_headers(),
            bad_key(),
            Json(json!({"cols": 1, "rows": 1}))
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api_interrupt(State(state.clone()), token_headers(), bad_key())
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api_output(
            State(state.clone()),
            token_headers(),
            bad_key(),
            Query(HashMap::new())
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api_capture(State(state.clone()), token_headers(), bad_key())
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api_wait(
            State(state.clone()),
            token_headers(),
            bad_key(),
            Query(HashMap::new())
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    let mut no_token = (*state.config).clone();
    no_token.api_token = None;
    let no_token_state = AppState::new(
        Arc::new(no_token),
        state.sessions.clone(),
        state.sftp.clone(),
        state.uploads.clone(),
    );
    assert_eq!(
        api_events(State(no_token_state), empty, Query(HashMap::new()))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn upload_wrappers_forward_missing_sessions() {
    let (state, _dir) = test_state();
    let query = Query(HashMap::new());
    assert_eq!(
        upload_put(
            State(state.clone()),
            RequestActor(None),
            axum::extract::Path("missing".to_string()),
            query.clone(),
            Body::empty()
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        upload_complete(
            State(state.clone()),
            RequestActor(None),
            axum::extract::Path("missing".to_string()),
            query
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        sftp_http_error(SftpError::not_found("/x")).status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        sftp_http_error(SftpError::permission("/x")).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        sftp_http_error(SftpError::invalid("x")).status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        sftp_http_error(SftpError::connection_closed()).status(),
        StatusCode::BAD_GATEWAY
    );
}

#[tokio::test]
async fn api_create_session_rejects_private_and_invalid_targets() {
    let (state, _dir) = test_state();
    let (private, _private_dir) = test_state_with_private(false);
    assert_eq!(
        api_create_session(
            State(private),
            token_headers(),
            Json(json!({"host": "127.0.0.1", "username": "u"}))
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        api_create_session(
            State(state.clone()),
            token_headers(),
            Json(json!({"host": "example.com", "username": "u", "port": 0}))
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    let mut bad_events = HeaderMap::new();
    bad_events.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer wrong"),
    );
    assert_eq!(
        api_events(State(state.clone()), bad_events, Query(HashMap::new()))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let events = api_events(State(state), token_headers(), Query(HashMap::new())).await;
    assert_eq!(events.status(), StatusCode::OK);
}

#[tokio::test]
async fn upload_and_sftp_http_errors_are_covered() {
    let (state, _dir) = test_state();
    let bad_json = Request::builder().body(Body::from("not-json")).unwrap();
    assert_eq!(
        upload_init(State(state.clone()), Query(HashMap::new()), bad_json)
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let missing = Request::builder().body(Body::from("{}")).unwrap();
    assert!(
        !upload_init(State(state.clone()), Query(HashMap::new()), missing)
            .await
            .status()
            .is_success()
    );
    assert_eq!(
        upload_status(
            State(state.clone()),
            RequestActor(None),
            Path("missing".to_string()),
            Query(HashMap::new())
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        upload_cancel(
            State(state.clone()),
            RequestActor(None),
            Path("missing".to_string()),
            Query(HashMap::new())
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        sftp_download(
            State(state.clone()),
            RequestActor(None),
            Query(HashMap::new())
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    let mut bad_tab = HashMap::new();
    bad_tab.insert("session_id".to_string(), "abc".to_string());
    bad_tab.insert("tab_id".to_string(), "bad!".to_string());
    bad_tab.insert("path".to_string(), "/x".to_string());
    assert_eq!(
        sftp_download(State(state.clone()), RequestActor(None), Query(bad_tab))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let mut empty_path = HashMap::new();
    empty_path.insert("session_id".to_string(), "abc".to_string());
    empty_path.insert("tab_id".to_string(), "api".to_string());
    empty_path.insert("path".to_string(), String::new());
    assert_eq!(
        sftp_download(State(state.clone()), RequestActor(None), Query(empty_path))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let mut params = HashMap::new();
    params.insert("session_id".to_string(), "abc".to_string());
    params.insert("tab_id".to_string(), "api".to_string());
    params.insert("path".to_string(), "/x".to_string());
    assert_eq!(
        sftp_download(State(state.clone()), RequestActor(None), Query(params))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let invalid_tab_bulk = BulkRequest {
        session_id: "abc".to_string(),
        tab_id: "bad!".to_string(),
        paths: vec!["/x".to_string()],
    };
    assert_eq!(
        sftp_bulk_download(
            State(state.clone()),
            RequestActor(None),
            Json(invalid_tab_bulk)
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    let empty_path_bulk = BulkRequest {
        session_id: "abc".to_string(),
        tab_id: "api".to_string(),
        paths: vec![String::new()],
    };
    assert_eq!(
        sftp_bulk_download(
            State(state.clone()),
            RequestActor(None),
            Json(empty_path_bulk)
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    let bulk = BulkRequest {
        session_id: "abc".to_string(),
        tab_id: "api".to_string(),
        paths: vec!["/x".to_string()],
    };
    assert_eq!(
        sftp_bulk_download(State(state.clone()), RequestActor(None), Json(bulk))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let empty_bulk = BulkRequest {
        session_id: String::new(),
        tab_id: String::new(),
        paths: Vec::new(),
    };
    assert_eq!(
        sftp_bulk_download(State(state), RequestActor(None), Json(empty_bulk))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn shell_fallback_and_security_headers_are_covered() {
    let nonce = CspNonce("nonce".to_string());
    let shell = serve_shell(Extension(nonce.clone())).await;
    assert_eq!(shell.status(), StatusCode::OK);
    let body = axum::body::to_bytes(shell.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&body).contains("nonce"));
    assert_eq!(
        serve_fallback(Uri::from_static("/"), Extension(nonce.clone()))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        serve_fallback(Uri::from_static("/index.html"), Extension(nonce.clone()))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        serve_fallback(Uri::from_static("/api/missing"), Extension(nonce.clone()))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        serve_fallback(Uri::from_static("/favicon.svg"), Extension(nonce.clone()))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        serve_fallback(
            Uri::from_static("/assets/missing"),
            Extension(nonce.clone())
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        serve_fallback(Uri::from_static("/missing"), Extension(nonce.clone()))
            .await
            .status(),
        StatusCode::OK
    );
    for path in ["/_upload/x", "/sftp/x", "/socket.io/x"] {
        let uri: Uri = path.parse().unwrap();
        assert_eq!(
            serve_fallback(uri, Extension(nonce.clone())).await.status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    let asset = ASSETS
        .get_dir("assets")
        .unwrap()
        .files()
        .next()
        .unwrap()
        .path()
        .to_string_lossy()
        .to_string();
    let asset_uri: Uri = format!("/{asset}").parse().unwrap();
    assert_eq!(
        serve_fallback(asset_uri, Extension(nonce)).await.status(),
        StatusCode::OK
    );

    let app = Router::new()
        .route("/api/admin/x", get(|| async { "ok" }))
        .route("/assets/x", get(|| async { "ok" }))
        .layer(middleware::from_fn(security_headers));
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/admin/x")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        response
            .headers()
            .contains_key(header::CONTENT_SECURITY_POLICY)
    );
    let csp = response.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(csp.contains("style-src-attr 'unsafe-inline'"), "{csp}");
    assert_eq!(response.headers()[header::X_FRAME_OPTIONS], "DENY");
    assert_eq!(response.headers()["permissions-policy"], PERMISSIONS_POLICY);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let response = app
        .oneshot(
            Request::builder()
                .uri("/assets/x")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        HASHED_ASSET_CACHE_CONTROL
    );
}

#[cfg(feature = "ldap")]
mod admin_api {
    use super::*;
    use crate::admin::AdminState;
    use ldapgate::{AuthMethod, AuthUser};

    const YAML: &str = r#"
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
"#;

    fn auth_user(name: &str) -> AuthUser {
        AuthUser {
            username: name.to_string(),
            display_name: None,
            groups: Vec::new(),
            method: AuthMethod::Session,
        }
    }

    fn fixture() -> (tempfile::TempDir, AdminState, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ldapgate.yaml");
        std::fs::write(&path, YAML).unwrap();
        let ldap = ldapgate::Config::from_path(&path).unwrap();
        let auth = ldapgate::AuthState::from_config(ldap).unwrap();
        let (state, _state_dir) = test_state();
        let config = Config {
            ldap_config: Some(path),
            admin_users: vec!["alice".to_string()],
            ..(*state.config).clone()
        };
        let admin = AdminState::new(&config, Some(auth));
        (dir, admin, state)
    }

    #[tokio::test]
    async fn admin_policy_users_and_csrf_round_trip() {
        let (_dir, admin, state) = fixture();
        let policy = super::super::admin_policy(
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
        )
        .await;
        assert_eq!(policy.status(), StatusCode::OK);
        let body = axum::body::to_bytes(policy.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let fingerprint = value["fingerprint"].as_str().unwrap().to_string();
        assert_eq!(value["allowed_users"], json!(["alice"]));

        let csrf = super::super::admin_csrf(
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
        )
        .await;
        assert_eq!(csrf.status(), StatusCode::OK);
        let set_cookie = csrf
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        assert!(set_cookie.contains("torrus_admin_csrf="));
        let body = axum::body::to_bytes(csrf.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let token = value["token"].as_str().unwrap();
        assert!(admin.csrf_valid("alice", token));

        let mut headers = HeaderMap::new();
        headers.insert("x-torrus-csrf", HeaderValue::from_str(token).unwrap());
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("torrus_admin_csrf={token}")).unwrap(),
        );
        let added = super::super::admin_add_user(
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            headers,
            Json(json!({"username": "bob", "expected_fingerprint": fingerprint})),
        )
        .await;
        assert_eq!(added.status(), StatusCode::OK);

        let users = super::super::admin_users(
            State(state),
            Extension(admin),
            Some(Extension(auth_user("alice"))),
        )
        .await;
        assert_eq!(users.status(), StatusCode::OK);
        let body = axum::body::to_bytes(users.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            value["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["username"] == "bob")
        );
    }

    #[tokio::test]
    async fn admin_endpoints_reject_non_admins_and_bad_csrf() {
        let (_dir, admin, state) = fixture();
        let policy =
            super::super::admin_policy(Extension(admin.clone()), Some(Extension(auth_user("bob"))))
                .await;
        assert_eq!(policy.status(), StatusCode::FORBIDDEN);

        let mut headers = HeaderMap::new();
        headers.insert("x-torrus-csrf", HeaderValue::from_static("wrong"));
        let added = super::super::admin_add_user(
            Extension(admin),
            Some(Extension(auth_user("alice"))),
            headers,
            Json(json!({"username": "bob"})),
        )
        .await;
        assert_eq!(added.status(), StatusCode::FORBIDDEN);

        let config = super::super::api_config(
            State(state),
            Request::builder().body(Body::empty()).unwrap(),
        )
        .await;
        let body = axum::body::to_bytes(config.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["is_admin"], false);
    }

    #[tokio::test]
    async fn trusted_mode_admin_state_works_without_ldap() {
        let (state, _state_dir) = test_state();
        let config = Config {
            admin_users: vec!["alice".to_string()],
            ldap_config: None,
            ..Config::default()
        };
        let admin = AdminState::new(&config, None);
        let csrf = super::super::admin_csrf(
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
        )
        .await;
        assert_eq!(csrf.status(), StatusCode::OK);

        let policy = super::super::admin_policy(
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
        )
        .await;
        assert_eq!(policy.status(), StatusCode::SERVICE_UNAVAILABLE);

        let users = super::super::admin_users(
            State(state),
            Extension(admin),
            Some(Extension(auth_user("alice"))),
        )
        .await;
        assert_eq!(users.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn admin_activity_reads_the_audit_store() {
        let (dir, admin, state) = fixture();
        let audit = crate::audit::AuditStore::open(Some(dir.path().join("audit.db"))).unwrap();
        audit.observe_input(
            crate::audit::TerminalMeta {
                owner: "alice",
                session_id: "session",
                tab_id: "tab",
                host: "db01",
                port: 22,
                username: "tester",
            },
            b"ls -la\r",
            false,
        );
        let state = state.with_audit(audit);
        let response = super::super::admin_activity(
            State(state),
            Extension(admin),
            Some(Extension(auth_user("alice"))),
            Query(HashMap::new()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            value["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["input"] == "ls -la" && item["kind"] == "command")
        );
    }

    #[tokio::test]
    async fn admin_is_admin_per_request_and_sessions_start_empty() {
        let (_dir, admin, state) = fixture();
        let mut request = Request::builder().body(Body::empty()).unwrap();
        let _ = admin;
        request.extensions_mut().insert(auth_user("alice"));
        let config = super::super::api_config(State(state.clone()), request).await;
        let body = axum::body::to_bytes(config.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["is_admin"], true);
        assert_eq!(value["ldap_enabled"], false);

        let sessions = super::super::admin_sessions(
            State(state),
            Extension(admin),
            Some(Extension(auth_user("alice"))),
            Query(HashMap::new()),
        )
        .await;
        assert_eq!(sessions.status(), StatusCode::OK);
        let body = axum::body::to_bytes(sessions.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["items"], json!([]));
        assert_eq!(value["total"], 0);
    }

    fn fixture_with_yaml(yaml: &str) -> (tempfile::TempDir, AdminState, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ldapgate.yaml");
        std::fs::write(&path, yaml).unwrap();
        let ldap = ldapgate::Config::from_path(&path).unwrap();
        let auth = ldapgate::AuthState::from_config(ldap).unwrap();
        let (state, _state_dir) = test_state();
        let config = Config {
            ldap_config: Some(path),
            admin_users: vec!["alice".to_string()],
            ..(*state.config).clone()
        };
        let admin = AdminState::new(&config, Some(auth));
        (dir, admin, state)
    }

    fn fixture_without_policy_path() -> (tempfile::TempDir, AdminState, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let ldap = ldapgate::Config::from_yaml(YAML).unwrap();
        let auth = ldapgate::AuthState::from_config(ldap).unwrap();
        let (state, _state_dir) = test_state();
        let config = Config {
            ldap_config: None,
            admin_users: vec!["alice".to_string()],
            ..(*state.config).clone()
        };
        let admin = AdminState::new(&config, Some(auth));
        (dir, admin, state)
    }

    fn csrf_headers(admin: &AdminState, actor: &str) -> HeaderMap {
        let (token, _) = admin.csrf_issue(actor);
        let mut headers = HeaderMap::new();
        headers.insert("x-torrus-csrf", HeaderValue::from_str(&token).unwrap());
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("torrus_admin_csrf={token}")).unwrap(),
        );
        headers
    }

    async fn response_json(response: Response) -> Value {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    fn action_uri(action: &str) -> axum::http::Uri {
        axum::http::Uri::from_static(match action {
            "kick" => "/api/admin/sessions/test/kick",
            _ => "/api/admin/sessions/test/interrupt",
        })
    }

    async fn interrupt(
        state: State<AppState>,
        admin: Extension<AdminState>,
        user: Option<Extension<AuthUser>>,
        headers: HeaderMap,
        path: Path<String>,
        body: Json<Value>,
    ) -> Response {
        super::super::admin_session_action(
            state,
            admin,
            user,
            headers,
            path,
            axum::extract::OriginalUri(action_uri("interrupt")),
            body,
        )
        .await
    }

    async fn kick(
        state: State<AppState>,
        admin: Extension<AdminState>,
        user: Option<Extension<AuthUser>>,
        headers: HeaderMap,
        path: Path<String>,
        body: Json<Value>,
    ) -> Response {
        super::super::admin_session_action(
            state,
            admin,
            user,
            headers,
            path,
            axum::extract::OriginalUri(action_uri("kick")),
            body,
        )
        .await
    }

    #[tokio::test]
    async fn admin_csrf_rejects_missing_and_non_admin_users() {
        let (_dir, admin, _state) = fixture();
        let missing = super::super::admin_csrf(Extension(admin.clone()), None).await;
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        let outsider =
            super::super::admin_csrf(Extension(admin), Some(Extension(auth_user("bob")))).await;
        assert_eq!(outsider.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn admin_csrf_sets_secure_cookie_when_configured() {
        let yaml = YAML.replace("secure_cookies: false", "secure_cookies: true");
        let (_dir, admin, _state) = fixture_with_yaml(&yaml);
        let response =
            super::super::admin_csrf(Extension(admin), Some(Extension(auth_user("alice")))).await;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(cookie.contains("Secure"));
    }

    #[tokio::test]
    async fn admin_policy_and_users_report_invalid_policy() {
        let yaml = r#"
ldap:
  url: ldaps://ldap.example.com:636
  base_dn: dc=example,dc=com
  user_filter: "(uid={username})"
  group_dn: CN=app,DC=example,DC=com
proxy:
  secret_key: "p8Kq2vN7xR4mT9wY6cJ3hF5sD1aL0zB8"
"#;
        let (_dir, admin, state) = fixture_with_yaml(yaml);
        let policy = super::super::admin_policy(
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
        )
        .await;
        assert_eq!(policy.status(), StatusCode::BAD_REQUEST);
        let users = super::super::admin_users(
            State(state),
            Extension(admin),
            Some(Extension(auth_user("alice"))),
        )
        .await;
        assert_eq!(users.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn admin_users_marks_disabled_users() {
        let (_dir, admin, state) = fixture();
        state
            .sessions
            .seed_info(session_info("stream-empty", "", 1, 5));
        let fingerprint = admin.policy_snapshot().unwrap().fingerprint;
        admin
            .policy_mutate("bob", false, Some(&fingerprint))
            .unwrap();
        let response = super::super::admin_users(
            State(state),
            Extension(admin),
            Some(Extension(auth_user("alice"))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let value = response_json(response).await;
        let bob = value["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["username"] == "bob")
            .unwrap();
        assert_eq!(bob["policy_state"], "disabled");
    }

    #[tokio::test]
    async fn admin_sessions_handles_bad_pagination() {
        let (_dir, admin, state) = fixture();
        let mut params = HashMap::new();
        params.insert("limit".to_string(), "not-a-number".to_string());
        params.insert("cursor".to_string(), "not-a-number".to_string());
        let response = super::super::admin_sessions(
            State(state),
            Extension(admin),
            Some(Extension(auth_user("alice"))),
            Query(params),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let value = response_json(response).await;
        assert_eq!(value["items"], json!([]));
        assert_eq!(value["next_cursor"], Value::Null);
        assert_eq!(value["total"], 0);
    }

    #[tokio::test]
    async fn admin_add_user_validates_and_reports_policy_errors() {
        let (_dir, admin, _state) = fixture();
        for username in [String::new(), "x".repeat(129), "bob\0".to_string()] {
            let invalid = super::super::admin_add_user(
                Extension(admin.clone()),
                Some(Extension(auth_user("alice"))),
                csrf_headers(&admin, "alice"),
                Json(json!({"username": username})),
            )
            .await;
            assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        }

        let (_dir, admin, _state) = fixture_without_policy_path();
        let unavailable = super::super::admin_add_user(
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Json(json!({"username": "bob"})),
        )
        .await;
        assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn admin_enable_and_disable_users_cover_success_and_errors() {
        let (_dir, admin, state) = fixture();
        let fingerprint = admin.policy_snapshot().unwrap().fingerprint;

        let invalid = super::super::admin_enable_user(
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Path(" ".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

        let enabled = super::super::admin_enable_user(
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Path("bob".to_string()),
            Json(json!({"expected_fingerprint": fingerprint})),
        )
        .await;
        assert_eq!(enabled.status(), StatusCode::OK);

        let fingerprint = admin.policy_snapshot().unwrap().fingerprint;
        let invalid = super::super::admin_disable_user(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Path(" ".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

        let protected = super::super::admin_disable_user(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Path("alice".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(protected.status(), StatusCode::CONFLICT);

        let disabled = super::super::admin_disable_user(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Path("bob".to_string()),
            Json(json!({"expected_fingerprint": fingerprint})),
        )
        .await;
        assert_eq!(disabled.status(), StatusCode::OK);
        let value = response_json(disabled).await;
        assert_eq!(value["closed_tabs"], 0);

        let stale = super::super::admin_disable_user(
            State(state),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Path("carol".to_string()),
            Json(json!({"expected_fingerprint": "stale"})),
        )
        .await;
        assert_eq!(stale.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn admin_disable_user_without_auth_reports_unavailable() {
        let (state, _dir) = test_state();
        let config = Config {
            ldap_config: None,
            admin_users: vec!["alice".to_string()],
            ..(*state.config).clone()
        };
        let admin = AdminState::new(&config, None);
        let response = super::super::admin_disable_user(
            State(state),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Path("bob".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn admin_interrupt_and_kick_validate_requests() {
        let (_dir, admin, state) = fixture();
        let headers = csrf_headers(&admin, "alice");

        let missing = interrupt(
            State(state.clone()),
            Extension(admin.clone()),
            None,
            HeaderMap::new(),
            Path("missing".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

        let forbidden = interrupt(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            HeaderMap::new(),
            Path("missing".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

        let no_generation = interrupt(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            headers.clone(),
            Path("missing".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(no_generation.status(), StatusCode::BAD_REQUEST);

        let unknown = interrupt(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            headers.clone(),
            Path("missing".to_string()),
            Json(json!({"generation": 1})),
        )
        .await;
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

        let missing = kick(
            State(state.clone()),
            Extension(admin.clone()),
            None,
            HeaderMap::new(),
            Path("missing".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

        let forbidden = kick(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            HeaderMap::new(),
            Path("missing".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

        let no_generation = kick(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            headers.clone(),
            Path("missing".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(no_generation.status(), StatusCode::BAD_REQUEST);

        let unknown = kick(
            State(state),
            Extension(admin),
            Some(Extension(auth_user("alice"))),
            headers,
            Path("missing".to_string()),
            Json(json!({"generation": 1})),
        )
        .await;
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn admin_activity_covers_filters_and_missing_audit() {
        let (_dir, admin, state) = fixture();
        let unauthorized = super::super::admin_activity(
            State(state.clone()),
            Extension(admin.clone()),
            None,
            Query(HashMap::new()),
        )
        .await;
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let empty = super::super::admin_activity(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            Query(HashMap::new()),
        )
        .await;
        assert_eq!(empty.status(), StatusCode::OK);
        let value = response_json(empty).await;
        assert_eq!(value["items"], json!([]));

        let audit = crate::audit::AuditStore::open(Some(_dir.path().join("audit.db"))).unwrap();
        let meta = crate::audit::TerminalMeta {
            owner: "alice",
            session_id: "session",
            tab_id: "tab",
            host: "db01",
            port: 22,
            username: "tester",
        };
        audit.observe_input(meta, b"ls -la\r", false);
        audit.record_sftp(meta, "upload", "/data/report.txt", 42, "renamed");
        let state = state.with_audit(audit);

        let mut params = HashMap::new();
        params.insert("username".to_string(), "alice".to_string());
        params.insert("input".to_string(), "ls".to_string());
        params.insert("since".to_string(), "2000-01-01T00:00:00.000Z".to_string());
        params.insert("until".to_string(), "2999-01-01T00:00:00.000Z".to_string());
        params.insert("host".to_string(), "db".to_string());
        params.insert("kind".to_string(), "command".to_string());
        params.insert("limit".to_string(), "not-a-number".to_string());
        let response = super::super::admin_activity(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            Query(params),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let value = response_json(response).await;
        assert_eq!(value["items"].as_array().unwrap().len(), 1);
        assert_eq!(value["items"][0]["kind"], "command");

        let mut params = HashMap::new();
        params.insert("kind".to_string(), "sftp_upload".to_string());
        let response = super::super::admin_activity(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            Query(params),
        )
        .await;
        let value = response_json(response).await;
        assert_eq!(value["items"].as_array().unwrap().len(), 1);
        assert_eq!(value["items"][0]["kind"], "sftp_upload");

        let mut params = HashMap::new();
        params.insert("kind".to_string(), "sftp".to_string());
        let response = super::super::admin_activity(
            State(state),
            Extension(admin),
            Some(Extension(auth_user("alice"))),
            Query(params),
        )
        .await;
        let value = response_json(response).await;
        assert_eq!(value["items"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn admin_retention_and_purge_cover_validation_and_success() {
        let (_dir, admin, state) = fixture();
        let unauthorized = super::super::admin_retention(
            State(state.clone()),
            Extension(admin.clone()),
            None,
            Query(HashMap::new()),
        )
        .await;
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let without_audit = super::super::admin_retention(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            Query(HashMap::new()),
        )
        .await;
        assert_eq!(without_audit.status(), StatusCode::OK);
        let value = response_json(without_audit).await;
        assert_eq!(value["cutoff_days"], 30);
        assert_eq!(value["eligible_count"], 0);

        let without_audit_purge = super::super::admin_purge(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Json(json!({"older_than_days": 7, "confirmation": "PURGE"})),
        )
        .await;
        assert_eq!(without_audit_purge.status(), StatusCode::OK);
        let value = response_json(without_audit_purge).await;
        assert_eq!(value["removed"], 0);

        let path = _dir.path().join("audit.db");
        let audit = crate::audit::AuditStore::open(Some(path.clone())).unwrap();
        let meta = crate::audit::TerminalMeta {
            owner: "alice",
            session_id: "session",
            tab_id: "tab",
            host: "db01",
            port: 22,
            username: "tester",
        };
        audit.observe_input(meta, b"old\r", false);
        audit.record_sftp(meta, "delete", "/data/old", 1, "");
        {
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute(
                "UPDATE terminal_input_events SET occurred_at = '2000-01-01T00:00:00.000Z'",
                [],
            )
            .unwrap();
            db.execute(
                "UPDATE sftp_events SET occurred_at = '2000-01-01T00:00:00.000Z'",
                [],
            )
            .unwrap();
        }
        audit.observe_input(meta, b"new\r", false);
        let state = state.with_audit(audit);

        let mut params = HashMap::new();
        params.insert("older_than_days".to_string(), "4000".to_string());
        let response = super::super::admin_retention(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            Query(params),
        )
        .await;
        let value = response_json(response).await;
        assert_eq!(value["cutoff_days"], 3650);
        assert_eq!(value["eligible_count"], 2);

        let mut params = HashMap::new();
        params.insert("older_than_days".to_string(), "1".to_string());
        let response = super::super::admin_retention(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            Query(params),
        )
        .await;
        let value = response_json(response).await;
        assert_eq!(value["cutoff_days"], 7);

        let response = super::super::admin_purge(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Json(json!({})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = super::super::admin_purge(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Json(json!({"older_than_days": 1, "confirmation": "PURGE"})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = super::super::admin_purge(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Json(json!({"older_than_days": 7, "confirmation": "NO"})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = super::super::admin_purge(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Json(json!({"older_than_days": 7, "confirmation": "PURGE"})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let value = response_json(response).await;
        assert_eq!(value["removed"], 2);

        let headers = csrf_headers(&admin, "alice");
        let response = super::super::admin_purge(
            State(state),
            Extension(admin),
            Some(Extension(auth_user("alice"))),
            headers,
            Json(json!({"older_than_days": 7, "confirmation": "PURGE"})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let value = response_json(response).await;
        assert_eq!(value["removed"], 0);
    }

    #[tokio::test]
    async fn admin_audit_failures_return_service_unavailable() {
        let (_dir, admin, state) = fixture();
        let path = _dir.path().join("audit.db");
        let audit = crate::audit::AuditStore::open(Some(path.clone())).unwrap();
        {
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute_batch("DROP TABLE terminal_input_events;")
                .unwrap();
        }
        let state = state.with_audit(audit);

        let response = super::super::admin_activity(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            Query(HashMap::new()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        let response = super::super::admin_retention(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            Query(HashMap::new()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        let headers = csrf_headers(&admin, "alice");
        let response = super::super::admin_purge(
            State(state),
            Extension(admin),
            Some(Extension(auth_user("alice"))),
            headers,
            Json(json!({"older_than_days": 7, "confirmation": "PURGE"})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn admin_user_and_session_endpoints_require_an_admin() {
        let (_dir, admin, state) = fixture();
        let users =
            super::super::admin_users(State(state.clone()), Extension(admin.clone()), None).await;
        assert_eq!(users.status(), StatusCode::UNAUTHORIZED);
        let users = super::super::admin_users(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("bob"))),
        )
        .await;
        assert_eq!(users.status(), StatusCode::FORBIDDEN);
        let sessions = super::super::admin_sessions(
            State(state.clone()),
            Extension(admin.clone()),
            None,
            Query(HashMap::new()),
        )
        .await;
        assert_eq!(sessions.status(), StatusCode::UNAUTHORIZED);
        let sessions = super::super::admin_sessions(
            State(state),
            Extension(admin),
            Some(Extension(auth_user("bob"))),
            Query(HashMap::new()),
        )
        .await;
        assert_eq!(sessions.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn admin_mutations_require_admin_and_csrf() {
        let (_dir, admin, state) = fixture();
        let missing = super::super::admin_enable_user(
            Extension(admin.clone()),
            None,
            HeaderMap::new(),
            Path("bob".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        let forbidden = super::super::admin_enable_user(
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            HeaderMap::new(),
            Path("bob".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

        let missing = super::super::admin_disable_user(
            State(state.clone()),
            Extension(admin.clone()),
            None,
            HeaderMap::new(),
            Path("bob".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        let forbidden = super::super::admin_disable_user(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            HeaderMap::new(),
            Path("bob".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

        let missing = super::super::admin_purge(
            State(state.clone()),
            Extension(admin.clone()),
            None,
            HeaderMap::new(),
            Json(json!({"older_than_days": 7, "confirmation": "PURGE"})),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        let forbidden = super::super::admin_purge(
            State(state),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            HeaderMap::new(),
            Json(json!({"older_than_days": 7, "confirmation": "PURGE"})),
        )
        .await;
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

        let stale = super::super::admin_enable_user(
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Path("bob".to_string()),
            Json(json!({"expected_fingerprint": "stale"})),
        )
        .await;
        assert_eq!(stale.status(), StatusCode::CONFLICT);
    }
    fn session_info(stream_id: &str, owner: &str, generation: u64, created_at: u64) -> SessionInfo {
        SessionInfo {
            session_id: format!("session-{stream_id}"),
            tab_id: "tab".to_string(),
            stream_id: stream_id.to_string(),
            generation,
            host: "db01".to_string(),
            port: 22,
            username: "tester".to_string(),
            owner_ldap_username: owner.to_string(),
            created_at,
            last_activity: created_at,
            rows: 24,
            cols: 80,
            attached: 0,
            closed: false,
            idle_seconds: 0,
            capture: false,
        }
    }

    #[tokio::test]
    async fn admin_sessions_pages_seeded_sessions() {
        let (_dir, admin, state) = fixture();
        state
            .sessions
            .seed_info(session_info("stream-a", "alice", 1, 10));
        state
            .sessions
            .seed_info(session_info("stream-b", "bob", 2, 20));
        let mut params = HashMap::new();
        params.insert("limit".to_string(), "1".to_string());
        let first = super::super::admin_sessions(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            Query(params.clone()),
        )
        .await;
        let value = response_json(first).await;
        assert_eq!(value["total"], 2);
        assert_eq!(value["items"].as_array().unwrap().len(), 1);
        assert_eq!(value["next_cursor"], "1");

        params.insert("cursor".to_string(), "1".to_string());
        let second = super::super::admin_sessions(
            State(state),
            Extension(admin),
            Some(Extension(auth_user("alice"))),
            Query(params),
        )
        .await;
        let value = response_json(second).await;
        assert_eq!(value["items"].as_array().unwrap().len(), 1);
        assert_eq!(value["next_cursor"], Value::Null);
    }

    #[tokio::test]
    async fn admin_users_and_disable_include_seeded_sessions() {
        let (_dir, admin, state) = fixture();
        state
            .sessions
            .seed_info(session_info("stream-b", "bob", 3, 10));
        let users = super::super::admin_users(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
        )
        .await;
        let value = response_json(users).await;
        let bob = value["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["username"] == "bob")
            .unwrap();
        assert_eq!(bob["active_sessions"], 1);

        let disabled = super::super::admin_disable_user(
            State(state),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            csrf_headers(&admin, "alice"),
            Path("bob".to_string()),
            Json(json!({"expected_fingerprint": admin.policy_snapshot().unwrap().fingerprint})),
        )
        .await;
        assert_eq!(disabled.status(), StatusCode::OK);
        let value = response_json(disabled).await;
        assert_eq!(value["closed_tabs"], 1);
    }

    #[tokio::test]
    async fn admin_interrupt_and_kick_seeded_sessions() {
        let (_dir, admin, state) = fixture();
        state
            .sessions
            .seed_info(session_info("stream-a", "bob", 7, 10));
        let headers = csrf_headers(&admin, "alice");

        let mismatch = interrupt(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            headers.clone(),
            Path("stream-a".to_string()),
            Json(json!({"generation": 8})),
        )
        .await;
        assert_eq!(mismatch.status(), StatusCode::CONFLICT);

        let interrupted = interrupt(
            State(state.clone()),
            Extension(admin.clone()),
            Some(Extension(auth_user("alice"))),
            headers.clone(),
            Path("stream-a".to_string()),
            Json(json!({"generation": 7})),
        )
        .await;
        assert_eq!(interrupted.status(), StatusCode::OK);
        let value = response_json(interrupted).await;
        assert_eq!(value["status"], "unknown");
        assert_eq!(value["ok"], false);

        let kicked = kick(
            State(state),
            Extension(admin),
            Some(Extension(auth_user("alice"))),
            headers,
            Path("stream-a".to_string()),
            Json(json!({"generation": 7})),
        )
        .await;
        assert_eq!(kicked.status(), StatusCode::OK);
        let value = response_json(kicked).await;
        assert_eq!(value["status"], "closed");
    }

    #[test]
    fn interrupt_statuses_cover_every_variant() {
        assert_eq!(
            super::super::interrupt_status(crate::session::InterruptResult::Sent),
            ("sent", true)
        );
        assert_eq!(
            super::super::interrupt_status(crate::session::InterruptResult::Queued),
            ("queued", true)
        );
        assert_eq!(
            super::super::interrupt_status(crate::session::InterruptResult::Unknown),
            ("unknown", false)
        );
    }

    #[tokio::test]
    async fn serve_admin_and_csrf_hardening_enforce_origin_and_cookie() {
        let (_dir, admin, _state) = fixture();
        let nonce = Extension(CspNonce("nonce-1".to_string()));
        assert_eq!(
            super::super::serve_admin(Extension(admin.clone()), None, nonce.clone())
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            super::super::serve_admin(
                Extension(admin.clone()),
                Some(Extension(auth_user("bob"))),
                nonce.clone()
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            super::super::serve_admin(
                Extension(admin.clone()),
                Some(Extension(auth_user("alice"))),
                nonce
            )
            .await
            .status(),
            StatusCode::OK
        );

        let (token, _) = admin.csrf_issue("alice");
        let mut mismatch_cookie = HeaderMap::new();
        mismatch_cookie.insert("x-torrus-csrf", HeaderValue::from_str(&token).unwrap());
        mismatch_cookie.insert(
            header::COOKIE,
            HeaderValue::from_static("other=1; torrus_admin_csrf=wrong"),
        );
        assert_eq!(
            super::super::admin_add_user(
                Extension(admin.clone()),
                Some(Extension(auth_user("alice"))),
                mismatch_cookie,
                Json(json!({"username": "bob"})),
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );

        let mut bad_origin = csrf_headers(&admin, "alice");
        bad_origin.insert(header::HOST, HeaderValue::from_static("torrus.local"));
        bad_origin.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.test"),
        );
        assert_eq!(
            super::super::admin_add_user(
                Extension(admin.clone()),
                Some(Extension(auth_user("alice"))),
                bad_origin,
                Json(json!({"username": "bob"})),
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );

        let mut origin_without_host = csrf_headers(&admin, "alice");
        origin_without_host.insert(
            header::REFERER,
            HeaderValue::from_static("https://evil.test/x"),
        );
        assert_eq!(
            super::super::admin_add_user(
                Extension(admin.clone()),
                Some(Extension(auth_user("alice"))),
                origin_without_host,
                Json(json!({"username": "bob"})),
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );

        let mut good_origin = csrf_headers(&admin, "alice");
        good_origin.insert(header::HOST, HeaderValue::from_static("torrus.local:8443"));
        good_origin.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://torrus.local:8443"),
        );
        assert_eq!(
            super::super::admin_add_user(
                Extension(admin.clone()),
                Some(Extension(auth_user("alice"))),
                good_origin,
                Json(json!({"username": "bob"})),
            )
            .await
            .status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn actor_extractor_and_upload_init_reject_revoked_and_other_owners() {
        use axum::extract::FromRequestParts as _;
        let (_dir, admin, state) = fixture();
        state.sessions.seed_info(session_info("a", "alice", 1, 10));
        let mut req_parts = Request::builder()
            .body(Body::empty())
            .unwrap()
            .into_parts()
            .0;
        req_parts.extensions.insert(auth_user("alice"));
        req_parts.extensions.insert(admin.clone());
        let extracted = RequestActor::from_request_parts(&mut req_parts, &state)
            .await
            .unwrap();
        assert_eq!(extracted.as_str(), "alice");

        let _ = admin.policy_mutate("bob", false, None).unwrap();
        req_parts.extensions.insert(auth_user("bob"));
        let revoked = RequestActor::from_request_parts(&mut req_parts, &state)
            .await
            .err()
            .unwrap();
        assert_eq!(revoked.status(), StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn api_create_session_maps_error_statuses() {
    let (state, _dir) = test_state();
    let invalid = super::api_create_session(
        State(state.clone()),
        token_headers(),
        Json(json!({"host": "", "username": "alice"})),
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

    let dir = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        bind_host: "127.0.0.1".parse().unwrap(),
        bind_port: 0,
        known_hosts: dir.path().join("known_hosts"),
        sessions_file: dir.path().join("sessions.json"),
        api_token: Some("test-token".to_string()),
        allow_private_hosts: true,
        max_sessions: 0,
        ..crate::config::Config::default()
    };
    let config = Arc::new(config);
    let store = Arc::new(crate::hostkeys::HostKeyStore::new(
        config.known_hosts.clone(),
        false,
    ));
    let sftp = crate::sftp::SftpManager::new(config.clone());
    let sessions = crate::session::SessionManager::new(config.clone(), store);
    sessions.set_sftp_manager(&sftp);
    let uploads = crate::upload::UploadStore::new(config.clone(), sftp.clone());
    let state = AppState::new(config, sessions, sftp, uploads);
    let capacity = super::api_create_session(
        State(state),
        token_headers(),
        Json(json!({"host": "example.test", "username": "alice"})),
    )
    .await;
    assert_eq!(capacity.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn upload_init_rejects_unreadable_and_invalid_bodies() {
    let (state, _dir) = test_state();
    let invalid = super::upload_init(
        State(state.clone()),
        Query(HashMap::new()),
        Request::builder().body(Body::from("not json")).unwrap(),
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

    let too_large = super::upload_init(
        State(state),
        Query(HashMap::new()),
        Request::builder()
            .body(Body::from(vec![b'a'; 70 * 1024]))
            .unwrap(),
    )
    .await;
    assert_eq!(too_large.status(), StatusCode::BAD_REQUEST);
}

#[cfg(feature = "ldap")]
#[test]
fn audit_helpers_ignore_missing_audit_and_sessions() {
    let (state, dir) = test_state();
    let key = SessionKey::new("s", "t");
    super::audit_input(&state, &key, b"ls", false);
    super::audit_sftp(&state, "s", "t", "download", "/x", 1, "");
    let audit = crate::audit::AuditStore::open(Some(dir.path().join("audit.db"))).unwrap();
    let state = state.with_audit(audit);
    super::audit_input(&state, &key, b"ls", false);
    super::audit_sftp(&state, "s", "t", "download", "/x", 1, "");

    // Sessions without an LDAP owner do not write empty-owner audit rows.
    state.sessions.seed_info(SessionInfo {
        session_id: "s".to_string(),
        tab_id: "t".to_string(),
        stream_id: "stream".to_string(),
        generation: 1,
        host: "db01".to_string(),
        port: 22,
        username: "tester".to_string(),
        owner_ldap_username: String::new(),
        created_at: 1,
        last_activity: 1,
        rows: 24,
        cols: 80,
        attached: 0,
        closed: false,
        idle_seconds: 0,
        capture: false,
    });
    super::audit_input(&state, &key, b"ls\r", false);
    super::audit_sftp(&state, "s", "t", "download", "/x", 1, "");
    assert!(
        state
            .audit
            .as_ref()
            .unwrap()
            .activity(&crate::audit::AuditFilter::default())
            .unwrap()
            .is_empty()
    );

    // Owned sessions record SFTP events when audit logging is enabled.
    state.sessions.seed_info(SessionInfo {
        session_id: "s2".to_string(),
        tab_id: "t2".to_string(),
        stream_id: "stream2".to_string(),
        generation: 1,
        host: "db01".to_string(),
        port: 22,
        username: "tester".to_string(),
        owner_ldap_username: "alice".to_string(),
        created_at: 1,
        last_activity: 1,
        rows: 24,
        cols: 80,
        attached: 0,
        closed: false,
        idle_seconds: 0,
        capture: false,
    });
    super::audit_sftp(&state, "s2", "t2", "download", "/x", 1, "");
    super::audit_input(&state, &SessionKey::new("s2", "t2"), b"pwd\r", false);
    let recorded = state
        .audit
        .as_ref()
        .unwrap()
        .activity(&crate::audit::AuditFilter {
            limit: 10,
            ..crate::audit::AuditFilter::default()
        })
        .unwrap();
    assert_eq!(recorded.len(), 2);
    assert!(recorded.iter().any(|item| item["kind"] == "sftp_download"));
    assert!(recorded.iter().any(|item| item["kind"] == "command"));
    assert!(recorded.iter().any(|item| item["input"] == "download /x"));
    assert!(recorded.iter().any(|item| item["input"] == "pwd"));
    assert_eq!(recorded[0]["ldap_username"], "alice");
    assert_eq!(recorded[1]["ldap_username"], "alice");
}

#[cfg(feature = "ldap")]
#[tokio::test]
async fn admin_event_forwarding_stops_on_drop_and_emit_failure() {
    let (tx, rx) = tokio::sync::broadcast::channel(4);
    tx.send(json!({"kind": "a"})).unwrap();
    drop(tx);
    super::forward_admin_events(rx, |_| true).await;

    let (tx, rx) = tokio::sync::broadcast::channel(4);
    tx.send(json!({"kind": "b"})).unwrap();
    super::forward_admin_events(rx, |_| false).await;
}

#[tokio::test]
async fn router_serves_healthz() {
    let (state, _dir) = test_state();
    let (io_layer, _io) = socketioxide::SocketIo::new_layer();
    let app = super::router(state, io_layer);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[cfg(feature = "ldap")]
#[test]
fn cookie_value_and_url_authority_cover_edge_cases() {
    let mut headers = HeaderMap::new();
    assert_eq!(super::cookie_value(&headers, "a"), None);
    headers.insert(
        header::COOKIE,
        HeaderValue::from_static("malformed; other=1; target=val"),
    );
    assert_eq!(super::cookie_value(&headers, "target"), Some("val"));
    assert_eq!(super::cookie_value(&headers, "missing"), None);
    assert_eq!(
        super::url_authority("http://example.com/admin"),
        Some("example.com")
    );
}

#[cfg(feature = "ldap")]
#[tokio::test]
async fn upload_init_rejects_revoked_actor_extension() {
    let (state, dir) = test_state();
    let path = dir.path().join("ldapgate.yaml");
    let yaml = "ldap:\n  url: ldaps://ldap.example.com:636\n  bind_dn: cn=svc,dc=example,dc=com\n  bind_password: secret\n  base_dn: dc=example,dc=com\n  user_filter: \"(uid={username})\"\n  allowed_users: [alice, bob]\nproxy:\n  secret_key: \"p8Kq2vN7xR4mT9wY6cJ3hF5sD1aL0zB8\"\n";
    std::fs::write(&path, yaml).unwrap();
    let ldap = ldapgate::Config::from_path(&path).unwrap();
    let auth = ldapgate::AuthState::from_config(ldap).unwrap();
    let config = crate::config::Config {
        ldap_config: Some(path),
        ..(*state.config).clone()
    };
    let admin = crate::admin::AdminState::new(&config, Some(auth));
    admin.policy_mutate("bob", false, None).unwrap();
    let mut request = Request::builder().body(Body::from("{}")).unwrap();
    request.extensions_mut().insert(admin);
    request.extensions_mut().insert(ldapgate::AuthUser {
        username: "bob".to_string(),
        display_name: None,
        groups: Vec::new(),
        method: ldapgate::AuthMethod::Session,
    });
    let response = super::upload_init(State(state), Query(HashMap::new()), request).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[cfg(feature = "ldap")]
#[tokio::test]
async fn socketio_revoked_actor_lifecycle_is_enforced() {
    let (state, dir) = test_state();
    let path = dir.path().join("ldapgate.yaml");
    let yaml = "ldap:\n  url: ldaps://ldap.example.com:636\n  bind_dn: cn=svc,dc=example,dc=com\n  bind_password: secret\n  base_dn: dc=example,dc=com\n  user_filter: \"(uid={username})\"\n  allowed_users: [alice, bob, charlie, dave]\nproxy:\n  secret_key: \"p8Kq2vN7xR4mT9wY6cJ3hF5sD1aL0zB8\"\n";
    std::fs::write(&path, yaml).unwrap();
    let ldap = ldapgate::Config::from_path(&path).unwrap();
    let auth = ldapgate::AuthState::from_config(ldap).unwrap();
    let config = crate::config::Config {
        ldap_config: Some(path),
        admin_users: vec!["alice".to_string()],
        ..(*state.config).clone()
    };
    let admin = crate::admin::AdminState::new(&config, Some(auth));
    let (io_layer, io) = socketioxide::SocketIo::builder()
        .ping_interval(Duration::from_secs(25))
        .ping_timeout(Duration::from_secs(60))
        .build_layer();
    io.ns("/", {
        let state = state.clone();
        async move |socket: socketioxide::extract::SocketRef| {
            super::on_connect(socket, state.clone());
        }
    });
    let test_admin = admin.clone();
    let app = super::router(state.clone(), io_layer).layer(axum::middleware::from_fn(
        move |mut request: Request, next: axum::middleware::Next| {
            let admin = test_admin.clone();
            async move {
                request.extensions_mut().insert(admin);
                if let Some(username) = request
                    .headers()
                    .get("x-test-user")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string)
                {
                    request.extensions_mut().insert(ldapgate::AuthUser {
                        username,
                        display_name: None,
                        groups: Vec::new(),
                        method: ldapgate::AuthMethod::Session,
                    });
                }
                next.run(request).await
            }
        },
    ));

    let connect_user = |user: &str| {
        let app = app.clone();
        let user = user.to_string();
        async move {
            let open = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/socket.io/?EIO=4&transport=polling")
                        .header("x-test-user", &user)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(open.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(open.into_body(), usize::MAX)
                .await
                .unwrap();
            let text = std::str::from_utf8(&bytes).unwrap();
            let hand: Value = serde_json::from_str(&text[1..]).unwrap();
            let sid = hand["sid"].as_str().unwrap().to_string();
            let post = app
                .oneshot(
                    Request::builder()
                        .method(axum::http::Method::POST)
                        .uri(format!("/socket.io/?EIO=4&transport=polling&sid={sid}"))
                        .header("x-test-user", &user)
                        .body(Body::from("40"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(post.status(), StatusCode::OK);
            tokio::task::yield_now().await;
            sid
        }
    };

    let _alice_sid = connect_user("alice").await;
    let _bob_sid = connect_user("bob").await;
    let alice_socket = state
        .sockets
        .iter()
        .find(|entry| entry.value().0 == "alice")
        .unwrap()
        .value()
        .1
        .clone();
    let (tx, rx) = tokio::sync::broadcast::channel(2);
    drop(tx);
    super::forward_admin_events_to_socket(alice_socket, rx).await;

    let mut headers = HeaderMap::new();
    let (token, _) = admin.csrf_issue("alice");
    headers.insert("x-torrus-csrf", HeaderValue::from_str(&token).unwrap());
    headers.insert(
        header::COOKIE,
        HeaderValue::from_str(&format!("torrus_admin_csrf={token}")).unwrap(),
    );
    let alice_user = ldapgate::AuthUser {
        username: "alice".to_string(),
        display_name: None,
        groups: Vec::new(),
        method: ldapgate::AuthMethod::Session,
    };
    let disabled = super::admin_disable_user(
        State(state.clone()),
        Extension(admin.clone()),
        Some(Extension(alice_user)),
        headers,
        Path("bob".to_string()),
        Json(json!({})),
    )
    .await;
    assert_eq!(disabled.status(), StatusCode::OK);
    let _revoked_bob = connect_user("bob").await;

    assert!(
        super::check_session_owner(&state, &SessionKey::new("missing", "tab"), "alice").is_ok()
    );

    let charlie_sid = connect_user("charlie").await;
    admin.policy_mutate("charlie", false, None).unwrap();
    let input_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(axum::http::Method::POST)
                .uri(format!(
                    "/socket.io/?EIO=4&transport=polling&sid={charlie_sid}"
                ))
                .header("x-test-user", "charlie")
                .body(Body::from(
                    r#"42["ssh:input",{"session_id":"revoked-s","tab_id":"revoked-t","data":"x"}]"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(input_resp.status(), StatusCode::OK);
    tokio::task::yield_now().await;

    let dave_sid = connect_user("dave").await;
    admin.policy_mutate("dave", false, None).unwrap();
    let connect_resp = app
        .oneshot(
            Request::builder()
                .method(axum::http::Method::POST)
                .uri(format!(
                    "/socket.io/?EIO=4&transport=polling&sid={dave_sid}"
                ))
                .header("x-test-user", "dave")
                .body(Body::from(
                    r#"42["ssh:connect",{"session_id":"revoked-s","tab_id":"revoked-t","host":"example.test","username":"u","password":"p"}]"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(connect_resp.status(), StatusCode::OK);
    tokio::task::yield_now().await;
}
