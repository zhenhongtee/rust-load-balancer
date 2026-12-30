use std::sync::{atomic::Ordering, Arc};

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{Html, IntoResponse, Response},
    routing::{any, get},
};
use tracing::{error, info, warn};

use crate::state::{AppState, Backend};

pub(crate) async fn proxy_request(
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

pub(crate) fn choose_backend(state: &AppState, skipped_urls: &[String]) -> Option<Arc<Backend>> {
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

pub(crate) async fn health_check_loop(state: AppState) {
    let mut interval = tokio::time::interval(state.health_check_interval);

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

pub(crate) async fn status_page(State(state): State<AppState>) -> impl IntoResponse {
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

pub(crate) async fn metrics_page(State(state): State<AppState>) -> impl IntoResponse {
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

pub(crate) fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/lb/status", get(status_page))
        .route("/lb/metrics", get(metrics_page))
        .route("/", any(proxy_request))
        .route("/*path", any(proxy_request))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::BackendConfig, state::Metrics};
    use std::{sync::atomic::AtomicUsize, time::Duration};

    fn test_backend(name: &str, port: u16) -> BackendConfig {
        BackendConfig {
            name: name.to_string(),
            url: format!("http://127.0.0.1:{port}"),
        }
    }

    fn test_state(backends: Vec<Arc<Backend>>) -> AppState {
        AppState {
            backends: Arc::new(backends),
            client: reqwest::Client::new(),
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
}
