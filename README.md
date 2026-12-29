# Rust Load Balancer

> **Portfolio overview with architecture diagrams:** [PORTFOLIO.md](PORTFOLIO.md)

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Rust](https://img.shields.io/badge/rust-stable-orange.svg)](https://www.rust-lang.org)

A local HTTP and TCP load balancer implemented in Rust, featuring round-robin HTTP routing, least-connections TCP routing, active health checks for HTTP backends, automatic HTTP retries on 5xx/connection errors, and HTML status and metrics pages.

The HTTP demo starts:

- Backend A on `http://127.0.0.1:3001`
- Backend B on `http://127.0.0.1:3002`
- Backend C on `http://127.0.0.1:3003`
- Load balancer on `http://127.0.0.1:8080`

The TCP demo starts:

- TCP Backend A on `127.0.0.1:4001`
- TCP Backend B on `127.0.0.1:4002`
- TCP Backend C on `127.0.0.1:4003`
- TCP load balancer on `127.0.0.1:9090`

These values come from `config.toml`.

Each HTTP request to the load balancer is forwarded to the next healthy backend in round-robin order.

Each TCP connection to the TCP load balancer is forwarded to the backend with the fewest active connections, with round-robin tie-breaking.

## Installation

### Prerequisites

- Rust stable (verified with 1.101.0)
- Cargo (comes with Rust)

### Build from Source

```bash
git clone https://github.com/zhenhongtee/rust-load-balancer.git
cd rust-load-balancer
cargo build --release
```

The binary will be available at `target/release/rust-load-balancer`.

### Run Development Version

```bash
cargo run
```

## Config

The load balancer reads `config.toml` on startup:

```toml
listen_addr = "127.0.0.1:8080"
health_check_interval_secs = 3
request_timeout_secs = 5
start_demo_backends = true

[[backends]]
name = "Backend A"
url = "http://127.0.0.1:3001"

[tcp]
listen_addr = "127.0.0.1:9090"
connect_timeout_secs = 2
idle_timeout_secs = 30
max_connections = 100
max_connections_per_backend = 50
start_demo_backends = true

[[tcp.backends]]
name = "TCP Backend A"
address = "127.0.0.1:4001"
```

Set `start_demo_backends = true` to have the load balancer start demo backend servers automatically for testing.

## Run

```bash
cargo run
```

Then open:

```text
http://localhost:8080/
```

Refresh the page a few times. The backend name should rotate between A, B, and C.

The load balancer also exposes a local status page:

```text
http://localhost:8080/lb/status
```

And a metrics page:

```text
http://localhost:8080/lb/metrics
```

You can test the TCP load balancer with `nc`:

```bash
nc 127.0.0.1 9090
```

Type a line and press Enter. The selected TCP demo backend should echo it back.

## Test

Run the automated unit tests:

```bash
cargo test
```

Verified 2026-12-29 (Rust 1.101.0, macOS arm64):

```text
$ cargo test
running 15 tests
test result: ok. 15 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out

$ cargo fmt -- --check
(no output)

$ cargo clippy -- -D warnings
Finished `dev` profile
```

Test coverage is unit-level only (config validation, URL parsing, backend
selection, hop-by-hop header matching); there are no end-to-end proxy, health
check, or TCP integration tests.

## Test Health Checks

The demo backends have direct test-only control URLs.

Mark Backend B unhealthy:

```bash
curl http://127.0.0.1:3002/demo/unhealthy
```

Wait a few seconds, then check the load balancer status:

```bash
curl http://127.0.0.1:8080/lb/status
```

Backend B should show as unhealthy. Requests to the load balancer should avoid Backend B:

```bash
curl -i http://127.0.0.1:8080/
```

Bring Backend B back:

```bash
curl http://127.0.0.1:3002/demo/healthy
```

After the next health check, Backend B should appear as healthy again and receive traffic again.

## Test Retries

You can also simulate a backend that is still healthy but fails normal requests.

Make Backend B return `500` for normal traffic:

```bash
curl http://127.0.0.1:3002/demo/fail-requests
```

Send traffic through the load balancer:

```bash
curl -i http://127.0.0.1:8080/
```

If the load balancer picks Backend B first, it should mark B unhealthy and retry another backend instead of returning B's `500`.

Recover Backend B:

```bash
curl http://127.0.0.1:3002/demo/recover-requests
curl http://127.0.0.1:3002/demo/healthy
```

## Architecture

HTTP requests retry across healthy backends on 5xx/connection errors. TCP
connections are closed on backend connect failure and are not retried on
another backend. Metrics are HTML status pages (no Prometheus endpoint or
latency histograms).

### HTTP Load Balancer Flow

```mermaid
flowchart TD
    A[Client Request] --> B[Load Balancer Port 8080]
    B --> C[Round-robin Selection]
    C --> D{Backend Healthy?}
    D -->|Yes| E[Forward to Backend]
    D -->|No| C
    E --> F{Request Success?}
    F -->|Yes| G[Return Response]
    F -->|No| H[Mark Unhealthy]
    H --> C
    C --> I{All Backends Failed?}
    I -->|Yes| J[Return 503 Service Unavailable]
    I -->|No| D
```

### TCP Load Balancer Flow

```mermaid
flowchart TD
    A[Client Connection] --> B[Load Balancer Port 9090]
    B --> C{Global Limit Reached?}
    C -->|Yes| D[Reject Connection]
    C -->|No| E[Least-connections Selection]
    E --> F{Backend Available?}
    F -->|No| D
    F -->|Yes| G[Establish Connection]
    G --> H{Connect Timeout?}
    H -->|Yes| I[Close Client Connection]
    H -->|No| J[Proxy Bytes Bidirectional]
    J --> K{Idle Timeout?}
    K -->|Yes| L[Close Connection]
    K -->|No| J
```

### Health Check Flow

```mermaid
flowchart TD
    A[Health Check Loop Every 3s] --> B[For Each Backend]
    B --> C[GET /health Endpoint]
    C --> D{2xx Response?}
    D -->|Yes| E[Mark Healthy]
    D -->|No| F[Mark Unhealthy]
    E --> G[Log Status Changes]
    F --> G
    G --> B
```
