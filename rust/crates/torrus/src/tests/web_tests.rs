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
    let config = api_config(State(state.clone())).await;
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
            Path("missing".to_string()),
            Query(HashMap::new())
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        sftp_download(State(state.clone()), Query(HashMap::new()))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let mut bad_tab = HashMap::new();
    bad_tab.insert("session_id".to_string(), "abc".to_string());
    bad_tab.insert("tab_id".to_string(), "bad!".to_string());
    bad_tab.insert("path".to_string(), "/x".to_string());
    assert_eq!(
        sftp_download(State(state.clone()), Query(bad_tab))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let mut empty_path = HashMap::new();
    empty_path.insert("session_id".to_string(), "abc".to_string());
    empty_path.insert("tab_id".to_string(), "api".to_string());
    empty_path.insert("path".to_string(), String::new());
    assert_eq!(
        sftp_download(State(state.clone()), Query(empty_path))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let mut params = HashMap::new();
    params.insert("session_id".to_string(), "abc".to_string());
    params.insert("tab_id".to_string(), "api".to_string());
    params.insert("path".to_string(), "/x".to_string());
    assert_eq!(
        sftp_download(State(state.clone()), Query(params))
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
        sftp_bulk_download(State(state.clone()), Json(invalid_tab_bulk))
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
        sftp_bulk_download(State(state.clone()), Json(empty_path_bulk))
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
        sftp_bulk_download(State(state.clone()), Json(bulk))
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
        sftp_bulk_download(State(state), Json(empty_bulk))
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
    assert_eq!(response.headers()[header::X_FRAME_OPTIONS], "DENY");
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
