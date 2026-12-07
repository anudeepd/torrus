//! Trusted reverse-proxy authentication.
//!
//! A username header is accepted only when the direct TCP peer is inside one of
//! the configured CIDRs. Embedded LDAP wins when both sources are configured.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderName, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ipnet::IpNet;
use ldapgate::{AuthMethod, AuthUser};
use serde_json::json;

use crate::config::Config;

#[derive(Clone)]
pub struct TrustedAuthState {
    networks: Vec<IpNet>,
    header: HeaderName,
    require_auth: bool,
}

impl TrustedAuthState {
    pub fn from_config(config: &Config) -> anyhow::Result<Option<Self>> {
        if config.trusted_auth_proxies.is_empty() {
            if config.require_auth {
                anyhow::bail!(
                    "--require-auth needs --trusted-auth-proxy or --ldap-config. \
                     Without it every request would be rejected."
                );
            }
            return Ok(None);
        }
        let mut networks = Vec::new();
        for value in &config.trusted_auth_proxies {
            let network: IpNet = value
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid trusted proxy CIDR: {value}"))?;
            networks.push(network);
        }
        let header = HeaderName::from_bytes(config.auth_user_header.as_bytes())
            .map_err(|_| anyhow::anyhow!("invalid authentication header name"))?;
        Ok(Some(Self {
            networks,
            header,
            require_auth: config.require_auth,
        }))
    }
}

pub async fn middleware(
    State(state): State<TrustedAuthState>,
    mut request: Request,
    next: Next,
) -> Response {
    if is_public(request.uri().path()) {
        return next.run(request).await;
    }
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    let trusted = peer.is_some_and(|peer| {
        state
            .networks
            .iter()
            .any(|network| network.contains(&peer.ip()))
    });
    let username = if trusted {
        request
            .headers()
            .get(&state.header)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| valid_username(value))
            .map(str::to_string)
    } else {
        None
    };
    request.headers_mut().remove(&state.header);
    match username {
        Some(username) => {
            request.extensions_mut().insert(AuthUser {
                username,
                display_name: None,
                groups: Vec::new(),
                method: AuthMethod::Session,
            });
            next.run(request).await
        }
        None if state.require_auth => (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"ok": false, "code": "auth_required", "message": "Authentication required."})),
        )
            .into_response(),
        None => next.run(request).await,
    }
}

fn is_public(path: &str) -> bool {
    path == "/healthz" || path == "/metrics" || path == "/api/v1" || path.starts_with("/api/v1/")
}

fn valid_username(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.chars().any(|character| character.is_control())
}

#[cfg(test)]
#[path = "tests/trusted_auth_tests.rs"]
mod tests;
