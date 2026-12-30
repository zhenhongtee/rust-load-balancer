# rust-load-balancer

An HTTP and raw TCP load balancer in Rust — round-robin routing for HTTP,
least-connections for TCP, active health checks, retry-with-exclusion on
5xx, and live status/metrics pages. ~1,300 lines on Tokio + Axum, driven
by one `config.toml`, no external services needed to run it.

Every service I've shipped sits behind a load balancer I never had to
think about. I wanted to know what it actually does to a request, so I
built the smallest version I could reason about: pick a healthy backend,
forward the bytes, notice when one gets sick, try another.

## How it fits together

```mermaid
flowchart LR
    subgraph LB["load balancer (:8080 HTTP / :9090 TCP)"]
        direction TB
        HTTP["HTTP proxy<br/>Axum + Reqwest"]
        TCP["TCP proxy<br/>raw TcpStream pipe"]
        RT["Router<br/>round-robin / least-connections"]
        HC["Health checker<br/>polls /health"]
        MET["Metrics<br/>requests · retries · failures"]
    end

    subgraph Backends
        A["Backend A :3001 / :4001"]
        B["Backend B :3002 / :4002"]
        C["Backend C :3003 / :4003"]
    end

    CLI(["config.toml"]) -.-> LB
    HTTP --> RT
    TCP --> RT
    RT --> A & B & C
    HC -.->|"marks healthy/unhealthy"| RT
    HTTP --> MET
```

The HTTP path is a plain reverse proxy: `choose_backend` picks the next
healthy backend round-robin, the request goes out over a pooled Reqwest
client, and hop-by-hop headers (`Connection`, `Keep-Alive`,
`Transfer-Encoding`, …) get stripped both ways so the LB doesn't forward
framing it didn't originate. If a backend returns 5xx or the connection
dies, that backend is marked failed *for this request* and the next
healthy one gets a shot — retrying the same sick backend is how retry
storms start, so already-tried backends are excluded. 4xx responses are
returned as-is; they're the client's problem, not a failover signal.

A background task polls each HTTP backend's `/health` every few seconds
and flips an atomic flag on state transitions. The demo backends expose
`/demo/unhealthy`, `/demo/fail-requests`, etc. so failover can be watched
live on `/lb/status` and `/lb/metrics` instead of trusted on faith.

TCP mode is deliberately dumber: no protocol parsing, just
`copy_bidirectional`-style piping between `TcpStream`s. Routing is
least-connections with round-robin tie-breaking, there are global and
per-backend connection caps, and each direction gets its own idle
timeout — which is what makes half-close work (client half-closes, still
gets the backend's remaining bytes) and TLS passthrough free (the LB
never sees plaintext).

## What I traded away

I won't pretend this is nginx. Every shortcut was deliberate:

- HTTP bodies are buffered in memory end-to-end — fine for a lab,
  embarrassing for multi-GB responses.
- TCP mode has no health checks and no retry on connect failure — a dead
  backend just closes the client connection. Passive failure marking is
  the honest upgrade.
- Metrics are HTML pages, not Prometheus — counters for
  requests/retries/failures exist, but no scrape endpoint, no latency
  histograms.
- Tests are unit-level only — config validation, backend selection,
  header matching. No end-to-end proxy test; I verified failover by hand
  with the demo endpoints instead, which is weaker evidence and I know it.
- Everything lives in one `main.rs` — it works, but splitting into
  `config`/`http`/`tcp`/`routing` modules is the obvious next step.

## Does it actually work?

```text
cargo test                     # 15 tests: config, selection, headers
cargo fmt -- --check           # clean
cargo clippy -- -D warnings    # clean
```

Verified 2026-12-29 (Rust 1.101.0, macOS arm64):

```text
HTTP rotation (6 requests) -> Backend A, B, C, A, B, C (all 200)
Mark B unhealthy -> status shows A healthy, B unhealthy, C healthy;
  6 requests -> 3 A, 3 C (B skipped); recover B -> healthy again
Fail B normal requests -> 6 client requests all 200 from A/C;
  metrics: total=12 successful=12 failed=0 retries=1; B marked unhealthy
TCP proxy -> 3 concurrent connections got Backend A/B/C greetings and echoed ping
TCP idle timeout (isolated 1s config) -> connection closed after 1.0s
```

## What's missing

Consistent-hash routing, weighted backends, TLS termination, real
metrics, TCP health checking, and any kind of load test beyond `nc` and
curl. If I were continuing this, splitting `main.rs` into modules comes
first — then weighted/consistent-hash routing, then deciding whether
metrics deserve a Prometheus endpoint or stay as the HTML pages they are.
