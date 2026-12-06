//! Torrus: a web-based SSH terminal.
//!
//! The server keeps the browser protocol stable (Socket.IO event names, HTTP
//! endpoints and static shell) while using one async task per SSH direction,
//! zero-copy output buffers, and a bounded resource budget for every session
//! and transfer.

#![cfg_attr(coverage, feature(coverage_attribute))]

pub mod config;
pub mod error;
pub mod hostkeys;
pub mod netcheck;
pub mod output;
pub mod session;
pub mod sftp;
pub mod ssh_config;
pub mod upload;
pub mod util;
pub mod web;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use socketioxide::SocketIo;
use tokio::sync::watch;

use crate::config::Config;
use crate::hostkeys::HostKeyStore;
use crate::session::SessionManager;
use crate::sftp::SftpManager;
use crate::upload::UploadStore;
use crate::web::AppState;

pub async fn run(config: Config) -> anyhow::Result<()> {
    if config.tls_key.is_some() != config.tls_cert.is_some() {
        anyhow::bail!("--ssl-keyfile and --ssl-certfile must be provided together");
    }
    let config = Arc::new(config);
    let store = Arc::new(HostKeyStore::new(
        config.known_hosts.clone(),
        config.strict_host_keys,
    ));

    let (io_layer, io) = SocketIo::builder()
        .max_payload(config.socket_max_payload)
        .max_buffer_size(128)
        .ping_interval(Duration::from_secs(25))
        .ping_timeout(Duration::from_secs(60))
        .build_layer();

    let sftp = SftpManager::new(config.clone());
    let sessions = SessionManager::new(config.clone(), store);
    sessions.set_sftp_manager(&sftp);
    let uploads = UploadStore::new(config.clone(), sftp.clone());
    let state = AppState::new(
        config.clone(),
        sessions.clone(),
        sftp.clone(),
        uploads.clone(),
    );

    io.ns("/", {
        let state = state.clone();
        async move |socket: socketioxide::extract::SocketRef| {
            web::on_connect(socket, state.clone());
        }
    });

    let app = web::router(state, io_layer);
    let addr = SocketAddr::new(config.bind_host, config.bind_port);
    let handle = axum_server::Handle::new();

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let sessions_task = tokio::spawn(sessions.clone().maintenance(shutdown_rx.clone()));
    let uploads_task = tokio::spawn(uploads.clone().maintenance(shutdown_rx));
    tokio::spawn({
        let sessions = sessions.clone();
        async move { sessions.restore_persisted().await }
    });

    let url = config.origin();
    tracing::info!(%url, "torrus listening");
    println!(
        "Torrus {version} listening on {url}",
        version = env!("CARGO_PKG_VERSION")
    );

    if config.open_browser {
        let url = url.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(350)).await;
            open_browser(&url);
        });
    }

    let shutdown = {
        let handle = handle.clone();
        async move {
            wait_for_signal().await;
            tracing::info!("shutdown signal received");
            handle.graceful_shutdown(Some(Duration::from_secs(10)));
        }
    };
    tokio::spawn(shutdown);

    let serve_result = if let (Some(cert), Some(key)) = (&config.tls_cert, &config.tls_key) {
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key)
            .await
            .with_context(|| {
                format!(
                    "loading TLS certificate {} / key {}",
                    cert.display(),
                    key.display()
                )
            })?;
        axum_server::bind_rustls(addr, tls)
            .handle(handle)
            .serve(app.into_make_service())
            .await
    } else {
        axum_server::bind(addr)
            .handle(handle)
            .serve(app.into_make_service())
            .await
    };
    serve_result.context("HTTP server failed")?;

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), sessions_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), uploads_task).await;
    sessions.shutdown().await;
    sftp.shutdown().await;
    uploads.shutdown().await;
    tracing::info!("torrus stopped");
    Ok(())
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("installing SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", ""]);
        command
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = std::process::Command::new("xdg-open");
    #[cfg(not(any(unix, target_os = "windows")))]
    let mut command = std::process::Command::new("true");

    match command.arg(url).spawn() {
        Ok(mut child) => {
            tokio::task::spawn_blocking(move || {
                let _ = child.wait();
            });
        }
        Err(err) => tracing::debug!(%url, %err, "could not open the browser"),
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[tokio::test]
    async fn partial_tls_configuration_is_rejected() {
        let config = Config {
            tls_key: Some(std::path::PathBuf::from("key.pem")),
            ..Config::default()
        };
        assert!(run(config).await.is_err());
    }

    #[tokio::test]
    async fn invalid_tls_files_report_context() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            bind_host: "127.0.0.1".parse().unwrap(),
            bind_port: 0,
            known_hosts: dir.path().join("known_hosts"),
            tls_key: Some(dir.path().join("missing.key")),
            tls_cert: Some(dir.path().join("missing.crt")),
            ..Config::default()
        };
        let error = run(config).await.unwrap_err();
        assert!(error.to_string().contains("loading TLS certificate"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_browser_handles_success_and_spawn_failure() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        for name in ["open", "xdg-open"] {
            let path = dir.path().join(name);
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let empty = tempfile::tempdir().unwrap();
        {
            let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
            let old = std::env::var_os("PATH");
            unsafe { std::env::set_var("PATH", dir.path()) };
            open_browser("http://127.0.0.1:1");
            match &old {
                Some(value) => unsafe { std::env::set_var("PATH", value) },
                None => unsafe { std::env::remove_var("PATH") },
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        {
            let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
            let old = std::env::var_os("PATH");
            unsafe { std::env::set_var("PATH", empty.path()) };
            open_browser("http://127.0.0.1:1");
            match &old {
                Some(value) => unsafe { std::env::set_var("PATH", value) },
                None => unsafe { std::env::remove_var("PATH") },
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        {
            let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
            let old = std::env::var_os("PATH");
            unsafe { std::env::remove_var("PATH") };
            open_browser("http://127.0.0.1:1");
            if let Some(value) = old {
                unsafe { std::env::set_var("PATH", value) }
            } else {
                unsafe { std::env::remove_var("PATH") }
            }
        }
    }
}
