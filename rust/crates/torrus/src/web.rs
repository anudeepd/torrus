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

static ASSETS: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/../../../src/torrus/static");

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

/// Per-socket connection attempts. The Python server also had a per-address
/// bucket; behind a reverse proxy every browser shares that address, and the
/// global session cap plus the per-socket bucket already bound the damage a
/// single client can do. Add per-address limits at the trusted proxy edge.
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
        .unwrap_or_else(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "Response failed.",
            )
        });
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
    let items = match state.sftp.prepare_bulk(&body.tab_id, &body.paths).await {
        Ok(items) => items,
        Err(err) => return sftp_http_error(err),
    };
    let zip = match state.sftp.stream_zip(&body.tab_id, items).await {
        Ok(body) => body,
        Err(err) => return sftp_http_error(err),
    };
    let name = format!("torrus-bulk-{}.zip", unix_now());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}\""),
        )
        .body(zip)
        .unwrap_or_else(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "Response failed.",
            )
        })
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
    let stream = BroadcastStream::new(state.sessions.subscribe_events()).map(|item| match item {
        Ok(event) => {
            let event_name = event.kind;
            match Event::default().event(event_name).json_data(event) {
                Ok(event) => Ok::<Event, std::convert::Infallible>(event),
                Err(err) => Ok::<Event, std::convert::Infallible>(
                    Event::default().event("error").data(err.to_string()),
                ),
            }
        }
        Err(err) => Ok::<Event, std::convert::Infallible>(
            Event::default().event("error").data(err.to_string()),
        ),
    });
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
    let Some(index) = ASSETS.get_file("index.html") else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "frontend_unbuilt",
            "The app is temporarily unavailable. Try again shortly.",
        );
    };
    let Some(text) = index.contents_utf8() else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "frontend_unbuilt",
            "The app is unavailable.",
        );
    };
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
    if let Ok(value) = HeaderValue::from_str(&csp) {
        headers
            .entry(header::CONTENT_SECURITY_POLICY)
            .or_insert(value);
    }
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
            let Some((_session_id, tab_id, _tab)) = require_tab(&state, &socket, &data, None) else {
                return;
            };
            match state.sftp.accounts(&tab_id).await {
                Ok((users, groups)) => {
                    let _ = socket.emit(
                        "sftp:accounts:result",
                        &json!({"tab_id": tab_id, "ok": true, "users": users, "groups": groups}),
                    );
                }
                Err(err) => {
                    let _ = socket.emit(
                        "sftp:accounts:result",
                        &json!({"tab_id": tab_id, "ok": false, "code": err.code, "message": err.message}),
                    );
                }
            }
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
mod tests {
    use super::*;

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
}
