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
fn account_parsers_skip_empty_comments_and_invalid_ids() {
    assert!(parse_passwd("\n# comment\nroot:x:bad\n").is_empty());
    assert!(parse_group("\n# comment\nroot:x:bad\n").is_empty());
}

#[test]
fn account_cache_is_fresh_only_within_the_window() {
    assert!(!account_cache_fresh(0, 1_000));
    assert!(account_cache_fresh(1_000, 1_000));
    assert!(account_cache_fresh(1_000, 1_059));
    assert!(!account_cache_fresh(1_000, 1_060));
}

#[test]
fn staging_names_are_hidden_and_stable() {
    let name = staging_name("report.txt", "abc123");
    assert_eq!(name, ".report.txt.upload-part-abc123");
    assert!(is_staging_name(&name));
    assert!(!is_staging_name("report.txt"));
}

#[test]
fn source_tabs_match_session_and_source() {
    assert!(source_matches("s", "a", "s", "a"));
    assert!(!source_matches("s", "b", "s", "a"));
    assert!(!source_matches("t", "a", "s", "a"));
    assert!(!source_matches("t", "b", "s", "a"));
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
    assert_eq!(path_ancestors("/a/b/c"), vec!["/a", "/a/b", "/a/b/c"]);
    assert_eq!(path_ancestors_within("/a/b", "/a"), vec!["/a/b"]);
    assert_eq!(path_ancestors_within("/a", "/a"), Vec::<String>::new());
    assert_eq!(path_ancestors_within("/a/b", "/"), vec!["/a", "/a/b"]);
    assert_eq!(path_ancestors_within("/a/b", ""), vec!["/a", "/a/b"]);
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
    manager.close_tab("missing").await;
    manager.close_for_source("session", "missing").await;
    manager.close_for_session("session").await;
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
        manager
            .open_upload_handle("missing", "s", "/", "x", "u")
            .await
            .err()
            .unwrap()
            .code,
        "CONNECTION_CLOSED"
    );
}

#[test]
fn error_helpers_map_transport_failures() {
    assert_eq!(sftp_connection_closed(()).code, "CONNECTION_CLOSED");
    assert!(!sftp_protocol_error("boom").message.is_empty());
    assert_eq!(sftp_handshake_error("boom").code, "TRANSFER_FAILED");
    let path = sftp_path_error::<&str>("/x")("boom");
    assert!(!path.message.is_empty());
}

#[tokio::test]
async fn write_zip_breaks_cleanly_when_entry_cannot_be_started() {
    use russh_sftp::protocol::{Handle, OpenFlags, Status, StatusCode, Version};

    struct OpenServer;

    impl russh_sftp::server::Handler for OpenServer {
        type Error = StatusCode;

        fn unimplemented(&self) -> Self::Error {
            StatusCode::OpUnsupported
        }

        async fn init(
            &mut self,
            _version: u32,
            _extensions: HashMap<String, String>,
        ) -> Result<Version, Self::Error> {
            Ok(Version::new())
        }

        async fn open(
            &mut self,
            id: u32,
            _filename: String,
            _pflags: OpenFlags,
            _attrs: FileAttributes,
        ) -> Result<Handle, Self::Error> {
            Ok(Handle {
                id,
                handle: "h1".into(),
            })
        }

        async fn close(
            &mut self,
            id: u32,
            _handle: russh_sftp::protocol::SftpHandle,
        ) -> Result<Status, Self::Error> {
            Ok(Status {
                id,
                status_code: StatusCode::Ok,
                error_message: String::new(),
                language_tag: String::new(),
            })
        }
    }

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        russh_sftp::server::run(server_io, OpenServer).await;
    });
    let session = russh_sftp::client::SftpSession::new(client_io)
        .await
        .unwrap();
    let (reader, writer) = tokio::io::duplex(1);
    drop(reader);
    let result = write_zip(
        &session,
        vec![ZipItem {
            path: "/a.txt".to_string(),
            arcname: "a.txt".to_string(),
            size: 1,
        }],
        writer,
    )
    .await;
    assert!(result.is_err());
}
