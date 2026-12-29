# Rust Load Balancer — Portfolio Overview

A compact HTTP **and** raw TCP load balancer written in Rust with
Tokio and Axum: round-robin HTTP routing, least-connections TCP routing, active
health checks for HTTP backends, HTTP retry-on-failure with backend exclusion,
hop-by-hop header hygiene, TCP connection limits and idle timeouts, and live
HTML status/metrics pages — all driven by a single `config.toml` and runnable
locally with zero external services.

## Architecture

```mermaid
flowchart LR
    subgraph LB["rust-load-balancer (:8080 HTTP / :9090 TCP)"]
        direction TB
        HTTP[HTTP proxy<br/>Axum + Reqwest]
        TCP["TCP proxy<br/>raw TcpStream pipe"]
        RR[Router<br/>round-robin / least-connections]
        HC[Health checker<br/>periodic /health polls]
        MET[Metrics<br/>requests · retries · failures]
    end

    subgraph Backends
        A[Backend A :3001 / :4001]
        B[Backend B :3002 / :4002]
        C[Backend C :3003 / :4003]
    end

    CLI((config.toml)) -.-> LB
    HTTP --> RR
    TCP --> RR
    RR --> A & B & C
    HC -.->|marks healthy/unhealthy| RR
    HTTP --> MET
```

## Request Path (HTTP)

```mermaid
sequenceDiagram
    participant C as Client
    participant LB as Load Balancer
    participant BE as Backend

    C->>LB: GET /api/data
    LB->>LB: choose_backend (round-robin, healthy only)
    LB->>BE: forward request (hop-by-hop headers stripped)
    BE-->>LB: 503
    LB->>LB: mark candidate failed, pick next healthy backend
    LB->>BE: retry on backend B
    BE-->>LB: 200
    LB-->>C: 200 (backend identity header preserved)
```

## Failure Handling

```mermaid
flowchart TD
    A[Request arrives] --> B{Any healthy backend?}
    B -- no --> Z[503 + failure counter]
    B -- yes --> C[Forward to selected backend]
    C --> D{Response}
    D -- 5xx / conn error --> E[Record failure metric<br/>exclude backend this request]
    E --> F{Other healthy backends<br/>not yet tried?}
    F -- yes --> C
    F -- no --> Z
    D -- 2xx/3xx/4xx --> G[Return response<br/>strip hop-by-hop headers]
```

## TCP Path Specifics

- Least-connections routing with round-robin tie-breaking.
- Global and per-backend connection caps (backpressure at the edge).
- Per-direction idle timeouts and independent half-close handling, so a client
  that half-closes still receives the backend's remaining bytes.
- TLS is passed through as opaque bytes — the LB never terminates it.

## Design Decisions

| Decision | Choice | Rationale / tradeoff |
|---|---|---|
| HTTP stack | Axum + Reqwest | Idiomatic async Rust; Reqwest gives pooling/middleware for free |
| TCP mode | Raw `tokio::io::copy_bidirectional`-style piping | No protocol parsing — works for any TCP service, TLS included |
| Health | Active polling of HTTP `/health` (TCP relies on connect success) | Simple and explicit; a failure-injection demo endpoint proves failover live |
| Retries | HTTP only: retry on 5xx/conn error, skip already-tried backends | Bounded by backend count; avoids retry storms on deterministic 4xx |
| State | `Arc<Backend>` + atomics | Lock-free health/metrics reads on the hot path |

## Current Status

**Implemented:** HTTP reverse proxy with round-robin, health-check loop,
retry-with-exclusion, status + metrics pages, demo backends with
failure/recovery injection endpoints; raw TCP proxy with least-connections,
connection limits, idle timeouts, half-open handling; TOML config with
validation; unit tests for config/backend-selection logic.

**Limitations:** HTTP request/response bodies are buffered in memory; TCP
connections have no health check or retry on connect failure; metrics are HTML
pages only (no Prometheus or latency histograms); tests are unit-level only
(no end-to-end proxy/health/TCP integration tests); `Cargo.lock` is not
tracked.

**Roadmap:** consistent-hash routing, weighted backends, TLS termination
option, latency-aware routing.

## Run It

```sh
cargo run            # starts 3 demo backends + LB per config.toml
curl localhost:8080/lb/status    # backend health
curl localhost:8080/lb/metrics   # request/retry/failure counters
```

For the full failure/recovery walkthrough (mark Backend B unhealthy, watch `/lb/status`, then recover it), see the **Test Health Checks** and **Test Retries** sections of [README.md](README.md).

Verified 2026-12-29 (Rust 1.101.0, macOS arm64):

```text
cargo test -> 15 passed; 0 failed
cargo fmt -- --check -> clean
cargo clippy -- -D warnings -> clean
HTTP rotation (6 requests) -> Backend A, B, C, A, B, C (all 200)
Mark B unhealthy -> status shows A healthy, B unhealthy, C healthy;
  6 requests -> 3 A, 3 C (B skipped); recover B -> healthy again
Fail B normal requests -> 6 client requests all 200 from A/C;
  metrics: total=12 successful=12 failed=0 retries=1; B marked unhealthy
TCP proxy -> 3 concurrent connections got Backend A/B/C greetings and echoed ping
TCP idle timeout (isolated 1s config) -> connection closed after 1.0s
```

## Interview Talking Points

- "Retries exclude already-tried backends — retrying the same sick backend is
  how retry storms start."
- "Hop-by-hop headers (`Connection`, `Keep-Alive`, `Transfer-Encoding`) are
  stripped so the LB doesn't forward framing it didn't originate."
- "TCP mode is deliberately protocol-agnostic byte piping with idle timeouts
  per direction — that's what makes half-open connections and TLS passthrough
  work without a parser."
- "Health is active polling, not passive outlier detection — simpler to reason
  about, and the tradeoff is detection latency equals the poll interval."
