//! Target resolution and the private-host SSRF guard.
//!
//! Resolution happens once and the resulting addresses are the ones the SSH
//! client dials, so a hostname cannot pass the guard and then resolve to a
//! different (private) address during the connect (DNS rebinding).

use std::net::{IpAddr, SocketAddr};

use crate::error::SshFailure;
use crate::util::is_non_public_ip;

pub async fn resolve_target(
    host: &str,
    port: u16,
    allow_private: bool,
) -> Result<Vec<SocketAddr>, SshFailure> {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        return Err(SshFailure::invalid_request());
    }
    let literal = host.parse::<IpAddr>().ok();
    let addrs: Vec<SocketAddr> = if let Some(ip) = literal {
        vec![SocketAddr::new(ip, port)]
    } else {
        let resolved = tokio::net::lookup_host((host, port)).await.map_err(|err| {
            tracing::debug!(host, %err, "target resolution failed");
            SshFailure::unreachable()
        })?;
        dedupe_addrs(resolved)
    };
    validate_addrs(addrs, allow_private)
}

fn dedupe_addrs(addrs: impl IntoIterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = Vec::new();
    for addr in addrs {
        if !out.contains(&addr) {
            out.push(addr);
        }
    }
    out
}

fn validate_addrs(
    mut addrs: Vec<SocketAddr>,
    allow_private: bool,
) -> Result<Vec<SocketAddr>, SshFailure> {
    if addrs.is_empty() {
        return Err(SshFailure::unreachable());
    }
    if !allow_private && addrs.iter().any(|addr| is_non_public_ip(addr.ip())) {
        return Err(SshFailure::private_blocked());
    }
    // Prefer IPv4 first for compatibility with older servers; the resolver
    // order is otherwise preserved.
    addrs.sort_by_key(|addr| match addr {
        SocketAddr::V4(_) => 0,
        SocketAddr::V6(_) => 1,
    });
    Ok(addrs)
}

#[cfg(test)]
#[path = "tests/netcheck_tests.rs"]
mod tests;
