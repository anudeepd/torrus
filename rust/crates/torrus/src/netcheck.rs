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
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn literal_loopback_is_refused() {
        let err = resolve_target("127.0.0.1", 22, false).await.unwrap_err();
        assert_eq!(err.code, "private_host_blocked");
    }

    #[tokio::test]
    async fn literal_public_is_allowed() {
        let addrs = resolve_target("1.1.1.1", 22, false).await.unwrap();
        assert_eq!(addrs.len(), 1);
    }

    #[tokio::test]
    async fn opt_in_allows_loopback() {
        let addrs = resolve_target("127.0.0.1", 22, true).await.unwrap();
        assert_eq!(addrs[0].port(), 22);
    }

    #[tokio::test]
    async fn empty_host_is_rejected() {
        let err = resolve_target("  []  ", 22, false).await.unwrap_err();
        assert_eq!(err.code, "invalid_request");
    }

    #[tokio::test]
    async fn unresolved_host_is_unreachable() {
        let err = resolve_target("definitely-not-a-host.invalid", 22, false)
            .await
            .unwrap_err();
        assert_eq!(err.code, "host_unreachable");
    }

    #[tokio::test]
    async fn hostname_resolution_returns_sorted_addresses() {
        let addrs = resolve_target("localhost", 22, true).await.unwrap();
        assert!(!addrs.is_empty());
        assert!(
            addrs
                .windows(2)
                .all(|pair| !(pair[0].is_ipv6() && pair[1].is_ipv4()))
        );
        let v6 = resolve_target("::1", 22, true).await.unwrap();
        assert!(matches!(v6[0], SocketAddr::V6(_)));
    }

    #[test]
    fn duplicate_addresses_are_removed() {
        let addr: SocketAddr = "1.1.1.1:22".parse().unwrap();
        assert_eq!(dedupe_addrs(vec![addr, addr]), vec![addr]);
    }

    #[test]
    fn empty_and_mixed_address_lists_are_validated() {
        assert_eq!(
            validate_addrs(Vec::new(), false).unwrap_err().code,
            "host_unreachable"
        );
        let v4: SocketAddr = "1.1.1.1:22".parse().unwrap();
        let v6: SocketAddr = "[2606:4700:4700::1111]:22".parse().unwrap();
        let sorted = validate_addrs(vec![v6, v4], false).unwrap();
        assert!(sorted[0].is_ipv4());
        assert!(sorted[1].is_ipv6());
    }
}
