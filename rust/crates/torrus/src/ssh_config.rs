//! Minimal OpenSSH client config resolution.
//!
//! Supports the keys that affect a gateway connection: `HostName`, `User`,
//! `Port`, `IdentityFile` and `ProxyJump`. Host patterns use OpenSSH's
//! `*`/`?` globs and `!` negation. First matching value wins, as in OpenSSH.
//! `ProxyJump` is detected and refused explicitly rather than silently
//! connecting directly to a host the operator expected to be reached through a
//! jump host.

use std::path::{Path, PathBuf};

use crate::config::home_dir;
use crate::util::glob_match;

#[derive(Debug, Default, Clone)]
pub struct ResolvedHost {
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_files: Vec<PathBuf>,
    pub proxy_jump: Option<String>,
}

#[derive(Debug, Clone)]
struct HostBlock {
    patterns: Vec<String>,
    hostname: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    identity_files: Vec<PathBuf>,
    proxy_jump: Option<String>,
}

/// Read and apply the user's SSH config. A missing or unreadable file is not an
/// error: it simply contributes no overrides.
pub fn resolve(path: &Path, host: &str) -> ResolvedHost {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(_) => return ResolvedHost::default(),
    };
    let blocks = parse(&text, path.parent().unwrap_or_else(|| Path::new(".")));
    let mut resolved = ResolvedHost::default();
    let host_lower = host.to_ascii_lowercase();
    for block in blocks {
        if !block_matches(&block.patterns, &host_lower) {
            continue;
        }
        if resolved.hostname.is_none() {
            resolved.hostname = block.hostname;
        }
        if resolved.user.is_none() {
            resolved.user = block.user;
        }
        if resolved.port.is_none() {
            resolved.port = block.port;
        }
        if resolved.identity_files.is_empty() {
            resolved.identity_files = block.identity_files;
        }
        if resolved.proxy_jump.is_none() {
            resolved.proxy_jump = block.proxy_jump;
        }
    }
    resolved
}

fn parse(text: &str, base: &Path) -> Vec<HostBlock> {
    let mut blocks: Vec<HostBlock> = Vec::new();
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = split_keyword(line) else {
            continue;
        };
        if key.eq_ignore_ascii_case("Host") {
            blocks.push(HostBlock {
                patterns: value
                    .split_whitespace()
                    .map(|pattern| pattern.to_ascii_lowercase())
                    .collect(),
                hostname: None,
                user: None,
                port: None,
                identity_files: Vec::new(),
                proxy_jump: None,
            });
            continue;
        }
        let Some(block) = blocks.last_mut() else {
            continue;
        };
        match key.to_ascii_lowercase().as_str() {
            "hostname" if block.hostname.is_none() => block.hostname = Some(value.to_string()),
            "user" if block.user.is_none() => block.user = Some(value.to_string()),
            "port" if block.port.is_none() => block.port = value.parse().ok(),
            "identityfile" => block.identity_files.push(expand_path(value, base)),
            "proxyjump" if block.proxy_jump.is_none() => block.proxy_jump = Some(value.to_string()),
            _ => {}
        }
    }
    blocks
}

fn split_keyword(line: &str) -> Option<(&str, &str)> {
    let index = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let key = &line[..index];
    let value = line[index..].trim_start_matches([' ', '\t', '=']).trim();
    if key.is_empty() || value.is_empty() {
        None
    } else {
        Some((key, value))
    }
}

fn expand_path(value: &str, base: &Path) -> PathBuf {
    let path = if value == "~" {
        home_dir()
    } else if let Some(rest) = value.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        PathBuf::from(value)
    };
    if path.has_root() {
        path
    } else {
        base.join(path)
    }
}

fn block_matches(patterns: &[String], host: &str) -> bool {
    let mut matched = false;
    for pattern in patterns {
        let (negated, pattern) = match pattern.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, pattern.as_str()),
        };
        let hit = glob_match(pattern, host);
        if hit && negated {
            return false;
        }
        if hit {
            matched = true;
        }
    }
    matched
}

#[cfg(test)]
#[path = "tests/ssh_config_tests.rs"]
mod tests;
