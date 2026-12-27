use std::net::SocketAddr;

use biliurl_rs::auth::AccessPasswordManager;
use biliurl_rs::build_app;
use biliurl_rs::config::AppConfig;
use biliurl_rs::state::AppState;
use tokio::net::TcpListener;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let _ = dotenvy::dotenv();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    let config = AppConfig::from_env();

    if args.iter().any(|a| a == "--reset-password") {
        let auth = AccessPasswordManager::new(
            config.access_password_file(),
            config.pbkdf2_iterations,
            config.legacy_access_password_salt.clone(),
            config.ncm_access_password.clone(),
            config.session_ttl_seconds,
        );
        match auth.reset_password_file() {
            Ok(_) => {
                info!(
                    "Password reset complete at {:?}",
                    config.access_password_file()
                );
                std::process::exit(0);
            }
            Err(e) => {
                error!("Password reset failed: {e}");
                std::process::exit(1);
            }
        }
    }

    let state = match AppState::new(config.clone()) {
        Ok(s) => s,
        Err(e) => {
            error!("Failed to initialize AppState: {e}");
            std::process::exit(1);
        }
    };

    // Startup lifespan checks: NCM API connectivity + session/guest cookie init
    state.ncm_client.check_api_connection().await;
    state.ncm_client.init_session(&state.ncm_cookies).await;

    let app = build_app(state);
    let addr_str = format!("{}:{}", config.host, config.port);
    let listener = match TcpListener::bind(&addr_str).await {
        Ok(l) => l,
        Err(e) => {
            error!("Failed to bind {addr_str}: {e}");
            std::process::exit(1);
        }
    };

    info!(
        "biliurl-server listening on http://{} (dev_mode={}, data_dir={:?})",
        addr_str, config.dev_mode, config.data_dir
    );

    if let Err(e) = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    {
        error!("Server error: {e}");
        std::process::exit(1);
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut sig) = signal(SignalKind::terminate()) {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("Shutdown signal received, exiting gracefully...");
}
