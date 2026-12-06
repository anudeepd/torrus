//! SFTP operations.
//!
//! Each SFTP tab owns one subsystem channel on the SSH transport of its source
//! terminal tab. Protocol requests are multiplexed by `russh-sftp`, so large
//! transfers do not block terminal input. Listing and mutation calls for one
//! tab are serialized to keep the tab's current directory consistent.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use base64::Engine as _;
use bytes::Bytes;
use dashmap::DashMap;
use parking_lot::RwLock;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, OpenFlags};
use serde::Serialize;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;
use tokio_util::io::ReaderStream;

use crate::config::Config;
use crate::error::{SftpError, map_sftp_error};
use crate::session::{ClientHandler, Session};
use crate::util::{basename, dedupe_arcname, dirname, join, resolve_remote_path};

const STAGING_MARKER: &str = ".upload-part-";

fn client_config() -> russh_sftp::client::Config {
    russh_sftp::client::Config {
        max_concurrent_reads: 32,
        max_concurrent_writes: 32,
        max_write_packet_len: 65535,
        ..Default::default()
    }
}
const ACCOUNT_CACHE: Duration = Duration::from_secs(60);
const MAX_ACCOUNT_FILE: u64 = 1024 * 1024;

pub struct SftpTab {
    pub session_id: String,
    pub source_tab_id: String,
    pub tab_id: String,
    pub target: (String, u16, String),
    pub is_root: bool,
    ssh_handle: Arc<russh::client::Handle<ClientHandler>>,
    client: Arc<SftpSession>,
    cwd: RwLock<String>,
    home: String,
    users: RwLock<HashMap<u32, String>>,
    groups: RwLock<HashMap<u32, String>>,
    refreshed: AtomicU64,
    op_lock: Mutex<()>,
}

impl SftpTab {
    pub fn client(&self) -> &Arc<SftpSession> {
        &self.client
    }

    pub fn cwd(&self) -> String {
        self.cwd.read().clone()
    }

    pub fn home(&self) -> String {
        self.home.clone()
    }

    pub fn resolve(&self, path: &str) -> String {
        let cwd = self.cwd();
        resolve_remote_path(&cwd, path, &self.home)
    }

    async fn refresh_accounts(&self) {
        let now = unix_now();
        let last = self.refreshed.load(Ordering::Relaxed);
        if last != 0 && now.saturating_sub(last) < ACCOUNT_CACHE.as_secs() {
            return;
        }
        let users = match read_remote_text(&self.client, "/etc/passwd").await {
            Some(text) => parse_passwd(&text),
            None => HashMap::new(),
        };
        let groups = match read_remote_text(&self.client, "/etc/group").await {
            Some(text) => parse_group(&text),
            None => HashMap::new(),
        };
        *self.users.write() = users;
        *self.groups.write() = groups;
        self.refreshed.store(now, Ordering::Relaxed);
    }
}

pub struct SftpManager {
    config: Arc<Config>,
    tabs: DashMap<String, Arc<SftpTab>>,
}

#[derive(Debug, Serialize)]
pub struct Entry {
    pub name: String,
    pub path: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub is_symlink: bool,
    pub size: u64,
    pub mtime: u32,
    pub mode: u32,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub owner: Option<String>,
    pub group: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Listing {
    pub ok: bool,
    pub path: String,
    pub entries: Vec<Entry>,
    pub username: String,
    pub is_root: bool,
}

pub struct InlineDownload {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub data_base64: String,
}

pub struct PreparedDownload {
    pub path: String,
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct ZipItem {
    pub path: String,
    pub arcname: String,
    pub size: u64,
}

#[derive(Debug, Serialize)]
pub struct Account {
    pub uid: u32,
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct Group {
    pub gid: u32,
    pub name: String,
}

impl SftpManager {
    pub fn new(config: Arc<Config>) -> Arc<Self> {
        Arc::new(Self {
            config,
            tabs: DashMap::new(),
        })
    }

    pub fn get(&self, tab_id: &str) -> Option<Arc<SftpTab>> {
        self.tabs.get(tab_id).map(|entry| entry.clone())
    }

    pub fn get_checked(&self, tab_id: &str, expected_session_id: &str) -> Option<Arc<SftpTab>> {
        self.get(tab_id)
            .filter(|tab| tab.session_id == expected_session_id)
    }

    pub fn source_tab_id(&self, tab_id: &str, expected_session_id: &str) -> Option<String> {
        self.get_checked(tab_id, expected_session_id)
            .map(|tab| tab.source_tab_id.clone())
    }

    pub async fn open(
        &self,
        session: &Session,
        sftp_tab_id: &str,
        source_tab_id: &str,
    ) -> Result<Arc<SftpTab>, SftpError> {
        let client = self.open_client(session).await?;
        let cwd = client
            .canonicalize(".")
            .await
            .unwrap_or_else(|_| ".".to_string());
        let home = cwd.clone();
        let tab = Arc::new(SftpTab {
            session_id: session.key.session_id.clone(),
            source_tab_id: source_tab_id.to_string(),
            tab_id: sftp_tab_id.to_string(),
            target: (session.host.clone(), session.port, session.username.clone()),
            is_root: session.is_root,
            ssh_handle: session.ssh_handle(),
            client,
            cwd: RwLock::new(cwd),
            home,
            users: RwLock::new(HashMap::new()),
            groups: RwLock::new(HashMap::new()),
            refreshed: AtomicU64::new(0),
            op_lock: Mutex::new(()),
        });
        if let Some(old) = self.tabs.insert(sftp_tab_id.to_string(), tab.clone()) {
            // An upload may still hold this channel; only close it when the
            // tab was the sole owner. Otherwise the last reference closes it.
            if Arc::strong_count(&old.client) == 1 {
                let _ = old.client.close().await;
            }
        }
        Ok(tab)
    }

    /// Open a dedicated SFTP channel (used by the upload engine so a large
    /// upload cannot starve interactive listings on the tab's channel).
    pub async fn open_client(&self, session: &Session) -> Result<Arc<SftpSession>, SftpError> {
        let channel = session
            .open_channel()
            .await
            .map_err(|_| SftpError::connection_closed())?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|err| map_sftp_error(err, ""))?;
        let client = SftpSession::new_with_config(channel.into_stream(), client_config())
            .await
            .map_err(|err| SftpError::failed(err.to_string()))?;
        Ok(Arc::new(client))
    }

    pub async fn close_tab(&self, tab_id: &str) {
        if let Some((_, tab)) = self.tabs.remove(tab_id)
            && Arc::strong_count(&tab.client) == 1
        {
            let _ = tab.client.close().await;
        }
    }

    pub async fn close_for_source(&self, session_id: &str, source_tab_id: &str) {
        let ids: Vec<String> = self
            .tabs
            .iter()
            .filter(|entry| {
                entry.value().session_id == session_id
                    && entry.value().source_tab_id == source_tab_id
            })
            .map(|entry| entry.key().clone())
            .collect();
        for id in ids {
            self.close_tab(&id).await;
        }
    }

    pub async fn close_for_session(&self, session_id: &str) {
        let ids: Vec<String> = self
            .tabs
            .iter()
            .filter(|entry| entry.value().session_id == session_id)
            .map(|entry| entry.key().clone())
            .collect();
        for id in ids {
            self.close_tab(&id).await;
        }
    }

    pub async fn shutdown(&self) {
        let ids: Vec<String> = self.tabs.iter().map(|entry| entry.key().clone()).collect();
        for id in ids {
            self.close_tab(&id).await;
        }
    }

    pub async fn list(&self, tab_id: &str, path: &str) -> Result<Listing, SftpError> {
        let tab = self.get(tab_id).ok_or_else(|| {
            SftpError::new(
                "PERMISSION_DENIED",
                "SFTP tab is not available for this session.",
            )
        })?;
        let _guard = tab.op_lock.lock().await;
        tab.refresh_accounts().await;
        let resolved = tab.resolve(path);
        let entries = build_listing(&tab, &resolved)
            .await
            .map_err(|err| map_sftp_error(err, &resolved))?;
        *tab.cwd.write() = resolved.clone();
        Ok(Listing {
            ok: true,
            path: resolved,
            entries,
            username: tab.target.2.clone(),
            is_root: tab.is_root,
        })
    }

    pub async fn inline_download(
        &self,
        tab_id: &str,
        path: &str,
    ) -> Result<InlineDownload, SftpError> {
        let tab = self
            .get(tab_id)
            .ok_or_else(|| SftpError::new("PERMISSION_DENIED", "SFTP tab is not available."))?;
        let _guard = tab.op_lock.lock().await;
        let resolved = tab.resolve(path);
        let metadata = tab
            .client
            .metadata(&resolved)
            .await
            .map_err(|err| map_sftp_error(err, &resolved))?;
        if metadata.is_dir() {
            return Err(SftpError::failed(format!(
                "Cannot download directory: {resolved}"
            )));
        }
        let size = metadata.size.unwrap_or(0);
        if size >= self.config.sftp_inline_max {
            return Err(SftpError::new(
                "TRANSFER_TOO_LARGE",
                format!(
                    "Files of {size} bytes or more must use the HTTP download endpoint /sftp/download."
                ),
            ));
        }
        let file = tab
            .client
            .open(&resolved)
            .await
            .map_err(|err| map_sftp_error(err, &resolved))?;
        let mut data = Vec::with_capacity(size as usize);
        file.take(self.config.sftp_inline_max)
            .read_to_end(&mut data)
            .await
            .map_err(|err| map_sftp_error(err, &resolved))?;
        Ok(InlineDownload {
            name: basename(&resolved),
            path: resolved,
            size: data.len() as u64,
            data_base64: base64::engine::general_purpose::STANDARD.encode(data),
        })
    }

    pub async fn prepare_download(
        &self,
        tab_id: &str,
        path: &str,
    ) -> Result<PreparedDownload, SftpError> {
        let tab = self
            .get(tab_id)
            .ok_or_else(|| SftpError::new("PERMISSION_DENIED", "SFTP tab is not available."))?;
        let _guard = tab.op_lock.lock().await;
        let resolved = tab.resolve(path);
        let metadata = tab
            .client
            .metadata(&resolved)
            .await
            .map_err(|err| map_sftp_error(err, &resolved))?;
        if metadata.is_dir() {
            return Err(SftpError::failed(format!(
                "Cannot download directory: {resolved}"
            )));
        }
        Ok(PreparedDownload {
            name: basename(&resolved),
            path: resolved,
            size: metadata.size.unwrap_or(0),
        })
    }

    /// Open a download stream. The returned handle owns the remote file; the
    /// response body reads it with backpressure from the socket.
    pub async fn stream_download(
        &self,
        tab_id: &str,
        path: &str,
    ) -> Result<(russh_sftp::client::fs::File, u64, String), SftpError> {
        let tab = self
            .get(tab_id)
            .ok_or_else(|| SftpError::new("PERMISSION_DENIED", "SFTP tab is not available."))?;
        let resolved = tab.resolve(path);
        let metadata = tab
            .client
            .metadata(&resolved)
            .await
            .map_err(|err| map_sftp_error(err, &resolved))?;
        if metadata.is_dir() {
            return Err(SftpError::failed(format!(
                "Cannot download directory: {resolved}"
            )));
        }
        let file = tab
            .client
            .open(&resolved)
            .await
            .map_err(|err| map_sftp_error(err, &resolved))?;
        Ok((file, metadata.size.unwrap_or(0), basename(&resolved)))
    }

    pub async fn prepare_bulk(
        &self,
        tab_id: &str,
        paths: &[String],
    ) -> Result<Vec<ZipItem>, SftpError> {
        let tab = self
            .get(tab_id)
            .ok_or_else(|| SftpError::new("PERMISSION_DENIED", "SFTP tab is not available."))?;
        if paths.is_empty() {
            return Err(SftpError::invalid("No paths selected for download."));
        }
        if paths.len() > self.config.max_sftp_batch_paths {
            return Err(SftpError::invalid(
                "Too many paths selected for one archive.",
            ));
        }
        let _guard = tab.op_lock.lock().await;
        let mut files: Vec<ZipItem> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for raw in paths {
            let resolved = tab.resolve(raw);
            let canonical = tab
                .client
                .canonicalize(&resolved)
                .await
                .map_err(|err| map_sftp_error(err, &resolved))?;
            let metadata = tab
                .client
                .metadata(&canonical)
                .await
                .map_err(|err| map_sftp_error(err, &canonical))?;
            if metadata.is_dir() {
                let top = basename(&canonical);
                walk_directory(
                    &tab,
                    &canonical,
                    &top,
                    &mut files,
                    &mut seen,
                    self.config.bulk_zip_max,
                )
                .await?;
            } else if seen.insert(canonical.clone()) {
                files.push(ZipItem {
                    arcname: basename(&canonical),
                    path: canonical,
                    size: metadata.size.unwrap_or(0),
                });
            }
        }
        files.sort_by(|a, b| a.arcname.cmp(&b.arcname));
        let mut taken = HashSet::new();
        for item in &mut files {
            item.arcname = dedupe_arcname(&item.arcname, &mut taken);
        }
        files.sort_by(|a, b| a.arcname.cmp(&b.arcname));
        let total: u64 = files.iter().map(|item| item.size).sum();
        if total > self.config.bulk_zip_max {
            return Err(SftpError::new(
                "ARCHIVE_TOO_LARGE",
                format!(
                    "This selection is larger than the archive limit ({} MB). Download files individually.",
                    self.config.bulk_zip_max / (1024 * 1024)
                ),
            ));
        }
        Ok(files)
    }

    /// Stream a ZIP archive without buffering it in memory. The reader side is
    /// handed to axum; the writer task reads files from SFTP as the client
    /// consumes the archive.
    pub async fn stream_zip(&self, tab_id: &str, items: Vec<ZipItem>) -> Result<Body, SftpError> {
        let tab = self
            .get(tab_id)
            .ok_or_else(|| SftpError::new("PERMISSION_DENIED", "SFTP tab is not available."))?;
        let (reader, writer) = tokio::io::duplex(256 * 1024);
        tokio::spawn(async move {
            if let Err(err) = write_zip(&tab, items, writer).await {
                tracing::warn!(tab = %tab.tab_id, error = %err, "bulk zip stream aborted");
            }
        });
        Ok(Body::from_stream(ReaderStream::new(reader)))
    }

    pub async fn delete(&self, tab_id: &str, path: &str) -> Result<String, SftpError> {
        let tab = self
            .get(tab_id)
            .ok_or_else(|| SftpError::new("PERMISSION_DENIED", "SFTP tab is not available."))?;
        let _guard = tab.op_lock.lock().await;
        let resolved = tab.resolve(path);
        let metadata = tab
            .client
            .symlink_metadata(&resolved)
            .await
            .map_err(|err| map_sftp_error(err, &resolved))?;
        if metadata.is_dir() {
            if let Err(err) = tab.client.remove_dir(&resolved).await {
                let mapped = map_sftp_error(err, &resolved);
                if mapped.code == "TRANSFER_FAILED"
                    && let Ok(entries) = tab.client.read_dir(&resolved).await
                    && entries.into_iter().next().is_some()
                {
                    return Err(SftpError::new(
                        "DIRECTORY_NOT_EMPTY",
                        format!("Directory is not empty: {resolved}"),
                    ));
                }
                return Err(mapped);
            }
        } else {
            tab.client
                .remove_file(&resolved)
                .await
                .map_err(|err| map_sftp_error(err, &resolved))?;
        }
        Ok(resolved)
    }

    pub async fn rename(
        &self,
        tab_id: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<(String, String), SftpError> {
        let tab = self
            .get(tab_id)
            .ok_or_else(|| SftpError::new("PERMISSION_DENIED", "SFTP tab is not available."))?;
        let _guard = tab.op_lock.lock().await;
        let old_resolved = tab.resolve(old_path);
        let new_resolved = tab.resolve(new_path);
        tab.client
            .rename(&old_resolved, &new_resolved)
            .await
            .map_err(|err| map_sftp_error(err, &old_resolved))?;
        Ok((old_resolved, new_resolved))
    }

    pub async fn mkdir(&self, tab_id: &str, path: &str) -> Result<String, SftpError> {
        let tab = self
            .get(tab_id)
            .ok_or_else(|| SftpError::new("PERMISSION_DENIED", "SFTP tab is not available."))?;
        let _guard = tab.op_lock.lock().await;
        let resolved = tab.resolve(path);
        tab.client
            .create_dir(&resolved)
            .await
            .map_err(|err| map_sftp_error(err, &resolved))?;
        Ok(resolved)
    }

    pub async fn mkdirs(&self, tab_id: &str, paths: &[String]) -> Result<Vec<String>, SftpError> {
        let tab = self
            .get(tab_id)
            .ok_or_else(|| SftpError::new("PERMISSION_DENIED", "SFTP tab is not available."))?;
        if paths.len() > self.config.max_sftp_batch_paths {
            return Err(SftpError::invalid("Too many directories in one request."));
        }
        let _guard = tab.op_lock.lock().await;
        let base = tab.home();
        let mut created = Vec::new();
        for path in paths {
            let resolved = tab.resolve(path);
            for ancestor in path_ancestors_within(&resolved, &base) {
                if tab.client.metadata(&ancestor).await.is_ok() {
                    continue;
                }
                tab.client
                    .create_dir(&ancestor)
                    .await
                    .map_err(|err| map_sftp_error(err, &ancestor))?;
                created.push(ancestor);
            }
        }
        created.sort();
        created.dedup();
        Ok(created)
    }

    pub async fn chmod(&self, tab_id: &str, path: &str, mode: u32) -> Result<String, SftpError> {
        let tab = self
            .get(tab_id)
            .ok_or_else(|| SftpError::new("PERMISSION_DENIED", "SFTP tab is not available."))?;
        let _guard = tab.op_lock.lock().await;
        let resolved = tab.resolve(path);
        let attrs = FileAttributes {
            permissions: Some(mode & 0o7777),
            ..Default::default()
        };
        tab.client
            .set_metadata(&resolved, attrs)
            .await
            .map_err(|err| map_sftp_error(err, &resolved))?;
        Ok(resolved)
    }

    pub async fn chown(
        &self,
        tab_id: &str,
        path: &str,
        uid: u32,
        gid: u32,
    ) -> Result<String, SftpError> {
        let tab = self
            .get(tab_id)
            .ok_or_else(|| SftpError::new("PERMISSION_DENIED", "SFTP tab is not available."))?;
        let _guard = tab.op_lock.lock().await;
        let resolved = tab.resolve(path);
        let attrs = FileAttributes {
            uid: Some(uid),
            gid: Some(gid),
            ..Default::default()
        };
        tab.client
            .set_metadata(&resolved, attrs)
            .await
            .map_err(|err| map_sftp_error(err, &resolved))?;
        Ok(resolved)
    }

    pub async fn accounts(&self, tab_id: &str) -> Result<(Vec<Account>, Vec<Group>), SftpError> {
        let tab = self
            .get(tab_id)
            .ok_or_else(|| SftpError::new("PERMISSION_DENIED", "SFTP tab is not available."))?;
        let _guard = tab.op_lock.lock().await;
        tab.refreshed.store(0, Ordering::Relaxed);
        tab.refresh_accounts().await;
        let mut users: Vec<Account> = tab
            .users
            .read()
            .iter()
            .map(|(uid, name)| Account {
                uid: *uid,
                name: name.clone(),
            })
            .collect();
        let mut groups: Vec<Group> = tab
            .groups
            .read()
            .iter()
            .map(|(gid, name)| Group {
                gid: *gid,
                name: name.clone(),
            })
            .collect();
        users.sort_by(|a, b| a.name.cmp(&b.name).then(a.uid.cmp(&b.uid)));
        groups.sort_by(|a, b| a.name.cmp(&b.name).then(a.gid.cmp(&b.gid)));
        Ok((users, groups))
    }

    pub fn resolve_upload_path(
        &self,
        tab_id: &str,
        remote: &str,
        expected_session_id: &str,
    ) -> Result<String, SftpError> {
        let tab = self
            .get_checked(tab_id, expected_session_id)
            .ok_or_else(|| {
                SftpError::new(
                    "PERMISSION_DENIED",
                    "SFTP tab is not available for this session.",
                )
            })?;
        Ok(tab.resolve(remote))
    }

    /// Create the staging file used by the chunked uploader and return its
    /// handle, the SFTP channel that owns it, and the staging/destination
    /// paths. The handle is opened once per upload so every window writes
    /// through the same remote file.
    pub async fn open_upload_handle(
        &self,
        tab_id: &str,
        session_id: &str,
        directory: &str,
        filename: &str,
        upload_id: &str,
    ) -> Result<
        (
            Arc<SftpSession>,
            russh_sftp::client::fs::File,
            String,
            String,
        ),
        SftpError,
    > {
        let tab = self
            .get_checked(tab_id, session_id)
            .ok_or_else(SftpError::connection_closed)?;
        // Each upload gets its own subsystem channel: a large write cannot
        // queue in front of an interactive directory listing, and closing the
        // upload cannot close the tab's browsing channel.
        let channel = tab
            .ssh_handle
            .channel_open_session()
            .await
            .map_err(|_| SftpError::connection_closed())?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|err| map_sftp_error(err, ""))?;
        let client = Arc::new(
            SftpSession::new_with_config(channel.into_stream(), client_config())
                .await
                .map_err(|err| SftpError::failed(err.to_string()))?,
        );
        client
            .metadata(directory)
            .await
            .map_err(|err| map_sftp_error(err, directory))?;
        let staging = join(directory, &staging_name(filename, upload_id));
        let destination = join(directory, filename);
        let file = client
            .open_with_flags(
                &staging,
                OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::TRUNCATE,
            )
            .await
            .map_err(|err| map_sftp_error(err, &staging))?;
        Ok((client, file, staging, destination))
    }

    /// Resolve an upload destination (used before opening a staging file).
    pub fn upload_paths(
        &self,
        tab_id: &str,
        session_id: &str,
        remote: &str,
        upload_id: &str,
    ) -> Result<(String, String, String), SftpError> {
        let tab = self
            .get_checked(tab_id, session_id)
            .ok_or_else(SftpError::connection_closed)?;
        let resolved = tab.resolve(remote);
        let directory = dirname(&resolved);
        let filename = basename(&resolved);
        let staging = join(&directory, &staging_name(&filename, upload_id));
        Ok((resolved, staging, join(&directory, &filename)))
    }
}

/// Every directory from the filesystem root down to `path`, excluding `/`.
fn path_ancestors(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for part in path.split('/').filter(|part| !part.is_empty()) {
        current.push('/');
        current.push_str(part);
        out.push(current.clone());
    }
    out
}

/// Ancestors below the tab's current directory. A folder upload must not try
/// to `stat` (or create) system directories above the user's home just to
/// reach its destination; those already exist and are outside the tab's view.
fn path_ancestors_within(path: &str, base: &str) -> Vec<String> {
    let base = base.trim_end_matches('/');
    let inside =
        base.is_empty() || base == "/" || path == base || path.starts_with(&format!("{base}/"));
    let ancestors = path_ancestors(path);
    if !inside {
        return ancestors;
    }
    ancestors
        .into_iter()
        .filter(|ancestor| ancestor.len() > base.len())
        .collect()
}

pub fn staging_name(filename: &str, upload_id: &str) -> String {
    format!(".{filename}{STAGING_MARKER}{upload_id}")
}

pub fn is_staging_name(name: &str) -> bool {
    name.contains(STAGING_MARKER)
}

async fn build_listing(tab: &SftpTab, resolved: &str) -> anyhow::Result<Vec<Entry>> {
    let read_dir = tab.client.read_dir(resolved).await?;
    let users = tab.users.read().clone();
    let groups = tab.groups.read().clone();
    let mut entries = Vec::new();
    for entry in read_dir {
        let name = entry.file_name();
        if is_staging_name(&name) {
            // Abandoned uploads (a killed browser, a proxy that dropped the
            // final request) leave a hidden staging file. It is never shown,
            // and after a day it is safe to reclaim.
            let metadata = entry.metadata();
            if metadata
                .mtime
                .is_some_and(|mtime| unix_now().saturating_sub(mtime as u64) > 24 * 3600)
            {
                let path = join(resolved, &name);
                let _ = tab.client.remove_file(&path).await;
            }
            continue;
        }
        if name == "." || name == ".." {
            continue;
        }
        let mut metadata = entry.metadata();
        let is_symlink = metadata.is_symlink();
        let mut is_dir = metadata.is_dir();
        let entry_path = join(resolved, &name);
        if is_symlink && let Ok(target) = tab.client.metadata(&entry_path).await {
            is_dir = target.is_dir();
            if target.size.is_some() {
                metadata.size = target.size;
            }
        }
        let mode = metadata.permissions.unwrap_or(0);
        entries.push(Entry {
            name,
            path: entry_path,
            kind: if is_dir {
                "directory"
            } else if is_symlink {
                "symlink"
            } else {
                "file"
            },
            is_symlink,
            size: metadata.size.unwrap_or(0),
            mtime: metadata.mtime.unwrap_or(0),
            mode,
            uid: metadata.uid,
            gid: metadata.gid,
            owner: metadata.uid.and_then(|uid| users.get(&uid).cloned()),
            group: metadata.gid.and_then(|gid| groups.get(&gid).cloned()),
        });
    }
    entries.sort_by(|a, b| {
        (a.kind != "directory")
            .cmp(&(b.kind != "directory"))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(entries)
}

async fn walk_directory(
    tab: &SftpTab,
    root: &str,
    arc_root: &str,
    files: &mut Vec<ZipItem>,
    seen: &mut HashSet<String>,
    limit: u64,
) -> Result<(), SftpError> {
    let mut stack = vec![(root.to_string(), arc_root.to_string())];
    let mut total = files.iter().map(|item| item.size).sum::<u64>();
    while let Some((dir, arc)) = stack.pop() {
        let entries = tab
            .client
            .read_dir(&dir)
            .await
            .map_err(|err| map_sftp_error(err, &dir))?;
        for entry in entries {
            let name = entry.file_name();
            if is_staging_name(&name) || name == "." || name == ".." {
                continue;
            }
            let path = join(&dir, &name);
            let arcname = format!("{arc}/{name}");
            let metadata = entry.metadata();
            if metadata.is_dir() && !metadata.is_symlink() {
                stack.push((path, arcname));
                continue;
            }
            if !seen.insert(path.clone()) {
                continue;
            }
            let size = metadata.size.unwrap_or(0);
            total = total.saturating_add(size);
            if total > limit {
                return Err(SftpError::new(
                    "ARCHIVE_TOO_LARGE",
                    format!(
                        "This selection is larger than the archive limit ({} MB). Download files individually.",
                        limit / (1024 * 1024)
                    ),
                ));
            }
            files.push(ZipItem {
                path,
                arcname,
                size,
            });
        }
    }
    Ok(())
}

async fn write_zip(
    tab: &SftpTab,
    items: Vec<ZipItem>,
    writer: tokio::io::DuplexStream,
) -> anyhow::Result<()> {
    use async_zip::base::write::ZipFileWriter;
    use async_zip::{Compression, ZipEntryBuilder};

    let mut zip = ZipFileWriter::with_tokio(writer);
    for item in items {
        let mut file = match tab.client.open(&item.path).await {
            Ok(file) => file,
            Err(err) => {
                tracing::warn!(path = %item.path, error = %err, "zip member could not be opened");
                break;
            }
        };
        let builder = ZipEntryBuilder::new(item.arcname.clone().into(), Compression::Deflate);
        let mut entry = match zip.write_entry_stream(builder).await {
            Ok(entry) => entry,
            Err(err) => {
                tracing::warn!(path = %item.path, error = %err, "zip entry could not be started");
                break;
            }
        };
        {
            use tokio_util::compat::FuturesAsyncWriteCompatExt as _;
            let mut entry_writer = (&mut entry).compat_write();
            if let Err(err) = tokio::io::copy(&mut file, &mut entry_writer).await {
                tracing::warn!(path = %item.path, error = %err, "zip member copy failed");
                break;
            }
        }
        entry.close().await?;
    }
    zip.close().await?;
    Ok(())
}

async fn read_remote_text(client: &SftpSession, path: &str) -> Option<String> {
    let file = client.open(path).await.ok()?;
    let mut buf = Vec::new();
    file.take(MAX_ACCOUNT_FILE)
        .read_to_end(&mut buf)
        .await
        .ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn parse_passwd(text: &str) -> HashMap<u32, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() < 3 {
            continue;
        }
        if let Ok(uid) = parts[2].parse::<u32>() {
            out.insert(uid, parts[0].to_string());
        }
    }
    out
}

fn parse_group(text: &str) -> HashMap<u32, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() < 3 {
            continue;
        }
        if let Ok(gid) = parts[2].parse::<u32>() {
            out.insert(gid, parts[0].to_string());
        }
    }
    out
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Content-Disposition helper used by download endpoints.
pub fn attachment_disposition(name: &str) -> String {
    let encoded = percent_encoding::utf8_percent_encode(name, percent_encoding::NON_ALPHANUMERIC);
    format!("attachment; filename*=UTF-8''{encoded}")
}

/// Byte counter shared by the upload engine (kept here so both modules agree
/// on what a remote staging file looks like).
pub fn ensure_remote_directory(path: &str) -> String {
    dirname(path)
}

/// A small alias used by tests and the upload engine.
pub type SftpClient = SftpSession;

/// Keep `Bytes` imported for the streaming API surface used by upload.
const _: fn(Bytes) = |_| {};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_parsers_ignore_malformed_lines() {
        let users = parse_passwd("root:x:0:0::/root:/bin/sh\nbad\nnobody:x:65534:\n");
        assert_eq!(users.get(&0).map(String::as_str), Some("root"));
        assert_eq!(users.get(&65534).map(String::as_str), Some("nobody"));
        let groups = parse_group("wheel:x:0:root\nbad\ndocker:x:999:\n");
        assert_eq!(groups.get(&999).map(String::as_str), Some("docker"));
    }

    #[test]
    fn staging_names_are_hidden_and_stable() {
        let name = staging_name("report.txt", "abc123");
        assert_eq!(name, ".report.txt.upload-part-abc123");
        assert!(is_staging_name(&name));
        assert!(!is_staging_name("report.txt"));
    }

    #[test]
    fn folder_upload_ancestors_stop_at_home() {
        let base = "/home/alice";
        assert_eq!(
            path_ancestors_within("/home/alice/upload/a/b", base),
            vec![
                "/home/alice/upload",
                "/home/alice/upload/a",
                "/home/alice/upload/a/b"
            ]
        );
        assert_eq!(
            path_ancestors_within("/opt/other", base),
            vec!["/opt", "/opt/other"]
        );
    }

    #[test]
    fn content_disposition_encodes_utf8() {
        assert_eq!(
            attachment_disposition("résumé.txt"),
            "attachment; filename*=UTF-8''r%C3%A9sum%C3%A9%2Etxt"
        );
    }

    #[test]
    fn directory_helpers_cover_edge_cases() {
        assert_eq!(ensure_remote_directory("/a/b.txt"), "/a");
        assert_eq!(ensure_remote_directory("b.txt"), ".");
        assert_eq!(path_ancestors("/a/b/c"), vec!["/a", "/a/b", "/a/b/c"]);
        assert_eq!(path_ancestors_within("/a/b", "/a"), vec!["/a/b"]);
        assert_eq!(path_ancestors_within("/a", "/a"), Vec::<String>::new());
    }

    fn manager() -> (Arc<SftpManager>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let config = Arc::new(Config {
            known_hosts: dir.path().join("known_hosts"),
            ..Config::default()
        });
        (SftpManager::new(config), dir)
    }

    #[tokio::test]
    async fn missing_tabs_return_stable_errors() {
        let (manager, _dir) = manager();
        assert!(manager.get("missing").is_none());
        assert!(manager.get_checked("missing", "session").is_none());
        assert!(manager.source_tab_id("missing", "session").is_none());
        manager.close_tab("missing").await;
        manager.close_for_source("session", "missing").await;
        manager.close_for_session("session").await;
        manager.shutdown().await;
        assert_eq!(
            manager.list("missing", ".").await.err().unwrap().code,
            "PERMISSION_DENIED"
        );
        assert_eq!(
            manager
                .inline_download("missing", "x")
                .await
                .err()
                .unwrap()
                .code,
            "PERMISSION_DENIED"
        );
        assert_eq!(
            manager
                .prepare_download("missing", "x")
                .await
                .err()
                .unwrap()
                .code,
            "PERMISSION_DENIED"
        );
        assert_eq!(
            manager
                .stream_download("missing", "x")
                .await
                .err()
                .unwrap()
                .code,
            "PERMISSION_DENIED"
        );
        assert_eq!(
            manager
                .prepare_bulk("missing", &["x".to_string()])
                .await
                .err()
                .unwrap()
                .code,
            "PERMISSION_DENIED"
        );
        assert_eq!(
            manager
                .stream_zip("missing", Vec::new())
                .await
                .err()
                .unwrap()
                .code,
            "PERMISSION_DENIED"
        );
        assert_eq!(
            manager.delete("missing", "x").await.err().unwrap().code,
            "PERMISSION_DENIED"
        );
        assert_eq!(
            manager
                .rename("missing", "x", "y")
                .await
                .err()
                .unwrap()
                .code,
            "PERMISSION_DENIED"
        );
        assert_eq!(
            manager.mkdir("missing", "x").await.err().unwrap().code,
            "PERMISSION_DENIED"
        );
        assert_eq!(
            manager
                .mkdirs("missing", &["x".to_string()])
                .await
                .err()
                .unwrap()
                .code,
            "PERMISSION_DENIED"
        );
        assert_eq!(
            manager
                .chmod("missing", "x", 0o644)
                .await
                .err()
                .unwrap()
                .code,
            "PERMISSION_DENIED"
        );
        assert_eq!(
            manager
                .chown("missing", "x", 1, 1)
                .await
                .err()
                .unwrap()
                .code,
            "PERMISSION_DENIED"
        );
        assert_eq!(
            manager.accounts("missing").await.err().unwrap().code,
            "PERMISSION_DENIED"
        );
        assert_eq!(
            manager
                .resolve_upload_path("missing", "x", "s")
                .err()
                .unwrap()
                .code,
            "PERMISSION_DENIED"
        );
        assert_eq!(
            manager
                .upload_paths("missing", "s", "x", "u")
                .err()
                .unwrap()
                .code,
            "CONNECTION_CLOSED"
        );
        assert_eq!(
            manager
                .open_upload_handle("missing", "s", "/", "x", "u")
                .await
                .err()
                .unwrap()
                .code,
            "CONNECTION_CLOSED"
        );
    }
}
