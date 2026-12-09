use super::*;
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Extension};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::get;
use tower::ServiceExt as _;

fn state(proxies: &[&str], require_auth: bool) -> TrustedAuthState {
    let config = Config {
        trusted_auth_proxies: proxies.iter().map(|value| value.to_string()).collect(),
        auth_user_header: "X-Forwarded-User".to_string(),
        require_auth,
        ..Config::default()
    };
    TrustedAuthState::from_config(&config).unwrap().unwrap()
}

fn app(state: TrustedAuthState) -> Router {
    Router::new()
        .route(
            "/",
            get(|user: Option<Extension<AuthUser>>| async move {
                user.map(|Extension(user)| user.username)
                    .unwrap_or_else(|| "anonymous".to_string())
            }),
        )
        .route("/healthz", get(|| async { "ok" }))
        .route(
            "/header",
            get(|headers: HeaderMap| async move {
                headers
                    .get("x-forwarded-user")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_string()
            }),
        )
        .layer(axum::middleware::from_fn_with_state(state, middleware))
}

fn request(path: &str, user: Option<&str>, peer: &str) -> Request<Body> {
    let mut builder = Request::builder().uri(path);
    if let Some(user) = user {
        builder = builder.header("X-Forwarded-User", user);
    }
    let mut request = builder.body(Body::empty()).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    request
}

async fn body(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn trusted_peer_gets_the_header_identity() {
    let app = app(state(&["127.0.0.1/32"], false));
    let response = app
        .clone()
        .oneshot(request("/", Some("alice"), "127.0.0.1:1234"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body(response).await, "alice");

    let stripped = app
        .oneshot(request("/header", Some("alice"), "127.0.0.1:1234"))
        .await
        .unwrap();
    assert_eq!(body(stripped).await, "");
}

#[tokio::test]
async fn untrusted_peers_cannot_supply_the_identity() {
    let app = app(state(&["127.0.0.1/32"], false));
    let response = app
        .oneshot(request("/", Some("mallory"), "10.0.0.5:1234"))
        .await
        .unwrap();
    assert_eq!(body(response).await, "anonymous");
}

#[tokio::test]
async fn require_auth_rejects_missing_and_untrusted_identities() {
    let app = app(state(&["127.0.0.1/32"], true));
    let missing = app
        .clone()
        .oneshot(request("/", None, "127.0.0.1:1234"))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

    let untrusted = app
        .clone()
        .oneshot(request("/", Some("alice"), "10.0.0.5:1234"))
        .await
        .unwrap();
    assert_eq!(untrusted.status(), StatusCode::UNAUTHORIZED);

    let public = app
        .oneshot(request("/healthz", None, "10.0.0.5:1234"))
        .await
        .unwrap();
    assert_eq!(public.status(), StatusCode::OK);
    assert_eq!(body(public).await, "ok");
}

#[test]
fn config_validation_rejects_bad_sources_and_headers() {
    let config = Config {
        trusted_auth_proxies: Vec::new(),
        require_auth: true,
        ..Config::default()
    };
    assert!(TrustedAuthState::from_config(&config).is_err());

    let config = Config {
        trusted_auth_proxies: vec!["not-a-cidr".to_string()],
        ..Config::default()
    };
    assert!(TrustedAuthState::from_config(&config).is_err());

    let config = Config {
        trusted_auth_proxies: vec!["127.0.0.1/32".to_string()],
        auth_user_header: "bad header".to_string(),
        ..Config::default()
    };
    assert!(TrustedAuthState::from_config(&config).is_err());

    assert!(valid_username("alice"));
    assert!(!valid_username(""));
    assert!(!valid_username("bad\nname"));
    assert!(!valid_username(&"x".repeat(129)));
}

#[test]
fn public_paths_exclude_api_and_metrics_and_strip_spoofed_headers() {
    assert!(is_public("/healthz"));
    assert!(is_public("/favicon.svg"));
    assert!(is_public("/favicon.ico"));
    assert!(is_public("/apple-touch-icon.png"));
    assert!(is_public("/manifest.webmanifest"));
    assert!(!is_public("/metrics"));
    assert!(!is_public("/api/v1"));
    assert!(!is_public("/api/v1/sessions"));
    assert!(!is_public("/"));
    assert!(!is_public("/api/v2"));
}
