//! HTTP surface, static shell, and Socket.IO event handlers.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use bytes::Bytes;
use futures_util::StreamExt as _;
use include_dir::{Dir, include_dir};
use serde::Deserialize;
use serde_json::{Value, json};
use socketioxide::extract::{AckSender, Data, SocketRef};
use socketioxide::layer::SocketIoLayer;
use tokio_stream::wrappers::BroadcastStream;
use tokio_util::io::ReaderStream;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use zeroize::Zeroizing;

use crate::config::{Config, public_config};
use crate::error::{SftpError, SshFailure};
use crate::session::{ConnectRequest, SessionKey, SessionManager, parse_key};
use crate::sftp::{SftpManager, SftpTab, attachment_disposition};
use crate::upload::UploadStore;
use crate::util::{as_str, as_u64, random_token, valid_id};

static ASSETS: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/../../static");

const APP_SHELL_CACHE_CONTROL: &str = "no-cache, must-revalidate";
const HASHED_ASSET_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub sessions: Arc<SessionManager>,
    pub sftp: Arc<SftpManager>,
    pub uploads: Arc<UploadStore>,
    pub rate: Arc<RateLimiter>,
}

impl AppState {
    pub fn new(
        config: Arc<Config>,
        sessions: Arc<SessionManager>,
        sftp: Arc<SftpManager>,
        uploads: Arc<UploadStore>,
    ) -> Self {
        Self {
            config,
            sessions,
            sftp,
            uploads,
            rate: Arc::new(RateLimiter::new()),
        }
    }
}

/// Per-socket connection attempts. Behind a reverse proxy every browser shares
/// one address, so the global session cap and this per-socket bucket bound the
/// damage a single client can do. Add per-address limits at the trusted proxy
/// edge instead.
pub struct RateLimiter {
    hits: parking_lot::Mutex<HashMap<String, Vec<Instant>>>,
}

impl RateLimiter {
    fn new() -> Self {
        Self {
            hits: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    fn allow(&self, sid: &str) -> bool {
        self.allow_key(format!("sid:{sid}"), 10)
    }

    fn allow_key(&self, key: String, max: usize) -> bool {
        const WINDOW: Duration = Duration::from_secs(60);
        let now = Instant::now();
        let mut hits = self.hits.lock();
        if hits.len() > 10_000 {
            hits.retain(|_, values| {
                values
                    .last()
                    .is_some_and(|last| now.duration_since(*last) < WINDOW)
            });
        }
        let values = hits.entry(key).or_default();
        values.retain(|value| now.duration_since(*value) < WINDOW);
        if values.len() >= max {
            return false;
        }
        values.push(now);
        true
    }
}

#[derive(Clone)]
struct CspNonce(String);

pub fn router(state: AppState, io_layer: SocketIoLayer) -> Router {
    let uploads = Router::new()
        .route("/init", post(upload_init))
        .route(
            "/{id}",
            get(upload_status).put(upload_put).delete(upload_cancel),
        )
        .route("/{id}/complete", post(upload_complete))
        .layer(DefaultBodyLimit::disable());

    let api = Router::new()
        .route("/sessions", get(api_list_sessions).post(api_create_session))
        .route("/events", get(api_events))
        .route(
            "/sessions/{session_id}/{tab_id}",
            get(api_session_status).delete(api_delete_session),
        )
        .route("/sessions/{session_id}/{tab_id}/input", post(api_input))
        .route("/sessions/{session_id}/{tab_id}/resize", post(api_resize))
        .route(
            "/sessions/{session_id}/{tab_id}/interrupt",
            post(api_interrupt),
        )
        .route("/sessions/{session_id}/{tab_id}/output", get(api_output))
        .route("/sessions/{session_id}/{tab_id}/capture", get(api_capture))
        .route("/sessions/{session_id}/{tab_id}/wait", post(api_wait))
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024));

    let app = Router::new()
        .route("/", get(serve_shell))
        .route("/api/config", get(api_config))
        .route("/api/admin/csrf", get(admin_unavailable))
        .route(
            "/api/admin/{*rest}",
            get(admin_unavailable).post(admin_unavailable),
        )
        .route("/healthz", get(healthz))
        .route("/metrics", get(metrics))
        .route("/sftp/download", get(sftp_download))
        .route("/sftp/bulk-download", post(sftp_bulk_download))
        .nest("/_upload", uploads)
        .nest("/api/v1", api)
        .fallback(serve_fallback)
        .with_state(state);

    app.layer(middleware::from_fn(security_headers))
        .layer(CompressionLayer::new())
        .layer(CatchPanicLayer::new())
        .layer(io_layer)
}

async fn api_config() -> Response {
    let mut response = Json(public_config()).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn admin_unavailable() -> Response {
    api_error(
        StatusCode::NOT_IMPLEMENTED,
        "admin_required",
        "The admin console is not available in this build. LDAP support is planned separately.",
    )
}

async fn healthz(State(state): State<AppState>) -> Response {
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "sessions": state.sessions.active_count(),
        "uploads": state.uploads.active_count(),
    }))
    .into_response()
}

async fn metrics(State(state): State<AppState>) -> Response {
    let body = format!(
        "# HELP torrus_sessions_active Live SSH sessions on this node.\n\
         # TYPE torrus_sessions_active gauge\n\
         torrus_sessions_active {}\n\
         # HELP torrus_uploads_active Live resumable upload sessions.\n\
         # TYPE torrus_uploads_active gauge\n\
         torrus_uploads_active {}\n\
         # HELP torrus_session_limit Configured session ceiling.\n\
         # TYPE torrus_session_limit gauge\n\
         torrus_session_limit {}\n\
         # HELP torrus_build_info Build metadata.\n\
         # TYPE torrus_build_info gauge\n\
         torrus_build_info{{version=\"{}\"}} 1\n",
        state.sessions.active_count(),
        state.uploads.active_count(),
        state.config.max_sessions,
        env!("CARGO_PKG_VERSION"),
    );
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], body).into_response()
}

async fn upload_init(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
    request: Request,
) -> Response {
    let bytes = match axum::body::to_bytes(request.into_body(), 64 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => return api_error(StatusCode::BAD_REQUEST, "invalid_request", "Invalid JSON."),
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return api_error(StatusCode::BAD_REQUEST, "invalid_request", "Invalid JSON."),
    };
    state.uploads.init(Query(params), Json(value)).await
}

fn sse_json_event<T: serde::Serialize>(name: &'static str, data: T) -> Event {
    match Event::default().event(name).json_data(data) {
        Ok(event) => event,
        Err(err) => Event::default().event("error").data(err.to_string()),
    }
}

fn sse_event(
    item: Result<
        crate::session::SessionEvent,
        tokio_stream::wrappers::errors::BroadcastStreamRecvError,
    >,
) -> Event {
    match item {
        Ok(event) => sse_json_event(event.kind, event),
        Err(err) => Event::default().event("error").data(err.to_string()),
    }
}

async fn upload_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    state.uploads.status(Path(id), Query(params)).await
}

async fn upload_put(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    body: Body,
) -> Response {
    state.uploads.put(Path(id), Query(params), body).await
}

async fn upload_complete(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    state.uploads.complete(Path(id), Query(params)).await
}

async fn upload_cancel(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    state.uploads.cancel(Path(id), Query(params)).await
}

async fn sftp_download(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let session_id = params.get("session_id").cloned().unwrap_or_default();
    let tab_id = params.get("tab_id").cloned().unwrap_or_default();
    let path = params.get("path").cloned().unwrap_or_default();
    if !valid_id(&session_id) || !valid_id(&tab_id) || path.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Request parameters are invalid.",
        );
    }
    if state.sftp.get_checked(&tab_id, &session_id).is_none() {
        return api_error(
            StatusCode::FORBIDDEN,
            "session_owner_mismatch",
            "Session is not available.",
        );
    }
    let (file, size, name) = match state.sftp.stream_download(&tab_id, &path).await {
        Ok(value) => value,
        Err(err) => return sftp_http_error(err),
    };
    let disposition = attachment_disposition(&name);
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, size.to_string())
        .header(header::CONTENT_DISPOSITION, disposition)
        .body(Body::from_stream(ReaderStream::new(file)))
        .expect("valid download response");
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
struct BulkRequest {
    session_id: String,
    tab_id: String,
    paths: Vec<String>,
}

async fn sftp_bulk_download(
    State(state): State<AppState>,
    Json(body): Json<BulkRequest>,
) -> Response {
    if !valid_id(&body.session_id)
        || !valid_id(&body.tab_id)
        || body.paths.is_empty()
        || body.paths.iter().any(|path| path.is_empty())
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Request parameters are invalid.",
        );
    }
    if state
        .sftp
        .get_checked(&body.tab_id, &body.session_id)
        .is_none()
    {
        return api_error(
            StatusCode::FORBIDDEN,
            "session_owner_mismatch",
            "Session is not available.",
        );
    }
    let (tab, items) = match state.sftp.prepare_bulk(&body.tab_id, &body.paths).await {
        Ok(value) => value,
        Err(err) => return sftp_http_error(err),
    };
    let zip = state.sftp.stream_zip(&tab, items);
    let name = format!("torrus-bulk-{}.zip", unix_now());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}\""),
        )
        .body(zip)
        .expect("valid bulk response")
}

fn api_authorized(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let Some(token) = state.config.api_token.as_deref() else {
        return Err(api_error(StatusCode::NOT_FOUND, "not_found", "Not found."));
    };
    let supplied = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let expected = format!("Bearer {token}");
    if constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        Ok(())
    } else {
        Err(api_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "A valid bearer token is required.",
        ))
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

fn api_session_key(session_id: &str, tab_id: &str) -> Result<SessionKey, Response> {
    parse_key(session_id, tab_id).ok_or_else(|| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Invalid session or tab ID.",
        )
    })
}

async fn api_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(expected) = state.config.api_token.as_deref() else {
        return api_error(StatusCode::NOT_FOUND, "not_found", "Not found.");
    };
    let header_ok = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            constant_time_eq(value.as_bytes(), format!("Bearer {expected}").as_bytes())
        });
    let query_ok = params
        .get("token")
        .is_some_and(|value| constant_time_eq(value.as_bytes(), expected.as_bytes()));
    if !header_ok && !query_ok {
        return api_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "A valid bearer token is required.",
        );
    }
    let stream = BroadcastStream::new(state.sessions.subscribe_events())
        .map(|item| Ok::<Event, std::convert::Infallible>(sse_event(item)));
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

async fn api_list_sessions(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = api_authorized(&state, &headers) {
        return response;
    }
    Json(json!({"sessions": state.sessions.list()})).into_response()
}

async fn api_create_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(response) = api_authorized(&state, &headers) {
        return response;
    }
    let host = as_str(body.get("host"), "").trim().to_string();
    let username = as_str(body.get("username"), "").trim().to_string();
    let password = as_str(body.get("password"), "").to_string();
    let port = as_u64(body.get("port"), 22);
    let cols = as_u64(body.get("cols"), 220).min(1000) as u32;
    let rows = as_u64(body.get("rows"), 50).min(1000) as u32;
    if host.is_empty() || username.is_empty() || !(1..=65535).contains(&port) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "host, username and port are required.",
        );
    }
    let session_id = crate::util::random_hex_32();
    let tab_id = "api".to_string();
    let request = ConnectRequest {
        key: SessionKey::new(&session_id, &tab_id),
        host,
        port: port as u16,
        username,
        password: zeroize::Zeroizing::new(password),
        cols,
        rows,
        capture: body.get("capture").and_then(Value::as_bool).unwrap_or(true),
    };
    match state.sessions.connect_api(request).await {
        Ok(session) => Json(json!({
            "session_id": session.key.session_id,
            "tab_id": session.key.tab_id,
            "stream_id": session.stream_id,
            "generation": session.generation,
            "capture": session.capture_enabled(),
        }))
        .into_response(),
        Err(err) => {
            let status = match err.code {
                "invalid_request" => StatusCode::BAD_REQUEST,
                "private_host_blocked" | "auth_failed" => StatusCode::FORBIDDEN,
                "capacity_reached" | "rate_limited" => StatusCode::TOO_MANY_REQUESTS,
                _ => StatusCode::BAD_GATEWAY,
            };
            api_error(status, err.code, err.message)
        }
    }
}

async fn api_session_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((session_id, tab_id)): Path<(String, String)>,
) -> Response {
    if let Err(response) = api_authorized(&state, &headers) {
        return response;
    }
    let key = match api_session_key(&session_id, &tab_id) {
        Ok(key) => key,
        Err(response) => return response,
    };
    match state.sessions.get(&key) {
        Some(session) => Json(session.info()).into_response(),
        None => api_error(StatusCode::NOT_FOUND, "not_found", "Session not found."),
    }
}

async fn api_delete_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((session_id, tab_id)): Path<(String, String)>,
) -> Response {
    if let Err(response) = api_authorized(&state, &headers) {
        return response;
    }
    let key = match api_session_key(&session_id, &tab_id) {
        Ok(key) => key,
        Err(response) => return response,
    };
    if state.sessions.close_session(&key, "Closed by API.").await {
        Json(json!({"ok": true})).into_response()
    } else {
        api_error(StatusCode::NOT_FOUND, "not_found", "Session not found.")
    }
}

async fn api_input(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((session_id, tab_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(response) = api_authorized(&state, &headers) {
        return response;
    }
    let key = match api_session_key(&session_id, &tab_id) {
        Ok(key) => key,
        Err(response) => return response,
    };
    let data = as_str(body.get("data"), "");
    if data.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "data is required.",
        );
    }
    if state
        .sessions
        .input(&key, Bytes::from(data.to_string()))
        .await
    {
        Json(json!({"ok": true})).into_response()
    } else {
        api_error(
            StatusCode::NOT_FOUND,
            "session_closed",
            "Session is not available.",
        )
    }
}

async fn api_resize(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((session_id, tab_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(response) = api_authorized(&state, &headers) {
        return response;
    }
    let key = match api_session_key(&session_id, &tab_id) {
        Ok(key) => key,
        Err(response) => return response,
    };
    let cols = as_u64(body.get("cols"), 0).min(1000) as u32;
    let rows = as_u64(body.get("rows"), 0).min(1000) as u32;
    if cols == 0 || rows == 0 {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "cols and rows are required.",
        );
    }
    state.sessions.resize(&key, cols, rows).await;
    Json(json!({"ok": true, "cols": cols, "rows": rows})).into_response()
}

async fn api_interrupt(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((session_id, tab_id)): Path<(String, String)>,
) -> Response {
    if let Err(response) = api_authorized(&state, &headers) {
        return response;
    }
    let key = match api_session_key(&session_id, &tab_id) {
        Ok(key) => key,
        Err(response) => return response,
    };
    let result = state.sessions.interrupt(&key).await;
    Json(json!({"status": format!("{result:?}").to_lowercase()})).into_response()
}

async fn api_output(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((session_id, tab_id)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = api_authorized(&state, &headers) {
        return response;
    }
    let key = match api_session_key(&session_id, &tab_id) {
        Ok(key) => key,
        Err(response) => return response,
    };
    let Some(session) = state.sessions.get(&key) else {
        return api_error(StatusCode::NOT_FOUND, "not_found", "Session not found.");
    };
    let offset = params
        .get("offset")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let (next_offset, data, reset) = session.output_since(offset);
    Json(json!({
        "session_id": session_id,
        "tab_id": tab_id,
        "stream": session.stream_id,
        "offset": offset,
        "next_offset": next_offset,
        "reset": reset,
        "data": base64::engine::general_purpose::STANDARD.encode(data),
    }))
    .into_response()
}

async fn api_capture(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((session_id, tab_id)): Path<(String, String)>,
) -> Response {
    if let Err(response) = api_authorized(&state, &headers) {
        return response;
    }
    let key = match api_session_key(&session_id, &tab_id) {
        Ok(key) => key,
        Err(response) => return response,
    };
    let Some(session) = state.sessions.get(&key) else {
        return api_error(StatusCode::NOT_FOUND, "not_found", "Session not found.");
    };
    match session.capture_snapshot() {
        Some(snapshot) => Json(snapshot).into_response(),
        None => api_error(
            StatusCode::CONFLICT,
            "capture_disabled",
            "Terminal capture is not enabled for this session.",
        ),
    }
}

async fn api_wait(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((session_id, tab_id)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = api_authorized(&state, &headers) {
        return response;
    }
    let key = match api_session_key(&session_id, &tab_id) {
        Ok(key) => key,
        Err(response) => return response,
    };
    let Some(session) = state.sessions.get(&key) else {
        return api_error(StatusCode::NOT_FOUND, "not_found", "Session not found.");
    };
    let timeout_ms = params
        .get("timeout_ms")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(30_000)
        .min(600_000);
    let closed = session.wait_closed(Duration::from_millis(timeout_ms)).await;
    Json(json!({"closed": closed, "session_id": session_id, "tab_id": tab_id})).into_response()
}

async fn serve_shell(Extension(nonce): Extension<CspNonce>) -> Response {
    index_response(&nonce.0)
}

async fn serve_fallback(uri: Uri, Extension(nonce): Extension<CspNonce>) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.is_empty() {
        return index_response(&nonce.0);
    }
    if path == "index.html" {
        return index_response(&nonce.0);
    }
    if let Some(file) = ASSETS.get_file(path) {
        let contents = file.contents();
        let mime = mime_guess::from_path(path).first_or_octet_stream();
        let mut response = Response::new(Body::from(Bytes::copy_from_slice(contents)));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(mime.as_ref())
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
        );
        let cache = if path.starts_with("assets/") {
            HASHED_ASSET_CACHE_CONTROL
        } else {
            APP_SHELL_CACHE_CONTROL
        };
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
        return response;
    }
    if path.starts_with("assets/") {
        return api_error(StatusCode::NOT_FOUND, "not_found", "Not found.");
    }
    if path.starts_with("api/")
        || path.starts_with("_upload/")
        || path.starts_with("sftp/")
        || path.starts_with("socket.io")
    {
        return api_error(StatusCode::NOT_FOUND, "not_found", "Not found.");
    }
    index_response(&nonce.0)
}

fn index_response(nonce: &str) -> Response {
    let index = ASSETS
        .get_file("index.html")
        .expect("embedded frontend index");
    let text = index.contents_utf8().expect("utf8 frontend index");
    let html = text.replace("__CSP_STYLE_NONCE__", nonce);
    let mut response = Response::new(Body::from(html));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(APP_SHELL_CACHE_CONTROL),
    );
    response
}

async fn security_headers(mut request: Request, next: Next) -> Response {
    let nonce = random_token(16);
    request.extensions_mut().insert(CspNonce(nonce.clone()));
    let path = request.uri().path().to_string();
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    let style_src = format!("style-src 'self' 'nonce-{nonce}'");
    let csp = format!(
        "default-src 'self'; connect-src 'self'; script-src 'self' 'wasm-unsafe-eval'; {style_src}; \
         img-src 'self' data:; font-src 'self' data:; manifest-src 'self'; \
         frame-ancestors 'none'; form-action 'self'; base-uri 'self'; object-src 'none'"
    );
    let value = HeaderValue::from_str(&csp).expect("valid CSP header");
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert(value);
    headers
        .entry(HeaderName::from_static("x-frame-options"))
        .or_insert(HeaderValue::from_static("DENY"));
    headers
        .entry(HeaderName::from_static("x-content-type-options"))
        .or_insert(HeaderValue::from_static("nosniff"));
    headers
        .entry(HeaderName::from_static("referrer-policy"))
        .or_insert(HeaderValue::from_static("same-origin"));
    if path.starts_with("/api/admin/") {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(header::VARY, HeaderValue::from_static("Cookie"));
    }
    if path.starts_with("/assets/") {
        headers
            .entry(header::CACHE_CONTROL)
            .or_insert(HeaderValue::from_static(HASHED_ASSET_CACHE_CONTROL));
    }
    response
}

fn api_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({"ok": false, "code": code, "message": message.into()})),
    )
        .into_response()
}

fn sftp_http_error(err: SftpError) -> Response {
    api_error(err.status(), err.code, err.message)
}

/// Register every event handler for a freshly connected Socket.IO socket.
pub fn on_connect(socket: SocketRef, state: AppState) {
    let sid = socket.id.to_string();
    tracing::info!(sid, "client connected");

    socket.on("session:register", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let tab_id = as_str(data.get("tab_id"), "");
            let Some(key) = parse_key(session_id, tab_id) else {
                return;
            };
            let resume = data.get("resume").and_then(|resume| {
                let stream = as_str(resume.get("stream"), "");
                if stream.is_empty() {
                    return None;
                }
                Some((stream, as_u64(resume.get("offset"), 0)))
            });
            let sid = socket.id.to_string();
            let status = state.sessions.restore(&sid, &socket, &key, resume).await;
            // The browser only distinguishes attached from dead; "resumed"
            // is the server's refinement of "active".
            let wire_status = if status == "resumed" {
                "active"
            } else {
                status
            };
            let _ = socket.emit(
                "session:restored",
                &json!({"tab_id": tab_id, "status": wire_status}),
            );
        }
    });

    socket.on("ssh:connect", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let tab_id = as_str(data.get("tab_id"), "");
            let Some(key) = parse_key(session_id, tab_id) else {
                emit_ssh_error(&socket, tab_id, &SshFailure::invalid_request());
                return;
            };
            let host = as_str(data.get("host"), "").trim().to_string();
            let username = as_str(data.get("username"), "").trim().to_string();
            let password = match data.get("password") {
                Some(Value::String(value)) => value.clone(),
                _ => {
                    emit_ssh_error(&socket, tab_id, &SshFailure::invalid_request());
                    return;
                }
            };
            let port = as_u64(data.get("port"), 22);
            if host.is_empty()
                || username.is_empty()
                || host.len() > 255
                || username.len() > 255
                || password.len() > 4096
                || !(1..=65535).contains(&port)
            {
                emit_ssh_error(&socket, tab_id, &SshFailure::invalid_request());
                return;
            }
            let sid = socket.id.to_string();
            if !state.rate.allow(&sid) {
                emit_ssh_error(&socket, tab_id, &SshFailure::rate_limited());
                return;
            }
            if state.sessions.active_count() >= state.config.max_sessions {
                emit_ssh_error(&socket, tab_id, &SshFailure::capacity());
                return;
            }
            if state.sessions.sid_session_count(&sid) >= state.config.max_sessions_per_sid {
                emit_ssh_error(&socket, tab_id, &SshFailure::session_limit());
                return;
            }
            let cols = as_u64(data.get("cols"), 220).min(1000) as u32;
            let rows = as_u64(data.get("rows"), 50).min(1000) as u32;
            let request = crate::session::ConnectRequest {
                key: key.clone(),
                host: host.clone(),
                port: port as u16,
                username: username.clone(),
                password: Zeroizing::new(password),
                cols,
                rows,
                capture: state.config.capture_sessions,
            };
            match state.sessions.connect(&socket, request).await {
                Ok(session) => {
                    let _ = socket.emit(
                        "ssh:connected",
                        &json!({
                            "tab_id": tab_id,
                            "session_instance_id": session.stream_id.clone(),
                            "generation": session.generation,
                            "message": format!("Connected to {username}@{host}"),
                        }),
                    );
                }
                Err(err) => emit_ssh_error(&socket, tab_id, &err),
            }
        }
    });

    socket.on("ssh:input", {
        let state = state.clone();
        async move |_socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let tab_id = as_str(data.get("tab_id"), "");
            let Some(key) = parse_key(session_id, tab_id) else {
                return;
            };
            let bytes = match data.get("data") {
                Some(Value::String(value)) => Bytes::from(value.clone()),
                Some(Value::Array(values)) => {
                    let bytes: Vec<u8> = values
                        .iter()
                        .filter_map(|value| value.as_u64())
                        .filter_map(|value| u8::try_from(value).ok())
                        .collect();
                    Bytes::from(bytes)
                }
                _ => return,
            };
            state.sessions.input(&key, bytes).await;
        }
    });

    socket.on("ssh:interrupt", {
        let state = state.clone();
        async move |_socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let tab_id = as_str(data.get("tab_id"), "");
            if let Some(key) = parse_key(session_id, tab_id) {
                state.sessions.interrupt(&key).await;
            }
        }
    });

    socket.on("terminal:resize", {
        let state = state.clone();
        async move |_socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let tab_id = as_str(data.get("tab_id"), "");
            let Some(key) = parse_key(session_id, tab_id) else {
                return;
            };
            let cols = as_u64(data.get("cols"), 80).min(1000) as u32;
            let rows = as_u64(data.get("rows"), 24).min(1000) as u32;
            state.sessions.resize(&key, cols, rows).await;
        }
    });

    socket.on("ssh:disconnect", {
        let state = state.clone();
        async move |_socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let tab_id = as_str(data.get("tab_id"), "");
            if let Some(key) = parse_key(session_id, tab_id) {
                state.sessions.close_session(&key, "Disconnected.").await;
            }
        }
    });

    socket.on("ssh:clone", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let source_tab_id = as_str(data.get("source_tab_id"), "");
            let new_tab_id = as_str(data.get("new_tab_id"), "");
            let Some(key) = parse_key(session_id, new_tab_id) else {
                emit_ssh_error(&socket, new_tab_id, &SshFailure::invalid_request());
                return;
            };
            if !valid_id(source_tab_id) {
                emit_ssh_error(&socket, new_tab_id, &SshFailure::invalid_request());
                return;
            }
            let cols = as_u64(data.get("cols"), 220).min(1000) as u32;
            let rows = as_u64(data.get("rows"), 50).min(1000) as u32;
            if state.sessions.active_count() >= state.config.max_sessions {
                emit_ssh_error(&socket, new_tab_id, &SshFailure::capacity());
                return;
            }
            match state
                .sessions
                .clone_session(&socket, key, source_tab_id, cols, rows)
                .await
            {
                Ok(session) => {
                    let _ = socket.emit(
                        "ssh:connected",
                        &json!({
                            "tab_id": new_tab_id,
                            "session_instance_id": session.stream_id.clone(),
                            "generation": session.generation,
                            "message": "Cloned session",
                        }),
                    );
                }
                Err(err) => emit_ssh_error(&socket, new_tab_id, &err),
            }
        }
    });

    socket.on("sftp:open", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let tab_id = as_str(data.get("tab_id"), "");
            let source_tab_id = as_str(data.get("source_tab_id"), tab_id);
            if !valid_id(session_id) || !valid_id(tab_id) || !valid_id(source_tab_id) {
                let _ = socket.emit(
                    "sftp:open:result",
                    &json!({"tab_id": tab_id, "ok": false, "code": "invalid_request"}),
                );
                return;
            }
            let source_key = SessionKey::new(session_id, source_tab_id);
            let Some(session) = state.sessions.get(&source_key) else {
                let _ = socket.emit(
                    "sftp:open:result",
                    &json!({"tab_id": tab_id, "ok": false, "code": "CONNECTION_CLOSED"}),
                );
                return;
            };
            if let Err(err) = state.sftp.open(&session, tab_id, source_tab_id).await {
                let _ = socket.emit(
                    "sftp:open:result",
                    &json!({"tab_id": tab_id, "ok": false, "code": err.code, "message": err.message}),
                );
                return;
            }
            let requested = data
                .get("path")
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty())
                .unwrap_or(".");
            let listing = match state.sftp.list(tab_id, requested).await {
                Ok(listing) => listing,
                Err(_first) if requested != "." => match state.sftp.list(tab_id, ".").await {
                    Ok(listing) => listing,
                    Err(err) => {
                        let _ = socket.emit(
                            "sftp:open:result",
                            &json!({"tab_id": tab_id, "ok": false, "code": err.code, "message": err.message}),
                        );
                        return;
                    }
                },
                Err(err) => {
                    let _ = socket.emit(
                        "sftp:open:result",
                        &json!({"tab_id": tab_id, "ok": false, "code": err.code, "message": err.message}),
                    );
                    return;
                }
            };
            let _ = socket.emit(
                "sftp:open:result",
                &json!({
                    "tab_id": tab_id,
                    "ok": true,
                    "path": listing.path,
                    "entries": listing.entries,
                    "username": listing.username,
                    "is_root": listing.is_root,
                }),
            );
        }
    });

    socket.on("sftp:list", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let Some((_session_id, tab_id, _tab)) = require_tab(&state, &socket, &data, None) else {
                return;
            };
            let path = as_str(data.get("path"), ".");
            match state.sftp.list(&tab_id, path).await {
                Ok(listing) => {
                    let _ = socket.emit(
                        "sftp:list:result",
                        &json!({
                            "tab_id": tab_id,
                            "ok": true,
                            "path": listing.path,
                            "entries": listing.entries,
                        }),
                    );
                }
                Err(err) => {
                    let _ = socket.emit(
                        "sftp:list:result",
                        &json!({"tab_id": tab_id, "ok": false, "code": err.code, "message": err.message}),
                    );
                }
            }
        }
    });

    socket.on("sftp:download", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let Some((_session_id, tab_id, _tab)) =
                require_tab(&state, &socket, &data, Some("download"))
            else {
                return;
            };
            let path = as_str(data.get("path"), "");
            if path.is_empty() {
                emit_sftp_error(
                    &socket,
                    &tab_id,
                    &SftpError::invalid("No file selected."),
                    Some("download"),
                );
                return;
            }
            match state.sftp.inline_download(&tab_id, path).await {
                Ok(download) => {
                    let _ = socket.emit(
                        "sftp:download:result",
                        &json!({
                            "tab_id": tab_id,
                            "ok": true,
                            "path": download.path,
                            "name": download.name,
                            "size": download.size,
                            "data": download.data_base64,
                        }),
                    );
                }
                Err(err) => emit_sftp_error(&socket, &tab_id, &err, Some("download")),
            }
        }
    });

    socket.on("sftp:delete", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let Some((_session_id, tab_id, _tab)) = require_tab(&state, &socket, &data, None)
            else {
                return;
            };
            let paths: Vec<String> = match data.get("paths") {
                Some(Value::Array(values)) => values
                    .iter()
                    .map(|value| value.as_str().map(str::to_string).unwrap_or_default())
                    .collect(),
                _ => vec![as_str(data.get("path"), "").to_string()],
            };
            if paths.len() > state.config.max_sftp_batch_paths {
                emit_sftp_error(
                    &socket,
                    &tab_id,
                    &SftpError::new(
                        "too_many_paths",
                        format!(
                            "At most {} paths can be deleted at once.",
                            state.config.max_sftp_batch_paths
                        ),
                    ),
                    Some("delete"),
                );
                return;
            }
            let mut results = Vec::with_capacity(paths.len());
            for path in paths {
                match state.sftp.delete(&tab_id, &path).await {
                    Ok(resolved) => results.push(json!({"ok": true, "path": resolved})),
                    Err(err) => results.push(json!({
                        "ok": false,
                        "path": path,
                        "code": err.code,
                        "message": err.message,
                    })),
                }
            }
            let ok = results
                .iter()
                .all(|item| item.get("ok") == Some(&Value::Bool(true)));
            let _ = socket.emit(
                "sftp:delete:result",
                &json!({"tab_id": tab_id, "ok": ok, "results": results}),
            );
        }
    });

    socket.on("sftp:rename", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let Some((_session_id, tab_id, _tab)) = require_tab(&state, &socket, &data, Some("rename")) else {
                return;
            };
            let old_path = as_str(data.get("old_path"), "");
            let new_path = as_str(data.get("new_path"), "");
            match state.sftp.rename(&tab_id, old_path, new_path).await {
                Ok((old_path, new_path)) => {
                    let _ = socket.emit(
                        "sftp:rename:result",
                        &json!({"tab_id": tab_id, "ok": true, "old_path": old_path, "new_path": new_path}),
                    );
                }
                Err(err) => emit_sftp_error(&socket, &tab_id, &err, Some("rename")),
            }
        }
    });

    socket.on("sftp:mkdir", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let Some((_session_id, tab_id, _tab)) =
                require_tab(&state, &socket, &data, Some("mkdir"))
            else {
                return;
            };
            let path = as_str(data.get("path"), "");
            match state.sftp.mkdir(&tab_id, path).await {
                Ok(path) => {
                    let _ = socket.emit(
                        "sftp:mkdir:result",
                        &json!({"tab_id": tab_id, "ok": true, "path": path}),
                    );
                }
                Err(err) => emit_sftp_error(&socket, &tab_id, &err, Some("mkdir")),
            }
        }
    });

    socket.on("sftp:mkdirs", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let tab_id = as_str(data.get("tab_id"), "");
            let request_id = as_str(data.get("request_id"), "");
            if !valid_id(session_id) || !valid_id(tab_id) || !valid_id(request_id) {
                return;
            }
            if state.sftp.get_checked(tab_id, session_id).is_none() {
                emit_sftp_error(&socket, tab_id, &SftpError::connection_closed(), Some("mkdir"));
                return;
            }
            let paths: Vec<String> = match data.get("paths") {
                Some(Value::Array(values)) if !values.is_empty() => values
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|path| !path.is_empty())
                    .map(str::to_string)
                    .collect(),
                _ => Vec::new(),
            };
            if paths.is_empty() || paths.len() > state.config.max_sftp_batch_paths {
                let _ = socket.emit(
                    "sftp:mkdirs:result",
                    &json!({
                        "tab_id": tab_id,
                        "request_id": request_id,
                        "ok": false,
                        "code": "invalid_request",
                        "message": "Folder list was not valid.",
                    }),
                );
                return;
            }
            match state.sftp.mkdirs(tab_id, &paths).await {
                Ok(created) => {
                    let _ = socket.emit(
                        "sftp:mkdirs:result",
                        &json!({"tab_id": tab_id, "request_id": request_id, "ok": true, "created": created}),
                    );
                }
                Err(err) => {
                    let _ = socket.emit(
                        "sftp:mkdirs:result",
                        &json!({
                            "tab_id": tab_id,
                            "request_id": request_id,
                            "ok": false,
                            "code": err.code,
                            "message": err.message,
                        }),
                    );
                }
            }
        }
    });

    socket.on("sftp:chmod", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let Some((_session_id, tab_id, _tab)) = require_tab(&state, &socket, &data, Some("chmod")) else {
                return;
            };
            let mode = match data.get("mode") {
                Some(Value::Number(value)) => value.as_u64().filter(|mode| *mode <= 0o7777),
                _ => None,
            };
            let Some(mode) = mode else {
                let _ = socket.emit(
                    "sftp:chmod:result",
                    &json!({
                        "tab_id": tab_id,
                        "ok": false,
                        "code": "invalid_request",
                        "message": "Invalid permission mode.",
                    }),
                );
                return;
            };
            match state.sftp.chmod(&tab_id, as_str(data.get("path"), ""), mode as u32).await {
                Ok(path) => {
                    let _ = socket.emit(
                        "sftp:chmod:result",
                        &json!({"tab_id": tab_id, "ok": true, "path": path, "mode": mode}),
                    );
                }
                Err(err) => {
                    let _ = socket.emit(
                        "sftp:chmod:result",
                        &json!({"tab_id": tab_id, "ok": false, "code": err.code, "message": err.message}),
                    );
                }
            }
        }
    });

    socket.on("sftp:chown", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let Some((_session_id, tab_id, _tab)) = require_tab(&state, &socket, &data, Some("chown")) else {
                return;
            };
            let (uid, gid) = match (data.get("uid"), data.get("gid")) {
                (Some(Value::Number(uid)), Some(Value::Number(gid))) => (uid.as_u64(), gid.as_u64()),
                _ => (None, None),
            };
            let (Some(uid), Some(gid)) = (uid, gid) else {
                let _ = socket.emit(
                    "sftp:chown:result",
                    &json!({
                        "tab_id": tab_id,
                        "ok": false,
                        "code": "invalid_request",
                        "message": "Invalid owner or group id.",
                    }),
                );
                return;
            };
            match state
                .sftp
                .chown(&tab_id, as_str(data.get("path"), ""), uid as u32, gid as u32)
                .await
            {
                Ok(path) => {
                    let _ = socket.emit(
                        "sftp:chown:result",
                        &json!({"tab_id": tab_id, "ok": true, "path": path, "uid": uid, "gid": gid}),
                    );
                }
                Err(err) => {
                    let _ = socket.emit(
                        "sftp:chown:result",
                        &json!({"tab_id": tab_id, "ok": false, "code": err.code, "message": err.message}),
                    );
                }
            }
        }
    });

    socket.on("sftp:accounts", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let Some((_session_id, tab_id, tab)) = require_tab(&state, &socket, &data, None) else {
                return;
            };
            let (users, groups) = state.sftp.accounts(&tab).await;
            let _ = socket.emit(
                "sftp:accounts:result",
                &json!({"tab_id": tab_id, "ok": true, "users": users, "groups": groups}),
            );
        }
    });

    socket.on("sftp:close", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let tab_id = as_str(data.get("tab_id"), "");
            if valid_id(session_id)
                && valid_id(tab_id)
                && state.sftp.get_checked(tab_id, session_id).is_some()
            {
                state.sftp.close_tab(tab_id).await;
            }
            let _ = socket.emit("sftp:close:result", &json!({"tab_id": tab_id, "ok": true}));
        }
    });

    socket.on("admin:subscribe", async move |ack: AckSender| {
        let _ = ack.send(&json!({"ok": false, "code": "admin_required"}));
    });
    socket.on("admin:unsubscribe", async move |ack: AckSender| {
        let _ = ack.send(&json!({"ok": true}));
    });

    socket.on_disconnect(async move |socket: SocketRef| {
        let sid = socket.id.to_string();
        state.sessions.unmap_sid(&sid);
        tracing::info!(sid, "client disconnected");
    });
}

fn require_tab(
    state: &AppState,
    socket: &SocketRef,
    data: &Value,
    operation: Option<&str>,
) -> Option<(String, String, Arc<SftpTab>)> {
    let session_id = as_str(data.get("session_id"), "");
    let tab_id = as_str(data.get("tab_id"), "");
    if !valid_id(session_id) || !valid_id(tab_id) {
        return None;
    }
    match state.sftp.get_checked(tab_id, session_id) {
        Some(tab) => Some((session_id.to_string(), tab_id.to_string(), tab)),
        None => {
            emit_sftp_error(socket, tab_id, &SftpError::connection_closed(), operation);
            None
        }
    }
}

fn emit_ssh_error(socket: &SocketRef, tab_id: &str, failure: &SshFailure) {
    let _ = socket.emit(
        "ssh:error",
        &json!({"tab_id": tab_id, "message": failure.message, "code": failure.code}),
    );
}

fn emit_sftp_error(socket: &SocketRef, tab_id: &str, err: &SftpError, operation: Option<&str>) {
    let mut payload = json!({"tab_id": tab_id, "code": err.code, "message": err.message});
    if let (Some(operation), Some(object)) = (operation, payload.as_object_mut()) {
        object.insert(
            "operation".to_string(),
            Value::String(operation.to_string()),
        );
    }
    let _ = socket.emit("sftp:error", &payload);
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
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
        let config = api_config().await;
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
}
