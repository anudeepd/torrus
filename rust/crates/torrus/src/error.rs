//! Error shapes shared by the socket and HTTP layers.

use axum::http::StatusCode;
use serde::Serialize;

/// A failure that is reported to the browser as `ssh:error`.
#[derive(Debug, Clone, Serialize)]
pub struct SshFailure {
    pub code: &'static str,
    pub message: String,
}

impl SshFailure {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid_request() -> Self {
        Self::new("invalid_request", "Missing required fields.")
    }

    pub fn auth_failed() -> Self {
        Self::new(
            "auth_failed",
            "Authentication failed. Check username and password.",
        )
    }

    pub fn timeout() -> Self {
        Self::new("timeout", "Connection timed out after 20 seconds.")
    }

    pub fn unreachable() -> Self {
        Self::new("host_unreachable", "Cannot reach host.")
    }

    pub fn private_blocked() -> Self {
        Self::new(
            "private_host_blocked",
            "Connections to private, loopback, link-local or shared (CGNAT) addresses are not allowed. \
             Set TORRUS_ALLOW_PRIVATE_HOSTS=true to allow them.",
        )
    }

    pub fn capacity() -> Self {
        Self::new(
            "capacity_reached",
            "The server is at its session limit. Close a session and try again.",
        )
    }

    pub fn session_limit() -> Self {
        Self::new("session_limit", "Too many active sessions.")
    }

    pub fn rate_limited() -> Self {
        Self::new("rate_limited", "Too many connection attempts. Please wait.")
    }
}

/// SFTP failures use stable codes so the existing browser error copy keeps
/// working.
#[derive(Debug, Clone, Serialize)]
pub struct SftpError {
    pub code: &'static str,
    pub message: String,
}

impl SftpError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn not_found(path: &str) -> Self {
        Self::new("FILE_NOT_FOUND", format!("File not found: {path}"))
    }

    pub fn permission(path: &str) -> Self {
        Self::new("PERMISSION_DENIED", format!("Permission denied: {path}"))
    }

    pub fn connection_closed() -> Self {
        Self::new(
            "CONNECTION_CLOSED",
            "SSH connection lost. Reconnect to continue.",
        )
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::new("TRANSFER_FAILED", message)
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("INVALID_REQUEST", message)
    }

    pub fn status(&self) -> StatusCode {
        match self.code {
            "FILE_NOT_FOUND" => StatusCode::NOT_FOUND,
            "PERMISSION_DENIED" => StatusCode::FORBIDDEN,
            "INVALID_REQUEST" | "INVALID_DESTINATION" => StatusCode::BAD_REQUEST,
            "TRANSFER_TOO_LARGE" | "ARCHIVE_TOO_LARGE" => StatusCode::PAYLOAD_TOO_LARGE,
            "CONNECTION_CLOSED" => StatusCode::BAD_GATEWAY,
            _ => StatusCode::BAD_GATEWAY,
        }
    }
}

impl std::fmt::Display for SftpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for SftpError {}

impl From<russh_sftp::client::error::Error> for SftpError {
    fn from(err: russh_sftp::client::error::Error) -> Self {
        map_sftp_error(err, "")
    }
}

/// Map a low-level SFTP/IO error to the stable wire codes.
pub fn map_sftp_error(err: impl std::fmt::Display, path: &str) -> SftpError {
    let message = err.to_string();
    let lower = message.to_ascii_lowercase();
    if lower.contains("no such file") || lower.contains("not found") || lower.contains("enoent") {
        return SftpError::not_found(path);
    }
    if lower.contains("permission denied") || lower.contains("eacces") || lower.contains("eperm") {
        return SftpError::permission(path);
    }
    if lower.contains("not empty") || lower.contains("enotempty") {
        return SftpError::new(
            "DIRECTORY_NOT_EMPTY",
            format!("Directory is not empty: {path}"),
        );
    }
    if lower.contains("closed")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("epipe")
        || lower.contains("not connected")
        || lower.contains("eof")
    {
        return SftpError::connection_closed();
    }
    SftpError::failed(if message.trim().is_empty() {
        "Transfer failed. Check connection and retry.".to_string()
    } else {
        message
    })
}

/// Map an SSH-level failure onto the browser's stable codes.
pub fn map_ssh_error(err: &russh::Error) -> SshFailure {
    match err {
        russh::Error::WrongServerSig
        | russh::Error::UnknownKey
        | russh::Error::KeyChanged { .. } => {
            SshFailure::new("host_key_mismatch", "The host key changed or was rejected.")
        }
        russh::Error::ConnectionTimeout => SshFailure::timeout(),
        russh::Error::IO(_) | russh::Error::SendError | russh::Error::Disconnect => {
            SshFailure::unreachable()
        }
        _ => SshFailure::new("ssh_error", "SSH connection failed."),
    }
}

#[cfg(test)]
#[path = "tests/error_tests.rs"]
mod tests;
