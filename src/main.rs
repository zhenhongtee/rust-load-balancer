use std::{
    fs, io,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{Html, IntoResponse, Response},
    routing::{any, get},
    Router,
};
use reqwest::Client;
use serde::Deserialize;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time,
};
use tracing::{error, info, warn};

const DEFAULT_CONFIG_PATH: &str = "config.toml";

#[derive(Clone)]
struct AppState {
    backends: Arc<Vec<Arc<Backend>>>,
    client: Client,
    health_check_interval: Duration,
    metrics: Arc<Metrics>,
    next_backend: Arc<AtomicUsize>,
}

struct Backend {
    name: String,
    url: String,
    healthy: AtomicBool,
    request_count: AtomicUsize,
    failure_count: AtomicUsize,
}

struct Metrics {
    total_requests: AtomicUsize,
    successful_requests: AtomicUsize,
    failed_requests: AtomicUsize,
    retry_count: AtomicUsize,
}

#[derive(Clone)]
struct TcpProxyState {
    backends: Arc<Vec<Arc<TcpBackend>>>,
    connect_timeout: Duration,
    idle_timeout: Duration,
    max_connections: usize,
    max_connections_per_backend: usize,
    active_connections: Arc<AtomicUsize>,
    total_connections: Arc<AtomicUsize>,
    rejected_connections: Arc<AtomicUsize>,
    next_backend: Arc<AtomicUsize>,
}

struct TcpBackend {
    name: String,
    address: String,
    active_connections: AtomicUsize,
    total_connections: AtomicUsize,
    failure_count: AtomicUsize,
}

#[derive(Clone)]
struct DemoBackendState {
    name: String,
    healthy: Arc<AtomicBool>,
    failing_requests: Arc<AtomicBool>,
}

#[derive(Deserialize)]
struct Config {
    listen_addr: String,
    health_check_interval_secs: u64,
    request_timeout_secs: u64,
    start_demo_backends: bool,
    backends: Vec<BackendConfig>,
    tcp: Option<TcpConfig>,
}

#[derive(Clone, Deserialize)]
struct BackendConfig {
    name: String,
    url: String,
}

#[derive(Clone, Deserialize)]
struct TcpConfig {
    listen_addr: String,
    connect_timeout_secs: u64,
    idle_timeout_secs: u64,
    max_connections: usize,
    max_connections_per_backend: usize,
    start_demo_backends: bool,
    backends: Vec<TcpBackendConfig>,
}

#[derive(Clone, Deserialize)]
struct TcpBackendConfig {
    name: String,
    address: String,
}

impl Backend {
    fn new(config: &BackendConfig) -> Arc<Self> {
        Arc::new(Self {
            name: config.name.clone(),
            url: config.url.clone(),
            healthy: AtomicBool::new(true),
            request_count: AtomicUsize::new(0),
            failure_count: AtomicUsize::new(0),
        })
    }

    fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Relaxed)
    }

    fn set_healthy(&self, healthy: bool) {
        self.healthy.store(healthy, Ordering::Relaxed);
    }
}

impl TcpBackend {
    fn new(config: &TcpBackendConfig) -> Arc<Self> {
        Arc::new(Self {
            name: config.name.clone(),
            address: config.address.clone(),
            active_connections: AtomicUsize::new(0),
            total_connections: AtomicUsize::new(0),
            failure_count: AtomicUsize::new(0),
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter("rust_load_balancer=debug,tower_http=debug,info")
        .init();

    let config = load_config(DEFAULT_CONFIG_PATH)?;
    validate_config(&config)?;

    if config.start_demo_backends {
        for backend in config.backends.clone() {
            tokio::spawn(run_demo_backend(backend));
        }
    }

    if let Some(tcp_config) = config.tcp.clone() {
        if tcp_config.start_demo_backends {
            for backend in tcp_config.backends.clone() {
                tokio::spawn(run_demo_tcp_backend(backend));
            }
        }

        let tcp_state = TcpProxyState {
            backends: Arc::new(tcp_config.backends.iter().map(TcpBackend::new).collect()),
            connect_timeout: Duration::from_secs(tcp_config.connect_timeout_secs),
            idle_timeout: Duration::from_secs(tcp_config.idle_timeout_secs),
            max_connections: tcp_config.max_connections,
            max_connections_per_backend: tcp_config.max_connections_per_backend,
            active_connections: Arc::new(AtomicUsize::new(0)),
            total_connections: Arc::new(AtomicUsize::new(0)),
            rejected_connections: Arc::new(AtomicUsize::new(0)),
            next_backend: Arc::new(AtomicUsize::new(0)),
        };

        tokio::spawn(run_tcp_proxy(tcp_config.listen_addr, tcp_state));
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

    tokio::spawn(health_check_loop(state.clone()));

    let app = Router::new()
        .route("/lb/status", get(status_page))
        .route("/lb/metrics", get(metrics_page))
        .route("/", any(proxy_request))
        .route("/*path", any(proxy_request))
        .with_state(state);

    let address: SocketAddr = config.listen_addr.parse()?;
    let listener = TcpListener::bind(address).await?;

    info!("load balancer listening on http://{address}");
    info!("refresh the page to see requests rotate across demo backends");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    Ok(())
}

fn load_config(path: &str) -> Result<Config, Box<dyn std::error::Error>> {
    let raw_config = fs::read_to_string(path)?;
    Ok(toml::from_str(&raw_config)?)
}

fn validate_config(config: &Config) -> Result<(), Box<dyn std::error::Error>> {
    if config.backends.is_empty() {
        return Err("config must define at least one backend".into());
    }

    if config.health_check_interval_secs == 0 {
        return Err("health_check_interval_secs must be greater than 0".into());
    }

    if config.request_timeout_secs == 0 {
        return Err("request_timeout_secs must be greater than 0".into());
    }

    if let Some(tcp) = &config.tcp {
        if tcp.backends.is_empty() {
            return Err("tcp.backends must define at least one backend".into());
        }

        if tcp.connect_timeout_secs == 0 {
            return Err("tcp.connect_timeout_secs must be greater than 0".into());
        }

        if tcp.idle_timeout_secs == 0 {
            return Err("tcp.idle_timeout_secs must be greater than 0".into());
        }

        if tcp.max_connections == 0 {
            return Err("tcp.max_connections must be greater than 0".into());
        }

        if tcp.max_connections_per_backend == 0 {
            return Err("tcp.max_connections_per_backend must be greater than 0".into());
        }
    }

    Ok(())
}

async fn proxy_request(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path_and_query = uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/");

    state.metrics.total_requests.fetch_add(1, Ordering::Relaxed);

    let mut tried_backends = Vec::new();
    let max_attempts = state.backends.len();

    for attempt in 1..=max_attempts {
        let Some(backend) = choose_backend(&state, &tried_backends) else {
            break;
        };

        if attempt > 1 {
            state.metrics.retry_count.fetch_add(1, Ordering::Relaxed);
        }

        tried_backends.push(backend.url.clone());

        match forward_to_backend(
            &state,
            &backend,
            &method,
            path_and_query,
            &headers,
            body.clone(),
            attempt,
        )
        .await
        {
            ForwardResult::Success(response) => {
                state
                    .metrics
                    .successful_requests
                    .fetch_add(1, Ordering::Relaxed);
                return response;
            }
            ForwardResult::Retry => {
                continue;
            }
        }
    }

    state
        .metrics
        .failed_requests
        .fetch_add(1, Ordering::Relaxed);

    (
        StatusCode::SERVICE_UNAVAILABLE,
        "all healthy backends failed or no healthy backends are available",
    )
        .into_response()
}

enum ForwardResult {
    Success(Response),
    Retry,
}

async fn forward_to_backend(
    state: &AppState,
    backend: &Backend,
    method: &Method,
    path_and_query: &str,
    headers: &HeaderMap,
    body: Bytes,
    attempt: usize,
) -> ForwardResult {
    let target_url = format!("{}{}", backend.url, path_and_query);

    backend.request_count.fetch_add(1, Ordering::Relaxed);

    info!(%method, backend = backend.name, %target_url, attempt, "forwarding request");

    let mut request = state.client.request(
        method.as_str().parse().unwrap_or(reqwest::Method::GET),
        target_url,
    );

    for (name, value) in headers.iter() {
        if name.as_str().eq_ignore_ascii_case("host") || is_hop_by_hop_header(name.as_str()) {
            continue;
        }

        request = request.header(name, value);
    }

    match request.body(body).send().await {
        Ok(response) => {
            if response.status().is_server_error() {
                backend.set_healthy(false);
                backend.failure_count.fetch_add(1, Ordering::Relaxed);
                warn!(
                    backend = backend.name,
                    status = %response.status(),
                    attempt,
                    "backend returned server error; retrying another backend"
                );
                return ForwardResult::Retry;
            }

            ForwardResult::Success(build_proxy_response(response).await)
        }
        Err(err) => {
            backend.set_healthy(false);
            backend.failure_count.fetch_add(1, Ordering::Relaxed);
            error!(backend = backend.name, error = %err, attempt, "backend request failed; retrying another backend");
            ForwardResult::Retry
        }
    }
}

fn choose_backend(state: &AppState, skipped_urls: &[String]) -> Option<Arc<Backend>> {
    if state.backends.is_empty() {
        return None;
    }

    for _ in 0..state.backends.len() {
        let index = state.next_backend.fetch_add(1, Ordering::Relaxed) % state.backends.len();
        let backend = state.backends.get(index)?;

        if backend.is_healthy() && !skipped_urls.contains(&backend.url) {
            return Some(backend.clone());
        }
    }

    None
}

async fn health_check_loop(state: AppState) {
    let mut interval = time::interval(state.health_check_interval);

    loop {
        interval.tick().await;

        for backend in state.backends.iter() {
            let health_url = format!("{}/health", backend.url);
            let healthy = match state.client.get(&health_url).send().await {
                Ok(response) => response.status().is_success(),
                Err(err) => {
                    warn!(backend = %backend.name, error = %err, "health check failed");
                    false
                }
            };

            let was_healthy = backend.is_healthy();
            backend.set_healthy(healthy);

            if healthy != was_healthy {
                info!(
                    backend = backend.name,
                    healthy, "backend health status changed"
                );
            }
        }
    }
}

async fn status_page(State(state): State<AppState>) -> impl IntoResponse {
    let rows = state
        .backends
        .iter()
        .map(|backend| {
            let health = if backend.is_healthy() {
                "healthy"
            } else {
                "unhealthy"
            };

            format!(
                "<tr><td>{}</td><td><code>{}</code></td><td>{}</td></tr>",
                backend.name, backend.url, health
            )
        })
        .collect::<Vec<_>>()
        .join("");

    Html(format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Load Balancer Status</title>
  <style>
    body {{
      background: #101418;
      color: #edf2f7;
      font-family: ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
      margin: 0;
      padding: 32px;
    }}

    main {{
      margin: 0 auto;
      max-width: 860px;
    }}

    table {{
      border-collapse: collapse;
      margin-top: 24px;
      width: 100%;
    }}

    th,
    td {{
      border-bottom: 1px solid #334155;
      padding: 12px;
      text-align: left;
    }}

    th {{
      color: #94a3b8;
      font-weight: 600;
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
    <h1>Load Balancer Status</h1>
    <table>
      <thead>
        <tr><th>Backend</th><th>URL</th><th>Health</th></tr>
      </thead>
      <tbody>{rows}</tbody>
    </table>
  </main>
</body>
</html>"#
    ))
}

async fn metrics_page(State(state): State<AppState>) -> impl IntoResponse {
    let backend_rows = state
        .backends
        .iter()
        .map(|backend| {
            format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td></tr>",
                backend.name,
                backend.request_count.load(Ordering::Relaxed),
                backend.failure_count.load(Ordering::Relaxed)
            )
        })
        .collect::<Vec<_>>()
        .join("");

    Html(format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Load Balancer Metrics</title>
  <style>
    body {{
      background: #101418;
      color: #edf2f7;
      font-family: ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
      margin: 0;
      padding: 32px;
    }}

    main {{
      margin: 0 auto;
      max-width: 860px;
    }}

    dl {{
      display: grid;
      gap: 12px;
      grid-template-columns: max-content 1fr;
      margin: 24px 0;
    }}

    dt {{
      color: #94a3b8;
    }}

    dd {{
      margin: 0;
    }}

    table {{
      border-collapse: collapse;
      margin-top: 24px;
      width: 100%;
    }}

    th,
    td {{
      border-bottom: 1px solid #334155;
      padding: 12px;
      text-align: left;
    }}

    th {{
      color: #94a3b8;
      font-weight: 600;
    }}
  </style>
</head>
<body>
  <main>
    <h1>Load Balancer Metrics</h1>
    <dl>
      <dt>Total requests</dt>
      <dd>{}</dd>
      <dt>Successful requests</dt>
      <dd>{}</dd>
      <dt>Failed requests</dt>
      <dd>{}</dd>
      <dt>Retries</dt>
      <dd>{}</dd>
    </dl>
    <table>
      <thead>
        <tr><th>Backend</th><th>Forward attempts</th><th>Failures</th></tr>
      </thead>
      <tbody>{backend_rows}</tbody>
    </table>
  </main>
</body>
</html>"#,
        state.metrics.total_requests.load(Ordering::Relaxed),
        state.metrics.successful_requests.load(Ordering::Relaxed),
        state.metrics.failed_requests.load(Ordering::Relaxed),
        state.metrics.retry_count.load(Ordering::Relaxed),
    ))
}

async fn build_proxy_response(response: reqwest::Response) -> Response {
    let status = response.status();
    let headers = response.headers().clone();

    let body = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(err) => {
            error!(error = %err, "failed to read backend response body");
            return (
                StatusCode::BAD_GATEWAY,
                format!("failed to read backend response body: {err}"),
            )
                .into_response();
        }
    };

    let mut builder = Response::builder().status(status);

    for (name, value) in headers.iter() {
        if is_hop_by_hop_header(name.as_str()) {
            continue;
        }

        builder = builder.header(name, value);
    }

    builder.body(body.into()).unwrap_or_else(|err| {
        error!(error = %err, "failed to build proxy response");
        StatusCode::BAD_GATEWAY.into_response()
    })
}

fn is_hop_by_hop_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

async fn run_demo_backend(backend: BackendConfig) {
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

async fn run_tcp_proxy(listen_addr: String, state: TcpProxyState) {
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

async fn run_demo_tcp_backend(backend: TcpBackendConfig) {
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

async fn shutdown_signal() {
    if let Err(err) = tokio::signal::ctrl_c().await {
        error!(error = %err, "failed to listen for shutdown signal");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_backend(name: &str, port: u16) -> BackendConfig {
        BackendConfig {
            name: name.to_string(),
            url: format!("http://127.0.0.1:{port}"),
        }
    }

    fn test_config(backends: Vec<BackendConfig>) -> Config {
        Config {
            listen_addr: "127.0.0.1:8080".to_string(),
            health_check_interval_secs: 3,
            request_timeout_secs: 5,
            start_demo_backends: true,
            backends,
            tcp: None,
        }
    }

    fn test_state(backends: Vec<Arc<Backend>>) -> AppState {
        AppState {
            backends: Arc::new(backends),
            client: Client::new(),
            health_check_interval: Duration::from_secs(3),
            metrics: Arc::new(Metrics {
                total_requests: AtomicUsize::new(0),
                successful_requests: AtomicUsize::new(0),
                failed_requests: AtomicUsize::new(0),
                retry_count: AtomicUsize::new(0),
            }),
            next_backend: Arc::new(AtomicUsize::new(0)),
        }
    }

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
    fn identifies_hop_by_hop_headers() {
        assert!(is_hop_by_hop_header("Connection"));
        assert!(is_hop_by_hop_header("keep-alive"));
        assert!(is_hop_by_hop_header("Transfer-Encoding"));
        assert!(is_hop_by_hop_header("upgrade"));
        assert!(!is_hop_by_hop_header("x-demo-backend"));
        assert!(!is_hop_by_hop_header("content-type"));
    }

    #[test]
    fn validate_config_accepts_valid_config() {
        let config = test_config(vec![test_backend("Backend A", 3001)]);

        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn validate_config_rejects_empty_backend_list() {
        let config = test_config(vec![]);

        let err = validate_config(&config).unwrap_err().to_string();

        assert_eq!(err, "config must define at least one backend");
    }

    #[test]
    fn validate_config_rejects_zero_health_check_interval() {
        let mut config = test_config(vec![test_backend("Backend A", 3001)]);
        config.health_check_interval_secs = 0;

        let err = validate_config(&config).unwrap_err().to_string();

        assert_eq!(err, "health_check_interval_secs must be greater than 0");
    }

    #[test]
    fn validate_config_rejects_zero_request_timeout() {
        let mut config = test_config(vec![test_backend("Backend A", 3001)]);
        config.request_timeout_secs = 0;

        let err = validate_config(&config).unwrap_err().to_string();

        assert_eq!(err, "request_timeout_secs must be greater than 0");
    }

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

    #[test]
    fn choose_backend_returns_next_healthy_backend() {
        let backend_a = Backend::new(&test_backend("Backend A", 3001));
        let backend_b = Backend::new(&test_backend("Backend B", 3002));
        let state = test_state(vec![backend_a, backend_b]);

        let chosen = choose_backend(&state, &[]).expect("expected a backend");

        assert_eq!(chosen.name, "Backend A");
    }

    #[test]
    fn choose_backend_skips_unhealthy_backend() {
        let backend_a = Backend::new(&test_backend("Backend A", 3001));
        backend_a.set_healthy(false);
        let backend_b = Backend::new(&test_backend("Backend B", 3002));
        let state = test_state(vec![backend_a, backend_b]);

        let chosen = choose_backend(&state, &[]).expect("expected a backend");

        assert_eq!(chosen.name, "Backend B");
    }

    #[test]
    fn choose_backend_skips_already_tried_backend() {
        let backend_a = Backend::new(&test_backend("Backend A", 3001));
        let backend_b = Backend::new(&test_backend("Backend B", 3002));
        let skipped = vec![backend_a.url.clone()];
        let state = test_state(vec![backend_a, backend_b]);

        let chosen = choose_backend(&state, &skipped).expect("expected a backend");

        assert_eq!(chosen.name, "Backend B");
    }

    #[test]
    fn choose_backend_returns_none_when_all_backends_unhealthy() {
        let backend_a = Backend::new(&test_backend("Backend A", 3001));
        backend_a.set_healthy(false);
        let backend_b = Backend::new(&test_backend("Backend B", 3002));
        backend_b.set_healthy(false);
        let state = test_state(vec![backend_a, backend_b]);

        assert!(choose_backend(&state, &[]).is_none());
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
