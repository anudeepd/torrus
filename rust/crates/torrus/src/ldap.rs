//! Embedded LDAP authentication via the shared ldapgate crate.
//!
//! Compiled only with the `ldap` feature. The middleware serves the login and
//! logout routes, issues signed session cookies, and injects the authenticated
//! user before Torrus handlers see the request.

use anyhow::Context as _;

use crate::config::Config;

/// Paths that must stay reachable without an LDAP session.
const PUBLIC_PATHS: [&str; 5] = [
    "/healthz",
    "/favicon.svg",
    "/favicon.ico",
    "/apple-touch-icon.png",
    "/manifest.webmanifest",
];

/// Load the LDAPGate YAML, apply Torrus defaults, and build the auth state.
///
/// Returns `None` when no config was supplied. A supplied but invalid config is
/// an error, so a misconfigured server fails closed instead of starting open.
pub fn build_auth(config: &mut Config) -> anyhow::Result<Option<ldapgate::AuthState>> {
    let Some(path) = config.ldap_config.as_deref() else {
        return Ok(None);
    };
    let mut ldap = ldapgate::Config::from_path(path)
        .with_context(|| format!("loading LDAP config {}", path.display()))?;
    augment_ldap_config(&mut ldap);
    config.ldap_enabled = true;
    config.ldap_idle_timeout = ldap.proxy.idle_timeout;
    let auth =
        ldapgate::AuthState::from_config(ldap).context("building embedded LDAP authentication")?;
    Ok(Some(auth))
}

fn augment_ldap_config(config: &mut ldapgate::Config) {
    for path in PUBLIC_PATHS {
        if !config
            .proxy
            .static_paths
            .iter()
            .any(|existing| existing == path)
        {
            config.proxy.static_paths.push(path.to_string());
        }
    }
    if config.proxy.session_cookie_name == ldapgate::DEFAULT_COOKIE_NAME {
        config.proxy.session_cookie_name = "torrus_session".to_string();
    }
    if config.proxy.app_name == "ldapgate" {
        config.proxy.app_name = "Torrus".to_string();
    }
}

#[cfg(test)]
#[path = "tests/ldap_tests.rs"]
mod tests;
