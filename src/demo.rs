use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use axum::{
    extract::State,
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{Html, IntoResponse, Response},
    routing::{any, get},
    Router,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tracing::{error, info, warn};

use crate::config::{BackendConfig, TcpBackendConfig};

#[derive(Clone)]
pub(crate) struct DemoBackendState {
    name: String,
    healthy: Arc<AtomicBool>,
    failing_requests: Arc<AtomicBool>,
}

pub(crate) async fn run_demo_backend(backend: BackendConfig) {
    let Some(address) = backend_address(&backend.url) else {
        error!(backend = %backend.name, url = %backend.url, "demo backend URL must include host and port");
        return;
    };

    let state = DemoBackendState {
        name: backend.name.clone(),
        healthy: Arc::new(AtomicBool::new(true)),
        failing_requests: Arc::new(AtomicBool::new(false)),
    };

    let app = Router::new()
        .route("/health", get(demo_backend_health))
        .route("/demo/healthy", get(mark_demo_backend_healthy))
        .route("/demo/unhealthy", get(mark_demo_backend_unhealthy))
        .route("/demo/fail-requests", get(make_demo_backend_fail_requests))
        .route(
            "/demo/recover-requests",
            get(make_demo_backend_recover_requests),
        )
        .route("/", any(demo_backend_response))
        .route("/*path", any(demo_backend_response))
        .with_state(state);

    let listener = match TcpListener::bind(&address).await {
        Ok(listener) => listener,
        Err(err) => {
            error!(%address, error = %err, "failed to bind demo backend");
            return;
        }
    };

    info!("{} listening on http://{address}", backend.name);

    if let Err(err) = axum::serve(listener, app).await {
        error!(%address, error = %err, "demo backend failed");
    }
}

fn backend_address(url: &str) -> Option<String> {
    url.strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .map(|url_without_scheme| url_without_scheme.trim_end_matches('/').to_string())
}

async fn demo_backend_health(State(state): State<DemoBackendState>) -> impl IntoResponse {
    if state.healthy.load(Ordering::Relaxed) {
        (StatusCode::OK, format!("{} is healthy", state.name))
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{} is unhealthy", state.name),
        )
    }
}

async fn mark_demo_backend_healthy(State(state): State<DemoBackendState>) -> impl IntoResponse {
    state.healthy.store(true, Ordering::Relaxed);
    format!("{} marked healthy", state.name)
}

async fn mark_demo_backend_unhealthy(State(state): State<DemoBackendState>) -> impl IntoResponse {
    state.healthy.store(false, Ordering::Relaxed);
    format!("{} marked unhealthy", state.name)
}

async fn make_demo_backend_fail_requests(
    State(state): State<DemoBackendState>,
) -> impl IntoResponse {
    state.failing_requests.store(true, Ordering::Relaxed);
    format!("{} will fail normal requests", state.name)
}

async fn make_demo_backend_recover_requests(
    State(state): State<DemoBackendState>,
) -> impl IntoResponse {
    state.failing_requests.store(false, Ordering::Relaxed);
    format!("{} will serve normal requests", state.name)
}

async fn demo_backend_response(
    State(state): State<DemoBackendState>,
    method: Method,
    uri: Uri,
) -> Response {
    let name = state.name;
    if state.failing_requests.load(Ordering::Relaxed) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html(format!("{name} is failing normal requests")),
        )
            .into_response();
    }

    let page = format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Rust Load Balancer</title>
  <style>
    body {{
      align-items: center;
      background: #101418;
      color: #edf2f7;
      display: grid;
      font-family: ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
      min-height: 100vh;
      margin: 0;
      place-items: center;
    }}

    main {{
      border: 1px solid #334155;
      border-radius: 8px;
      max-width: 680px;
      padding: 32px;
      width: min(680px, calc(100vw - 48px));
    }}

    h1 {{
      font-size: 32px;
      line-height: 1.1;
      margin: 0 0 16px;
    }}

    dl {{
      display: grid;
      gap: 12px;
      grid-template-columns: max-content 1fr;
      margin: 24px 0 0;
    }}

    dt {{
      color: #94a3b8;
    }}

    dd {{
      margin: 0;
    }}

    code {{
      background: #1f2937;
      border-radius: 6px;
      padding: 2px 6px;
    }}
  </style>
</head>
<body>
  <main>
    <h1>{name} handled this request</h1>
    <p>Refresh the page and the load balancer should send you to the next backend.</p>
    <dl>
      <dt>Method</dt>
      <dd><code>{method}</code></dd>
      <dt>Path</dt>
      <dd><code>{uri}</code></dd>
    </dl>
  </main>
</body>
</html>"#
    );

    let mut headers = HeaderMap::new();
    let backend_header =
        HeaderValue::from_str(&name).unwrap_or_else(|_| HeaderValue::from_static("unknown"));
    headers.insert("x-demo-backend", backend_header);

    (headers, Html(page)).into_response()
}

pub(crate) async fn run_demo_tcp_backend(backend: TcpBackendConfig) {
    let listener = match TcpListener::bind(&backend.address).await {
        Ok(listener) => listener,
        Err(err) => {
            error!(
                backend = backend.name,
                address = backend.address,
                error = %err,
                "failed to bind demo TCP backend"
            );
            return;
        }
    };

    info!(
        "{} TCP echo backend listening on {}",
        backend.name, backend.address
    );

    loop {
        match listener.accept().await {
            Ok((mut stream, peer_addr)) => {
                let backend_name = backend.name.clone();
                tokio::spawn(async move {
                    let greeting = format!("{backend_name} accepted TCP connection\n");
                    if let Err(err) = stream.write_all(greeting.as_bytes()).await {
                        warn!(%peer_addr, backend = backend_name, error = %err, "failed to write TCP greeting");
                        return;
                    }

                    if let Err(err) = echo_tcp_connection(stream).await {
                        warn!(%peer_addr, backend = backend_name, error = %err, "demo TCP backend connection failed");
                    }
                });
            }
            Err(err) => {
                error!(backend = backend.name, error = %err, "failed to accept demo TCP connection");
            }
        }
    }
}

async fn echo_tcp_connection(mut stream: TcpStream) -> io::Result<()> {
    let mut buffer = vec![0_u8; 8 * 1024];

    loop {
        let bytes_read = stream.read(&mut buffer).await?;

        if bytes_read == 0 {
            return Ok(());
        }

        stream.write_all(&buffer[..bytes_read]).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_address_extracts_host_and_port() {
        assert_eq!(
            backend_address("http://127.0.0.1:3001"),
            Some("127.0.0.1:3001".to_string())
        );
    }

    #[test]
    fn backend_address_trims_trailing_slash() {
        assert_eq!(
            backend_address("http://127.0.0.1:3001/"),
            Some("127.0.0.1:3001".to_string())
        );
    }

    #[test]
    fn backend_address_rejects_url_without_scheme() {
        assert_eq!(backend_address("127.0.0.1:3001"), None);
    }
}
