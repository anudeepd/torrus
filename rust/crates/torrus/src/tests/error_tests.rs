use super::*;

#[test]
fn ssh_failure_codes_are_stable() {
    let cases = [
        (SshFailure::invalid_request(), "invalid_request"),
        (SshFailure::auth_failed(), "auth_failed"),
        (SshFailure::timeout(), "timeout"),
        (SshFailure::unreachable(), "host_unreachable"),
        (SshFailure::private_blocked(), "private_host_blocked"),
        (SshFailure::capacity(), "capacity_reached"),
        (SshFailure::session_limit(), "session_limit"),
        (SshFailure::rate_limited(), "rate_limited"),
    ];
    for (failure, code) in cases {
        assert_eq!(failure.code, code);
        assert!(!failure.message.is_empty());
    }
    assert_eq!(SshFailure::new("x", "y").message, "y");
}

#[test]
fn sftp_status_mapping_covers_every_code() {
    let cases = [
        ("FILE_NOT_FOUND", StatusCode::NOT_FOUND),
        ("PERMISSION_DENIED", StatusCode::FORBIDDEN),
        ("INVALID_REQUEST", StatusCode::BAD_REQUEST),
        ("INVALID_DESTINATION", StatusCode::BAD_REQUEST),
        ("TRANSFER_TOO_LARGE", StatusCode::PAYLOAD_TOO_LARGE),
        ("ARCHIVE_TOO_LARGE", StatusCode::PAYLOAD_TOO_LARGE),
        ("CONNECTION_CLOSED", StatusCode::BAD_GATEWAY),
        ("SOMETHING_ELSE", StatusCode::BAD_GATEWAY),
    ];
    for (code, status) in cases {
        assert_eq!(SftpError::new(code, "message").status(), status);
    }
    assert_eq!(SftpError::not_found("/x").message, "File not found: /x");
    assert_eq!(SftpError::permission("/x").message, "Permission denied: /x");
    assert_eq!(
        SftpError::connection_closed().message,
        "SSH connection lost. Reconnect to continue."
    );
    assert_eq!(SftpError::failed("bad").code, "TRANSFER_FAILED");
    assert_eq!(SftpError::invalid("bad").code, "INVALID_REQUEST");
    assert_eq!(SftpError::new("A", "B").to_string(), "A: B");
}

#[test]
fn sftp_error_mapping_covers_known_io_shapes() {
    for message in ["no such file", "not found", "ENOENT"] {
        assert_eq!(map_sftp_error(message, "/x").code, "FILE_NOT_FOUND");
    }
    for message in ["permission denied", "EACCES", "EPERM"] {
        assert_eq!(map_sftp_error(message, "/x").code, "PERMISSION_DENIED");
    }
    for message in ["not empty", "ENOTEMPTY"] {
        assert_eq!(map_sftp_error(message, "/x").code, "DIRECTORY_NOT_EMPTY");
    }
    for message in [
        "closed",
        "connection reset",
        "broken pipe",
        "EPIPE",
        "not connected",
        "EOF",
    ] {
        assert_eq!(map_sftp_error(message, "/x").code, "CONNECTION_CLOSED");
    }
    assert_eq!(map_sftp_error("boom", "/x").message, "boom");
    assert_eq!(
        map_sftp_error("", "/x").message,
        "Transfer failed. Check connection and retry."
    );
    assert_eq!(
        SftpError::from(russh_sftp::client::error::Error::Timeout).code,
        "TRANSFER_FAILED"
    );
}

#[test]
fn ssh_error_mapping_covers_every_arm() {
    assert_eq!(
        map_ssh_error(&russh::Error::WrongServerSig).code,
        "host_key_mismatch"
    );
    assert_eq!(
        map_ssh_error(&russh::Error::UnknownKey).code,
        "host_key_mismatch"
    );
    assert_eq!(
        map_ssh_error(&russh::Error::KeyChanged { line: 3 }).code,
        "host_key_mismatch"
    );
    assert_eq!(
        map_ssh_error(&russh::Error::ConnectionTimeout).code,
        "timeout"
    );
    assert_eq!(
        map_ssh_error(&russh::Error::IO(std::io::Error::other("x"))).code,
        "host_unreachable"
    );
    assert_eq!(
        map_ssh_error(&russh::Error::SendError).code,
        "host_unreachable"
    );
    assert_eq!(
        map_ssh_error(&russh::Error::Disconnect).code,
        "host_unreachable"
    );
    assert_eq!(
        map_ssh_error(&russh::Error::NotAuthenticated).code,
        "ssh_error"
    );
}
