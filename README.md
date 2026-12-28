![Build Workflow](https://github.com/rust-dd/tako/actions/workflows/ci.yml/badge.svg)
[![Crates.io](https://img.shields.io/crates/v/tako-rs?style=flat-square)](https://crates.io/crates/tako-rs)
![License](https://img.shields.io/crates/l/tako-rs?style=flat-square)

# 🐙 Tako — Multi-Transport Rust Framework for Modern Network Services

> **Tako** (*"octopus"* in Japanese) is a pragmatic, ergonomic and extensible Rust framework for services that go beyond plain HTTP.
> Build one cohesive application across HTTP/1.1, HTTP/2, HTTP/3, WebSocket, SSE, gRPC, TCP, UDP, Unix sockets, and WebTransport with a single routing, middleware, and observability model.

📖 **Full documentation → [tako.rust-dd.com](https://tako.rust-dd.com)** &nbsp;·&nbsp; [API docs (docs.rs)](https://docs.rs/tako-rs/latest/tako/) &nbsp;·&nbsp; [Release notes](https://github.com/rust-dd/tako/releases) &nbsp;·&nbsp; [llms.txt](https://tako.rust-dd.com/llms.txt) for AI assistants

## Why Tako

- **Typed handlers** — ordinary async functions, typed request extractors, and flexible response types. A server does not start while a route lacks the state its handler takes.
- **Beyond HTTP** — add WebSockets, event streams, gRPC, or raw socket services as your application grows.
- **Its own protocol engines** — HTTP/1.1, HTTP/2 and HTTP/3 are part of Tako, with `quinn-proto` for QUIC.
- **Your choice of runtime** — Tokio or Compio, in one build; every transport but vsock runs on both.
- **One builder for every server** — `thread_per_core` runs one current-thread runtime per core, `multi_threaded` one work-stealing Tokio runtime, with any number of listeners.
- **Limits that hold together** — unfinished request bodies, WebSocket messages and QUIC windows share one memory budget, and a shutdown drains connections in a set time.
- **Tests without a port** — `tako::testing::TestClient` calls your router with its middleware and state.

## Quick start

Requires **Rust 1.95+**. Tako uses edition 2024.

Add these dependencies to your `Cargo.toml`:

```toml
[dependencies]
tako-rs = { git = "https://github.com/rust-dd/tako", branch = "v3" }
```

This is Tako 3.0, which is not on crates.io yet, so the dependency points at the
repository. The newest release is 2.8, with [its own docs](https://tako.rust-dd.com/docs/v2).

Then create `src/main.rs`. The package is `tako-rs`; the Rust import is `tako`.

```rust
use tako::{router::Router, server::Http1, Backend, Server, ServerError};

fn main() -> Result<(), ServerError> {
    let mut router = Router::new();
    router.get("/", || async { "Hello, Tako!" });

    Server::builder()
        .thread_per_core(Backend::Tokio)
        .listen(Http1, "127.0.0.1:8080")
        .serve(router)
}
```

`main` is a plain function because the server builds its own runtimes, one per
core. `serve` blocks until Ctrl+C or SIGTERM, then drains open connections.

Start it with `cargo run`, then visit <http://127.0.0.1:8080> or run:

```sh
curl http://127.0.0.1:8080/
```

Continue with the [Quickstart guide](https://tako.rust-dd.com/docs/v3/getting-started/quickstart)
or explore the [runnable examples](./examples). Coming from Axum? The
[Axum guide](https://tako.rust-dd.com/docs/v3/getting-started/coming-from-axum) maps
each building block, and the [comparison](https://tako.rust-dd.com/docs/v3/concepts/comparison)
covers when to pick Tako, Axum, or Actix Web. The
[tutorials](https://tako.rust-dd.com/docs/v3/tutorials) build three complete
applications.

## At a glance

| Area | Capabilities |
| --- | --- |
| Transports | HTTP/1.1, HTTP/2, HTTP/3, WebSocket, WebTransport, SSE, TCP, UDP, Unix sockets, PROXY protocol |
| Extractors | JSON, form, query, path, headers, cookies, JWT claims, API keys, multipart, protobuf |
| Middleware | Authentication, CSRF, sessions, security headers, request IDs, body limits, rate limiting, CORS, idempotency, compression |
| Integrations | GraphQL, gRPC (unary and streaming), OpenAPI, Prometheus, OpenTelemetry, signals |
| Background jobs | Queues with retries, deduplication and a store of your own, cron schedules with time zones |

The default setup uses Tokio and includes HTTP/1.1. Enable additional protocols
and integrations through [Cargo features](https://tako.rust-dd.com/docs/v3/reference/features).
See the [runtime compatibility guide](https://tako.rust-dd.com/docs/v3/concepts/runtimes)
for transport support on Tokio and Compio.

For HTTP/3 and WebTransport diagnostics, enable `http3-qlog` and configure
`.h3_qlog_dir(...)` on the server builder. See the
[qlog guide](https://tako.rust-dd.com/docs/v3/transports/http3#quic-diagnostics-with-qlog)
for per-connection trace files and output limits.

## Upgrading

The [3.0 migration guide](https://tako.rust-dd.com/docs/v3/reference/migration-3-0)
lists every change from 2.8, and how replicas on both versions run side by side.
Handlers, extractors and plugins stay as they are in most applications; code that
starts a server changes. The guides for older releases are in the
[2.x docs](https://tako.rust-dd.com/docs/v2/reference/migration-2-6).

## Performance

CPU cycles of the server per request, the released 2.8.1 against 3.0:

| Request | HTTP/1.1, 2.8.1 | 3.0 | HTTP/2, 2.8.1 | 3.0 |
| --- | ---: | ---: | ---: | ---: |
| `GET`, 13 bytes of text | 24,849 | 25,612 | 5,164 | 2,015 |
| `GET`, 0.8 KB of JSON | 27,367 | 25,336 | 17,365 | 4,738 |
| `POST`, JSON both ways | 29,198 | 26,567 | 7,457 | 3,454 |
| `GET`, 50 JSON items with gzip | 66,995 | 50,638 | 63,569 | 29,879 |

Medians of nine rounds that took turns, with default settings on Tokio, one
worker, an Apple M4 Max and `h2load` as the client, in December 2026. Over HTTP/1.1
most cycles of a small request are the system calls of its connection, so there is
little to gain there.

The [benchmarks page](https://tako.rust-dd.com/docs/v3/benchmarks) compares Tako 2.4
with Axum, Actix Web and ntex. [HttpArena](https://http-arena.com/) compares
frameworks across HTTP/1.1, HTTP/2, HTTP/3, gRPC and WebSocket under one set of
rules; its board has the official numbers.

## License

`MIT` — see [LICENSE](./LICENSE).

Made with ❤️ & 🦀 by the Tako contributors.
