mod config;
mod demo;
mod http;
mod state;
mod tcp;

use std::{net::SocketAddr, sync::atomic::AtomicUsize, sync::Arc, time::Duration};

use config::{load_config, validate_config};
use reqwest::Client;
use state::{AppState, Backend, Metrics};
use tokio::net::TcpListener;
use tracing::{error, info};

const DEFAULT_CONFIG_PATH: &str = "config.toml";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter("rust_load_balancer=debug,tower_http=debug,info")
        .init();

    let config = load_config(DEFAULT_CONFIG_PATH)?;
    validate_config(&config)?;

    if config.start_demo_backends {
        for backend in config.backends.clone() {
            tokio::spawn(demo::run_demo_backend(backend));
        }
    }

    if let Some(tcp_config) = config.tcp.clone() {
        if tcp_config.start_demo_backends {
            for backend in tcp_config.backends.clone() {
                tokio::spawn(demo::run_demo_tcp_backend(backend));
            }
        }

        let tcp_state = tcp::TcpProxyState {
            backends: Arc::new(
                tcp_config
                    .backends
                    .iter()
                    .map(tcp::TcpBackend::new)
                    .collect(),
            ),
            connect_timeout: Duration::from_secs(tcp_config.connect_timeout_secs),
            idle_timeout: Duration::from_secs(tcp_config.idle_timeout_secs),
            max_connections: tcp_config.max_connections,
            max_connections_per_backend: tcp_config.max_connections_per_backend,
            active_connections: Arc::new(AtomicUsize::new(0)),
            total_connections: Arc::new(AtomicUsize::new(0)),
            rejected_connections: Arc::new(AtomicUsize::new(0)),
            next_backend: Arc::new(AtomicUsize::new(0)),
        };

        tokio::spawn(tcp::run_tcp_proxy(tcp_config.listen_addr, tcp_state));
    }

    let backends = Arc::new(config.backends.iter().map(Backend::new).collect());

    let state = AppState {
        backends,
        client: Client::builder()
            .timeout(Duration::from_secs(config.request_timeout_secs))
            .build()?,
        health_check_interval: Duration::from_secs(config.health_check_interval_secs),
        metrics: Arc::new(Metrics {
            total_requests: AtomicUsize::new(0),
            successful_requests: AtomicUsize::new(0),
            failed_requests: AtomicUsize::new(0),
            retry_count: AtomicUsize::new(0),
        }),
        next_backend: Arc::new(AtomicUsize::new(0)),
    };

    tokio::spawn(http::health_check_loop(state.clone()));

    let app = http::router().with_state(state);

    let address: SocketAddr = config.listen_addr.parse()?;
    let listener = TcpListener::bind(address).await?;

    info!("load balancer listening on http://{address}");
    info!("refresh the page to see requests rotate across demo backends");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    Ok(())
}

async fn shutdown_signal() {
    if let Err(err) = tokio::signal::ctrl_c().await {
        error!(error = %err, "failed to listen for shutdown signal");
    }
}
