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
    if path.is_absolute() {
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

fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == b'?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            mark = ti;
        } else if let Some(star_pi) = star {
            pi = star_pi + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }
    pi == pattern.len()
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn resolves_first_matching_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        std::fs::write(
            &path,
            "\
Host prod
  HostName prod.example.com
  User deploy
  Port 2222
  IdentityFile ~/.ssh/prod

Host *.internal
  User internal

Host *
  User fallback
  IdentityFile relative-key
",
        )
        .unwrap();
        let resolved = resolve(&path, "prod");
        assert_eq!(resolved.hostname.as_deref(), Some("prod.example.com"));
        assert_eq!(resolved.user.as_deref(), Some("deploy"));
        assert_eq!(resolved.port, Some(2222));
        assert_eq!(resolved.identity_files[0], home_dir().join(".ssh/prod"));
        let wildcard = resolve(&path, "db.internal");
        assert_eq!(wildcard.user.as_deref(), Some("internal"));
        assert_eq!(wildcard.identity_files[0], dir.path().join("relative-key"));
    }

    #[test]
    fn negation_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host *.example.com !bad.example.com\n  User x\n").unwrap();
        assert_eq!(
            resolve(&path, "good.example.com").user.as_deref(),
            Some("x")
        );
        assert!(resolve(&path, "bad.example.com").user.is_none());
    }

    #[test]
    fn parser_covers_ignored_and_duplicate_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        std::fs::write(
            &path,
            "BareKeyword\nHostName ignored-before-host\n\
             Host prod\n  HostName first.example\n  HostName second.example\n\
             User first\n  User second\n  Port 2222\n  Port 2223\n\
             ProxyJump jump.example\n  ProxyJump other.example\n\
             IdentityFile ~\n  IdentityFile ~/key\n  IdentityFile = /abs/key\n\
             BadKey value\nHost *\n  User fallback\n",
        )
        .unwrap();
        let resolved = resolve(&path, "prod");
        assert_eq!(resolved.hostname.as_deref(), Some("first.example"));
        assert_eq!(resolved.user.as_deref(), Some("first"));
        assert_eq!(resolved.port, Some(2222));
        assert_eq!(resolved.proxy_jump.as_deref(), Some("jump.example"));
        assert_eq!(resolved.identity_files[0], home_dir());
        assert_eq!(resolved.identity_files[1], home_dir().join("key"));
        assert_eq!(resolved.identity_files[2], PathBuf::from("/abs/key"));
    }

    #[test]
    fn keyword_and_glob_edge_cases() {
        assert!(split_keyword("BareKeyword").is_none());
        assert!(split_keyword("Key = ").is_none());
        assert_eq!(split_keyword("Key=value"), Some(("Key", "value")));
        assert!(glob_match("foo*", "foo"));
        assert!(glob_match("f?o", "foo"));
        assert!(!glob_match("foo", "bar"));
        assert!(!block_matches(&["!bad".to_string()], "bad"));
    }

    #[test]
    fn missing_config_is_empty() {
        let resolved = resolve(Path::new("/does/not/exist"), "host");
        assert!(resolved.hostname.is_none());
        assert!(resolved.identity_files.is_empty());
    }
}
