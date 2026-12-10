//! Torrus: a web-based SSH terminal.
//!
//! The server keeps the browser protocol stable (Socket.IO event names, HTTP
//! endpoints and static shell) while using one async task per SSH direction,
//! zero-copy output buffers, and a bounded resource budget for every session
//! and transfer.

#[cfg(feature = "ldap")]
pub mod admin;
#[cfg(feature = "ldap")]
pub mod audit;
pub mod config;
pub mod error;
pub mod hostkeys;
#[cfg(feature = "ldap")]
pub mod ldap;
pub mod netcheck;
pub mod output;
pub mod session;
pub mod sftp;
pub mod ssh_config;
#[cfg(feature = "ldap")]
pub mod trusted_auth;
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
    #[cfg(feature = "ldap")]
    let mut config = config;
    #[cfg(feature = "ldap")]
    let ldap_auth = ldap::build_auth(&mut config)?;
    #[cfg(feature = "ldap")]
    let trusted_auth = if ldap_auth.is_some() {
        if !config.trusted_auth_proxies.is_empty() {
            tracing::warn!("embedded LDAP is configured; --trusted-auth-proxy is ignored");
        }
        None
    } else {
        crate::trusted_auth::TrustedAuthState::from_config(&config)?
    };
    #[cfg(feature = "ldap")]
    let admin_state = crate::admin::AdminState::new(&config, ldap_auth.clone());
    #[cfg(feature = "ldap")]
    let audit = crate::audit::AuditStore::open(None)?;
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
    #[cfg(feature = "ldap")]
    sessions.set_audit(&audit);
    let uploads = UploadStore::new(config.clone(), sftp.clone());
    #[allow(unused_mut)]
    let mut state = AppState::new(
        config.clone(),
        sessions.clone(),
        sftp.clone(),
        uploads.clone(),
    );
    #[cfg(feature = "ldap")]
    {
        state = state.with_audit(audit.clone());
    }

    io.ns("/", {
        let state = state.clone();
        async move |socket: socketioxide::extract::SocketRef| {
            web::on_connect(socket, state.clone());
        }
    });

    let app = web::router_without_api(state.clone(), io_layer);
    #[cfg(feature = "ldap")]
    let app = app.layer(axum::Extension(admin_state));
    #[cfg(feature = "ldap")]
    let app = if let Some(trusted) = trusted_auth {
        app.layer(axum::middleware::from_fn_with_state(
            trusted,
            crate::trusted_auth::middleware,
        ))
    } else {
        app
    };
    #[cfg(feature = "ldap")]
    let app = match ldap_auth {
        Some(auth) => app
            .layer(axum::middleware::from_fn_with_state(
                auth,
                ldapgate::middleware,
            ))
            .layer(axum::middleware::from_fn(web::normalize_permissions_policy)),
        None => app,
    };
    let app = web::finish_router(app.merge(web::api_router(state)));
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
            .serve(app.into_make_service_with_connect_info::<SocketAddr>())
            .await
    } else {
        axum_server::bind(addr)
            .handle(handle)
            .serve(app.into_make_service_with_connect_info::<SocketAddr>())
            .await
    };
    serve_result.context("HTTP server failed")?;

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), sessions_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), uploads_task).await;
    sessions.shutdown().await;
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
#[path = "tests/lib_tests.rs"]
mod tests;
