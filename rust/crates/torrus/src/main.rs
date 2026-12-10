use std::path::PathBuf;

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

use torrus::config::{Config, expand_home, resolve_bind_host};

#[derive(Debug, Parser)]
#[command(
    name = "torrus",
    version,
    about = "Web-based SSH terminal that works behind any reverse proxy"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the web terminal server.
    Serve(ServeArgs),
    /// Inspect or purge persistent audit records. Requires the `ldap` feature.
    Audit(AuditCommandArgs),
}

#[derive(Debug, Parser)]
struct AuditCommandArgs {
    #[command(subcommand)]
    action: Option<AuditSubcommand>,
    #[command(flatten)]
    show: AuditShowArgs,
}

#[derive(Debug, Subcommand)]
enum AuditSubcommand {
    /// Print stored audit events.
    Show(AuditShowArgs),
    /// Delete audit events older than the retention window.
    Purge(AuditPurgeArgs),
}

#[derive(Debug, Parser)]
struct AuditShowArgs {
    /// LDAP username to filter by.
    #[arg(long)]
    user: Option<String>,
    /// ISO date/time lower bound.
    #[arg(long)]
    since: Option<String>,
    /// Maximum number of events to return.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u64).range(1..=10_000))]
    limit: u64,
}

#[derive(Debug, Parser)]
struct AuditPurgeArgs {
    /// Delete events older than this many days.
    #[arg(long, default_value_t = 90, value_parser = clap::value_parser!(u64).range(1..))]
    older_than: u64,
}

#[derive(Debug, Parser)]
struct ServeArgs {
    /// Bind host. [default: 127.0.0.1]
    #[arg(long)]
    host: Option<String>,
    /// Bind port. [default: 8080]
    #[arg(long)]
    port: Option<u16>,
    /// Don't open the browser automatically.
    #[arg(long)]
    no_browser: bool,
    /// TLS private key, to serve HTTPS directly.
    #[arg(long, value_name = "PATH")]
    ssl_keyfile: Option<PathBuf>,
    /// TLS certificate matching --ssl-keyfile.
    #[arg(long, value_name = "PATH")]
    ssl_certfile: Option<PathBuf>,
    /// Write the server log to a file as well as stderr.
    #[arg(long, value_name = "PATH")]
    log_file: Option<PathBuf>,
    /// LDAPGate-compatible YAML config. Requires the `ldap` feature.
    #[arg(long, env = "TORRUS_LDAP_CONFIG", value_name = "PATH")]
    ldap_config: Option<PathBuf>,
    /// CIDR of a reverse proxy allowed to supply the authentication header.
    #[arg(long = "trusted-auth-proxy", value_name = "CIDR")]
    trusted_auth_proxies: Vec<String>,
    /// Header carrying the proxy-authenticated username.
    #[arg(long, value_name = "HEADER")]
    user_header: Option<String>,
    /// Reject unauthenticated requests; needs a trusted proxy or LDAP.
    #[arg(long)]
    require_auth: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Serve(args) => {
            let mut config = Config::from_env();
            apply_serve_args(&mut config, args)?;
            let log_file = config.log_file.clone();
            let _log_guard = init_logging(log_file.as_deref())?;
            torrus::run(config).await
        }
        Command::Audit(args) => run_audit(args, &mut std::io::stdout()),
    }
}

#[cfg(feature = "ldap")]
fn run_audit(args: AuditCommandArgs, out: &mut impl std::io::Write) -> anyhow::Result<()> {
    let audit = torrus::audit::AuditStore::open(None)?;
    match args.action {
        None => print_audit(&audit, args.show, out),
        Some(AuditSubcommand::Show(show)) => print_audit(&audit, show, out),
        Some(AuditSubcommand::Purge(purge)) => {
            let removed = audit.purge_older_than(purge.older_than)?;
            writeln!(out, "Purged {removed} audit events")?;
            Ok(())
        }
    }
}

#[cfg(feature = "ldap")]
fn print_audit(
    audit: &torrus::audit::AuditStore,
    show: AuditShowArgs,
    out: &mut impl std::io::Write,
) -> anyhow::Result<()> {
    let items = audit.activity(&torrus::audit::AuditFilter {
        username: show.user,
        since: show.since,
        limit: show.limit as usize,
        ..Default::default()
    })?;
    for item in items {
        let occurred = item["occurred_at"].as_str().unwrap_or("");
        let owner = item["ldap_username"].as_str().unwrap_or("");
        let kind = item["kind"].as_str().unwrap_or("");
        let input = item["input"].as_str().unwrap_or("");
        writeln!(out, "{occurred} {owner} kind={kind} {input}")?;
    }
    Ok(())
}

#[cfg(not(feature = "ldap"))]
fn run_audit(_args: AuditCommandArgs, _out: &mut impl std::io::Write) -> anyhow::Result<()> {
    anyhow::bail!("Audit commands require the ldap feature. Rebuild with --features ldap.")
}

fn apply_serve_args(config: &mut Config, args: ServeArgs) -> anyhow::Result<()> {
    let host = match args.host.as_deref() {
        Some(raw) => Some(
            resolve_bind_host(raw).with_context(|| format!("could not resolve --host {raw:?}"))?,
        ),
        None => None,
    };
    config.apply_cli(
        host,
        args.port,
        args.no_browser,
        args.ssl_keyfile,
        args.ssl_certfile,
        args.log_file.map(expand_home),
    );
    config.ldap_config = args.ldap_config.map(expand_home);
    if !args.trusted_auth_proxies.is_empty() {
        config.trusted_auth_proxies = args.trusted_auth_proxies;
    }
    if let Some(header) = args.user_header {
        config.auth_user_header = header;
    }
    if args.require_auth {
        config.require_auth = true;
    }
    #[cfg(not(feature = "ldap"))]
    if config.ldap_config.is_some() {
        anyhow::bail!(
            "LDAP authentication is not built in. Rebuild with --features ldap, \
             or unset --ldap-config / TORRUS_LDAP_CONFIG to continue."
        );
    }
    #[cfg(not(feature = "ldap"))]
    if !config.trusted_auth_proxies.is_empty() || config.require_auth {
        anyhow::bail!(
            "Trusted-proxy authentication is not built in. Rebuild with \
             --features ldap, or unset --trusted-auth-proxy / \
             TORRUS_TRUSTED_AUTH_PROXIES and --require-auth to continue."
        );
    }
    Ok(())
}

fn init_logging(
    log_file: Option<&std::path::Path>,
) -> anyhow::Result<Option<tracing_appender::non_blocking::WorkerGuard>> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("torrus=info,tower_http=warn,socketioxide=warn,engineioxide=warn,russh=warn")
    });
    match log_file {
        Some(path) => {
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(std::path::Path::new("."));
            let name = path
                .file_name()
                .context("--log-file must name a file")?
                .to_os_string();
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
            let appender = tracing_appender::rolling::never(parent, name);
            let (writer, guard) = tracing_appender::non_blocking(appender);
            tracing_subscriber::registry()
                .with(filter)
                .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_writer(writer)
                        .with_ansi(false),
                )
                .init();
            Ok(Some(guard))
        }
        None => {
            tracing_subscriber::registry()
                .with(filter)
                .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
                .init();
            Ok(None)
        }
    }
}

#[cfg(test)]
#[path = "tests/main_tests.rs"]
mod tests;
