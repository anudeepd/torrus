//! HTTP surface, static shell, and Socket.IO event handlers.

use std::collections::HashMap;
#[cfg(feature = "ldap")]
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use bytes::Bytes;
use dashmap::DashMap;
use futures_util::StreamExt as _;
use include_dir::{Dir, include_dir};
use serde::Deserialize;
use serde_json::{Value, json};
use socketioxide::extract::{AckSender, Data, SocketRef};
use socketioxide::layer::SocketIoLayer;
#[cfg(feature = "ldap")]
use tokio::task::AbortHandle;
use tokio_stream::wrappers::BroadcastStream;
use tokio_util::io::ReaderStream;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use zeroize::Zeroizing;

#[cfg(feature = "ldap")]
use crate::admin::{AdminState, PolicyError, policy_error};
use crate::config::Config;
use crate::error::{SftpError, SshFailure};
#[cfg(feature = "ldap")]
use crate::session::SessionInfo;
use crate::session::{ConnectRequest, SessionKey, SessionManager, parse_key};
use crate::sftp::{SftpManager, SftpTab, attachment_disposition};
use crate::upload::UploadStore;
use crate::util::{as_str, as_u64, owner_matches, random_token, valid_id};
#[cfg(feature = "ldap")]
use axum::extract::OriginalUri;
#[cfg(feature = "ldap")]
use ldapgate::AuthUser;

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
    pub sockets: Arc<DashMap<String, (String, SocketRef)>>,
    #[cfg(feature = "ldap")]
    pub admin_tasks: Arc<DashMap<String, AbortHandle>>,
    #[cfg(feature = "ldap")]
    pub audit: Option<Arc<crate::audit::AuditStore>>,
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
            sockets: Arc::new(DashMap::new()),
            #[cfg(feature = "ldap")]
            admin_tasks: Arc::new(DashMap::new()),
            #[cfg(feature = "ldap")]
            audit: None,
        }
    }

    #[cfg(feature = "ldap")]
    pub fn with_audit(mut self, audit: Arc<crate::audit::AuditStore>) -> Self {
        self.audit = Some(audit);
        self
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

pub fn api_router(state: AppState) -> Router {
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
    Router::new().nest("/api/v1", api).with_state(state)
}

pub fn router_without_api(state: AppState, io_layer: SocketIoLayer) -> Router {
    let uploads = Router::new()
        .route("/init", post(upload_init))
        .route(
            "/{id}",
            get(upload_status).put(upload_put).delete(upload_cancel),
        )
        .route("/{id}/complete", post(upload_complete))
        .layer(DefaultBodyLimit::disable());

    #[allow(unused_mut)]
    let mut app = Router::new()
        .route("/", get(serve_shell))
        .route("/api/config", get(api_config));
    #[cfg(feature = "ldap")]
    {
        app = app
            .route("/admin", get(serve_admin))
            .route("/admin/{*rest}", get(serve_admin))
            .route("/api/admin/csrf", get(admin_csrf))
            .route("/api/admin/policy", get(admin_policy))
            .route("/api/admin/users", get(admin_users).post(admin_add_user))
            .route(
                "/api/admin/users/{username}/disable",
                post(admin_disable_user),
            )
            .route(
                "/api/admin/users/{username}/enable",
                post(admin_enable_user),
            )
            .route("/api/admin/sessions", get(admin_sessions))
            .route(
                "/api/admin/sessions/{session_instance_id}/interrupt",
                post(admin_session_action),
            )
            .route(
                "/api/admin/sessions/{session_instance_id}/kick",
                post(admin_session_action),
            )
            .route("/api/admin/activity", get(admin_activity))
            .route("/api/admin/retention", get(admin_retention))
            .route("/api/admin/retention/purge", post(admin_purge));
    }
    #[cfg(not(feature = "ldap"))]
    {
        app = app.route("/api/admin/csrf", get(admin_unavailable)).route(
            "/api/admin/{*rest}",
            get(admin_unavailable).post(admin_unavailable),
        );
    }
    app.route("/healthz", get(healthz))
        .route("/metrics", get(metrics))
        .route("/sftp/download", get(sftp_download))
        .route("/sftp/bulk-download", post(sftp_bulk_download))
        .nest("/_upload", uploads)
        .fallback(serve_fallback)
        .with_state(state)
        .layer(io_layer)
}

pub fn finish_router(app: Router) -> Router {
    app.layer(middleware::from_fn(security_headers))
        .layer(CompressionLayer::new())
        .layer(CatchPanicLayer::new())
}

pub fn router(state: AppState, io_layer: SocketIoLayer) -> Router {
    let app = router_without_api(state.clone(), io_layer).merge(api_router(state));
    finish_router(app)
}

async fn api_config(State(state): State<AppState>, request: Request) -> Response {
    #[cfg(feature = "ldap")]
    let is_admin = request
        .extensions()
        .get::<ldapgate::AuthUser>()
        .map(|user| state.config.is_admin(&user.username))
        .unwrap_or(false);
    #[cfg(not(feature = "ldap"))]
    let is_admin = {
        let _ = &request;
        false
    };
    let mut response = Json(state.config.public_config(is_admin)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(feature = "ldap")]
async fn serve_admin(
    Extension(admin): Extension<AdminState>,
    user: Option<Extension<AuthUser>>,
    Extension(nonce): Extension<CspNonce>,
) -> Response {
    if let Err(response) = admin_actor(&admin, user.as_ref().map(|Extension(user)| user)) {
        return response;
    }
    index_response(&nonce.0)
}

#[cfg(feature = "ldap")]
fn admin_actor(admin: &AdminState, user: Option<&AuthUser>) -> Result<String, Response> {
    let Some(user) = user else {
        return Err(api_error(
            StatusCode::UNAUTHORIZED,
            "auth_required",
            "Authentication required.",
        ));
    };
    if !admin.is_admin(&user.username) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "admin_required",
            "Administrator access required.",
        ));
    }
    Ok(user.username.clone())
}

#[cfg(feature = "ldap")]
fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        if let Some((key, value)) = part.trim().split_once('=')
            && key.trim() == name
        {
            return Some(value.trim());
        }
    }
    None
}

#[cfg(feature = "ldap")]
fn url_authority(value: &str) -> Option<&str> {
    let rest = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))?;
    rest.split('/').next().filter(|host| !host.is_empty())
}

#[cfg(feature = "ldap")]
fn same_origin_request(headers: &HeaderMap) -> bool {
    let candidate = headers
        .get(header::ORIGIN)
        .or_else(|| headers.get(header::REFERER))
        .and_then(|value| value.to_str().ok());
    let Some(candidate) = candidate else {
        return true;
    };
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    url_authority(candidate.trim()).is_some_and(|authority| authority.eq_ignore_ascii_case(host))
}

#[cfg(feature = "ldap")]
fn admin_mutation(
    admin: &AdminState,
    user: Option<&AuthUser>,
    headers: &HeaderMap,
) -> Result<String, Response> {
    let actor = admin_actor(admin, user)?;
    if !same_origin_request(headers) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "csrf_required",
            "Cross-origin admin request rejected.",
        ));
    }
    let token = headers
        .get("x-torrus-csrf")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let cookie = cookie_value(headers, "torrus_admin_csrf").unwrap_or_default();
    if token.is_empty()
        || !admin.csrf_valid(&actor, token)
        || !constant_time_eq(cookie.as_bytes(), token.as_bytes())
    {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "csrf_required",
            "Reload the admin page and retry.",
        ));
    }
    Ok(actor)
}

#[cfg(feature = "ldap")]
fn policy_response(error: &PolicyError) -> Response {
    let (status, body) = policy_error(error);
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
        Json(body),
    )
        .into_response()
}

#[cfg(feature = "ldap")]
async fn admin_csrf(
    Extension(admin): Extension<AdminState>,
    user: Option<Extension<AuthUser>>,
) -> Response {
    let actor = match admin_actor(&admin, user.as_ref().map(|Extension(user)| user)) {
        Ok(actor) => actor,
        Err(response) => return response,
    };
    let (token, expires_in) = admin.csrf_issue(&actor);
    let secure = if admin.secure_cookies() {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "torrus_admin_csrf={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={expires_in}{secure}"
    );
    let mut response = Json(json!({
        "ok": true,
        "token": token,
        "expires_in": expires_in,
    }))
    .into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("admin cookie is valid"),
    );
    response
}

#[cfg(feature = "ldap")]
async fn admin_policy(
    Extension(admin): Extension<AdminState>,
    user: Option<Extension<AuthUser>>,
) -> Response {
    if let Err(response) = admin_actor(&admin, user.as_ref().map(|Extension(user)| user)) {
        return response;
    }
    let mut pending: Vec<String> = admin.disabled_users().into_iter().collect();
    pending.sort();
    let snapshot = {
        let admin = admin.clone();
        tokio::task::spawn_blocking(move || admin.policy_snapshot())
            .await
            .expect("policy snapshot task panicked")
    };
    match snapshot {
        Ok(snapshot) => Json(json!({
            "ok": true,
            "fingerprint": snapshot.fingerprint,
            "allowed_users": snapshot.allowed_users,
            "pending_users": pending,
            "restart_required": false,
        }))
        .into_response(),
        Err(error) => policy_response(&error),
    }
}

#[cfg(feature = "ldap")]
async fn admin_users(
    State(state): State<AppState>,
    Extension(admin): Extension<AdminState>,
    user: Option<Extension<AuthUser>>,
) -> Response {
    if let Err(response) = admin_actor(&admin, user.as_ref().map(|Extension(user)| user)) {
        return response;
    }
    let snapshot = {
        let admin = admin.clone();
        tokio::task::spawn_blocking(move || admin.policy_snapshot())
            .await
            .expect("policy snapshot task panicked")
    };
    let allowed = match snapshot {
        Ok(snapshot) => snapshot.allowed_users,
        Err(PolicyError::Unavailable(_)) => Vec::new(),
        Err(error) => return policy_response(&error),
    };
    let disabled = admin.disabled_users();
    let items = user_rows(
        allowed,
        &state.sessions.list(),
        &disabled,
        admin.admin_usernames(),
    );
    Json(json!({
        "items": items,
        "observed_at": crate::admin::unix_now(),
    }))
    .into_response()
}

#[cfg(feature = "ldap")]
fn user_rows(
    allowed: Vec<String>,
    sessions: &[SessionInfo],
    disabled: &HashSet<String>,
    admins: &[String],
) -> Vec<Value> {
    let mut usernames: BTreeSet<String> = allowed.into_iter().collect();
    for session in sessions {
        if !session.owner_ldap_username.is_empty() {
            usernames.insert(session.owner_ldap_username.clone());
        }
    }
    usernames.extend(disabled.iter().cloned());
    usernames.extend(admins.iter().cloned());
    usernames
        .into_iter()
        .map(|username| {
            let active_sessions = sessions
                .iter()
                .filter(|session| session.owner_ldap_username.eq_ignore_ascii_case(&username))
                .count();
            let policy_state = if disabled.contains(&username.to_ascii_lowercase()) {
                "disabled"
            } else {
                "allowed"
            };
            json!({
                "username": username,
                "active_sessions": active_sessions,
                "policy_state": policy_state,
            })
        })
        .collect()
}

#[cfg(feature = "ldap")]
fn session_page(
    mut sessions: Vec<SessionInfo>,
    limit: usize,
    cursor: usize,
) -> (Vec<Value>, Option<String>, usize) {
    sessions.sort_by_key(|session| std::cmp::Reverse(session.created_at));
    let total = sessions.len();
    let page = sessions
        .iter()
        .skip(cursor)
        .take(limit)
        .map(|session| {
            json!({
                "session_instance_id": session.stream_id,
                "generation": session.generation,
                "owner_ldap_username": session.owner_ldap_username,
                "host": session.host,
                "port": session.port,
                "username": session.username,
                "tab_id": session.tab_id,
                "created_at": session.created_at,
                "last_activity": session.last_activity,
            })
        })
        .collect();
    let next_cursor = if cursor + limit < total {
        Some((cursor + limit).to_string())
    } else {
        None
    };
    (page, next_cursor, total)
}

#[cfg(feature = "ldap")]
async fn admin_sessions(
    State(state): State<AppState>,
    Extension(admin): Extension<AdminState>,
    user: Option<Extension<AuthUser>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = admin_actor(&admin, user.as_ref().map(|Extension(user)| user)) {
        return response;
    }
    let limit = params
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 100);
    let cursor = params
        .get("cursor")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let (page, next_cursor, total) = session_page(state.sessions.list(), limit, cursor);
    Json(json!({
        "items": page,
        "next_cursor": next_cursor,
        "total": total,
        "observed_at": crate::admin::unix_now(),
    }))
    .into_response()
}

#[cfg(feature = "ldap")]
fn session_target(sessions: &[SessionInfo], stream_id: &str) -> Option<(SessionKey, u64)> {
    sessions
        .iter()
        .find(|session| session.stream_id == stream_id)
        .map(|session| {
            (
                SessionKey::new(session.session_id.clone(), session.tab_id.clone()),
                session.generation,
            )
        })
}

#[cfg(feature = "ldap")]
fn admin_session_request(
    state: &AppState,
    admin: &AdminState,
    user: Option<&AuthUser>,
    headers: &HeaderMap,
    session_instance_id: &str,
    body: &Value,
) -> Result<(SessionKey, u64), Response> {
    admin_mutation(admin, user, headers)?;
    admin_session_body(&state.sessions.list(), session_instance_id, body)
}

#[cfg(feature = "ldap")]
macro_rules! admin_session {
    ($state:expr, $admin:expr, $user:expr, $headers:expr, $id:expr, $body:expr) => {
        match admin_session_request($state, $admin, $user, $headers, $id, $body) {
            Ok(value) => value,
            Err(response) => return response,
        }
    };
}

#[cfg(feature = "ldap")]
fn admin_session_body(
    sessions: &[SessionInfo],
    session_instance_id: &str,
    body: &Value,
) -> Result<(SessionKey, u64), Response> {
    let Some(generation) = body.get("generation").and_then(Value::as_u64) else {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "generation is required.",
        ));
    };
    let Some((key, actual_generation)) = session_target(sessions, session_instance_id) else {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "session_not_found",
            "Session not found.",
        ));
    };
    if actual_generation != generation {
        return Err(api_error(
            StatusCode::CONFLICT,
            "generation_mismatch",
            "The session changed; refresh the admin console.",
        ));
    }
    Ok((key, generation))
}

#[cfg(feature = "ldap")]
fn interrupt_status(result: crate::session::InterruptResult) -> (&'static str, bool) {
    match result {
        crate::session::InterruptResult::Sent => ("sent", true),
        crate::session::InterruptResult::Queued => ("queued", true),
        crate::session::InterruptResult::Unknown => ("unknown", false),
    }
}

#[cfg(feature = "ldap")]
async fn admin_session_action(
    State(state): State<AppState>,
    Extension(admin): Extension<AdminState>,
    user: Option<Extension<AuthUser>>,
    headers: HeaderMap,
    Path(session_instance_id): Path<String>,
    OriginalUri(uri): OriginalUri,
    Json(body): Json<Value>,
) -> Response {
    let (key, generation) = admin_session!(
        &state,
        &admin,
        user.as_ref().map(|Extension(user)| user),
        &headers,
        &session_instance_id,
        &body
    );
    if uri.path().ends_with("/kick") {
        state
            .sessions
            .close_session(&key, "Closed by an administrator.")
            .await;
        let payload = json!({"ok": true, "status": "closed", "generation": generation});
        admin.publish("kick", payload.clone());
        return Json(payload).into_response();
    }
    let (status, ok) = interrupt_status(state.sessions.interrupt(&key).await);
    let payload = json!({
        "ok": ok,
        "status": status,
        "generation": generation,
    });
    admin.publish("interrupt", payload.clone());
    Json(payload).into_response()
}

#[cfg(feature = "ldap")]
fn valid_admin_identity(username: &str) -> bool {
    let username = username.trim();
    !username.is_empty() && username.len() <= 128 && !username.contains('\0')
}

#[cfg(feature = "ldap")]
fn policy_success(
    admin: &AdminState,
    mutation: &crate::admin::PolicyMutation,
    state: &str,
) -> Response {
    let payload = policy_payload(mutation, state);
    admin.publish("policy", payload.clone());
    Json(payload).into_response()
}

#[cfg(feature = "ldap")]
fn policy_payload(mutation: &crate::admin::PolicyMutation, state: &str) -> Value {
    json!({
        "ok": true,
        "policy_state": state,
        "restart_required": false,
        "fingerprint": mutation.fingerprint,
        "backup_id": mutation.backup_id,
        "message": format!("User {state}; no restart required."),
    })
}

#[cfg(feature = "ldap")]
async fn admin_add_user(
    Extension(admin): Extension<AdminState>,
    user: Option<Extension<AuthUser>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(response) =
        admin_mutation(&admin, user.as_ref().map(|Extension(user)| user), &headers)
    {
        return response;
    }
    let username = body.get("username").and_then(Value::as_str).unwrap_or("");
    if !valid_admin_identity(username) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "A valid username is required.",
        );
    }
    let expected = body
        .get("expected_fingerprint")
        .and_then(Value::as_str)
        .map(str::to_string);
    let target_user = username.trim().to_string();
    let result = {
        let admin = admin.clone();
        tokio::task::spawn_blocking(move || {
            admin.policy_mutate(&target_user, true, expected.as_deref())
        })
        .await
        .expect("policy mutate task panicked")
    };
    match result {
        Ok(mutation) => policy_success(&admin, &mutation, "allowed"),
        Err(error) => policy_response(&error),
    }
}

#[cfg(feature = "ldap")]
async fn admin_enable_user(
    Extension(admin): Extension<AdminState>,
    user: Option<Extension<AuthUser>>,
    headers: HeaderMap,
    Path(username): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(response) =
        admin_mutation(&admin, user.as_ref().map(|Extension(user)| user), &headers)
    {
        return response;
    }
    if !valid_admin_identity(&username) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "A valid username is required.",
        );
    }
    let expected = body
        .get("expected_fingerprint")
        .and_then(Value::as_str)
        .map(str::to_string);
    let target_user = username.trim().to_string();
    let result = {
        let admin = admin.clone();
        let target_user = target_user.clone();
        tokio::task::spawn_blocking(move || {
            admin.policy_mutate(&target_user, true, expected.as_deref())
        })
        .await
        .expect("policy mutate task panicked")
    };
    match result {
        Ok(mutation) => {
            admin.restore_user(&target_user);
            policy_success(&admin, &mutation, "allowed")
        }
        Err(error) => policy_response(&error),
    }
}

#[cfg(feature = "ldap")]
fn matching_session_keys(sessions: &[SessionInfo], username: &str) -> Vec<SessionKey> {
    sessions
        .iter()
        .filter(|session| session.owner_ldap_username.eq_ignore_ascii_case(username))
        .map(|session| SessionKey::new(session.session_id.clone(), session.tab_id.clone()))
        .collect()
}

#[cfg(feature = "ldap")]
async fn close_user_sessions(state: &AppState, keys: &[SessionKey]) -> u64 {
    for key in keys {
        state
            .sessions
            .close_session(key, "Account disabled by an administrator.")
            .await;
    }
    keys.len() as u64
}

#[cfg(feature = "ldap")]
async fn admin_disable_user(
    State(state): State<AppState>,
    Extension(admin): Extension<AdminState>,
    user: Option<Extension<AuthUser>>,
    headers: HeaderMap,
    Path(username): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(response) =
        admin_mutation(&admin, user.as_ref().map(|Extension(user)| user), &headers)
    {
        return response;
    }
    let username = username.trim().to_string();
    if !valid_admin_identity(&username) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "A valid username is required.",
        );
    }
    if admin.is_admin(&username) {
        return api_error(
            StatusCode::CONFLICT,
            "admin_protected",
            "Administrator accounts cannot be disabled.",
        );
    }
    let expected = body
        .get("expected_fingerprint")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mutation = {
        let admin = admin.clone();
        let username = username.clone();
        tokio::task::spawn_blocking(move || {
            admin.policy_mutate(&username, false, expected.as_deref())
        })
        .await
        .expect("policy mutate task panicked")
    };
    let mutation = match mutation {
        Ok(mutation) => mutation,
        Err(error) => return policy_response(&error),
    };
    let revoked = admin.revoke_user(&username);
    let keys = matching_session_keys(&state.sessions.list(), &username);
    let closed = close_user_sessions(&state, &keys).await;
    let stale_sockets: Vec<SocketRef> = state
        .sockets
        .iter()
        .filter(|entry| entry.value().0.eq_ignore_ascii_case(&username))
        .map(|entry| entry.value().1.clone())
        .collect();
    for socket in stale_sockets {
        let _ = socket.disconnect();
    }
    let mut payload = policy_payload(&mutation, "disabled");
    payload["revoked_cookies"] = json!(revoked);
    payload["closed_tabs"] = json!(closed);
    admin.publish("policy", payload.clone());
    Json(payload).into_response()
}

#[cfg(feature = "ldap")]
async fn admin_activity(
    State(state): State<AppState>,
    Extension(admin): Extension<AdminState>,
    user: Option<Extension<AuthUser>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = admin_actor(&admin, user.as_ref().map(|Extension(user)| user)) {
        return response;
    }
    let value = |name: &str| {
        params
            .get(name)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let filter = crate::audit::AuditFilter {
        username: value("username"),
        input: value("input"),
        since: value("since"),
        until: value("until"),
        host: value("host"),
        kind: value("kind"),
        limit: params
            .get("limit")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(100),
    };
    let Some(audit) = state.audit.clone() else {
        return Json(json!({"items": [], "observed_at": crate::admin::unix_now()})).into_response();
    };
    let result = tokio::task::spawn_blocking(move || audit.activity(&filter))
        .await
        .expect("audit activity task panicked");
    match result {
        Ok(items) => Json(json!({
            "items": items,
            "observed_at": crate::admin::unix_now(),
        }))
        .into_response(),
        Err(error) => {
            tracing::warn!(%error, "reading audit activity failed");
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "audit_unavailable",
                "Audit storage is not available.",
            )
        }
    }
}

#[cfg(feature = "ldap")]
async fn admin_retention(
    State(state): State<AppState>,
    Extension(admin): Extension<AdminState>,
    user: Option<Extension<AuthUser>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = admin_actor(&admin, user.as_ref().map(|Extension(user)| user)) {
        return response;
    }
    let days = params
        .get("older_than_days")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(30)
        .clamp(7, 3650);
    let eligible = match state.audit.clone() {
        Some(audit) => {
            let count = tokio::task::spawn_blocking(move || audit.count_older_than(days))
                .await
                .expect("audit count task panicked");
            match count {
                Ok(count) => count,
                Err(error) => {
                    tracing::warn!(%error, "counting audit retention rows failed");
                    return api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "audit_unavailable",
                        "Audit storage is not available.",
                    );
                }
            }
        }
        None => 0,
    };
    Json(json!({
        "cutoff_days": days,
        "minimum_age_days": 7,
        "eligible_count": eligible,
        "terminal_rows_only": true,
        "admin_events_retained": true,
        "observed_at": crate::admin::unix_now(),
    }))
    .into_response()
}

#[cfg(feature = "ldap")]
async fn admin_purge(
    State(state): State<AppState>,
    Extension(admin): Extension<AdminState>,
    user: Option<Extension<AuthUser>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(response) =
        admin_mutation(&admin, user.as_ref().map(|Extension(user)| user), &headers)
    {
        return response;
    }
    let Some(days) = body.get("older_than_days").and_then(Value::as_u64) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "older_than_days is required.",
        );
    };
    if !(7..=3650).contains(&days)
        || body.get("confirmation").and_then(Value::as_str) != Some("PURGE")
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "confirmation_required",
            "Type PURGE and choose retention between 7 and 3650 days.",
        );
    }
    let removed = match state.audit.clone() {
        Some(audit) => {
            let purged = tokio::task::spawn_blocking(move || audit.purge_older_than(days))
                .await
                .expect("audit purge task panicked");
            match purged {
                Ok(removed) => removed,
                Err(error) => {
                    tracing::warn!(%error, "purging audit retention rows failed");
                    return api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "audit_unavailable",
                        "Audit storage is not available.",
                    );
                }
            }
        }
        None => 0,
    };
    let payload = json!({"ok": true, "removed": removed, "older_than_days": days});
    admin.publish("purge", payload.clone());
    Json(payload).into_response()
}

#[allow(dead_code)]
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

struct RequestActor(Option<String>);

impl RequestActor {
    fn as_str(&self) -> &str {
        self.0.as_deref().unwrap_or("")
    }
}

fn actor_from_extensions(extensions: &axum::http::Extensions) -> Result<Option<String>, Response> {
    #[cfg(feature = "ldap")]
    {
        let user = extensions.get::<AuthUser>();
        let admin = extensions.get::<AdminState>();
        if let Some(user) = user {
            if admin.is_some_and(|admin| admin.is_user_revoked(&user.username)) {
                return Err(api_error(
                    StatusCode::FORBIDDEN,
                    "account_disabled",
                    "Account has been disabled.",
                ));
            }
            return Ok(Some(user.username.clone()));
        }
    }
    #[cfg(not(feature = "ldap"))]
    let _ = extensions;
    Ok(None)
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for RequestActor {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        actor_from_extensions(&parts.extensions).map(Self)
    }
}

fn sftp_session_owner(state: &AppState, session_id: &str, tab_id: &str) -> Option<String> {
    let key = match state.sftp.get_checked(tab_id, session_id) {
        Some(tab) => SessionKey::new(&tab.session_id, &tab.source_tab_id),
        None => SessionKey::new(session_id, tab_id),
    };
    state.sessions.owner(&key)
}

async fn upload_init(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
    request: Request,
) -> Response {
    let actor = match actor_from_extensions(request.extensions()) {
        Ok(actor) => actor,
        Err(response) => return response,
    };
    let actor_name = actor.as_deref().unwrap_or("");
    let bytes = match axum::body::to_bytes(request.into_body(), 64 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => return api_error(StatusCode::BAD_REQUEST, "invalid_request", "Invalid JSON."),
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return api_error(StatusCode::BAD_REQUEST, "invalid_request", "Invalid JSON."),
    };
    let session_id = params.get("session_id").map(String::as_str).unwrap_or("");
    let tab_id = params.get("tab_id").map(String::as_str).unwrap_or("");
    if let Some(session_owner) = sftp_session_owner(&state, session_id, tab_id)
        && !owner_matches(&session_owner, actor_name)
    {
        return api_error(
            StatusCode::FORBIDDEN,
            "session_owner_mismatch",
            "Not session owner.",
        );
    }
    state
        .uploads
        .init(actor_name, Query(params), Json(value))
        .await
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
    actor: RequestActor,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    state
        .uploads
        .status(actor.as_str(), Path(id), Query(params))
        .await
}

async fn upload_put(
    State(state): State<AppState>,
    actor: RequestActor,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    body: Body,
) -> Response {
    state
        .uploads
        .put(actor.as_str(), Path(id), Query(params), body)
        .await
}

#[allow(unused_variables)]
async fn upload_complete(
    State(state): State<AppState>,
    actor: RequestActor,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (download, _audit) = state
        .uploads
        .complete(actor.as_str(), Path(id.clone()), Query(params.clone()))
        .await;
    #[cfg(feature = "ldap")]
    if download.status() == StatusCode::OK {
        let (tab_id, destination, size) =
            _audit.expect("successful completion returns audit metadata");
        if let Some(tab) = state.sftp.get(&tab_id) {
            audit_sftp(
                &state,
                &tab.session_id,
                &tab.source_tab_id,
                "upload",
                &destination,
                size,
                "",
            );
        }
    }
    download
}

async fn upload_cancel(
    State(state): State<AppState>,
    actor: RequestActor,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    state
        .uploads
        .cancel(actor.as_str(), Path(id), Query(params))
        .await
}

#[cfg(feature = "ldap")]
fn audit_sftp(
    state: &AppState,
    session_id: &str,
    source_tab_id: &str,
    operation: &str,
    path: &str,
    size: u64,
    detail: &str,
) {
    let Some(audit) = &state.audit else {
        return;
    };
    let key = SessionKey::new(session_id, source_tab_id);
    let Some(session) = state.sessions.get(&key) else {
        return;
    };
    audit.record_sftp(
        crate::audit::TerminalMeta {
            owner: &session.owner,
            session_id,
            tab_id: source_tab_id,
            host: &session.host,
            port: session.port,
            username: &session.username,
        },
        operation,
        path,
        size,
        detail,
    );
}

#[allow(unused_variables)]
async fn sftp_download(
    State(state): State<AppState>,
    actor: RequestActor,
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
    let Some(tab) = state.sftp.get_checked(&tab_id, &session_id) else {
        return api_error(
            StatusCode::FORBIDDEN,
            "session_owner_mismatch",
            "Session is not available.",
        );
    };
    if let Some(owner) = state
        .sessions
        .owner(&SessionKey::new(&tab.session_id, &tab.source_tab_id))
        && !owner_matches(&owner, actor.as_str())
    {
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
    #[cfg(feature = "ldap")]
    audit_sftp(
        &state,
        &tab.session_id,
        &tab.source_tab_id,
        "download",
        &path,
        size,
        "",
    );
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
    actor: RequestActor,
    Json(body): Json<BulkRequest>,
) -> Response {
    if !valid_id(&body.session_id)
        || !valid_id(&body.tab_id)
        || body.paths.iter().any(|path| path.is_empty())
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Request parameters are invalid.",
        );
    }
    let Some(tab) = state.sftp.get_checked(&body.tab_id, &body.session_id) else {
        return api_error(
            StatusCode::FORBIDDEN,
            "session_owner_mismatch",
            "Session is not available.",
        );
    };
    if let Some(owner) = state
        .sessions
        .owner(&SessionKey::new(&tab.session_id, &tab.source_tab_id))
        && !owner_matches(&owner, actor.as_str())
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
    #[cfg(feature = "ldap")]
    for item in &items {
        audit_sftp(
            &state,
            &tab.session_id,
            &tab.source_tab_id,
            "bulk_download",
            &item.path,
            item.size,
            "",
        );
    }
    let zip = state.sftp.stream_zip(&tab, items);
    let name = format!("torrus-bulk-{}.zip", unix_now());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CACHE_CONTROL, "no-store")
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
        owner: String::new(),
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

fn api_session(
    state: &AppState,
    headers: &HeaderMap,
    session_id: &str,
    tab_id: &str,
) -> Result<Arc<crate::session::Session>, Response> {
    api_authorized(state, headers)?;
    let key = api_session_key(session_id, tab_id)?;
    state
        .sessions
        .get(&key)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "not_found", "Session not found."))
}

async fn api_output(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((session_id, tab_id)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let session = match api_session(&state, &headers, &session_id, &tab_id) {
        Ok(session) => session,
        Err(response) => return response,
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
    let session = match api_session(&state, &headers, &session_id, &tab_id) {
        Ok(session) => session,
        Err(response) => return response,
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
    let session = match api_session(&state, &headers, &session_id, &tab_id) {
        Ok(session) => session,
        Err(response) => return response,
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
            HeaderValue::from_str(mime.as_ref()).expect("MIME types are valid header values"),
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
#[allow(unused_variables)]
#[cfg(feature = "ldap")]
fn audit_input(state: &AppState, key: &SessionKey, bytes: &[u8], sensitive: bool) {
    let Some(audit) = &state.audit else {
        return;
    };
    let Some(session) = state.sessions.get(key) else {
        return;
    };
    audit.observe_input(
        crate::audit::TerminalMeta {
            owner: &session.owner,
            session_id: &key.session_id,
            tab_id: &key.tab_id,
            host: &session.host,
            port: session.port,
            username: &session.username,
        },
        bytes,
        sensitive,
    );
}

#[cfg(feature = "ldap")]
async fn forward_admin_events(
    mut events: tokio::sync::broadcast::Receiver<Value>,
    mut emit: impl FnMut(&Value) -> bool,
) {
    while let Ok(event) = events.recv().await {
        if !emit(&event) {
            break;
        }
    }
}

#[cfg(feature = "ldap")]
async fn forward_admin_events_to_socket(
    socket: SocketRef,
    events: tokio::sync::broadcast::Receiver<Value>,
) {
    forward_admin_events(events, |event| socket.emit("admin:event", event).is_ok()).await;
}

fn socket_actor(socket: &SocketRef) -> Result<String, ()> {
    #[cfg(feature = "ldap")]
    {
        let user = socket.req_parts().extensions.get::<AuthUser>();
        let admin = socket.req_parts().extensions.get::<AdminState>();
        if let Some(user) = user {
            if admin.is_some_and(|admin| admin.is_user_revoked(&user.username)) {
                let _ = socket.clone().disconnect();
                return Err(());
            }
            return Ok(user.username.clone());
        }
    }
    #[cfg(not(feature = "ldap"))]
    let _ = socket;
    Ok(String::new())
}

fn socket_owns_session(state: &AppState, socket: &SocketRef, key: &SessionKey) -> bool {
    let Ok(actor) = socket_actor(socket) else {
        return false;
    };
    state
        .sessions
        .owner(key)
        .is_none_or(|owner| owner_matches(&owner, &actor))
}

pub fn on_connect(socket: SocketRef, state: AppState) {
    let sid = socket.id.to_string();
    let Ok(actor) = socket_actor(&socket) else {
        tracing::info!(sid, "rejected disabled user socket");
        return;
    };
    state
        .sockets
        .insert(sid.clone(), (actor.to_ascii_lowercase(), socket.clone()));
    tracing::info!(sid, "client connected");

    socket.on("session:register", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let tab_id = as_str(data.get("tab_id"), "");
            let Some(key) = parse_key(session_id, tab_id) else {
                return;
            };
            if !socket_owns_session(&state, &socket, &key) {
                let _ = socket.emit(
                    "session:restored",
                    &json!({"tab_id": tab_id, "status": "dead"}),
                );
                return;
            }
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
            let Ok(owner) = socket_actor(&socket) else {
                emit_ssh_error(
                    &socket,
                    tab_id,
                    &SshFailure::new("account_disabled", "Account has been disabled."),
                );
                return;
            };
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
                owner,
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
        async move |socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let tab_id = as_str(data.get("tab_id"), "");
            let Some(key) = parse_key(session_id, tab_id) else {
                return;
            };
            if !socket_owns_session(&state, &socket, &key) {
                return;
            }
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
            let _sensitive = data
                .get("sensitive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            #[cfg(feature = "ldap")]
            audit_input(&state, &key, &bytes, _sensitive);
            state.sessions.input(&key, bytes).await;
        }
    });

    socket.on("ssh:interrupt", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let tab_id = as_str(data.get("tab_id"), "");
            if let Some(key) = parse_key(session_id, tab_id)
                && socket_owns_session(&state, &socket, &key)
            {
                state.sessions.interrupt(&key).await;
            }
        }
    });

    socket.on("terminal:resize", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let tab_id = as_str(data.get("tab_id"), "");
            let Some(key) = parse_key(session_id, tab_id) else {
                return;
            };
            if !socket_owns_session(&state, &socket, &key) {
                return;
            }
            let cols = as_u64(data.get("cols"), 80).min(1000) as u32;
            let rows = as_u64(data.get("rows"), 24).min(1000) as u32;
            state.sessions.resize(&key, cols, rows).await;
        }
    });

    socket.on("ssh:disconnect", {
        let state = state.clone();
        async move |socket: SocketRef, Data::<Value>(data)| {
            let session_id = as_str(data.get("session_id"), "");
            let tab_id = as_str(data.get("tab_id"), "");
            if let Some(key) = parse_key(session_id, tab_id)
                && socket_owns_session(&state, &socket, &key)
            {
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
            let source_key = SessionKey::new(session_id, source_tab_id);
            if !socket_owns_session(&state, &socket, &source_key) {
                emit_ssh_error(
                    &socket,
                    new_tab_id,
                    &SshFailure::new("session_owner_mismatch", "Session is not available."),
                );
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
            let Ok(actor) = socket_actor(&socket) else {
                let _ = socket.emit(
                    "sftp:open:result",
                    &json!({"tab_id": tab_id, "ok": false, "code": "account_disabled"}),
                );
                return;
            };
            let source_key = SessionKey::new(session_id, source_tab_id);
            let Some(session) = state.sessions.get(&source_key) else {
                let _ = socket.emit(
                    "sftp:open:result",
                    &json!({"tab_id": tab_id, "ok": false, "code": "CONNECTION_CLOSED"}),
                );
                return;
            };
            if !owner_matches(&session.owner, &actor) {
                let _ = socket.emit(
                    "sftp:open:result",
                    &json!({"tab_id": tab_id, "ok": false, "code": "PERMISSION_DENIED"}),
                );
                return;
            }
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
                    #[cfg(feature = "ldap")]
                    audit_sftp(
                        &state,
                        &_tab.session_id,
                        &_tab.source_tab_id,
                        "download",
                        &download.path,
                        download.size,
                        "",
                    );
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
                    Ok(resolved) => {
                        #[cfg(feature = "ldap")]
                        audit_sftp(
                            &state,
                            &_tab.session_id,
                            &_tab.source_tab_id,
                            "delete",
                            &resolved,
                            0,
                            "",
                        );
                        results.push(json!({"ok": true, "path": resolved}));
                    }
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
                    #[cfg(feature = "ldap")]
                    audit_sftp(&state, &_tab.session_id, &_tab.source_tab_id, "rename", &old_path, 0, &new_path);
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
                    #[cfg(feature = "ldap")]
                    audit_sftp(
                        &state,
                        &_tab.session_id,
                        &_tab.source_tab_id,
                        "mkdir",
                        &path,
                        0,
                        "",
                    );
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
            let Ok(actor) = socket_actor(&socket) else {
                emit_sftp_error(
                    &socket,
                    tab_id,
                    &SftpError::new("PERMISSION_DENIED", "Account has been disabled."),
                    Some("mkdir"),
                );
                return;
            };
            let Some(_tab) = state.sftp.get_checked(tab_id, session_id) else {
                emit_sftp_error(&socket, tab_id, &SftpError::connection_closed(), Some("mkdir"));
                return;
            };
            if state
                .sessions
                .owner(&SessionKey::new(&_tab.session_id, &_tab.source_tab_id))
                .is_some_and(|owner| !owner_matches(&owner, &actor))
            {
                emit_sftp_error(
                    &socket,
                    tab_id,
                    &SftpError::new("PERMISSION_DENIED", "Not session owner."),
                    Some("mkdir"),
                );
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
            if paths.is_empty() {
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
                    #[cfg(feature = "ldap")]
                    for path in &created {
                        audit_sftp(&state, &_tab.session_id, &_tab.source_tab_id, "mkdir", path, 0, "");
                    }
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
                    #[cfg(feature = "ldap")]
                    audit_sftp(&state, &_tab.session_id, &_tab.source_tab_id, "chmod", &path, 0, &format!("mode={mode:o}"));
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
                    #[cfg(feature = "ldap")]
                    audit_sftp(&state, &_tab.session_id, &_tab.source_tab_id, "chown", &path, 0, &format!("uid={uid} gid={gid}"));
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
                && let Ok(actor) = socket_actor(&socket)
                && let Some(tab) = state.sftp.get_checked(tab_id, session_id)
                && state
                    .sessions
                    .owner(&SessionKey::new(&tab.session_id, &tab.source_tab_id))
                    .is_none_or(|owner| owner_matches(&owner, &actor))
            {
                state.sftp.close_tab(tab_id).await;
            }
            let _ = socket.emit("sftp:close:result", &json!({"tab_id": tab_id, "ok": true}));
        }
    });

    socket.on("admin:subscribe", {
        #[cfg(feature = "ldap")]
        let state = state.clone();
        async move |_socket: SocketRef, ack: AckSender| {
            #[cfg(feature = "ldap")]
            {
                let admin = _socket.req_parts().extensions.get::<AdminState>().cloned();
                let user = _socket.req_parts().extensions.get::<AuthUser>().cloned();
                if let (Some(admin), Some(user)) = (admin, user)
                    && admin.is_admin(&user.username)
                {
                    let events = admin.subscribe();
                    let _ = ack.send(&json!({"ok": true}));
                    let handle =
                        tokio::spawn(forward_admin_events_to_socket(_socket.clone(), events))
                            .abort_handle();
                    if let Some(previous) = state.admin_tasks.insert(_socket.id.to_string(), handle)
                    {
                        previous.abort();
                    }
                    return;
                }
            }
            let _ = ack.send(&json!({"ok": false, "code": "admin_required"}));
        }
    });
    socket.on("admin:unsubscribe", {
        #[cfg(feature = "ldap")]
        let state = state.clone();
        async move |_socket: SocketRef, ack: AckSender| {
            #[cfg(feature = "ldap")]
            if let Some((_, handle)) = state.admin_tasks.remove(&_socket.id.to_string()) {
                handle.abort();
            }
            let _ = ack.send(&json!({"ok": true}));
        }
    });

    socket.on_disconnect(async move |socket: SocketRef| {
        let sid = socket.id.to_string();
        state.sockets.remove(&sid);
        #[cfg(feature = "ldap")]
        if let Some((_, handle)) = state.admin_tasks.remove(&sid) {
            handle.abort();
        }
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
    let Ok(actor) = socket_actor(socket) else {
        emit_sftp_error(
            socket,
            tab_id,
            &SftpError::new("PERMISSION_DENIED", "Account has been disabled."),
            operation,
        );
        return None;
    };
    let Some(tab) = state.sftp.get_checked(tab_id, session_id) else {
        emit_sftp_error(socket, tab_id, &SftpError::connection_closed(), operation);
        return None;
    };
    let source_key = SessionKey::new(&tab.session_id, &tab.source_tab_id);
    if state
        .sessions
        .owner(&source_key)
        .is_some_and(|owner| !owner_matches(&owner, &actor))
    {
        emit_sftp_error(
            socket,
            tab_id,
            &SftpError::new("PERMISSION_DENIED", "Not session owner."),
            operation,
        );
        return None;
    }
    Some((session_id.to_string(), tab_id.to_string(), tab))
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
#[path = "tests/web_tests.rs"]
mod tests;
