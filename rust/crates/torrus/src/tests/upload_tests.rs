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

    let mut invalid_tab = std::collections::HashMap::new();
    invalid_tab.insert("session_id".to_string(), "abc".to_string());
    invalid_tab.insert("tab_id".to_string(), "bad!".to_string());
    let response = uploads
        .init(Query(invalid_tab), Json(json!({"filename": "a.txt"})))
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

#[cfg(feature = "ldap")]
use std::collections::HashMap;

#[cfg(feature = "ldap")]
struct Mini;

#[cfg(feature = "ldap")]
impl russh_sftp::server::Handler for Mini {
    type Error = russh_sftp::protocol::StatusCode;

    fn unimplemented(&self) -> Self::Error {
        russh_sftp::protocol::StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<russh_sftp::protocol::Version, Self::Error> {
        Ok(russh_sftp::protocol::Version::new())
    }
}

#[cfg(feature = "ldap")]
#[tokio::test]
async fn audit_info_reads_live_upload_metadata() {
    let (uploads, _config) = store(2);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        russh_sftp::server::run(server_io, Mini).await;
    });
    let client = russh_sftp::client::SftpSession::new(client_io)
        .await
        .unwrap();
    let permit = uploads.permits.clone().try_acquire_owned().unwrap();
    let session = Arc::new(UploadSession {
        id: "upload".to_string(),
        remote_session_id: "session".to_string(),
        tab_id: "tab".to_string(),
        resolved: "/dest.txt".to_string(),
        size: 42,
        directory: "/".to_string(),
        filename: "dest.txt".to_string(),
        staging: "/staging".to_string(),
        destination: "/dest.txt".to_string(),
        client: Arc::new(client),
        file: Mutex::new(None),
        ranges: Mutex::new(RangeTracker::default()),
        _permit: permit,
        closing: AtomicBool::new(false),
        last_touch: AtomicU64::new(0),
        expires_at: AtomicU64::new(0),
    });
    uploads.sessions.insert("upload".to_string(), session);
    assert_eq!(
        uploads.audit_info("upload"),
        Some(("tab".to_string(), "/dest.txt".to_string(), 42))
    );
    assert_eq!(uploads.audit_info("missing"), None);
}

#[test]
fn new_ranges_insert_between_existing_spans() {
    let mut ranges = RangeTracker::default();
    ranges.add(0, 10);
    ranges.add(20, 30);
    ranges.add(40, 50);
    ranges.add(12, 18);
    assert_eq!(
        ranges.to_json(),
        vec![(0, 10), (12, 18), (20, 30), (40, 50)]
    );
}
