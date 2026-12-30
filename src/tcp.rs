use std::{
    io,
    net::SocketAddr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time,
};
use tracing::{error, info, warn};

use crate::config::TcpBackendConfig;

#[derive(Clone)]
pub(crate) struct TcpProxyState {
    pub(crate) backends: Arc<Vec<Arc<TcpBackend>>>,
    pub(crate) connect_timeout: Duration,
    pub(crate) idle_timeout: Duration,
    pub(crate) max_connections: usize,
    pub(crate) max_connections_per_backend: usize,
    pub(crate) active_connections: Arc<AtomicUsize>,
    pub(crate) total_connections: Arc<AtomicUsize>,
    pub(crate) rejected_connections: Arc<AtomicUsize>,
    pub(crate) next_backend: Arc<AtomicUsize>,
}

pub(crate) struct TcpBackend {
    pub(crate) name: String,
    pub(crate) address: String,
    pub(crate) active_connections: AtomicUsize,
    pub(crate) total_connections: AtomicUsize,
    pub(crate) failure_count: AtomicUsize,
}

impl TcpBackend {
    pub(crate) fn new(config: &TcpBackendConfig) -> Arc<Self> {
        Arc::new(Self {
            name: config.name.clone(),
            address: config.address.clone(),
            active_connections: AtomicUsize::new(0),
            total_connections: AtomicUsize::new(0),
            failure_count: AtomicUsize::new(0),
        })
    }
}

pub(crate) async fn run_tcp_proxy(listen_addr: String, state: TcpProxyState) {
    let listener = match TcpListener::bind(&listen_addr).await {
        Ok(listener) => listener,
        Err(err) => {
            error!(%listen_addr, error = %err, "failed to bind TCP proxy");
            return;
        }
    };

    info!("TCP load balancer listening on {listen_addr}");

    loop {
        match listener.accept().await {
            Ok((client, client_addr)) => {
                let state = state.clone();
                tokio::spawn(async move {
                    handle_tcp_connection(state, client, client_addr).await;
                });
            }
            Err(err) => {
                error!(error = %err, "failed to accept TCP connection");
            }
        }
    }
}

async fn handle_tcp_connection(
    state: TcpProxyState,
    mut client: TcpStream,
    client_addr: SocketAddr,
) {
    let current_connections = state.active_connections.fetch_add(1, Ordering::Relaxed) + 1;

    if current_connections > state.max_connections {
        state.active_connections.fetch_sub(1, Ordering::Relaxed);
        state.rejected_connections.fetch_add(1, Ordering::Relaxed);
        warn!(
            %client_addr,
            current_connections,
            max_connections = state.max_connections,
            "rejecting TCP connection because global connection limit is reached"
        );
        let _ = client.shutdown().await;
        return;
    }

    let Some(backend) = choose_tcp_backend(&state) else {
        state.active_connections.fetch_sub(1, Ordering::Relaxed);
        state.rejected_connections.fetch_add(1, Ordering::Relaxed);
        warn!(%client_addr, "rejecting TCP connection because all backend limits are reached");
        let _ = client.shutdown().await;
        return;
    };

    backend.active_connections.fetch_add(1, Ordering::Relaxed);
    backend.total_connections.fetch_add(1, Ordering::Relaxed);
    state.total_connections.fetch_add(1, Ordering::Relaxed);

    info!(
        %client_addr,
        backend = backend.name,
        backend_address = backend.address,
        backend_active = backend.active_connections.load(Ordering::Relaxed),
        "proxying TCP connection"
    );

    let connect_result =
        time::timeout(state.connect_timeout, TcpStream::connect(&backend.address)).await;

    let backend_stream = match connect_result {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => {
            backend.failure_count.fetch_add(1, Ordering::Relaxed);
            warn!(
                %client_addr,
                backend = backend.name,
                backend_address = backend.address,
                error = %err,
                "failed to connect to TCP backend"
            );
            finish_tcp_connection(&state, &backend);
            let _ = client.shutdown().await;
            return;
        }
        Err(_) => {
            backend.failure_count.fetch_add(1, Ordering::Relaxed);
            warn!(
                %client_addr,
                backend = backend.name,
                backend_address = backend.address,
                timeout_secs = state.connect_timeout.as_secs(),
                "timed out connecting to TCP backend"
            );
            finish_tcp_connection(&state, &backend);
            let _ = client.shutdown().await;
            return;
        }
    };

    let transfer_result = proxy_tcp_streams(client, backend_stream, state.idle_timeout).await;

    if let Err(err) = transfer_result {
        backend.failure_count.fetch_add(1, Ordering::Relaxed);
        warn!(
            %client_addr,
            backend = backend.name,
            error = %err,
            "TCP proxy connection ended with an error"
        );
    }

    finish_tcp_connection(&state, &backend);
}

fn finish_tcp_connection(state: &TcpProxyState, backend: &TcpBackend) {
    state.active_connections.fetch_sub(1, Ordering::Relaxed);
    backend.active_connections.fetch_sub(1, Ordering::Relaxed);
}

fn choose_tcp_backend(state: &TcpProxyState) -> Option<Arc<TcpBackend>> {
    if state.backends.is_empty() {
        return None;
    }

    let start = state.next_backend.fetch_add(1, Ordering::Relaxed);

    state
        .backends
        .iter()
        .enumerate()
        .filter_map(|(index, backend)| {
            let active = backend.active_connections.load(Ordering::Relaxed);

            if active >= state.max_connections_per_backend {
                return None;
            }

            let rotation_distance = (index + state.backends.len() - start % state.backends.len())
                % state.backends.len();

            Some((active, rotation_distance, backend.clone()))
        })
        .min_by_key(|(active, rotation_distance, _)| (*active, *rotation_distance))
        .map(|(_, _, backend)| backend)
}

async fn proxy_tcp_streams(
    client: TcpStream,
    backend: TcpStream,
    idle_timeout: Duration,
) -> io::Result<()> {
    let (client_reader, client_writer) = client.into_split();
    let (backend_reader, backend_writer) = backend.into_split();

    let client_to_backend = pipe_with_idle_timeout(client_reader, backend_writer, idle_timeout);
    let backend_to_client = pipe_with_idle_timeout(backend_reader, client_writer, idle_timeout);

    let (client_result, backend_result) = tokio::join!(client_to_backend, backend_to_client);

    client_result?;
    backend_result?;

    Ok(())
}

async fn pipe_with_idle_timeout<R, W>(
    mut reader: R,
    mut writer: W,
    idle_timeout: Duration,
) -> io::Result<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0_u8; 16 * 1024];
    let mut bytes_copied = 0;

    loop {
        let bytes_read = match time::timeout(idle_timeout, reader.read(&mut buffer)).await {
            Ok(result) => result?,
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "TCP connection idle timeout reached",
                ));
            }
        };

        if bytes_read == 0 {
            writer.shutdown().await?;
            return Ok(bytes_copied);
        }

        writer.write_all(&buffer[..bytes_read]).await?;
        bytes_copied += bytes_read as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_tcp_backend(name: &str, port: u16) -> TcpBackendConfig {
        TcpBackendConfig {
            name: name.to_string(),
            address: format!("127.0.0.1:{port}"),
        }
    }

    fn test_tcp_state(backends: Vec<Arc<TcpBackend>>) -> TcpProxyState {
        TcpProxyState {
            backends: Arc::new(backends),
            connect_timeout: Duration::from_secs(1),
            idle_timeout: Duration::from_secs(3),
            max_connections: 10,
            max_connections_per_backend: 2,
            active_connections: Arc::new(AtomicUsize::new(0)),
            total_connections: Arc::new(AtomicUsize::new(0)),
            rejected_connections: Arc::new(AtomicUsize::new(0)),
            next_backend: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[test]
    fn choose_tcp_backend_returns_least_connected_backend() {
        let backend_a = TcpBackend::new(&test_tcp_backend("TCP Backend A", 4001));
        backend_a.active_connections.store(2, Ordering::Relaxed);
        let backend_b = TcpBackend::new(&test_tcp_backend("TCP Backend B", 4002));
        backend_b.active_connections.store(1, Ordering::Relaxed);
        let state = test_tcp_state(vec![backend_a, backend_b]);

        let chosen = choose_tcp_backend(&state).expect("expected a TCP backend");

        assert_eq!(chosen.name, "TCP Backend B");
    }

    #[test]
    fn choose_tcp_backend_skips_backends_at_connection_limit() {
        let backend_a = TcpBackend::new(&test_tcp_backend("TCP Backend A", 4001));
        backend_a.active_connections.store(2, Ordering::Relaxed);
        let backend_b = TcpBackend::new(&test_tcp_backend("TCP Backend B", 4002));
        let state = test_tcp_state(vec![backend_a, backend_b]);

        let chosen = choose_tcp_backend(&state).expect("expected a TCP backend");

        assert_eq!(chosen.name, "TCP Backend B");
    }

    #[test]
    fn choose_tcp_backend_returns_none_when_all_backends_at_connection_limit() {
        let backend_a = TcpBackend::new(&test_tcp_backend("TCP Backend A", 4001));
        backend_a.active_connections.store(2, Ordering::Relaxed);
        let backend_b = TcpBackend::new(&test_tcp_backend("TCP Backend B", 4002));
        backend_b.active_connections.store(2, Ordering::Relaxed);
        let state = test_tcp_state(vec![backend_a, backend_b]);

        assert!(choose_tcp_backend(&state).is_none());
    }
}
