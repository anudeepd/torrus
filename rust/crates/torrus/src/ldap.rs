//! Embedded LDAP authentication via the shared ldapgate crate.
//!
//! Compiled only with the `ldap` feature. The middleware serves the login and
//! logout routes, issues signed session cookies, and injects the authenticated
//! user before Torrus handlers see the request.

use std::sync::Arc;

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
    let auth = ldapgate::AuthState::from_config(ldap)
        .context("building embedded LDAP authentication")?
        .with_login_renderer(Arc::new(render_login_page));
    Ok(Some(auth))
}

const LOGIN_TEMPLATE: &str = include_str!("../templates/login.html");

const ERROR_BLOCK_PREFIX: &str = r#"
      <div class="error" id="login-error" role="alert" tabindex="-1">
        <svg class="error-icon" aria-hidden="true" width="14" height="14" viewBox="0 0 15 15" fill="none">
          <path d="M7.5 1a6.5 6.5 0 1 0 0 13A6.5 6.5 0 0 0 7.5 1ZM7 4.5a.5.5 0 0 1 1 0v4a.5.5 0 0 1-1 0v-4Zm.5 6.5a.75.75 0 1 1 0-1.5.75.75 0 0 1 0 1.5Z" fill="currentColor"/>
        </svg>
        <span>"#;

const ERROR_BLOCK_SUFFIX: &str = r#"</span>
      </div>
"#;

fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn login_error_code(message: &str) -> &'static str {
    match message {
        "Invalid username or password." | "Invalid username or password" => "invalid",
        "Enter a username and password." | "Username and password required." => "required",
        "Too many attempts. Try again later."
        | "Too many failed attempts. Please try again later." => "locked",
        _ => "",
    }
}

fn login_error_display(message: &str) -> &str {
    match message {
        "Invalid form submission" => "Your sign-in page expired. Please try again.",
        other => other,
    }
}

pub fn render_login_page(context: &ldapgate::LoginRender<'_>) -> String {
    let error_block = match context.error {
        Some(message) => format!(
            "{ERROR_BLOCK_PREFIX}{}{ERROR_BLOCK_SUFFIX}",
            escape_html(login_error_display(message))
        ),
        None => String::new(),
    };
    let redirect_input = if context.redirect.is_empty() {
        String::new()
    } else {
        format!(
            "<input type=\"hidden\" name=\"redirect\" value=\"{}\">",
            escape_html(context.redirect)
        )
    };
    let (username_attrs, password_attrs, has_error) = if context.error.is_some() {
        (
            " aria-describedby=\"login-error\" aria-invalid=\"true\"",
            " aria-describedby=\"login-error\" aria-invalid=\"true\"",
            "true",
        )
    } else {
        (" autofocus", "", "false")
    };
    LOGIN_TEMPLATE
        .replace("__CSRF_NONCE__", &escape_html(context.nonce))
        .replace("__ERROR_BLOCK__", &error_block)
        .replace("__LOGIN_PATH__", &escape_html(context.action))
        .replace("__REDIRECT_INPUT__", &redirect_input)
        .replace(
            "__ERROR_CODE__",
            login_error_code(context.error.unwrap_or("")),
        )
        .replace("__CSRF_TOKEN__", &escape_html(context.csrf))
        .replace("__USERNAME_ATTRS__", username_attrs)
        .replace("__PASSWORD_ATTRS__", password_attrs)
        .replace("__HAS_ERROR__", has_error)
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
