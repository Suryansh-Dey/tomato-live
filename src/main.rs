use std::net::{Ipv4Addr, Ipv6Addr};

use anyhow::Context;
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};
use tomato_live::{auth, config::Config, http, state::AppState};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let config = Config::from_env()?;
    let port = config.port;
    let state = AppState::connect(config).await?;
    auth::routes::ensure_admin(&state).await?;
    state.start_workers();

    let mut terminate = signal(SignalKind::terminate())?;
    let stopper = state.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        tracing::info!("stopping");
        stopper.stop();
    });

    // The IPv6 wildcard takes IPv4 too. Some machines have IPv6 turned off.
    let listener = match TcpListener::bind((Ipv6Addr::UNSPECIFIED, port)).await {
        Ok(listener) => listener,
        Err(_) => TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await.context("opening the port")?,
    };
    tracing::info!(port, "listening");
    http::serve(state, listener).await?;
    Ok(())
}
