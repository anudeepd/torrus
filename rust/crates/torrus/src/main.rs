#![cfg_attr(coverage, feature(coverage_attribute))]

use std::net::IpAddr;
use std::path::PathBuf;

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

use torrus::config::Config;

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
}

#[derive(Debug, Parser)]
struct ServeArgs {
    /// Bind host. [default: 127.0.0.1]
    #[arg(long)]
    host: Option<IpAddr>,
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
    /// Accepted for CLI compatibility; LDAP is not part of this build.
    #[arg(long, value_name = "PATH", hide = true)]
    ldap_config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Serve(args) => {
            if args.ldap_config.is_some() || std::env::var_os("TORRUS_LDAP_CONFIG").is_some() {
                anyhow::bail!(
                    "LDAP authentication is not implemented in this build. \
                     Unset TORRUS_LDAP_CONFIG / --ldap-config to continue."
                );
            }
            let mut config = Config::from_env();
            config.apply_cli(
                args.host,
                args.port,
                args.no_browser,
                args.ssl_keyfile,
                args.ssl_certfile,
                args.log_file,
            );
            let log_file = config.log_file.clone();
            let _log_guard = init_logging(log_file.as_deref())?;
            torrus::run(config).await
        }
    }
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
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn logging_initializes_without_a_file() {
        assert!(init_logging(None).is_ok());
    }
}
