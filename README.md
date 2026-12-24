![Build Workflow](https://github.com/rust-dd/tako/actions/workflows/ci.yml/badge.svg)
[![Crates.io](https://img.shields.io/crates/v/tako-rs?style=flat-square)](https://crates.io/crates/tako-rs)
![License](https://img.shields.io/crates/l/tako-rs?style=flat-square)

# 🐙 Tako — Multi-Transport Rust Framework for Modern Network Services

> **Tako** (*"octopus"* in Japanese) is a pragmatic, ergonomic and extensible Rust framework for services that go beyond plain HTTP.
> Build one cohesive application across HTTP/1.1, HTTP/2, HTTP/3, WebSocket, SSE, gRPC, TCP, UDP, Unix sockets, and WebTransport with a single routing, middleware, and observability model.

📖 **Full documentation → [tako.rust-dd.com](https://tako.rust-dd.com)** &nbsp;·&nbsp; [API docs (docs.rs)](https://docs.rs/tako-rs/latest/tako/) &nbsp;·&nbsp; [Release notes](https://github.com/rust-dd/tako/releases) &nbsp;·&nbsp; [llms.txt](https://tako.rust-dd.com/llms.txt) for AI assistants

## Why Tako

- **Typed handlers** — ordinary async functions, typed request extractors, and flexible response types.
- **Beyond HTTP** — add WebSockets, event streams, gRPC, or raw socket services as your application grows.
- **Your choice of runtime** — Tokio or Compio; every transport runs on both.
- **Thread-per-core when you need it** — `thread_per_core` runs HTTP/1.1, HTTP/2, TLS, and HTTP/3 with one current-thread runtime per core; `multi_threaded` runs one work-stealing Tokio runtime.
- **Room to tune** — opt into SIMD JSON, zero-copy extractors, compression, or jemalloc when your workload calls for them.

## Quick start

Requires **Rust 1.95+**. Tako uses edition 2024.

Add these dependencies to your `Cargo.toml`:

```toml
[dependencies]
tako-rs = { git = "https://github.com/rust-dd/tako", branch = "v3" }
```

Tako 3.0 is unreleased, so the dependency points at the `v3` branch. Then
create `src/main.rs`. The package is `tako-rs`; the Rust import is `tako`.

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
covers when to pick Tako, Axum, or Actix Web.

## At a glance

| Area | Capabilities |
| --- | --- |
| Transports | HTTP/1.1, HTTP/2, HTTP/3, WebSocket, WebTransport, SSE, TCP, UDP, Unix sockets, PROXY protocol |
| Extractors | JSON, form, query, path, headers, cookies, JWT claims, API keys, multipart, protobuf |
| Middleware | Authentication, CSRF, sessions, security headers, request IDs, body limits, rate limiting, CORS, idempotency, compression |
| Integrations | GraphQL, gRPC (unary and streaming), OpenAPI, Prometheus, OpenTelemetry, queues, signals |

The default setup uses Tokio and includes HTTP/1.1. Enable additional protocols
and integrations through [Cargo features](https://tako.rust-dd.com/docs/v3/reference/features).
See the [runtime compatibility guide](https://tako.rust-dd.com/docs/v3/concepts/runtimes)
for transport support on Tokio and Compio.

For HTTP/3 and WebTransport diagnostics, enable `http3-qlog` and configure
`.h3_qlog_dir(...)` on the server builder. See the
[qlog guide](https://tako.rust-dd.com/docs/v3/transports/http3#quic-diagnostics-with-qlog)
for per-connection trace files and output limits.

Moving to 3.0? The unreleased `v3` branch serves HTTP/1.1 and HTTP/2 on tako's
own engines instead of hyper. The draft
[3.0 migration guide](https://tako.rust-dd.com/docs/v3/reference/migration-3-0)
lists what changes.

Upgrading to 2.8? Compression now prefers gzip at level 1, `ServeDir` keeps
small files in memory, and `CronScheduler::new` returns `CronParseError`. The
[2.8.0 release notes](https://github.com/rust-dd/tako/releases/tag/v2.8.0) list
every change.

From older releases: 2.6 changes session stores, idempotency identity, request
body limits, and queue lifecycle behavior. Follow the
[2.6 migration guide](https://tako.rust-dd.com/docs/reference/migration-2-6).
The [2.5 migration guide](https://tako.rust-dd.com/docs/reference/migration-2-5)
covers the WebSocket API, removed deprecated APIs, and raw multipart changes.
The [2.4 migration guide](https://tako.rust-dd.com/docs/reference/migration-2-4)
covers core pinning, the header deadline, and extractor entries. The
[2.3 migration guide](https://tako.rust-dd.com/docs/reference/migration-2-3)
covers the removed HTTP client, WebTransport, and gRPC changes, the
[2.2 migration guide](https://tako.rust-dd.com/docs/reference/migration-2-2) the per-thread
changes, and the [2.1 migration guide](https://tako.rust-dd.com/docs/reference/migration-2-1)
the API changes and opt-in transport features from 2.0.

## Benchmarks

### Hello world

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/rust-dd/tako/main/website/public/benchmarks/hello-world-dark.svg">
  <img alt="Hello-world requests per second under loopback, server-bound, and pipelined load for Tako per-thread with and without core pinning, Actix Web, ntex, Tako, Tako with jemalloc, and Axum" src="https://raw.githubusercontent.com/rust-dd/tako/main/website/public/benchmarks/hello-world-light.svg">
</picture>

| Framework | Loopback · 1,000 conns | Server-bound · 256 conns | Pipelined ×16 · 256 conns |
| --- | ---: | ---: | ---: |
| **Tako per-thread** | 1,842,063 | 612,091 | 15,033,668 |
| **Tako per-thread, pinned** | 1,780,810 | 611,956 | 15,716,822 |
| Actix Web | 1,786,640 | 570,865 | 12,806,477 |
| ntex | 1,740,750 | 543,076 | 8,749,294 |
| **Tako** | 1,401,625 | 483,526 | 11,512,467 |
| **Tako + `jemalloc`** | 1,386,954 | 469,807 | 10,853,271 |
| Axum | 1,132,259 | 389,844 | — |

Requests per second for `GET /` → `Hello, World!`. The thread-per-core
[`per-thread`](https://tako.rust-dd.com/docs/deployment#thread-per-core) server
serves 3% more requests than Actix Web on loopback, where kernel time
dominates, 7% more when the server is the bottleneck, and 17% more when `wrk`
pipelines 16 requests at a time. The pinned row turns on `pin_to_core`, which
is off by default. Tako's default server serves about 24% more than Axum on the
same Tokio runtime, at 1,000 connections and server-bound alike. Axum has no
pipelined number because `axum::serve` leaves `TCP_NODELAY` off.

Each number is the median of five 15-second `wrk` runs in a 24 vCPU Linux
container (AMD EPYC 9655P), measured with tako-rs 2.4.0 in October 2026.
Results move with hardware and configuration, so read the
[methodology and reproduction steps](https://tako.rust-dd.com/docs/benchmarks)
before drawing conclusions.

### HTTP/2, gRPC, and static files

| Profile | 2.7.1 · multi-thread `Server` | 2.8 · `per-thread` |
| --- | ---: | ---: |
| HTTP/2 cleartext | 270,000 | 1,260,000 |
| HTTP/2 over TLS | 234,000 | 1,180,000 |
| gRPC unary | 146,000 | 990,000 |
| Static files over HTTP/2 | 9,100 | 200,000 |
| Static files over TLS | 10,600 | 78,000 |

Requests per second for the [HttpArena](https://http-arena.com/) profiles,
measured with tako's HttpArena entries on 12 cores of a 24 vCPU Linux machine,
with `h2load` and `wrk` on the other 12, in December 2026. In 2.8 the
`per-thread` server keeps each HTTP/2 connection and its streams on one core,
and `ServeDir` serves small files from memory. HttpArena compares frameworks
across HTTP/1.1, HTTP/2, HTTP/3, gRPC, and WebSocket under one set of rules;
its board has the official numbers.

## License

`MIT` — see [LICENSE](./LICENSE).

Made with ❤️ & 🦀 by the Tako contributors.
