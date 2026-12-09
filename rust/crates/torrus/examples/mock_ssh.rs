//! Deterministic SSH server used by end-to-end tests.
//!
//! It accepts any password, answers the tmux/root probe, echoes shell input,
//! and serves a local directory over SFTP. It intentionally has no host-key
//! persistence: tests point torrus at a throwaway known_hosts file.
//!
//! Run: `TORRUS_MOCK_ROOT=/tmp/dir cargo run -p torrus --example mock_ssh -- 2222`

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use russh::server::{Auth, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, Packet, SftpHandle, SftpString,
    Status, StatusCode, Version,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

fn fail(name: &str) -> bool {
    std::env::var_os(name).is_some()
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

#[derive(Clone)]
struct Server {
    root: Option<PathBuf>,
    stream_file: Option<PathBuf>,
    channels: Arc<tokio::sync::Mutex<HashMap<ChannelId, Channel<Msg>>>>,
}

impl russh::server::Server for Server {
    type Handler = Conn;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self::Handler {
        Conn {
            probes: std::collections::HashSet::new(),
            shells: std::collections::HashSet::new(),
            root: self.root.clone(),
            stream_file: self.stream_file.clone(),
            channels: self.channels.clone(),
            channels_opened: 0,
            sftp_subsystems: 0,
        }
    }
}

struct Conn {
    probes: std::collections::HashSet<ChannelId>,
    shells: std::collections::HashSet<ChannelId>,
    root: Option<PathBuf>,
    stream_file: Option<PathBuf>,
    channels: Arc<tokio::sync::Mutex<HashMap<ChannelId, Channel<Msg>>>>,
    channels_opened: usize,
    sftp_subsystems: usize,
}

impl russh::server::Handler for Conn {
    type Error = russh::Error;

    async fn auth_password(&mut self, _user: &str, _password: &str) -> Result<Auth, Self::Error> {
        if let Some(ms) = env_u64("TORRUS_MOCK_AUTH_DELAY_MS") {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        if fail("TORRUS_MOCK_AUTH_ERROR") {
            return Err(russh::Error::Disconnect);
        }
        if fail("TORRUS_MOCK_AUTH_FAIL") || fail("TORRUS_MOCK_PASSWORD_FAIL") {
            return Ok(Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            });
        }
        Ok(Auth::Accept)
    }

    async fn auth_publickey(
        &mut self,
        _user: &str,
        _key: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if let Some(ms) = env_u64("TORRUS_MOCK_AUTH_DELAY_MS") {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        if fail("TORRUS_MOCK_AUTH_ERROR") {
            return Err(russh::Error::Disconnect);
        }
        if fail("TORRUS_MOCK_AUTH_FAIL") {
            return Ok(Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            });
        }
        Ok(Auth::Accept)
    }

    async fn auth_openssh_certificate(
        &mut self,
        _user: &str,
        _certificate: &russh::keys::Certificate,
    ) -> Result<Auth, Self::Error> {
        if let Some(ms) = env_u64("TORRUS_MOCK_AUTH_DELAY_MS") {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        if fail("TORRUS_MOCK_AUTH_FAIL") {
            return Ok(Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            });
        }
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels_opened += 1;
        if env_u64("TORRUS_MOCK_FAIL_CHANNEL_OPEN_AFTER")
            .is_some_and(|after| self.channels_opened > after as usize)
        {
            reply
                .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        }
        self.channels.lock().await.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if fail("TORRUS_MOCK_FAIL_PTY") {
            return Err(russh::Error::Disconnect);
        }
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if fail("TORRUS_MOCK_FAIL_SHELL") {
            return Err(russh::Error::Disconnect);
        }
        self.shells.insert(channel);
        session.channel_success(channel)?;
        if !fail("TORRUS_MOCK_SILENT_SHELL") {
            session.data(channel, b"mock-shell-ready\r\n".to_vec())?;
        }
        if fail("TORRUS_MOCK_EMPTY_DATA") {
            session.data(channel, Vec::new())?;
        }
        if fail("TORRUS_MOCK_CLOSE_SHELL") {
            session.exit_status_request(channel, 0)?;
            session.eof(channel)?;
            session.close(channel)?;
            return Ok(());
        }
        if let Some(path) = self.stream_file.clone() {
            let Some(channel) = self.channels.lock().await.remove(&channel) else {
                return Ok(());
            };
            tokio::spawn(async move {
                let Ok(mut file) = tokio::fs::File::open(&path).await else {
                    return;
                };
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match tokio::io::AsyncReadExt::read(&mut file, &mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            if channel.data_bytes(buf[..read].to_vec()).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                let _ = channel.eof().await;
                let _ = channel.close().await;
            });
        }
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if fail("TORRUS_MOCK_FAIL_EXEC") {
            session.channel_failure(channel)?;
            return Ok(());
        }
        let command = String::from_utf8_lossy(data);
        if fail("TORRUS_MOCK_FAIL_TMUX_EXEC") && command.contains("tmux") {
            return Err(russh::Error::Disconnect);
        }
        session.channel_success(channel)?;
        self.probes.insert(channel);
        if fail("TORRUS_MOCK_PROBE_BIG") {
            session.data(channel, vec![b'x'; 5000])?;
        } else if !fail("TORRUS_MOCK_NO_PROBE") {
            if command.contains("command -v tmux") && fail("TORRUS_MOCK_TMUX") {
                session.data(channel, b"1\n1000\n".to_vec())?;
            } else if command.contains("id -u") {
                session.data(channel, b"0\n1000\n".to_vec())?;
            }
        }
        session.exit_status_request(channel, 0)?;
        session.eof(channel)?;
        session.close(channel)?;
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if !self.probes.contains(&channel) {
            session.data(
                channel,
                format!("\r\n[mock:resize {col_width}x{row_height}]\r\n").into_bytes(),
            )?;
        }
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.probes.contains(&channel) || !self.shells.contains(&channel) {
            return Ok(());
        }
        if fail("TORRUS_MOCK_DISCONNECT_ON_DATA") {
            let _ = session.disconnect(russh::Disconnect::ByApplication, "", "");
            return Ok(());
        }
        if let Some(ms) = env_u64("TORRUS_MOCK_SLOW_DATA_MS") {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        if data == [3] {
            session.data(channel, b"^C\r\n".to_vec())?;
            return Ok(());
        }
        session.data(channel, data.to_vec())?;
        if data.contains(&b'\r') {
            session.data(channel, b"\r\n".to_vec())?;
        }
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name != "sftp" {
            session.channel_failure(channel_id)?;
            return Ok(());
        }
        if fail("TORRUS_MOCK_NO_SFTP") {
            return Err(russh::Error::Disconnect);
        }
        self.sftp_subsystems += 1;
        if env_u64("TORRUS_MOCK_FAIL_SFTP_SUBSYSTEM_AFTER")
            .is_some_and(|after| self.sftp_subsystems > after as usize)
        {
            return Err(russh::Error::Disconnect);
        }
        if env_u64("TORRUS_MOCK_CLOSE_SFTP_AFTER")
            .is_some_and(|after| self.sftp_subsystems > after as usize)
        {
            let channel = self.channels.lock().await.remove(&channel_id);
            if let Some(channel) = channel {
                let _ = channel.close().await;
            }
            return Ok(());
        }
        let root = match &self.root {
            Some(root) => root.clone(),
            None => {
                session.channel_failure(channel_id)?;
                return Ok(());
            }
        };
        let Some(channel) = self.channels.lock().await.remove(&channel_id) else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        session.channel_success(channel_id)?;
        if fail("TORRUS_MOCK_CLOSE_SFTP") {
            let _ = channel.close().await;
            return Ok(());
        }
        russh_sftp::server::run(channel.into_stream(), SftpSession::new(root)).await;
        Ok(())
    }
}

#[derive(Default)]
struct SftpSession {
    root: PathBuf,
    handles: HashMap<String, HandleKind>,
    counter: u64,
    failed_staging_rename: bool,
    fsyncs: u64,
}

enum HandleKind {
    File {
        file: tokio::fs::File,
        path: PathBuf,
    },
    Dir {
        entries: Vec<(String, std::fs::Metadata)>,
        sent: bool,
    },
}

impl SftpSession {
    fn new(root: PathBuf) -> Self {
        Self {
            root: std::fs::canonicalize(&root).unwrap_or(root),
            handles: HashMap::new(),
            counter: 0,
            failed_staging_rename: false,
            fsyncs: 0,
        }
    }

    fn next_handle(&mut self) -> String {
        self.counter += 1;
        format!("h{}", self.counter)
    }

    fn resolve(&self, path: &str) -> Result<PathBuf, StatusCode> {
        let path = if path.is_empty() || path == "." || path == "/" {
            self.root.clone()
        } else if path.starts_with('/') {
            let absolute = PathBuf::from(path);
            if absolute.starts_with(&self.root) {
                absolute
            } else {
                self.root.join(path.trim_start_matches('/'))
            }
        } else {
            self.root.join(path)
        };
        let mut clean = PathBuf::new();
        for component in path.components() {
            use std::path::Component;
            match component {
                Component::Prefix(prefix) => clean.push(prefix.as_os_str()),
                Component::RootDir => clean.push("/"),
                Component::CurDir => {}
                Component::ParentDir => {
                    clean.pop();
                }
                Component::Normal(part) => clean.push(part),
            }
        }
        if !clean.starts_with(&self.root) {
            return Err(StatusCode::PermissionDenied);
        }
        Ok(clean)
    }

    async fn attrs(&self, path: &Path) -> Result<FileAttributes, StatusCode> {
        let meta = tokio::fs::symlink_metadata(path)
            .await
            .map_err(|_| StatusCode::NoSuchFile)?;
        Ok(attributes(&meta))
    }
}

#[cfg(unix)]
fn attributes(meta: &std::fs::Metadata) -> FileAttributes {
    use std::os::unix::fs::MetadataExt;
    FileAttributes {
        size: if fail("TORRUS_MOCK_NO_STAT_SIZE") {
            None
        } else {
            Some(meta.size())
        },
        uid: Some(meta.uid()),
        user: None,
        gid: Some(meta.gid()),
        group: None,
        permissions: Some(meta.mode()),
        atime: Some(meta.atime() as u32),
        mtime: Some(meta.mtime() as u32),
    }
}

#[cfg(not(unix))]
fn attributes(meta: &std::fs::Metadata) -> FileAttributes {
    FileAttributes {
        size: Some(meta.len()),
        permissions: meta
            .permissions()
            .readonly()
            .then_some(0o444)
            .or(Some(0o644)),
        mtime: meta
            .modified()
            .ok()
            .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|value| value.as_secs() as u32),
        ..Default::default()
    }
}

impl russh_sftp::server::Handler for SftpSession {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        let mut version = Version::new();
        if fail("TORRUS_MOCK_POSIX_RENAME") {
            version.extensions.insert(
                russh_sftp::extensions::POSIX_RENAME.to_string(),
                "1".to_string(),
            );
        }
        if fail("TORRUS_MOCK_FSYNC") {
            version
                .extensions
                .insert(russh_sftp::extensions::FSYNC.to_string(), "1".to_string());
        }
        Ok(version)
    }

    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> Result<Packet, Self::Error> {
        if request == russh_sftp::extensions::FSYNC {
            self.fsyncs += 1;
            let fail_at = env_u64("TORRUS_MOCK_FAIL_FSYNC_AFTER");
            if fail("TORRUS_MOCK_FAIL_FSYNC") || fail_at.is_some_and(|at| self.fsyncs >= at) {
                return Err(StatusCode::Failure);
            }
            return Ok(Packet::Status(ok_status(id)));
        }
        if request != russh_sftp::extensions::POSIX_RENAME {
            return Err(StatusCode::OpUnsupported);
        }
        if fail("TORRUS_MOCK_FAIL_POSIX_RENAME") {
            return Err(StatusCode::Failure);
        }
        let mut bytes = bytes::Bytes::from(data);
        let extension: russh_sftp::extensions::PosixRenameExtension =
            russh_sftp::de::from_bytes(&mut bytes).map_err(|_| StatusCode::BadMessage)?;
        let old = self.resolve(extension.oldpath.as_str())?;
        let new = self.resolve(extension.newpath.as_str())?;
        std::fs::rename(&old, &new).map_err(|_| StatusCode::Failure)?;
        Ok(Packet::Status(ok_status(id)))
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        if fail("TORRUS_MOCK_FAIL_REALPATH") {
            return Err(StatusCode::Failure);
        }
        let resolved = self.resolve(&path)?;
        let real = match tokio::fs::canonicalize(&resolved).await {
            Ok(target) if target.starts_with(&self.root) => target,
            Ok(_) => return Err(StatusCode::PermissionDenied),
            Err(_) => resolved,
        };
        Ok(Name {
            id,
            files: vec![File::dummy(real.to_string_lossy().into_owned())],
        })
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        if fail("TORRUS_MOCK_FAIL_STAT") {
            return Err(StatusCode::Failure);
        }
        let path = self.resolve(&path)?;
        let meta = tokio::fs::metadata(&path)
            .await
            .map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Attrs {
            id,
            attrs: attributes(&meta),
        })
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        if fail("TORRUS_MOCK_FAIL_STAT") {
            return Err(StatusCode::Failure);
        }
        let path = self.resolve(&path)?;
        Ok(Attrs {
            id,
            attrs: self.attrs(&path).await?,
        })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        pflags: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        if fail("TORRUS_MOCK_FAIL_OPEN") {
            return Err(StatusCode::Failure);
        }
        let path = self.resolve(&filename)?;
        let mut options = tokio::fs::OpenOptions::new();
        options.read(pflags.contains(OpenFlags::READ));
        options.write(pflags.contains(OpenFlags::WRITE));
        options.append(pflags.contains(OpenFlags::APPEND));
        options.create(pflags.contains(OpenFlags::CREATE));
        options.truncate(pflags.contains(OpenFlags::TRUNCATE));
        let file = options.open(&path).await.map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
            std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
            _ => StatusCode::Failure,
        })?;
        if let Some(mode) = attrs.permissions {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ =
                    tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).await;
            }
            #[cfg(not(unix))]
            let _ = mode;
        }
        let handle = self.next_handle();
        self.handles
            .insert(handle.clone(), HandleKind::File { file, path });
        Ok(Handle {
            id,
            handle: handle.into(),
        })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        let key = handle_key(&handle);
        self.handles.remove(key.as_str());
        Ok(ok_status(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        if fail("TORRUS_MOCK_FAIL_READ") {
            return Err(StatusCode::Failure);
        }
        let key = handle_key(&handle);
        let Some(HandleKind::File { file, .. }) = self.handles.get_mut(key.as_str()) else {
            return Err(StatusCode::Failure);
        };
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|_| StatusCode::Failure)?;
        let mut data = vec![0u8; len as usize];
        let read = file
            .read(&mut data)
            .await
            .map_err(|_| StatusCode::Failure)?;
        data.truncate(read);
        Ok(Data { id, data })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        if fail("TORRUS_MOCK_FAIL_WRITE") {
            return Err(StatusCode::Failure);
        }
        let key = handle_key(&handle);
        let Some(HandleKind::File { file, .. }) = self.handles.get_mut(key.as_str()) else {
            return Err(StatusCode::Failure);
        };
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|_| StatusCode::Failure)?;
        file.write_all(&data)
            .await
            .map_err(|_| StatusCode::Failure)?;
        Ok(ok_status(id))
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
        let key = handle_key(&handle);
        let Some(HandleKind::File { file, .. }) = self.handles.get_mut(key.as_str()) else {
            return Err(StatusCode::Failure);
        };
        let meta = file.metadata().await.map_err(|_| StatusCode::Failure)?;
        Ok(Attrs {
            id,
            attrs: attributes(&meta),
        })
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: SftpString,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        if fail("TORRUS_MOCK_FAIL_SETSTAT") {
            return Err(StatusCode::Failure);
        }
        let path = self.resolve(&path)?;
        apply_attrs(&path, &attrs).await?;
        Ok(ok_status(id))
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        handle: SftpHandle,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        if fail("TORRUS_MOCK_FAIL_SETSTAT") {
            return Err(StatusCode::Failure);
        }
        let key = handle_key(&handle);
        let Some(HandleKind::File { path, .. }) = self.handles.get(key.as_str()) else {
            return Err(StatusCode::Failure);
        };
        let path = path.clone();
        apply_attrs(&path, &attrs).await?;
        Ok(ok_status(id))
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, Self::Error> {
        if fail("TORRUS_MOCK_FAIL_READDIR") {
            return Err(StatusCode::Failure);
        }
        let path = self.resolve(&path)?;
        if let Ok(fragment) = std::env::var("TORRUS_MOCK_FAIL_READDIR_PATH")
            && !fragment.is_empty()
            && path.to_string_lossy().contains(&fragment)
        {
            return Err(StatusCode::Failure);
        }
        let mut reader = tokio::fs::read_dir(&path)
            .await
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
                std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
                _ => StatusCode::Failure,
            })?;
        let mut entries = Vec::new();
        while let Some(entry) = reader.next_entry().await.map_err(|_| StatusCode::Failure)? {
            if let Ok(meta) = std::fs::symlink_metadata(entry.path()) {
                entries.push((entry.file_name().to_string_lossy().into_owned(), meta));
            }
        }
        let handle = self.next_handle();
        self.handles.insert(
            handle.clone(),
            HandleKind::Dir {
                entries,
                sent: false,
            },
        );
        Ok(Handle {
            id,
            handle: handle.into(),
        })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let key = handle_key(&handle);
        let Some(HandleKind::Dir { entries, sent }) = self.handles.get_mut(key.as_str()) else {
            return Err(StatusCode::Failure);
        };
        if *sent {
            return Err(StatusCode::Eof);
        }
        *sent = true;
        let files = entries
            .drain(..)
            .map(|(name, meta)| File::new(name, attributes(&meta)))
            .collect();
        Ok(Name { id, files })
    }

    async fn remove(&mut self, id: u32, filename: SftpString) -> Result<Status, Self::Error> {
        if fail("TORRUS_MOCK_FAIL_REMOVE") {
            return Err(StatusCode::Failure);
        }
        let path = self.resolve(&filename)?;
        tokio::fs::remove_file(&path)
            .await
            .map_err(|_| StatusCode::Failure)?;
        Ok(ok_status(id))
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: SftpString,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        if fail("TORRUS_MOCK_FAIL_MKDIR") {
            return Err(StatusCode::Failure);
        }
        let path = self.resolve(&path)?;
        std::fs::create_dir(&path).map_err(|_| StatusCode::Failure)?;
        apply_attrs(&path, &attrs).await?;
        Ok(ok_status(id))
    }

    async fn rmdir(&mut self, id: u32, path: SftpString) -> Result<Status, Self::Error> {
        if fail("TORRUS_MOCK_FAIL_REMOVE") {
            return Err(StatusCode::Failure);
        }
        if fail("TORRUS_MOCK_RMDIR_PERMISSION") {
            return Err(StatusCode::PermissionDenied);
        }
        let path = self.resolve(&path)?;
        std::fs::remove_dir(&path).map_err(|_| StatusCode::Failure)?;
        Ok(ok_status(id))
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: SftpString,
        newpath: SftpString,
    ) -> Result<Status, Self::Error> {
        if let Some(ms) = env_u64("TORRUS_MOCK_SLOW_RENAME_MS") {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        if fail("TORRUS_MOCK_FAIL_RENAME") {
            return Err(StatusCode::Failure);
        }
        let old = self.resolve(&oldpath)?;
        let new = self.resolve(&newpath)?;
        let staging = oldpath.contains("upload-part-");
        if fail("TORRUS_MOCK_FAIL_STAGING_RENAME") && staging {
            return Err(StatusCode::Failure);
        }
        if fail("TORRUS_MOCK_FAIL_FIRST_STAGING_RENAME") && staging && !self.failed_staging_rename {
            self.failed_staging_rename = true;
            return Err(StatusCode::Failure);
        }
        if fail("TORRUS_MOCK_RENAME_EXISTING_FAIL") && new.exists() {
            return Err(StatusCode::Failure);
        }
        std::fs::rename(&old, &new).map_err(|_| StatusCode::Failure)?;
        Ok(ok_status(id))
    }

    async fn readlink(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        let path = self.resolve(&path)?;
        let target = tokio::fs::read_link(&path)
            .await
            .map_err(|_| StatusCode::Failure)?;
        Ok(Name {
            id,
            files: vec![File::dummy(target.to_string_lossy().into_owned())],
        })
    }

    async fn symlink(
        &mut self,
        id: u32,
        linkpath: SftpString,
        targetpath: SftpString,
    ) -> Result<Status, Self::Error> {
        let link = self.resolve(&linkpath)?;
        #[cfg(unix)]
        tokio::fs::symlink(&targetpath, &link)
            .await
            .map_err(|_| StatusCode::Failure)?;
        #[cfg(not(unix))]
        let _ = (&targetpath, &link);
        Ok(ok_status(id))
    }
}

async fn apply_attrs(path: &Path, attrs: &FileAttributes) -> Result<(), StatusCode> {
    if let Some(mode) = attrs.permissions {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .await
                .map_err(|_| StatusCode::Failure)?;
        }
        #[cfg(not(unix))]
        let _ = (path, mode);
    }
    Ok(())
}

fn handle_key(handle: &SftpHandle) -> String {
    String::from_utf8_lossy(handle.as_bytes()).into_owned()
}

fn ok_status(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: "Ok".to_string(),
        language_tag: "en-US".to_string(),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = env_logger::builder().is_test(false).try_init();
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(2222);
    let root = std::env::var_os("TORRUS_MOCK_ROOT").map(PathBuf::from);
    let stream_file = std::env::var_os("TORRUS_MOCK_STREAM_FILE").map(PathBuf::from);
    let mut rng = {
        use rand010::SeedableRng as _;
        rand010::rngs::StdRng::try_from_rng(&mut rand010::rngs::SysRng)?
    };
    let config = russh::server::Config {
        auth_rejection_time: Duration::from_millis(10),
        auth_rejection_time_initial: Some(Duration::from_millis(0)),
        keys: vec![russh::keys::PrivateKey::random(
            &mut rng,
            russh::keys::ssh_key::Algorithm::Ed25519,
        )?],
        ..Default::default()
    };
    let mut server = Server {
        root,
        stream_file,
        channels: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
    };
    server
        .run_on_address(Arc::new(config), ("127.0.0.1", port))
        .await?;
    Ok(())
}
