//! Runtime configuration.
//!
//! Every knob is an environment variable so the existing service units and
//! container images keep working. CLI flags for the same values are applied on
//! top by the binary CLI layer.

use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;

/// How tmux persistence is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmuxMode {
    /// Use tmux when the remote host has it.
    Auto,
    /// Never use tmux.
    Off,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub bind_host: IpAddr,
    pub bind_port: u16,
    pub open_browser: bool,
    pub tls_key: Option<PathBuf>,
    pub tls_cert: Option<PathBuf>,
    pub log_file: Option<PathBuf>,

    pub allow_private_hosts: bool,
    pub strict_host_keys: bool,
    pub known_hosts: PathBuf,
    /// Where restart-survivable key/agent session descriptors are kept.
    pub sessions_file: PathBuf,
    /// OpenSSH client config used for host aliases and identity files.
    pub ssh_config: PathBuf,
    pub tmux: TmuxMode,
    /// Try the local SSH agent for outbound authentication.
    pub ssh_agent: bool,
    /// Private keys tried when password/agent authentication does not succeed.
    pub ssh_identity_files: Vec<PathBuf>,

    pub replay_bytes: usize,
    pub max_sessions: usize,
    pub max_sessions_per_sid: usize,
    pub max_sftp_batch_paths: usize,
    pub idle_timeout: Duration,
    pub keepalive_interval: Duration,
    pub cleanup_interval: Duration,
    pub connect_timeout: Duration,
    pub probe_timeout: Duration,

    pub input_queue_bytes: usize,
    pub input_chunk_bytes: usize,

    pub sftp_inline_max: u64,
    pub bulk_zip_max: u64,
    pub max_upload_bytes: u64,
    pub upload_chunk_bytes: u64,
    pub upload_concurrency: usize,
    pub upload_session_ttl: Duration,
    pub upload_sweep_interval: Duration,
    pub upload_max_sessions: usize,

    pub socket_max_payload: u64,
    pub dev_mode: bool,
    /// Bearer token for the agent API. The API is disabled when unset.
    pub api_token: Option<String>,
    /// Maintain terminal state for browser sessions (enables capture/search).
    pub capture_sessions: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind_host: IpAddr::from([127, 0, 0, 1]),
            bind_port: 8080,
            open_browser: true,
            tls_key: None,
            tls_cert: None,
            log_file: None,
            allow_private_hosts: false,
            strict_host_keys: false,
            known_hosts: default_known_hosts(),
            sessions_file: default_sessions_file(),
            ssh_config: home_dir().join(".ssh").join("config"),
            tmux: TmuxMode::Auto,
            ssh_agent: true,
            ssh_identity_files: default_identity_files(),
            replay_bytes: 64 * 1024,
            max_sessions: 1024,
            max_sessions_per_sid: 20,
            max_sftp_batch_paths: 500,
            idle_timeout: Duration::from_secs(4 * 3600),
            keepalive_interval: Duration::from_secs(30),
            cleanup_interval: Duration::from_secs(300),
            connect_timeout: Duration::from_secs(20),
            probe_timeout: Duration::from_secs(5),
            input_queue_bytes: 1024 * 1024,
            input_chunk_bytes: 32 * 1024,
            sftp_inline_max: 5 * 1024 * 1024,
            bulk_zip_max: 2 * 1024 * 1024 * 1024,
            max_upload_bytes: 1024 * 1024 * 1024 * 1024,
            upload_chunk_bytes: 32 * 1024 * 1024,
            upload_concurrency: 4,
            upload_session_ttl: Duration::from_secs(3600),
            upload_sweep_interval: Duration::from_secs(300),
            upload_max_sessions: 512,
            socket_max_payload: 10 * 1024 * 1024,
            dev_mode: false,
            api_token: std::env::var("TORRUS_API_TOKEN")
                .ok()
                .filter(|value| !value.is_empty()),
            capture_sessions: env_flag("TORRUS_CAPTURE", false),
        }
    }
}

impl Config {
    /// Read the environment. CLI overrides are applied afterwards by
    /// [`Config::apply_cli`].
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        cfg.bind_host = std::env::var("TORRUS_HOST")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(cfg.bind_host);
        cfg.bind_port = env_u64("TORRUS_PORT", cfg.bind_port as u64)
            .try_into()
            .unwrap_or(cfg.bind_port);
        cfg.open_browser = !env_flag("TORRUS_NO_BROWSER", false);
        cfg.log_file = std::env::var_os("TORRUS_LOG_FILE").map(PathBuf::from);
        cfg.allow_private_hosts = env_flag("TORRUS_ALLOW_PRIVATE_HOSTS", false);
        cfg.strict_host_keys = std::env::var("TORRUS_SSH_HOST_KEY_POLICY")
            .map(|v| v.trim().eq_ignore_ascii_case("strict"))
            .unwrap_or(false);
        cfg.known_hosts = std::env::var_os("TORRUS_SSH_KNOWN_HOSTS")
            .map(PathBuf::from)
            .unwrap_or_else(|| cfg.known_hosts.clone());
        cfg.sessions_file = std::env::var_os("TORRUS_SESSIONS_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| cfg.sessions_file.clone());
        cfg.ssh_config = std::env::var_os("TORRUS_SSH_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| cfg.ssh_config.clone());
        if std::env::var("TORRUS_TMUX")
            .map(|v| v.trim().eq_ignore_ascii_case("off"))
            .unwrap_or(false)
        {
            cfg.tmux = TmuxMode::Off;
        }
        cfg.ssh_agent = env_flag("TORRUS_SSH_AGENT", true);
        if let Ok(raw) = std::env::var("TORRUS_SSH_IDENTITY") {
            cfg.ssh_identity_files = raw
                .split([',', ':'])
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| PathBuf::from(value).expand_home())
                .collect();
        }
        cfg.dev_mode = env_flag("TORRUS_DEV", false);

        cfg.replay_bytes = env_usize("TORRUS_REPLAY_BYTES", cfg.replay_bytes).max(1024);
        cfg.max_sessions = env_usize("TORRUS_MAX_SSH_SESSIONS", cfg.max_sessions).max(1);
        cfg.max_sessions_per_sid =
            env_usize("TORRUS_MAX_SESSIONS_PER_SID", cfg.max_sessions_per_sid).max(1);
        cfg.max_sftp_batch_paths =
            env_usize("TORRUS_MAX_SFTP_BATCH_PATHS", cfg.max_sftp_batch_paths).max(1);
        cfg.idle_timeout =
            Duration::from_secs(env_u64("TORRUS_IDLE_TIMEOUT", cfg.idle_timeout.as_secs()).max(1));
        cfg.keepalive_interval = Duration::from_secs(
            env_u64(
                "TORRUS_KEEPALIVE_INTERVAL",
                cfg.keepalive_interval.as_secs(),
            )
            .max(1),
        );
        cfg.cleanup_interval = Duration::from_secs(
            env_u64("TORRUS_CLEANUP_INTERVAL", cfg.cleanup_interval.as_secs()).max(1),
        );
        cfg.connect_timeout = Duration::from_secs(
            env_u64("TORRUS_CONNECT_TIMEOUT", cfg.connect_timeout.as_secs()).max(1),
        );
        cfg.probe_timeout = Duration::from_secs(
            env_u64("TORRUS_PROBE_TIMEOUT", cfg.probe_timeout.as_secs()).max(1),
        );
        cfg.input_queue_bytes =
            env_usize("TORRUS_INPUT_QUEUE_BYTES", cfg.input_queue_bytes).max(32 * 1024);
        cfg.input_chunk_bytes = env_usize("TORRUS_INPUT_CHUNK_BYTES", cfg.input_chunk_bytes)
            .clamp(1024, cfg.input_queue_bytes);

        cfg.sftp_inline_max =
            env_u64("TORRUS_SFTP_INLINE_MAX_BYTES", cfg.sftp_inline_max).max(1024);
        cfg.bulk_zip_max = env_u64("TORRUS_BULK_ZIP_MAX_BYTES", cfg.bulk_zip_max).max(1024);
        cfg.max_upload_bytes = env_u64("TORRUS_MAX_UPLOAD_BYTES", cfg.max_upload_bytes).max(1);
        cfg.upload_chunk_bytes = env_u64("TORRUS_UPLOAD_CHUNK_BYTES", cfg.upload_chunk_bytes)
            .clamp(1024 * 1024, 64 * 1024 * 1024);
        cfg.upload_concurrency =
            env_usize("TORRUS_UPLOAD_CONCURRENCY", cfg.upload_concurrency).clamp(1, 16);
        cfg.upload_session_ttl = Duration::from_secs(
            env_u64(
                "TORRUS_UPLOAD_SESSION_TTL",
                cfg.upload_session_ttl.as_secs(),
            )
            .max(1),
        );
        cfg.upload_sweep_interval = Duration::from_secs(
            env_u64(
                "TORRUS_UPLOAD_SWEEP_INTERVAL",
                cfg.upload_sweep_interval.as_secs(),
            )
            .max(1),
        );
        cfg.upload_max_sessions =
            env_usize("TORRUS_UPLOAD_MAX_SESSIONS", cfg.upload_max_sessions).max(1);
        cfg
    }

    pub fn apply_cli(
        &mut self,
        host: Option<IpAddr>,
        port: Option<u16>,
        no_browser: bool,
        tls_key: Option<PathBuf>,
        tls_cert: Option<PathBuf>,
        log_file: Option<PathBuf>,
    ) {
        self.bind_host = host.unwrap_or(self.bind_host);
        self.bind_port = port.unwrap_or(self.bind_port);
        self.open_browser = self.open_browser && !no_browser;
        self.tls_key = tls_key.or_else(|| self.tls_key.take());
        self.tls_cert = tls_cert.or_else(|| self.tls_cert.take());
        self.log_file = log_file.or_else(|| self.log_file.take());
    }

    pub fn origin(&self) -> String {
        let scheme = if self.tls_cert.is_some() {
            "https"
        } else {
            "http"
        };
        let host = match self.bind_host {
            IpAddr::V4(v4) if v4.is_unspecified() => "127.0.0.1".to_string(),
            IpAddr::V6(v6) if v6.is_unspecified() => "[::1]".to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
            IpAddr::V4(v4) => v4.to_string(),
        };
        format!("{scheme}://{host}:{}", self.bind_port)
    }
}

/// Everything the frontend is allowed to know about server policy.
#[derive(Debug, Serialize)]
pub struct PublicConfig {
    pub ldap_enabled: bool,
    pub ldap_idle_timeout: u64,
    pub is_admin: bool,
    pub version: &'static str,
}

pub fn public_config() -> PublicConfig {
    PublicConfig {
        ldap_enabled: false,
        ldap_idle_timeout: 0,
        is_admin: false,
        version: env!("CARGO_PKG_VERSION"),
    }
}

fn default_sessions_file() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local").join("state"));
    base.join("torrus").join("sessions.json")
}

fn default_known_hosts() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local").join("state"));
    base.join("torrus").join("known_hosts")
}

fn default_identity_files() -> Vec<PathBuf> {
    let ssh = home_dir().join(".ssh");
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .into_iter()
        .map(|name| ssh.join(name))
        .collect()
}

trait ExpandHome {
    fn expand_home(self) -> PathBuf;
}

impl ExpandHome for PathBuf {
    fn expand_home(self) -> PathBuf {
        let raw = self.to_string_lossy();
        if raw == "~" {
            return home_dir();
        }
        if let Some(rest) = raw.strip_prefix("~/") {
            return home_dir().join(rest);
        }
        self
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn env_flag(name: &str, default: bool) -> bool {
    std::env::var(name)
        .map(|raw| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(default)
}

fn env_u64(name: &str, default: u64) -> u64 {
    match std::env::var(name) {
        Ok(raw) => raw.trim().parse().unwrap_or_else(|_| {
            tracing::warn!(variable = name, value = %raw, "ignoring non-numeric environment value");
            default
        }),
        Err(_) => default,
    }
}

fn env_usize(name: &str, default: usize) -> usize {
    env_u64(name, default as u64) as usize
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn with_env(vars: &[(&str, Option<&str>)], f: impl FnOnce()) {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let old: Vec<(String, Option<OsString>)> = vars
            .iter()
            .map(|(key, _)| ((*key).to_string(), std::env::var_os(key)))
            .collect();
        for (key, value) in vars {
            match value {
                Some(value) => unsafe { std::env::set_var(key, value) },
                None => unsafe { std::env::remove_var(key) },
            }
        }
        f();
        for (key, value) in old {
            match value {
                Some(value) => unsafe { std::env::set_var(&key, value) },
                None => unsafe { std::env::remove_var(&key) },
            }
        }
    }

    #[test]
    fn origin_maps_wildcard_binds_to_loopback() {
        let mut cfg = Config {
            bind_host: IpAddr::from([0, 0, 0, 0]),
            ..Config::default()
        };
        assert_eq!(cfg.origin(), "http://127.0.0.1:8080");
        cfg.bind_host = "::".parse().unwrap();
        assert_eq!(cfg.origin(), "http://[::1]:8080");
        cfg.tls_cert = Some(PathBuf::from("cert.pem"));
        assert!(cfg.origin().starts_with("https://"));
        cfg.bind_host = "2001:db8::1".parse().unwrap();
        assert_eq!(cfg.origin(), "https://[2001:db8::1]:8080");
        cfg.bind_host = "203.0.113.5".parse().unwrap();
        assert_eq!(cfg.origin(), "https://203.0.113.5:8080");
    }

    #[test]
    fn cli_overrides_replace_every_optional_field() {
        let mut cfg = Config::default();
        cfg.apply_cli(
            Some("127.0.0.2".parse().unwrap()),
            Some(1234),
            true,
            Some(PathBuf::from("key.pem")),
            Some(PathBuf::from("cert.pem")),
            Some(PathBuf::from("torrus.log")),
        );
        assert_eq!(cfg.bind_host, "127.0.0.2".parse::<IpAddr>().unwrap());
        assert_eq!(cfg.bind_port, 1234);
        assert!(!cfg.open_browser);
        assert_eq!(
            cfg.tls_key.as_deref(),
            Some(std::path::Path::new("key.pem"))
        );
        assert_eq!(
            cfg.tls_cert.as_deref(),
            Some(std::path::Path::new("cert.pem"))
        );
        assert_eq!(
            cfg.log_file.as_deref(),
            Some(std::path::Path::new("torrus.log"))
        );
    }

    #[test]
    fn public_config_is_stable() {
        let config = public_config();
        assert!(!config.ldap_enabled);
        assert_eq!(config.ldap_idle_timeout, 0);
        assert!(!config.is_admin);
        assert!(!config.version.is_empty());
    }

    #[test]
    fn home_expansion_covers_tilde_forms() {
        with_env(&[("HOME", Some("/tmp/torrus-home"))], || {
            assert_eq!(
                PathBuf::from("~").expand_home(),
                PathBuf::from("/tmp/torrus-home")
            );
            assert_eq!(
                PathBuf::from("~/keys/id").expand_home(),
                PathBuf::from("/tmp/torrus-home/keys/id")
            );
            assert_eq!(
                PathBuf::from("relative").expand_home(),
                PathBuf::from("relative")
            );
        });
    }

    #[test]
    fn environment_overrides_are_parsed_and_invalid_values_are_ignored() {
        with_env(
            &[
                ("TORRUS_TMUX", Some("off")),
                ("TORRUS_SSH_IDENTITY", Some("~/a, ~/b")),
                ("TORRUS_PORT", Some("not-a-number")),
                ("TORRUS_REPLAY_BYTES", Some("bad")),
                ("TORRUS_SSH_AGENT", Some("0")),
                ("TORRUS_DEV", Some("1")),
                ("TORRUS_SSH_KNOWN_HOSTS", Some("/tmp/kh")),
                ("TORRUS_SESSIONS_FILE", Some("/tmp/sessions")),
                ("TORRUS_SSH_CONFIG", Some("/tmp/ssh_config")),
            ],
            || {
                let cfg = Config::from_env();
                assert_eq!(cfg.tmux, TmuxMode::Off);
                assert_eq!(
                    cfg.ssh_identity_files,
                    vec![
                        PathBuf::from(std::env::var("HOME").unwrap()).join("a"),
                        PathBuf::from(std::env::var("HOME").unwrap()).join("b"),
                    ]
                );
                assert_eq!(cfg.bind_port, 8080);
                assert_eq!(cfg.replay_bytes, 65536);
                assert!(!cfg.ssh_agent);
                assert!(cfg.dev_mode);
                assert_eq!(cfg.known_hosts, PathBuf::from("/tmp/kh"));
                assert_eq!(cfg.sessions_file, PathBuf::from("/tmp/sessions"));
                assert_eq!(cfg.ssh_config, PathBuf::from("/tmp/ssh_config"));
            },
        );
    }

    #[test]
    fn environment_cleanup_handles_absent_values() {
        with_env(&[("TORRUS_TEST_ABSENT", None)], || {
            assert!(std::env::var_os("TORRUS_TEST_ABSENT").is_none());
        });
    }

    #[test]
    fn state_paths_honour_xdg_state_home() {
        with_env(&[("XDG_STATE_HOME", Some("/tmp/torrus-state"))], || {
            assert_eq!(
                default_sessions_file(),
                PathBuf::from("/tmp/torrus-state/torrus/sessions.json")
            );
            assert_eq!(
                default_known_hosts(),
                PathBuf::from("/tmp/torrus-state/torrus/known_hosts")
            );
        });
    }

    #[test]
    fn defaults_are_bounded() {
        let cfg = Config::default();
        assert!(cfg.input_queue_bytes >= cfg.input_chunk_bytes);
        assert!(cfg.replay_bytes >= 1024);
        assert!(cfg.max_sessions > 0);
    }
}
