//! Resumable chunked uploads over SFTP.
//!
//! Wire protocol (compatible with the existing browser client):
//!
//! * `POST /_upload/init`            -> `{upload_id, chunk_size, concurrency, size, expires_at}`
//! * `PUT  /_upload/{id}?offset=N`   raw body -> `{received, ranges, next_offset, ...}`
//! * `GET  /_upload/{id}`            -> status
//! * `POST /_upload/{id}/complete`   -> `{path, size}`
//! * `DELETE /_upload/{id}`          -> `{ok: true}`
//!
//! Committed *byte ranges* are tracked, not chunk indices: the browser may
//! retry a window from any offset after a proxy drops the response, and a
//! duplicate write simply overwrites the same staging bytes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use dashmap::DashMap;
use russh_sftp::client::SftpSession;
use russh_sftp::client::fs::File;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

use crate::config::Config;
use crate::error::SftpError;
use crate::sftp::SftpManager;
use crate::util::{basename, dirname, join, random_hex_32, valid_id};

#[derive(Debug, Default, Clone)]
pub struct RangeTracker {
    spans: Vec<(u64, u64)>,
}

impl RangeTracker {
    pub fn add(&mut self, start: u64, end: u64) {
        if end <= start {
            return;
        }
        let (mut lo, mut hi) = (start, end);
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(self.spans.len() + 1);
        let mut placed = false;
        for (span_start, span_end) in self.spans.drain(..) {
            if span_end < lo {
                merged.push((span_start, span_end));
            } else if span_start > hi {
                if !placed {
                    merged.push((lo, hi));
                    placed = true;
                }
                merged.push((span_start, span_end));
            } else {
                lo = lo.min(span_start);
                hi = hi.max(span_end);
            }
        }
        if !placed {
            merged.push((lo, hi));
        }
        self.spans = merged;
    }

    pub fn total(&self) -> u64 {
        self.spans.iter().map(|(start, end)| end - start).sum()
    }

    pub fn covers(&self, size: u64) -> bool {
        if size == 0 {
            return self.spans.is_empty();
        }
        self.spans == vec![(0, size)]
    }

    pub fn missing(&self, size: u64) -> Vec<(u64, u64)> {
        let mut gaps = Vec::new();
        let mut cursor = 0;
        for (start, end) in &self.spans {
            if *start > cursor {
                gaps.push((cursor, (*start).min(size)));
            }
            cursor = cursor.max(*end);
        }
        if cursor < size {
            gaps.push((cursor, size));
        }
        gaps
    }

    pub fn to_json(&self) -> Vec<(u64, u64)> {
        self.spans.clone()
    }
}

pub struct UploadSession {
    pub id: String,
    pub remote_session_id: String,
    pub tab_id: String,
    pub resolved: String,
    pub size: u64,
    pub directory: String,
    pub filename: String,
    pub staging: String,
    pub destination: String,
    client: Arc<SftpSession>,
    file: Mutex<Option<File>>,
    ranges: Mutex<RangeTracker>,
    _permit: OwnedSemaphorePermit,
    closing: AtomicBool,
    last_touch: AtomicU64,
    expires_at: AtomicU64,
}

pub struct UploadStore {
    config: Arc<Config>,
    sftp: Arc<SftpManager>,
    sessions: DashMap<String, Arc<UploadSession>>,
    permits: Arc<Semaphore>,
}

#[derive(Deserialize)]
struct InitBody {
    filename: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    dir: String,
}

#[derive(Serialize)]
struct InitResponse {
    upload_id: String,
    chunk_size: u64,
    concurrency: usize,
    size: u64,
    expires_at: u64,
}

#[derive(Serialize)]
struct StatusResponse {
    size: u64,
    chunk_size: u64,
    concurrency: usize,
    ranges: Vec<(u64, u64)>,
    received: u64,
    next_offset: u64,
    expires_at: u64,
}

impl UploadStore {
    pub fn new(config: Arc<Config>, sftp: Arc<SftpManager>) -> Arc<Self> {
        let permits = Arc::new(Semaphore::new(config.upload_max_sessions));
        Arc::new(Self {
            config,
            sftp,
            sessions: DashMap::new(),
            permits,
        })
    }

    pub fn active_count(&self) -> usize {
        self.sessions.len()
    }

    fn status_payload(
        &self,
        session: &UploadSession,
        ranges: &RangeTracker,
        next_offset: u64,
    ) -> StatusResponse {
        StatusResponse {
            size: session.size,
            chunk_size: self.config.upload_chunk_bytes,
            concurrency: self.config.upload_concurrency,
            ranges: ranges.to_json(),
            received: ranges.total(),
            next_offset,
            expires_at: session.expires_at.load(Ordering::Relaxed),
        }
    }

    pub(crate) async fn init(
        &self,
        Query(params): Query<std::collections::HashMap<String, String>>,
        Json(body): Json<Value>,
    ) -> Response {
        let session_id = params.get("session_id").cloned().unwrap_or_default();
        let tab_id = params.get("tab_id").cloned().unwrap_or_default();
        if !valid_id(&session_id) || !valid_id(&tab_id) {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Missing or invalid tab.",
            );
        }
        let body: InitBody = match serde_json::from_value(body) {
            Ok(body) => body,
            Err(_) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Invalid upload request.",
                );
            }
        };
        let filename = sanitize_filename(&body.filename);
        if filename.is_empty() {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_filename",
                "The file name is not valid.",
            );
        }
        if body.size > self.config.max_upload_bytes {
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                "Upload exceeds size limit.",
            );
        }
        let permit = match self.permits.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                return error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "too_many_uploads",
                    "Too many concurrent uploads.",
                );
            }
        };
        let dir = percent_encoding::percent_decode_str(&body.dir)
            .decode_utf8()
            .map(|value| value.into_owned())
            .unwrap_or(body.dir);
        let upload_id = random_hex_32();
        let resolved = {
            let tab = match self.sftp.get_checked(&tab_id, &session_id) {
                Some(tab) => tab,
                None => {
                    return error(
                        StatusCode::BAD_GATEWAY,
                        "CONNECTION_CLOSED",
                        "SSH connection lost. Reconnect to continue.",
                    );
                }
            };
            tab.resolve(&join(&dir, &filename))
        };
        let directory = dirname(&resolved);
        let filename = basename(&resolved);
        let (client, file, staging, destination) = match self
            .sftp
            .open_upload_handle(&tab_id, &session_id, &directory, &filename, &upload_id)
            .await
        {
            Ok(value) => value,
            Err(err) => return sftp_error(err),
        };
        let now = unix_now();
        let ttl = self.config.upload_session_ttl.as_secs();
        let session = Arc::new(UploadSession {
            id: upload_id.clone(),
            remote_session_id: session_id,
            tab_id,
            resolved: resolved.clone(),
            size: body.size,
            directory,
            filename,
            staging,
            destination,
            client,
            file: Mutex::new(Some(file)),
            ranges: Mutex::new(RangeTracker::default()),
            _permit: permit,
            closing: AtomicBool::new(false),
            last_touch: AtomicU64::new(now),
            expires_at: AtomicU64::new(now + ttl),
        });
        self.sessions.insert(upload_id.clone(), session);
        Json(InitResponse {
            upload_id,
            chunk_size: self.config.upload_chunk_bytes,
            concurrency: self.config.upload_concurrency,
            size: body.size,
            expires_at: now + ttl,
        })
        .into_response()
    }

    pub(crate) async fn status(
        &self,
        Path(id): Path<String>,
        Query(params): Query<std::collections::HashMap<String, String>>,
    ) -> Response {
        let Some(session) = self.lookup(&id, &params) else {
            return error(
                StatusCode::NOT_FOUND,
                "upload_not_found",
                "Upload session not found.",
            );
        };
        let ranges = session.ranges.lock().await.clone();
        Json(self.status_payload(&session, &ranges, 0)).into_response()
    }

    pub(crate) async fn put(
        &self,
        Path(id): Path<String>,
        Query(params): Query<std::collections::HashMap<String, String>>,
        body: Body,
    ) -> Response {
        let Some(session) = self.lookup(&id, &params) else {
            return error(
                StatusCode::NOT_FOUND,
                "upload_not_found",
                "Upload session not found.",
            );
        };
        if session.closing.load(Ordering::Acquire) {
            return error(
                StatusCode::CONFLICT,
                "upload_closing",
                "Upload session is closing.",
            );
        }
        let offset: u64 = params
            .get("offset")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        if offset > session.size {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_offset",
                "offset out of range",
            );
        }
        let mut written = 0u64;
        let remaining = session.size - offset;
        let mut stream = body.into_data_stream();
        use futures_util::StreamExt as _;
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(err) => {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        format!("Upload body failed: {err}"),
                    );
                }
            };
            if written + chunk.len() as u64 > remaining {
                return error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "too_large",
                    "Chunk exceeds remaining upload size",
                );
            }
            let mut guard = session.file.lock().await;
            let Some(file) = guard.as_mut() else {
                return error(
                    StatusCode::CONFLICT,
                    "upload_closing",
                    "Upload session is closing.",
                );
            };
            // Seeking to an absolute position is local and cannot fail.
            let _ = file.seek(std::io::SeekFrom::Start(offset + written)).await;
            if let Err(err) = file.write_all(&chunk).await {
                return sftp_error(SftpError::failed(format!("Upload write failed: {err}")));
            }
            if let Err(err) = file.flush().await {
                return sftp_error(SftpError::failed(format!("Upload write failed: {err}")));
            }
            written += chunk.len() as u64;
        }

        let mut ranges = session.ranges.lock().await;
        ranges.add(offset, offset + written);
        let total = ranges.total();
        let now = unix_now();
        session.last_touch.store(now, Ordering::Relaxed);
        session.expires_at.store(
            now + self.config.upload_session_ttl.as_secs(),
            Ordering::Relaxed,
        );
        let payload = self.status_payload(&session, &ranges, offset + written);
        Json(json!({
            "size": payload.size,
            "chunk_size": payload.chunk_size,
            "concurrency": payload.concurrency,
            "ranges": payload.ranges,
            "received": written,
            "total_received": total,
            "next_offset": payload.next_offset,
            "expires_at": payload.expires_at,
        }))
        .into_response()
    }

    pub(crate) async fn complete(
        &self,
        Path(id): Path<String>,
        Query(params): Query<std::collections::HashMap<String, String>>,
    ) -> Response {
        let Some(session) = self.lookup(&id, &params) else {
            return error(
                StatusCode::NOT_FOUND,
                "upload_not_found",
                "Upload session not found.",
            );
        };
        if session.closing.swap(true, Ordering::AcqRel) {
            return error(
                StatusCode::CONFLICT,
                "upload_closing",
                "Upload session is closing.",
            );
        }
        let ranges = session.ranges.lock().await.clone();
        if !ranges.covers(session.size) {
            session.closing.store(false, Ordering::Release);
            return error(
                StatusCode::BAD_REQUEST,
                "upload_incomplete",
                format!(
                    "Upload incomplete, missing ranges: {:?}",
                    ranges.missing(session.size)
                ),
            );
        }
        let mut guard = session.file.lock().await;
        let Some(mut file) = guard.take() else {
            session.closing.store(false, Ordering::Release);
            return error(
                StatusCode::CONFLICT,
                "upload_closing",
                "Upload session is closing.",
            );
        };
        if let Err(err) = file.sync_all().await {
            *guard = Some(file);
            session.closing.store(false, Ordering::Release);
            return sftp_error(SftpError::failed(format!("Upload finalize failed: {err}")));
        }
        let _ = file.shutdown().await;
        drop(file);
        drop(guard);

        if let Err(err) = publish(&session).await {
            self.abort_session(&session).await;
            self.sessions.remove(&id);
            return sftp_error(err);
        }
        self.sessions.remove(&id);
        let _ = session.client.close().await;
        let resolved = session.resolved.clone();
        let size = session.size;
        Json(json!({"path": resolved, "size": size})).into_response()
    }

    pub(crate) async fn cancel(
        &self,
        Path(id): Path<String>,
        Query(params): Query<std::collections::HashMap<String, String>>,
    ) -> Response {
        let Some((_, session)) = self.sessions.remove(&id) else {
            return error(
                StatusCode::NOT_FOUND,
                "upload_not_found",
                "Upload session not found.",
            );
        };
        if !params_match(&session, &params) {
            self.sessions.insert(id, session);
            return error(
                StatusCode::FORBIDDEN,
                "session_owner_mismatch",
                "Not session owner.",
            );
        }
        self.abort_session(&session).await;
        Json(json!({"ok": true})).into_response()
    }

    fn lookup(
        &self,
        id: &str,
        params: &std::collections::HashMap<String, String>,
    ) -> Option<Arc<UploadSession>> {
        let session = self.sessions.get(id).map(|entry| entry.clone())?;
        if params_match(&session, params) {
            Some(session)
        } else {
            None
        }
    }

    async fn abort_session(&self, session: &UploadSession) {
        session.closing.store(true, Ordering::Release);
        if let Some(mut file) = session.file.lock().await.take() {
            let _ = file.shutdown().await;
            drop(file);
        }
        let _ = session.client.remove_file(&session.staging).await;
        let _ = session.client.close().await;
    }

    pub async fn sweep(&self) -> usize {
        let now = unix_now();
        let expired: Vec<String> = self
            .sessions
            .iter()
            .filter(|entry| entry.value().expires_at.load(Ordering::Relaxed) <= now)
            .map(|entry| entry.key().clone())
            .collect();
        let count = expired.len();
        for id in expired {
            if let Some((_, session)) = self.sessions.remove(&id) {
                self.abort_session(&session).await;
            }
        }
        count
    }

    pub async fn shutdown(&self) {
        let ids: Vec<String> = self
            .sessions
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        for id in ids {
            if let Some((_, session)) = self.sessions.remove(&id) {
                self.abort_session(&session).await;
            }
        }
    }

    pub async fn maintenance(self: Arc<Self>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        let mut interval = tokio::time::interval(self.config.upload_sweep_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = interval.tick() => {
                    let reclaimed = self.sweep().await;
                    if reclaimed > 0 {
                        tracing::info!(count = reclaimed, "reclaimed stale upload sessions");
                    }
                }
            }
        }
    }
}

async fn publish(session: &UploadSession) -> Result<(), SftpError> {
    let client = &session.client;
    match client
        .posix_rename(&session.staging, &session.destination)
        .await
    {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(err) => {
            // Some servers reject a rename when the destination exists even
            // with the extension advertised; fall through to the backup path.
            tracing::debug!(error = %err, "posix rename failed; trying portable rename");
        }
    }
    if let Ok(meta) = client.metadata(&session.destination).await
        && meta.is_dir()
    {
        return Err(SftpError::new(
            "INVALID_DESTINATION",
            "A directory already exists at the upload destination.",
        ));
    }
    if client
        .rename(&session.staging, &session.destination)
        .await
        .is_ok()
    {
        return Ok(());
    }
    let backup = join(
        &session.directory,
        &format!(".{}.replaced.upload-part-{}", session.filename, session.id),
    );
    let saved = match client.rename(&session.destination, &backup).await {
        Ok(()) => true,
        Err(_) => false,
    };
    if let Err(err) = client.rename(&session.staging, &session.destination).await {
        if saved {
            let _ = client.rename(&backup, &session.destination).await;
        }
        return Err(SftpError::failed(format!("Upload finalize failed: {err}")));
    }
    if saved {
        let _ = client.remove_file(&backup).await;
    }
    Ok(())
}

fn params_match(
    session: &UploadSession,
    params: &std::collections::HashMap<String, String>,
) -> bool {
    match (params.get("session_id"), params.get("tab_id")) {
        (Some(session_id), Some(tab_id)) => {
            session.remote_session_id == *session_id && session.tab_id == *tab_id
        }
        _ => false,
    }
}

fn sanitize_filename(raw: &str) -> String {
    let name = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    if name.is_empty() || name == "." || name == ".." {
        return String::new();
    }
    name.to_string()
}

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({"ok": false, "code": code, "message": message.into()})),
    )
        .into_response()
}

fn sftp_error(err: SftpError) -> Response {
    (
        err.status(),
        Json(json!({"ok": false, "code": err.code, "message": err.message})),
    )
        .into_response()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn ranges_merge_and_report_holes() {
        let mut ranges = RangeTracker::default();
        ranges.add(10, 20);
        ranges.add(0, 10);
        assert_eq!(ranges.to_json(), vec![(0, 20)]);
        assert!(ranges.covers(20));
        ranges.add(30, 40);
        assert_eq!(ranges.missing(40), vec![(20, 30)]);
        assert_eq!(ranges.total(), 30);
        assert!(!ranges.covers(40));
    }

    #[test]
    fn empty_ranges_are_ignored() {
        let mut ranges = RangeTracker::default();
        ranges.add(5, 5);
        ranges.add(10, 9);
        assert_eq!(ranges.total(), 0);
        assert_eq!(ranges.to_json(), Vec::<(u64, u64)>::new());
    }

    #[test]
    fn empty_upload_is_complete() {
        let ranges = RangeTracker::default();
        assert!(ranges.covers(0));
        assert!(
            !RangeTracker {
                spans: vec![(0, 0)]
            }
            .covers(1)
        );
    }

    #[test]
    fn overlapping_writes_do_not_double_count() {
        let mut ranges = RangeTracker::default();
        ranges.add(0, 100);
        ranges.add(20, 30);
        ranges.add(90, 120);
        assert_eq!(ranges.total(), 120);
        assert_eq!(ranges.to_json(), vec![(0, 120)]);
    }

    #[test]
    fn filenames_cannot_escape_their_directory() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename(".."), "");
        assert_eq!(sanitize_filename("normal.txt"), "normal.txt");
        assert_eq!(sanitize_filename(""), "");
        assert_eq!(sanitize_filename("."), "");
        assert_eq!(sanitize_filename("a\\b.txt"), "b.txt");
    }

    fn store(max_sessions: usize) -> (Arc<UploadStore>, Arc<Config>) {
        let config = Config {
            upload_max_sessions: max_sessions,
            max_upload_bytes: 10,
            ..Config::default()
        };
        let config = Arc::new(config);
        let sftp = SftpManager::new(config.clone());
        (UploadStore::new(config.clone(), sftp), config)
    }

    #[tokio::test]
    async fn init_rejects_invalid_requests() {
        let (uploads, _config) = store(2);
        let response = uploads
            .init(Query(std::collections::HashMap::new()), Json(json!({})))
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let mut params = std::collections::HashMap::new();
        params.insert("session_id".to_string(), "abc".to_string());
        params.insert("tab_id".to_string(), "api".to_string());
        let response = uploads
            .init(Query(params.clone()), Json(json!({"filename": 1})))
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = uploads
            .init(
                Query(params.clone()),
                Json(json!({"filename": "..", "size": 1, "dir": "/"})),
            )
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = uploads
            .init(
                Query(params.clone()),
                Json(json!({"filename": "a.txt", "size": 11, "dir": "/"})),
            )
            .await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let response = uploads
            .init(
                Query(params),
                Json(json!({"filename": "a.txt", "size": 1, "dir": "/"})),
            )
            .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);

        let (zero, _config) = store(0);
        let mut params = std::collections::HashMap::new();
        params.insert("session_id".to_string(), "abc".to_string());
        params.insert("tab_id".to_string(), "api".to_string());
        let response = zero
            .init(
                Query(params),
                Json(json!({"filename": "a.txt", "size": 1, "dir": "/"})),
            )
            .await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn missing_uploads_return_not_found() {
        let (uploads, _config) = store(2);
        let id = "missing".to_string();
        let query = Query(std::collections::HashMap::new());
        assert_eq!(
            uploads
                .status(Path(id.clone()), query.clone())
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            uploads
                .put(Path(id.clone()), query.clone(), Body::empty())
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            uploads
                .complete(Path(id.clone()), query.clone())
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            uploads.cancel(Path(id), query).await.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(uploads.sweep().await, 0);
        uploads.shutdown().await;
    }

    #[tokio::test]
    async fn maintenance_stops_on_shutdown() {
        let (uploads, _config) = store(1);
        let (tx, rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(uploads.maintenance(rx));
        tx.send(true).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn helper_errors_keep_stable_codes() {
        assert_eq!(
            error(StatusCode::BAD_REQUEST, "x", "y").status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            sftp_error(SftpError::not_found("/x")).status(),
            StatusCode::NOT_FOUND
        );
        assert!(unix_now() > 0);
    }
}
