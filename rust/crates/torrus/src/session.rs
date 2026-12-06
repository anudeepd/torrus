//! SSH session registry.
//!
//! One [`Session`] is one interactive shell channel. It owns:
//!
//! * a bounded replay buffer (last N bytes of output),
//! * a bounded input channel (backpressure to the browser),
//! * a priority control channel (Ctrl+C jumps ordinary input),
//! * the currently attached Socket.IO socket.
//!
//! Dropping the browser socket does not drop the SSH session: a reconnecting
//! tab re-registers and receives exactly the bytes it missed. An idle session
//! costs a parked async task instead of a worker thread.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU16;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use bytes::Bytes;
use dashmap::DashMap;
use parking_lot::{Mutex as SyncMutex, RwLock};
use russh::client::{self, Handle};
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::AgentClient;
use russh::keys::{
    Algorithm, PrivateKeyWithHashAlg, PublicKey, load_openssh_certificate, load_secret_key,
};
use russh::{ChannelMsg, ChannelReadHalf, ChannelWriteHalf};
use serde::{Deserialize, Serialize};
use socketioxide::extract::SocketRef;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, broadcast, mpsc, oneshot};
use tokio::task::AbortHandle;

use crate::config::{Config, TmuxMode};
use crate::error::{SshFailure, map_ssh_error};
use crate::hostkeys::{HostKeyStore, VerifyOutcome};
use crate::netcheck::resolve_target;
use crate::output::{OutputRing, sanitize_replay};
use crate::sftp::SftpManager;
use crate::ssh_config;
use crate::util::{random_token, valid_id};
use zeroize::Zeroizing;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionKey {
    pub session_id: String,
    pub tab_id: String,
}

impl SessionKey {
    pub fn new(session_id: impl Into<String>, tab_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            tab_id: tab_id.into(),
        }
    }
}

impl std::fmt::Display for SessionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.session_id, self.tab_id)
    }
}

#[derive(Clone)]
pub struct ConnectRequest {
    pub key: SessionKey,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Zeroizing<String>,
    pub cols: u32,
    pub rows: u32,
    pub capture: bool,
}

impl std::fmt::Debug for ConnectRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectRequest")
            .field("key", &self.key)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .finish()
    }
}

pub struct Session {
    pub key: SessionKey,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub stream_id: String,
    pub generation: u64,
    pub created_at: SystemTime,
    pub is_root: bool,
    pub cols: AtomicU32,
    pub rows: AtomicU32,
    last_activity: AtomicU64,
    closed: AtomicBool,
    handle: Arc<Handle<ClientHandler>>,
    writer: ChannelWriteHalf<client::Msg>,
    output: SyncMutex<OutputRing>,
    input_tx: mpsc::Sender<Bytes>,
    control_tx: mpsc::Sender<ControlRequest>,
    attached: RwLock<HashMap<String, SocketRef>>,
    reader_abort: std::sync::OnceLock<AbortHandle>,
    writer_abort: std::sync::OnceLock<AbortHandle>,
    capture: Option<SyncMutex<vt100::Parser>>,
    closed_notify: Notify,
    _permit: OwnedSemaphorePermit,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaptureSnapshot {
    pub text: String,
    pub rows: u16,
    pub cols: u16,
    pub cursor_row: u16,
    pub cursor_col: u16,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionEvent {
    pub kind: &'static str,
    pub session_id: String,
    pub tab_id: String,
    pub stream_id: String,
    pub at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSession {
    session_id: String,
    tab_id: String,
    host: String,
    port: u16,
    username: String,
    cols: u32,
    rows: u32,
    capture: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub tab_id: String,
    pub stream_id: String,
    pub generation: u64,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub rows: u32,
    pub cols: u32,
    pub attached: usize,
    pub closed: bool,
    pub idle_seconds: u64,
    pub capture: bool,
}

pub struct ControlRequest {
    data: Bytes,
    reply: oneshot::Sender<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptResult {
    Sent,
    Queued,
    Unknown,
}

#[derive(Serialize)]
struct OutputPayload<'a> {
    tab_id: &'a str,
    data: Bytes,
    offset: u64,
    stream: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reset: Option<bool>,
}

#[derive(Serialize)]
struct ClosedPayload<'a> {
    tab_id: &'a str,
    reason: &'a str,
}

impl Session {
    fn touch(&self) {
        self.last_activity.store(now_unix(), Ordering::Relaxed);
    }

    pub fn idle_for(&self) -> Duration {
        Duration::from_secs(now_unix().saturating_sub(self.last_activity.load(Ordering::Relaxed)))
    }

    pub fn is_alive(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && !self.handle.is_closed()
    }

    /// A clone of the SSH transport handle, for SFTP/upload channels.
    pub fn ssh_handle(&self) -> Arc<Handle<ClientHandler>> {
        self.handle.clone()
    }

    /// Open an additional channel on this session's SSH transport.
    pub async fn open_channel(&self) -> Result<russh::Channel<client::Msg>, russh::Error> {
        self.handle.channel_open_session().await
    }

    fn mark_closed(&self) -> bool {
        let was_open = !self.closed.swap(true, Ordering::AcqRel);
        if was_open {
            self.closed_notify.notify_waiters();
        }
        was_open
    }

    async fn publish(&self, data: Bytes) {
        if data.is_empty() {
            return;
        }
        self.touch();
        if let Some(capture) = &self.capture {
            capture.lock().process(&data);
        }
        let (offset, sockets) = {
            let mut output = self.output.lock();
            output.append(data.clone());
            (output.len(), self.snapshot_attachments())
        };
        for (sid, socket) in sockets {
            let payload = OutputPayload {
                tab_id: &self.key.tab_id,
                data: data.clone(),
                offset,
                stream: &self.stream_id,
                reset: None,
            };
            if socket.emit("ssh:output", &payload).is_err() {
                tracing::warn!(key = %self.key, sid, "socket output buffer full; forcing reconnect");
                let _ = socket.disconnect();
                self.detach(&sid);
            }
        }
    }

    fn snapshot_attachments(&self) -> Vec<(String, SocketRef)> {
        self.attached
            .read()
            .iter()
            .map(|(sid, socket)| (sid.clone(), socket.clone()))
            .collect()
    }

    pub fn detach(&self, sid: &str) {
        self.attached.write().remove(sid);
    }

    /// Re-attach a browser socket and replay output.
    ///
    /// Returns `resumed` when everything the browser already drew is still in
    /// the ring; otherwise the caller sends a reset snapshot.
    pub fn restore(
        &self,
        sid: &str,
        socket: &SocketRef,
        resume: Option<(&str, u64)>,
    ) -> (&'static str, bool) {
        if !self.is_alive() {
            return ("dead", false);
        }
        self.touch();
        self.attached
            .write()
            .insert(sid.to_string(), socket.clone());

        let (chunks, snapshot, total, reset) = {
            let output = self.output.lock();
            match resume {
                Some((stream, offset)) if stream == self.stream_id => {
                    match output.chunks_from(offset) {
                        Some(chunks) => (chunks, None, output.len(), None),
                        None => (
                            Vec::new(),
                            Some(sanitize_replay(&output.snapshot())),
                            output.len(),
                            Some(true),
                        ),
                    }
                }
                Some(_) => {
                    // The stream id belongs to a previous shell; the terminal
                    // must clear before the new session is painted.
                    (
                        Vec::new(),
                        Some(sanitize_replay(&output.snapshot())),
                        output.len(),
                        Some(true),
                    )
                }
                None => (
                    Vec::new(),
                    Some(sanitize_replay(&output.snapshot())),
                    output.len(),
                    None,
                ),
            }
        };

        if let Some(snapshot) = snapshot {
            // An empty snapshot still matters when the stream changed: the
            // browser needs the reset flag to clear its old terminal.
            if !snapshot.is_empty() || reset == Some(true) {
                let payload = OutputPayload {
                    tab_id: &self.key.tab_id,
                    data: snapshot,
                    offset: total,
                    stream: &self.stream_id,
                    reset,
                };
                let _ = socket.emit("ssh:output", &payload);
            }
        } else {
            for (offset, chunk) in chunks {
                if chunk.is_empty() {
                    continue;
                }
                let payload = OutputPayload {
                    tab_id: &self.key.tab_id,
                    data: chunk,
                    offset,
                    stream: &self.stream_id,
                    reset: None,
                };
                let _ = socket.emit("ssh:output", &payload);
            }
        }
        (
            if reset.is_none() && resume.is_some() {
                "resumed"
            } else {
                "active"
            },
            true,
        )
    }

    async fn force_redraw(&self) {
        let cols = self.cols.load(Ordering::Relaxed);
        let rows = self.rows.load(Ordering::Relaxed);
        let _ = self
            .writer
            .window_change(cols.saturating_add(1), rows, 0, 0)
            .await;
        let _ = self.writer.window_change(cols, rows, 0, 0).await;
    }

    pub async fn resize(&self, cols: u32, rows: u32) {
        let cols = cols.clamp(1, 1000);
        let rows = rows.clamp(1, 1000);
        self.cols.store(cols, Ordering::Relaxed);
        self.rows.store(rows, Ordering::Relaxed);
        if let Some(capture) = &self.capture {
            let rows = NonZeroU16::new(rows.min(u16::MAX as u32) as u16).unwrap_or(NonZeroU16::MIN);
            let cols = NonZeroU16::new(cols.min(u16::MAX as u32) as u16).unwrap_or(NonZeroU16::MIN);
            capture.lock().set_size(rows, cols);
        }
        if self.is_alive() {
            let _ = self.writer.window_change(cols, rows, 0, 0).await;
        }
    }

    pub fn capture_enabled(&self) -> bool {
        self.capture.is_some()
    }

    pub fn capture_snapshot(&self) -> Option<CaptureSnapshot> {
        let capture = self.capture.as_ref()?;
        let parser = capture.lock();
        let screen = parser.screen();
        let (rows, cols) = screen.size();
        let (cursor_row, cursor_col) = screen.cursor_position();
        Some(CaptureSnapshot {
            text: screen.contents(),
            rows: rows.get(),
            cols: cols.get(),
            cursor_row,
            cursor_col,
        })
    }

    /// Bytes the caller has not read yet. When the caller has fallen outside
    /// the replay window, `reset` is true and the returned bytes are a
    /// sanitized snapshot rather than a delta.
    pub fn output_since(&self, offset: u64) -> (u64, Bytes, bool) {
        let output = self.output.lock();
        if let Some(chunks) = output.chunks_from(offset) {
            let mut data = Vec::new();
            for (_, chunk) in chunks {
                data.extend_from_slice(&chunk);
            }
            (output.len(), Bytes::from(data), false)
        } else {
            (output.len(), sanitize_replay(&output.snapshot()), true)
        }
    }

    pub fn attached_count(&self) -> usize {
        self.attached.read().len()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub async fn wait_closed(&self, timeout: Duration) -> bool {
        // Register before the check: Notify does not retain a notification for
        // a waiter that arrives after the close, so the order matters.
        let notified = self.closed_notify.notified();
        if self.is_closed() {
            return true;
        }
        tokio::time::timeout(timeout, notified).await.is_ok() || self.is_closed()
    }

    pub fn info(&self) -> SessionInfo {
        SessionInfo {
            session_id: self.key.session_id.clone(),
            tab_id: self.key.tab_id.clone(),
            stream_id: self.stream_id.clone(),
            generation: self.generation,
            host: self.host.clone(),
            port: self.port,
            username: self.username.clone(),
            rows: self.rows.load(Ordering::Relaxed),
            cols: self.cols.load(Ordering::Relaxed),
            attached: self.attached_count(),
            closed: self.is_closed(),
            idle_seconds: self.idle_for().as_secs(),
            capture: self.capture.is_some(),
        }
    }

    /// Queue input with bounded backpressure. Chunks are `Bytes` slices of the
    /// original payload, so a large paste is copied at most once.
    pub async fn input(&self, data: Bytes, chunk_size: usize) -> bool {
        if !self.is_alive() || data.is_empty() {
            return self.is_alive();
        }
        self.touch();
        let chunk_size = chunk_size.max(1024);
        let mut offset = 0;
        while offset < data.len() {
            let end = (offset + chunk_size).min(data.len());
            if self.input_tx.send(data.slice(offset..end)).await.is_err() {
                return false;
            }
            offset = end;
        }
        true
    }

    pub async fn interrupt(&self) -> InterruptResult {
        if !self.is_alive() {
            return InterruptResult::Unknown;
        }
        let (reply, rx) = oneshot::channel();
        let request = ControlRequest {
            data: Bytes::from_static(b"\x03"),
            reply,
        };
        if self.control_tx.try_send(request).is_err() {
            return InterruptResult::Unknown;
        }
        match tokio::time::timeout(Duration::from_secs(3), rx).await {
            Ok(Ok(status)) => {
                if status == "sent" {
                    InterruptResult::Sent
                } else {
                    InterruptResult::Queued
                }
            }
            _ => InterruptResult::Queued,
        }
    }

    /// Mark the session closed and notify the attached browser.
    fn begin_close(&self, reason: &str) -> bool {
        if !self.mark_closed() {
            return false;
        }
        let attached = std::mem::take(&mut *self.attached.write());
        for (_sid, socket) in attached {
            let payload = ClosedPayload {
                tab_id: &self.key.tab_id,
                reason,
            };
            let _ = socket.emit("ssh:closed", &payload);
        }
        if let Some(abort) = self.writer_abort.get() {
            abort.abort();
        }
        true
    }

    fn abort_all(&self) {
        if let Some(abort) = self.reader_abort.get() {
            abort.abort();
        }
        if let Some(abort) = self.writer_abort.get() {
            abort.abort();
        }
    }
}

#[derive(Debug)]
enum HostKeyCheck {
    Outcome(VerifyOutcome),
    Error(String),
}

/// Per-connection russh handler. The only job is host-key verification.
pub struct ClientHandler {
    store: Arc<HostKeyStore>,
    host: String,
    port: u16,
    outcome: Arc<SyncMutex<Option<HostKeyCheck>>>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        match self
            .store
            .verify(&self.host, self.port, server_public_key)
            .await
        {
            Ok(outcome) => {
                let accept = matches!(
                    outcome,
                    VerifyOutcome::Accepted | VerifyOutcome::Recorded { .. }
                );
                *self.outcome.lock() = Some(HostKeyCheck::Outcome(outcome));
                Ok(accept)
            }
            Err(err) => {
                *self.outcome.lock() = Some(HostKeyCheck::Error(err.to_string()));
                Ok(false)
            }
        }
    }
}

struct PendingGuard<'a> {
    pending: &'a SyncMutex<HashSet<SessionKey>>,
    key: SessionKey,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.pending.lock().remove(&self.key);
    }
}

pub struct SessionManager {
    config: Arc<Config>,
    store: Arc<HostKeyStore>,
    sessions: DashMap<SessionKey, Arc<Session>>,
    pending: SyncMutex<HashSet<SessionKey>>,
    sid_map: DashMap<String, HashSet<SessionKey>>,
    generation: AtomicU64,
    sftp: std::sync::OnceLock<std::sync::Weak<SftpManager>>,
    permits: Arc<Semaphore>,
    events: broadcast::Sender<SessionEvent>,
    sessions_file: std::path::PathBuf,
    persisted: SyncMutex<HashMap<SessionKey, PersistedSession>>,
    persist_lock: tokio::sync::Mutex<()>,
    shutting_down: AtomicBool,
}

impl SessionManager {
    pub fn new(config: Arc<Config>, store: Arc<HostKeyStore>) -> Arc<Self> {
        let permits = Arc::new(Semaphore::new(config.max_sessions));
        let sessions_file = config.sessions_file.clone();
        let (events, _) = broadcast::channel(1024);
        Arc::new(Self {
            config,
            store,
            sessions: DashMap::new(),
            pending: SyncMutex::new(HashSet::new()),
            sid_map: DashMap::new(),
            generation: AtomicU64::new(1),
            sftp: std::sync::OnceLock::new(),
            permits,
            events,
            sessions_file,
            persisted: SyncMutex::new(HashMap::new()),
            persist_lock: tokio::sync::Mutex::new(()),
            shutting_down: AtomicBool::new(false),
        })
    }

    pub fn set_sftp_manager(&self, sftp: &Arc<SftpManager>) {
        let _ = self.sftp.set(Arc::downgrade(sftp));
    }

    pub fn active_count(&self) -> usize {
        self.sessions.len()
    }

    async fn persist_add(&self, descriptor: PersistedSession) {
        let key = SessionKey::new(descriptor.session_id.clone(), descriptor.tab_id.clone());
        let json = {
            let mut map = self.persisted.lock();
            map.insert(key, descriptor);
            match serde_json::to_vec_pretty(&map.values().collect::<Vec<_>>()) {
                Ok(json) => json,
                Err(err) => {
                    tracing::warn!(%err, "could not serialize persisted sessions");
                    return;
                }
            }
        };
        self.write_persisted(&json).await;
    }

    async fn persist_remove(&self, key: &SessionKey) {
        let json = {
            let mut map = self.persisted.lock();
            if map.remove(key).is_none() {
                return;
            }
            match serde_json::to_vec_pretty(&map.values().collect::<Vec<_>>()) {
                Ok(json) => json,
                Err(err) => {
                    tracing::warn!(%err, "could not serialize persisted sessions");
                    return;
                }
            }
        };
        self.write_persisted(&json).await;
    }

    async fn write_persisted(&self, json: &[u8]) {
        let _guard = self.persist_lock.lock().await;
        let path = &self.sessions_file;
        if let Some(parent) = path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let tmp = path.with_extension("tmp");
        if let Err(err) = tokio::fs::write(&tmp, json).await {
            tracing::warn!(path = %path.display(), %err, "could not write persisted sessions");
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).await;
        }
        if let Err(err) = tokio::fs::rename(&tmp, path).await {
            tracing::warn!(path = %path.display(), %err, "could not publish persisted sessions");
        }
    }

    /// Reconnect key/agent sessions that were live before this process started.
    /// Password sessions are deliberately not persisted: there is no safe place
    /// to keep a user's password, and tmux only preserves the remote shell.
    pub async fn restore_persisted(self: &Arc<Self>) {
        let bytes = match tokio::fs::read(&self.sessions_file).await {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(err) => {
                tracing::warn!(path = %self.sessions_file.display(), %err, "could not read persisted sessions");
                return;
            }
        };
        let sessions: Vec<PersistedSession> = match serde_json::from_slice(&bytes) {
            Ok(sessions) => sessions,
            Err(err) => {
                tracing::warn!(path = %self.sessions_file.display(), %err, "ignoring malformed persisted sessions");
                return;
            }
        };
        {
            let mut map = self.persisted.lock();
            for session in &sessions {
                map.insert(
                    SessionKey::new(&session.session_id, &session.tab_id),
                    session.clone(),
                );
            }
        }
        for session in sessions {
            let key = SessionKey::new(session.session_id, session.tab_id);
            if self.get(&key).is_some() {
                continue;
            }
            let request = ConnectRequest {
                key: key.clone(),
                host: session.host,
                port: session.port,
                username: session.username,
                password: Zeroizing::new(String::new()),
                cols: session.cols,
                rows: session.rows,
                capture: session.capture,
            };
            match self.connect_api(request).await {
                Ok(_) => tracing::info!(key = %key, "restored persisted session"),
                Err(err) => {
                    tracing::warn!(key = %key, code = err.code, "could not restore persisted session")
                }
            }
        }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<SessionEvent> {
        self.events.subscribe()
    }

    fn emit_event(&self, kind: &'static str, session: &Session) {
        let _ = self.events.send(SessionEvent {
            kind,
            session_id: session.key.session_id.clone(),
            tab_id: session.key.tab_id.clone(),
            stream_id: session.stream_id.clone(),
            at: now_unix(),
        });
    }

    pub fn get(&self, key: &SessionKey) -> Option<Arc<Session>> {
        self.sessions.get(key).map(|entry| entry.clone())
    }

    pub fn sid_session_count(&self, sid: &str) -> usize {
        self.sid_map.get(sid).map(|set| set.len()).unwrap_or(0)
    }

    fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::Relaxed)
    }

    pub fn unmap_sid(&self, sid: &str) {
        if let Some((_, keys)) = self.sid_map.remove(sid) {
            for key in keys {
                if let Some(session) = self.get(&key) {
                    session.detach(sid);
                    session.touch();
                }
            }
        }
    }

    fn note_sid(&self, sid: &str, key: &SessionKey) {
        self.sid_map
            .entry(sid.to_string())
            .or_default()
            .insert(key.clone());
    }

    /// Connect and register a fresh session. Errors are already user-facing.
    pub async fn connect(
        self: &Arc<Self>,
        socket: &SocketRef,
        req: ConnectRequest,
    ) -> Result<Arc<Session>, SshFailure> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(SshFailure::new(
                "server_shutting_down",
                "The server is shutting down.",
            ));
        }
        {
            let mut pending = self.pending.lock();
            if pending.contains(&req.key) {
                return Err(SshFailure::new(
                    "connect_in_progress",
                    "Connection already in progress.",
                ));
            }
            pending.insert(req.key.clone());
        }
        // The guard releases the in-progress key even if the browser
        // disconnects and this future is cancelled mid-handshake.
        let _pending = PendingGuard {
            pending: &self.pending,
            key: req.key.clone(),
        };
        let permit = match self.permits.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => return Err(SshFailure::capacity()),
        };
        self.connect_inner(Some(socket), req.clone(), permit).await
    }

    pub async fn connect_api(
        self: &Arc<Self>,
        req: ConnectRequest,
    ) -> Result<Arc<Session>, SshFailure> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(SshFailure::new(
                "server_shutting_down",
                "The server is shutting down.",
            ));
        }
        {
            let mut pending = self.pending.lock();
            if pending.contains(&req.key) {
                return Err(SshFailure::new(
                    "connect_in_progress",
                    "Connection already in progress.",
                ));
            }
            pending.insert(req.key.clone());
        }
        let _pending = PendingGuard {
            pending: &self.pending,
            key: req.key.clone(),
        };
        let permit = match self.permits.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => return Err(SshFailure::capacity()),
        };
        self.connect_inner(None, req, permit).await
    }

    pub fn list(&self) -> Vec<SessionInfo> {
        self.sessions
            .iter()
            .map(|entry| entry.value().info())
            .collect()
    }

    async fn connect_inner(
        self: &Arc<Self>,
        socket: Option<&SocketRef>,
        mut req: ConnectRequest,
        permit: OwnedSemaphorePermit,
    ) -> Result<Arc<Session>, SshFailure> {
        // A reconnect creates a fresh shell; close any previous channel for
        // this key first so output cannot interleave.
        if let Some(previous) = self.sessions.remove(&req.key).map(|(_, value)| value) {
            self.close_session_value(previous, "Session replaced by a new connection.")
                .await;
        }

        let ssh = ssh_config::resolve(&self.config.ssh_config, &req.host);
        if let Some(jump) = &ssh.proxy_jump {
            return Err(SshFailure::new(
                "proxy_jump_unsupported",
                format!("ProxyJump is configured for this host ({jump}) but is not supported yet."),
            ));
        }
        let connect_host = ssh.hostname.unwrap_or_else(|| req.host.clone());
        let connect_port = ssh.port.unwrap_or(req.port);
        let mut identity_files = self.config.ssh_identity_files.clone();
        identity_files.extend(ssh.identity_files);
        let addrs =
            resolve_target(&connect_host, connect_port, self.config.allow_private_hosts).await?;
        tracing::info!(key = %req.key, host = %connect_host, port = connect_port, "connecting");
        let outcome = Arc::new(SyncMutex::new(None));
        let mut last_error: Option<russh::Error> = None;
        let mut handle = None;
        for addr in addrs {
            let config = client_config();
            let handler = ClientHandler {
                store: self.store.clone(),
                host: connect_host.clone(),
                port: connect_port,
                outcome: outcome.clone(),
            };
            match tokio::time::timeout(
                self.config.connect_timeout,
                client::connect(Arc::new(config), addr, handler),
            )
            .await
            {
                Ok(Ok(value)) => {
                    handle = Some(value);
                    break;
                }
                Ok(Err(err)) => {
                    let check = outcome.lock().take();
                    if let Some(check) = check
                        && !matches!(
                            check,
                            HostKeyCheck::Outcome(
                                VerifyOutcome::Accepted | VerifyOutcome::Recorded { .. }
                            )
                        )
                    {
                        return Err(host_key_failure(check));
                    }
                    last_error = Some(err);
                }
                Err(_) => {
                    last_error = Some(russh::Error::ConnectionTimeout);
                }
            }
        }
        let mut handle = match handle {
            Some(handle) => handle,
            None => {
                let err = last_error.unwrap_or(russh::Error::ConnectionTimeout);
                return Err(map_ssh_error(&err));
            }
        };

        let authenticated = tokio::time::timeout(
            self.config.connect_timeout,
            authenticate_outbound(
                &mut handle,
                &req.username,
                req.password.as_str(),
                &self.config,
                &identity_files,
            ),
        )
        .await;
        match authenticated {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return Err(SshFailure::auth_failed()),
            Ok(Err(err)) => return Err(err),
            Err(_) => return Err(SshFailure::timeout()),
        }

        let (has_tmux, is_root) = if self.config.tmux == TmuxMode::Auto {
            match tokio::time::timeout(Duration::from_secs(5), probe_remote(&handle)).await {
                Ok(Ok(value)) => value,
                _ => (false, false),
            }
        } else {
            (false, false)
        };

        let (read_half, write_half) = if has_tmux && self.config.tmux == TmuxMode::Auto {
            let name = tmux_name(&req.key);
            open_tmux_channel(&handle, &name, req.cols, req.rows).await?
        } else {
            open_shell_channel(&handle, req.cols, req.rows).await?
        };

        req.host = connect_host;
        req.port = connect_port;
        let session = self
            .register(
                req,
                Arc::new(handle),
                read_half,
                write_half,
                is_root,
                permit,
            )
            .await;
        if let Some(socket) = socket {
            let sid = socket.id.to_string();
            self.note_sid(&sid, &session.key);
            let _ = session.restore(&sid, socket, None);
        }
        Ok(session)
    }

    /// Clone an existing shell onto a new tab using the same SSH transport.
    pub async fn clone_session(
        self: &Arc<Self>,
        socket: &SocketRef,
        key: SessionKey,
        source_tab_id: &str,
        cols: u32,
        rows: u32,
    ) -> Result<Arc<Session>, SshFailure> {
        if self.sid_session_count(&socket.id.to_string()) >= self.config.max_sessions_per_sid {
            return Err(SshFailure::session_limit());
        }
        let permit = match self.permits.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => return Err(SshFailure::capacity()),
        };
        let source_key = SessionKey::new(key.session_id.clone(), source_tab_id);
        let source = self.get(&source_key).ok_or_else(|| {
            SshFailure::new("clone_failed", "Source session is no longer active.")
        })?;
        if !source.is_alive() {
            return Err(SshFailure::new(
                "clone_failed",
                "Source session is no longer active.",
            ));
        }
        if let Some(previous) = self.sessions.remove(&key).map(|(_, value)| value) {
            self.close_session_value(previous, "Session replaced by a clone.")
                .await;
        }
        let (read_half, write_half) = open_shell_channel(&source.handle, cols, rows).await?;
        let req = ConnectRequest {
            key: key.clone(),
            host: source.host.clone(),
            port: source.port,
            username: source.username.clone(),
            password: Zeroizing::new(String::new()),
            cols,
            rows,
            capture: source.capture_enabled(),
        };
        let session = self
            .register(
                req,
                source.handle.clone(),
                read_half,
                write_half,
                source.is_root,
                permit,
            )
            .await;
        let sid = socket.id.to_string();
        self.note_sid(&sid, &key);
        let _ = session.restore(&sid, socket, None);
        Ok(session)
    }

    async fn register(
        self: &Arc<Self>,
        req: ConnectRequest,
        handle: Arc<Handle<ClientHandler>>,
        read_half: ChannelReadHalf,
        write_half: ChannelWriteHalf<client::Msg>,
        is_root: bool,
        permit: OwnedSemaphorePermit,
    ) -> Arc<Session> {
        let persist = req.password.is_empty();
        let descriptor = PersistedSession {
            session_id: req.key.session_id.clone(),
            tab_id: req.key.tab_id.clone(),
            host: req.host.clone(),
            port: req.port,
            username: req.username.clone(),
            cols: req.cols,
            rows: req.rows,
            capture: req.capture,
        };
        let output = OutputRing::new(self.config.replay_bytes);
        let chunk_capacity = (self.config.input_queue_bytes / self.config.input_chunk_bytes).max(8);
        let (input_tx, input_rx) = mpsc::channel(chunk_capacity);
        let (control_tx, control_rx) = mpsc::channel(8);
        let session = Arc::new(Session {
            key: req.key.clone(),
            host: req.host,
            port: req.port,
            username: req.username,
            stream_id: random_token(18),
            generation: self.next_generation(),
            created_at: SystemTime::now(),
            is_root,
            cols: AtomicU32::new(req.cols.clamp(1, 1000)),
            rows: AtomicU32::new(req.rows.clamp(1, 1000)),
            last_activity: AtomicU64::new(now_unix()),
            closed: AtomicBool::new(false),
            handle,
            writer: write_half,
            output: SyncMutex::new(output),
            input_tx,
            control_tx,
            attached: RwLock::new(HashMap::new()),
            reader_abort: std::sync::OnceLock::new(),
            writer_abort: std::sync::OnceLock::new(),
            capture: req.capture.then(|| {
                let rows =
                    NonZeroU16::new(req.rows.clamp(1, 1000) as u16).unwrap_or(NonZeroU16::MIN);
                let cols =
                    NonZeroU16::new(req.cols.clamp(1, 1000) as u16).unwrap_or(NonZeroU16::MIN);
                SyncMutex::new(vt100::Parser::new(rows, cols, 10_000))
            }),
            closed_notify: Notify::new(),
            _permit: permit,
        });
        self.sessions.insert(req.key.clone(), session.clone());
        self.emit_event("opened", &session);
        if persist {
            self.persist_add(descriptor).await;
        }

        let writer_session = session.clone();
        let writer_task = tokio::spawn(async move {
            write_loop(writer_session, input_rx, control_rx).await;
        });
        let _ = session.writer_abort.set(writer_task.abort_handle());

        let reader_session = session.clone();
        let manager = self.clone();
        let key = req.key.clone();
        let reader_task = tokio::spawn(async move {
            manager.read_loop(reader_session, read_half, key).await;
        });
        let _ = session.reader_abort.set(reader_task.abort_handle());

        tracing::info!(key = %session.key, stream = %session.stream_id, "session established");
        session
    }

    async fn read_loop(
        self: Arc<Self>,
        session: Arc<Session>,
        mut read_half: ChannelReadHalf,
        key: SessionKey,
    ) {
        let mut reason = "Connection closed by remote host.";
        loop {
            match read_half.wait().await {
                Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                    session.publish(data).await;
                }
                Some(ChannelMsg::ExitStatus { .. }) => {
                    reason = "Connection closed by remote host.";
                }
                Some(ChannelMsg::Close) | None => break,
                Some(_) => {}
            }
        }
        self.finish_reader(&session, &key, reason).await;
    }

    async fn finish_reader(&self, session: &Arc<Session>, key: &SessionKey, reason: &str) {
        let already_closed = !session.mark_closed();
        if !already_closed {
            self.emit_event("closed", session);
            let attached = std::mem::take(&mut *session.attached.write());
            for (_sid, socket) in attached {
                let payload = ClosedPayload {
                    tab_id: &session.key.tab_id,
                    reason,
                };
                let _ = socket.emit("ssh:closed", &payload);
            }
        }
        if let Some(abort) = session.writer_abort.get() {
            abort.abort();
        }
        let removed = self
            .sessions
            .remove(key)
            .map(|(_, value)| value)
            .filter(|value| Arc::ptr_eq(value, session));
        if removed.is_some() || already_closed {
            if !self.shutting_down.load(Ordering::Acquire) {
                self.persist_remove(&session.key).await;
            }
            self.cleanup_sftp_for_session(session).await;
        }
    }

    /// Explicit close from the browser or the server.
    pub async fn close_session(&self, key: &SessionKey, reason: &str) -> bool {
        let Some((_, session)) = self.sessions.remove(key) else {
            return false;
        };
        self.close_session_value(session, reason).await;
        true
    }

    async fn close_session_value(&self, session: Arc<Session>, reason: &str) {
        if session.begin_close(reason) {
            self.emit_event("closed", &session);
            if !self.shutting_down.load(Ordering::Acquire) {
                self.persist_remove(&session.key).await;
            }
            let _ = session.writer.eof().await;
            let _ = session.writer.close().await;
        }
        self.cleanup_sftp_for_session(&session).await;
        session.abort_all();
    }

    async fn cleanup_sftp_for_session(&self, session: &Session) {
        if let Some(sftp) = self.sftp.get().and_then(std::sync::Weak::upgrade) {
            let still_open = self
                .sessions
                .iter()
                .any(|entry| entry.key().session_id == session.key.session_id);
            if still_open {
                sftp.close_for_source(&session.key.session_id, &session.key.tab_id)
                    .await;
            } else {
                sftp.close_for_session(&session.key.session_id).await;
            }
        }
    }

    pub async fn restore(
        &self,
        sid: &str,
        socket: &SocketRef,
        key: &SessionKey,
        resume: Option<(&str, u64)>,
    ) -> &'static str {
        let Some(session) = self.get(key) else {
            return "dead";
        };
        if !session.is_alive() {
            return "dead";
        }
        self.note_sid(sid, key);
        let (status, _) = session.restore(sid, socket, resume);
        if status == "active" {
            session.force_redraw().await;
        }
        status
    }

    pub async fn resize(&self, key: &SessionKey, cols: u32, rows: u32) {
        if let Some(session) = self.get(key) {
            session.resize(cols, rows).await;
        }
    }

    pub async fn interrupt(&self, key: &SessionKey) -> InterruptResult {
        match self.get(key) {
            Some(session) => session.interrupt().await,
            None => InterruptResult::Unknown,
        }
    }

    pub async fn input(&self, key: &SessionKey, data: Bytes) -> bool {
        match self.get(key) {
            Some(session) => session.input(data, self.config.input_chunk_bytes).await,
            None => false,
        }
    }

    /// Background keepalive and idle reaping. A single timer serves every
    /// session; there is no task churn per connection beyond the reader/writer
    /// pair that owns it.
    pub async fn maintenance(self: Arc<Self>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        let mut keepalive = tokio::time::interval(self.config.keepalive_interval);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut cleanup = tokio::time::interval(self.config.cleanup_interval);
        cleanup.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = keepalive.tick() => {
                    let sessions: Vec<Arc<Session>> = self.sessions.iter().map(|e| e.value().clone()).collect();
                    for session in sessions {
                        if session.handle.is_closed() {
                            self.close_session(&session.key, "SSH connection lost.").await;
                            continue;
                        }
                        if session.handle.send_keepalive(true).await.is_err() {
                            self.close_session(&session.key, "SSH keepalive failed.").await;
                        }
                    }
                }
                _ = cleanup.tick() => {
                    let idle = self.config.idle_timeout;
                    let expired: Vec<SessionKey> = self.sessions
                        .iter()
                        .filter(|entry| entry.value().idle_for() > idle)
                        .map(|entry| entry.key().clone())
                        .collect();
                    for key in expired {
                        self.close_session(&key, "Session expired after inactivity.").await;
                    }
                }
            }
        }
    }

    pub async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        let keys: Vec<SessionKey> = self
            .sessions
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        for key in keys {
            self.close_session(&key, "Server shutting down.").await;
        }
    }
}

async fn write_loop(
    session: Arc<Session>,
    mut input_rx: mpsc::Receiver<Bytes>,
    mut control_rx: mpsc::Receiver<ControlRequest>,
) {
    loop {
        tokio::select! {
            biased;
            Some(request) = control_rx.recv() => {
                match session.writer.data_bytes(request.data).await {
                    Ok(()) => { let _ = request.reply.send("sent"); }
                    Err(_) => { let _ = request.reply.send("unknown"); break; }
                }
            }
            Some(data) = input_rx.recv() => {
                if session.writer.data_bytes(data).await.is_err() {
                    break;
                }
            }
            else => break,
        }
    }
    session.mark_closed();
}

const PROBE_COMMAND: &str =
    "if command -v tmux >/dev/null 2>&1; then echo 1; else echo 0; fi; id -u";

async fn probe_remote(handle: &Handle<ClientHandler>) -> anyhow::Result<(bool, bool)> {
    let mut channel = handle
        .channel_open_session()
        .await
        .context("opening probe channel")?;
    channel
        .exec(true, PROBE_COMMAND)
        .await
        .context("running probe")?;
    let mut output = Vec::new();
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                output.extend_from_slice(&data);
                if output.len() > 4096 {
                    break;
                }
            }
            Some(ChannelMsg::ExitStatus { .. }) | Some(ChannelMsg::Close) | None => break,
            Some(_) => {}
        }
    }
    let _ = channel.close().await;
    let text = String::from_utf8_lossy(&output);
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let has_tmux = lines.next().is_some_and(|line| line == "1");
    let is_root = lines.next().and_then(|line| line.parse::<u32>().ok()) == Some(0);
    Ok((has_tmux, is_root))
}

async fn open_shell_channel(
    handle: &Handle<ClientHandler>,
    cols: u32,
    rows: u32,
) -> Result<(ChannelReadHalf, ChannelWriteHalf<client::Msg>), SshFailure> {
    let channel = handle
        .channel_open_session()
        .await
        .map_err(|err| map_ssh_error(&err))?;
    let _ = channel.set_env(false, "COLORTERM", "truecolor").await;
    let _ = channel.set_env(false, "TERM", "xterm-256color").await;
    channel
        .request_pty(false, "xterm-256color", cols.max(1), rows.max(1), 0, 0, &[])
        .await
        .map_err(|err| map_ssh_error(&err))?;
    channel
        .request_shell(false)
        .await
        .map_err(|err| map_ssh_error(&err))?;
    Ok(channel.split())
}

async fn open_tmux_channel(
    handle: &Handle<ClientHandler>,
    name: &str,
    cols: u32,
    rows: u32,
) -> Result<(ChannelReadHalf, ChannelWriteHalf<client::Msg>), SshFailure> {
    let channel = handle
        .channel_open_session()
        .await
        .map_err(|err| map_ssh_error(&err))?;
    let _ = channel.set_env(false, "COLORTERM", "truecolor").await;
    let _ = channel.set_env(false, "TERM", "xterm-256color").await;
    channel
        .request_pty(false, "xterm-256color", cols.max(1), rows.max(1), 0, 0, &[])
        .await
        .map_err(|err| map_ssh_error(&err))?;
    let command = format!(
        "tmux has-session -t '{name}' 2>/dev/null || tmux new-session -d -s '{name}'; \
         tmux set-option -t '{name}' status off; exec tmux attach-session -t '{name}'"
    );
    channel
        .exec(false, command)
        .await
        .map_err(|err| map_ssh_error(&err))?;
    Ok(channel.split())
}

fn tmux_name(key: &SessionKey) -> String {
    let clean = |value: &str| -> String {
        value
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(48)
            .collect()
    };
    format!("sc_{}_{}", clean(&key.session_id), clean(&key.tab_id))
}

async fn authenticate_outbound(
    handle: &mut Handle<ClientHandler>,
    username: &str,
    password: &str,
    config: &Config,
    identity_files: &[std::path::PathBuf],
) -> Result<bool, SshFailure> {
    if !password.is_empty() {
        match handle
            .authenticate_password(username.to_string(), password)
            .await
        {
            Ok(result) if result.success() => return Ok(true),
            Ok(_) => {}
            Err(err) => return Err(map_ssh_error(&err)),
        }
    }
    if config.ssh_agent && try_agent(handle, username).await {
        return Ok(true);
    }
    if try_identity_files(handle, username, identity_files).await {
        return Ok(true);
    }
    Ok(false)
}

async fn try_agent(handle: &mut Handle<ClientHandler>, username: &str) -> bool {
    let mut agent = match AgentClient::connect_env().await {
        Ok(agent) => agent,
        Err(err) => {
            tracing::debug!(%err, "SSH agent unavailable");
            return false;
        }
    };
    let identities = match agent.request_identities().await {
        Ok(identities) => identities,
        Err(err) => {
            tracing::debug!(%err, "SSH agent identity request failed");
            return false;
        }
    };
    for identity in identities {
        let (key, cert) = match &identity {
            AgentIdentity::PublicKey { key, .. } => (key.clone(), None),
            AgentIdentity::Certificate { certificate, .. } => (
                PublicKey::new(certificate.public_key().clone(), ""),
                Some(certificate.clone()),
            ),
        };
        let hash_alg = match key.algorithm() {
            Algorithm::Rsa { .. } => handle
                .best_supported_rsa_hash()
                .await
                .ok()
                .flatten()
                .flatten(),
            _ => None,
        };
        let result = if let Some(cert) = cert {
            handle
                .authenticate_certificate_with(username.to_string(), cert, hash_alg, &mut agent)
                .await
                .map(|result| result.success())
        } else {
            handle
                .authenticate_publickey_with(username.to_string(), key, hash_alg, &mut agent)
                .await
                .map(|result| result.success())
        };
        match result {
            Ok(true) => return true,
            Ok(false) => {}
            Err(err) => tracing::debug!(%err, "SSH agent authentication attempt failed"),
        }
    }
    false
}

async fn try_identity_files(
    handle: &mut Handle<ClientHandler>,
    username: &str,
    paths: &[std::path::PathBuf],
) -> bool {
    for path in paths {
        if !path.exists() {
            continue;
        }
        let key = match load_secret_key(path, None) {
            Ok(key) => key,
            Err(err) => {
                tracing::debug!(path = %path.display(), %err, "could not load SSH identity");
                continue;
            }
        };
        let hash_alg = handle
            .best_supported_rsa_hash()
            .await
            .ok()
            .flatten()
            .flatten();
        let key = PrivateKeyWithHashAlg::new(std::sync::Arc::new(key), hash_alg);
        let cert_path = path.with_file_name(format!(
            "{}-cert.pub",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
        if cert_path.exists()
            && let Ok(cert) = load_openssh_certificate(&cert_path)
        {
            match handle
                .authenticate_openssh_cert(username.to_string(), key, cert)
                .await
            {
                Ok(result) if result.success() => return true,
                Ok(_) => {}
                Err(err) => {
                    tracing::debug!(path = %cert_path.display(), %err, "SSH certificate authentication failed")
                }
            }
            continue;
        }
        match handle
            .authenticate_publickey(username.to_string(), key)
            .await
        {
            Ok(result) if result.success() => return true,
            Ok(_) => {}
            Err(err) => {
                tracing::debug!(path = %path.display(), %err, "SSH key authentication failed")
            }
        }
    }
    false
}

fn client_config() -> client::Config {
    client::Config {
        inactivity_timeout: None,
        keepalive_interval: None,
        nodelay: true,
        window_size: 16 * 1024 * 1024,
        maximum_packet_size: 65535,
        channel_buffer_size: 128,
        ..Default::default()
    }
}

fn host_key_failure(check: HostKeyCheck) -> SshFailure {
    match check {
        HostKeyCheck::Outcome(VerifyOutcome::Mismatch {
            expected,
            got,
            key_type,
        }) => SshFailure::new(
            "host_key_mismatch",
            format!(
                "Host key changed: expected {}, got {got} ({key_type}). If the host was rebuilt, \
                 remove its entry from the torrus known_hosts store and reconnect.",
                expected.join(" or ")
            ),
        ),
        HostKeyCheck::Outcome(VerifyOutcome::Unknown {
            fingerprint,
            key_type,
        }) => SshFailure::new(
            "host_key_mismatch",
            format!(
                "Unknown host key ({key_type} {fingerprint}). Add it to the known_hosts store or set \
                 TORRUS_SSH_HOST_KEY_POLICY=accept-new to record it on first use."
            ),
        ),
        HostKeyCheck::Outcome(VerifyOutcome::Accepted | VerifyOutcome::Recorded { .. }) => {
            SshFailure::new("ssh_error", "Host key verification failed.")
        }
        HostKeyCheck::Error(message) => SshFailure::new("host_key_mismatch", message),
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Validate the query/payload identifiers before doing any work.
pub fn parse_key(session_id: &str, tab_id: &str) -> Option<SessionKey> {
    if valid_id(session_id) && valid_id(tab_id) {
        Some(SessionKey::new(session_id, tab_id))
    } else {
        None
    }
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SessionManager>();
    assert_send_sync::<Session>();
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::hostkeys::HostKeyStore;
    use std::sync::Arc;

    fn manager() -> (Arc<SessionManager>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            known_hosts: dir.path().join("known_hosts"),
            sessions_file: dir.path().join("sessions.json"),
            allow_private_hosts: false,
            connect_timeout: std::time::Duration::from_secs(1),
            max_sessions: 2,
            max_sessions_per_sid: 2,
            ..Config::default()
        };
        let config = Arc::new(config);
        let store = Arc::new(HostKeyStore::new(config.known_hosts.clone(), false));
        (SessionManager::new(config, store), dir)
    }

    fn manager_with_sessions_file(sessions_file: std::path::PathBuf) -> Arc<SessionManager> {
        let config = Config {
            known_hosts: sessions_file.with_extension("known_hosts"),
            sessions_file,
            ..Config::default()
        };
        let config = Arc::new(config);
        let store = Arc::new(HostKeyStore::new(config.known_hosts.clone(), false));
        SessionManager::new(config, store)
    }

    fn request(key: &str, host: &str) -> ConnectRequest {
        ConnectRequest {
            key: SessionKey::new(key, "tab"),
            host: host.to_string(),
            port: 1,
            username: "alice".to_string(),
            password: zeroize::Zeroizing::new("secret".to_string()),
            cols: 80,
            rows: 24,
            capture: false,
        }
    }

    #[test]
    fn key_formatting_and_parsing_are_stable() {
        let key = SessionKey::new("s", "t");
        assert_eq!(key.to_string(), "s/t");
        assert_eq!(parse_key("s", "t"), Some(key));
        assert!(parse_key("", "t").is_none());
        assert!(parse_key("s", "../t").is_none());
        let request = request("s", "example.test");
        let debug = format!("{request:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("secret"));
    }

    #[tokio::test]
    async fn missing_sessions_are_noops() {
        let (manager, _dir) = manager();
        let key = SessionKey::new("missing", "tab");
        assert!(manager.get(&key).is_none());
        assert_eq!(manager.active_count(), 0);
        assert!(manager.list().is_empty());
        assert_eq!(manager.sid_session_count("sid"), 0);
        manager.resize(&key, 80, 24).await;
        assert_eq!(manager.interrupt(&key).await, InterruptResult::Unknown);
        assert!(!manager.input(&key, Bytes::from_static(b"x")).await);
        assert!(!manager.close_session(&key, "test").await);
        manager.unmap_sid("sid");
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn connect_api_rejects_bad_targets() {
        let (manager, _dir) = manager();
        let empty = manager
            .connect_api(request("empty", ""))
            .await
            .err()
            .unwrap();
        assert_eq!(empty.code, "invalid_request");
        let private = manager
            .connect_api(request("private", "127.0.0.1"))
            .await
            .err()
            .unwrap();
        assert_eq!(private.code, "private_host_blocked");
        let unreachable = manager
            .connect_api(request("unreachable", "1.1.1.1"))
            .await
            .err()
            .unwrap();
        assert!(matches!(
            unreachable.code,
            "host_unreachable" | "timeout" | "ssh_error"
        ));
    }

    #[tokio::test]
    async fn restore_persisted_handles_missing_and_malformed_files() {
        let (manager, dir) = manager();
        manager.restore_persisted().await;
        std::fs::write(dir.path().join("sessions.json"), b"not-json").unwrap();
        manager.restore_persisted().await;
        std::fs::write(dir.path().join("sessions.json"), b"[]").unwrap();
        manager.restore_persisted().await;
    }

    fn descriptor(host: &str) -> PersistedSession {
        PersistedSession {
            session_id: "persisted".to_string(),
            tab_id: "tab".to_string(),
            host: host.to_string(),
            port: 22,
            username: "alice".to_string(),
            cols: 80,
            rows: 24,
            capture: false,
        }
    }

    #[tokio::test]
    async fn persisted_sessions_are_written_and_removed() {
        let (manager, dir) = manager();
        manager.persist_add(descriptor("example.test")).await;
        let text = std::fs::read_to_string(dir.path().join("sessions.json")).unwrap();
        assert!(text.contains("persisted"));
        manager
            .persist_remove(&SessionKey::new("persisted", "tab"))
            .await;
        manager
            .persist_remove(&SessionKey::new("missing", "tab"))
            .await;
        let text = std::fs::read_to_string(dir.path().join("sessions.json")).unwrap();
        assert!(!text.contains("persisted"));
    }

    #[tokio::test]
    async fn persisted_write_failures_are_logged() {
        let (_manager, dir) = manager();
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, b"x").unwrap();
        manager_with_sessions_file(blocked.join("sessions.json"))
            .write_persisted(b"[]")
            .await;
        let target = dir.path().join("directory-target");
        std::fs::create_dir(&target).unwrap();
        manager_with_sessions_file(target)
            .write_persisted(b"[]")
            .await;
    }

    #[tokio::test]
    async fn restore_persisted_attempts_known_descriptors() {
        let (manager, dir) = manager();
        let sessions = serde_json::to_vec(&vec![descriptor("")]).unwrap();
        std::fs::write(dir.path().join("sessions.json"), sessions).unwrap();
        manager.restore_persisted().await;
    }

    #[tokio::test]
    async fn shutdown_rejects_new_connections() {
        let (manager, _dir) = manager();
        manager.shutdown().await;
        let error = manager
            .connect_api(request("after-shutdown", "1.1.1.1"))
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, "server_shutting_down");
    }

    #[tokio::test]
    async fn proxy_jump_is_refused_explicitly() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join("ssh_config");
        std::fs::write(&ssh, "Host proxy.test\n  ProxyJump jump.example\n").unwrap();
        let config = Config {
            known_hosts: dir.path().join("known_hosts"),
            sessions_file: dir.path().join("sessions.json"),
            ssh_config: ssh,
            connect_timeout: std::time::Duration::from_secs(1),
            ..Config::default()
        };
        let config = Arc::new(config);
        let store = Arc::new(HostKeyStore::new(config.known_hosts.clone(), false));
        let manager = SessionManager::new(config, store);
        let error = manager
            .connect_api(request("proxy", "proxy.test"))
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, "proxy_jump_unsupported");
    }

    #[tokio::test]
    async fn capacity_is_reported_when_no_permits_remain() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            known_hosts: dir.path().join("known_hosts"),
            sessions_file: dir.path().join("sessions.json"),
            max_sessions: 0,
            ..Config::default()
        };
        let config = Arc::new(config);
        let store = Arc::new(HostKeyStore::new(config.known_hosts.clone(), false));
        let manager = SessionManager::new(config, store);
        let error = manager
            .connect_api(request("capacity", "1.1.1.1"))
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, "capacity_reached");
    }

    #[tokio::test]
    async fn duplicate_pending_connections_are_rejected() {
        let (manager, _dir) = manager();
        let first = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.connect_api(request("pending", "1.1.1.1")).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let second = manager
            .connect_api(request("pending", "1.1.1.1"))
            .await
            .err()
            .unwrap();
        assert_eq!(second.code, "connect_in_progress");
        let _ = first.await;
    }

    #[tokio::test]
    async fn maintenance_stops_on_shutdown() {
        let (manager, _dir) = manager();
        let (tx, rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(manager.maintenance(rx));
        tx.send(true).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn host_key_failures_have_stable_messages() {
        let mismatch = host_key_failure(HostKeyCheck::Outcome(VerifyOutcome::Mismatch {
            expected: vec!["a".to_string(), "b".to_string()],
            got: "c".to_string(),
            key_type: "ssh-ed25519".to_string(),
        }));
        assert_eq!(mismatch.code, "host_key_mismatch");
        assert!(mismatch.message.contains("a or b"));
        let unknown = host_key_failure(HostKeyCheck::Outcome(VerifyOutcome::Unknown {
            fingerprint: "fp".to_string(),
            key_type: "ssh-ed25519".to_string(),
        }));
        assert!(unknown.message.contains("Unknown host key"));
        let accepted = host_key_failure(HostKeyCheck::Outcome(VerifyOutcome::Accepted));
        assert_eq!(accepted.code, "ssh_error");
        let recorded = host_key_failure(HostKeyCheck::Outcome(VerifyOutcome::Recorded {
            fingerprint: "fp".to_string(),
        }));
        assert_eq!(recorded.code, "ssh_error");
        let error = host_key_failure(HostKeyCheck::Error("boom".to_string()));
        assert_eq!(error.code, "host_key_mismatch");
        assert_eq!(error.message, "boom");
    }

    #[test]
    fn tmux_names_are_bounded_and_sanitized() {
        let name = tmux_name(&SessionKey::new("a-b/c.d", "e f"));
        assert_eq!(name, "sc_abcd_ef");
        let long = tmux_name(&SessionKey::new("x".repeat(80), "y".repeat(80)));
        assert!(long.len() <= 3 + 48 + 1 + 48);
        assert!(long.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    }

    #[test]
    fn send_sync_assertion_compiles() {
        _assert_send_sync();
    }
}
