use std::sync::Arc;

use anyhow::Context;
use tokio::net::TcpListener;

use doso_voice_gateway::config::VoiceGatewayConfig;
use doso_voice_gateway::{AppState, build_router};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = VoiceGatewayConfig::from_env()?;
    let bind = config.bind.clone();
    let state = AppState::new(config)?;
    let app = build_router(Arc::clone(&state));

    let listener = TcpListener::bind(&bind)
        .await
        .with_context(|| format!("failed to bind voice-gateway on {bind}"))?;
    eprintln!("doso-voice-gateway v2 listening on http://{bind}");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("voice-gateway server error")?;

    state.metering.flush_now();
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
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
}
