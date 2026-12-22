# Contributing to Rust Load Balancer

Thank you for your interest in contributing to this project! This is a learning-focused project for understanding backend reliability concepts through HTTP and TCP load balancing.

## Development Setup

1. **Install Rust**: Ensure you have Rust installed via [rustup](https://rustup.rs/)
2. **Clone the repository**: 
   ```bash
   git clone https://github.com/zhenhongtee/rust-load-balancer.git
   cd rust-load-balancer
   ```
3. **Run the project**:
   ```bash
   cargo run
   ```
4. **Run tests**:
   ```bash
   cargo test
   ```

## Project Structure

- `src/main.rs` - Main application with HTTP and TCP load balancing logic
- `config.toml` - Configuration file for backends and settings
- `README.md` - Project documentation and usage guide
- `demo.md` - Step-by-step demo script
- `plan.md` - Project plan with goals, decisions, and milestones

## Code Style

- Follow standard Rust conventions (`cargo fmt`)
- Use meaningful variable and function names
- Add comments for complex logic
- Keep functions focused and single-purpose

## Testing

- Unit tests are included in `src/main.rs`
- Run tests with `cargo test`
- Ensure all tests pass before submitting changes
- Add tests for new features or bug fixes

## Project Scope

This is intentionally a **learning MVP**, not a production load balancer. The project aims to demonstrate:
- HTTP reverse proxying
- Round-robin and least-connections load balancing
- Health checks and retries
- TCP connection proxying
- Config-driven architecture

## What This Project Is Not

This project is not meant to replace NGINX, HAProxy, Envoy, or cloud load balancers. It does not include:
- Full HTTP spec handling
- Security hardening
- TLS termination
- Production-grade observability
- Load testing
- Operational packaging

## Suggested Contributions

Good areas for contribution (if you're learning):
- Integration tests with real local HTTP servers
- Prometheus-style plain-text metrics
- Graceful shutdown behavior
- Weighted routing for canary releases
- TCP health checks
- CLI flags for configuration
- Module refactoring (split `main.rs` into focused modules)

## Submitting Changes

1. Fork the repository
2. Create a feature branch (`git checkout -b feature/amazing-feature`)
3. Commit your changes (`git commit -m 'Add amazing feature'`)
4. Push to the branch (`git push origin feature/amazing-feature`)
5. Open a Pull Request

## Questions?

Feel free to open an issue for questions or discussion about potential contributions.
