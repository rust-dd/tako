Tako is a Rust web framework for HTTP/1.1, HTTP/2, HTTP/3, WebSocket, SSE, gRPC
and WebTransport behind one router, on Tokio or Compio. The same server can also
listen for raw TCP, UDP, QUIC and Unix sockets.

The package on crates.io is `tako-rs`; the library it provides is `tako`. The
separate `tako` crate on crates.io is an unrelated project.

# Quickstart

```toml
[dependencies]
tako-rs = "3.0.0-rc.1"
```

3.0 is a release candidate, which Cargo picks only by its full version.

```rust,no_run
use tako::{router::Router, server::Http, Backend, Server, ServerError};

fn main() -> Result<(), ServerError> {
    let mut router = Router::new();
    router.get("/", || async { "Hello, Tako!" });

    Server::builder()
        .thread_per_core(Backend::Tokio)
        .listen(Http, "127.0.0.1:8080")
        .serve(router)
}
```

`Http` serves HTTP/1.1 and, with the `http2` feature, HTTP/2 with prior knowledge on one
port. `serve` blocks until Ctrl+C or SIGTERM and then drains. Every listener of one server
shares its router and shutdown, so one server can speak HTTP/1.1, TLS and HTTP/3 on
three addresses:

```rust,no_run
# #[cfg(all(feature = "tls", feature = "http3"))]
# fn run(router: tako::router::Router, cert: tako::TlsCert) -> Result<(), tako::ServerError> {
use tako::server::{Http, Tls, H3};
use tako::{Backend, Server};

let handle = Server::builder()
    .thread_per_core(Backend::Tokio)
    .workers(8)
    .listen(Http, "0.0.0.0:8080")
    .listen(Tls(cert.clone()), "0.0.0.0:8443")
    .listen(H3(cert), "0.0.0.0:8443")
    .start(router)?;
handle.wait()
# }
```

`multi_threaded(Backend::Tokio)` runs one work-stealing runtime instead, and
`.on_current_runtime()` puts it on the runtime of `#[tokio::main]`.

# Handlers and extractors

Handlers are async functions. Their arguments are extractors that pull typed
data out of the request, and their return values implement
[`Responder`](responder::Responder). Only the last argument may consume the
body.

```rust
use serde::{Deserialize, Serialize};
use tako::extractors::{json::Json, path::Path, state::State};
use tako::{responder::Responder, router::Router, StatusCode};

#[derive(Clone)]
struct AppState {
    greeting: String,
}

#[derive(Deserialize)]
struct NewUser {
    name: String,
}

#[derive(Serialize)]
struct User {
    id: u64,
    name: String,
}

async fn show_user(Path(id): Path<u64>, State(state): State<AppState>) -> String {
    format!("{}, user {id}", state.greeting)
}

async fn create_user(Json(new): Json<NewUser>) -> impl Responder {
    (StatusCode::CREATED, Json(User { id: 1, name: new.name }))
}

let mut router = Router::new();
router.with_state(AppState { greeting: "Hello".into() });
router.get("/users/{id}", show_user);
router.post("/users", create_user);
```

# Feature flags

The default build serves HTTP/1.1, raw TCP, and Unix sockets on Tokio, with the
core extractors and middleware. Everything else is opt-in:

| Feature | Enables |
| --- | --- |
| `http2`, `http3`, `tls` | HTTP/2 including h2c, HTTP/3 over QUIC, and rustls TLS |
| `ws`, `sse`, `udp` | WebSocket upgrades, Server-Sent Events, and UDP servers |
| `grpc`, `protobuf` | gRPC over HTTP/2 and protobuf bodies |
| `plugins` | CORS, compression, rate limiting, and idempotency |
| `signals`, `queue-cron` | In-process signals and cron-scheduled queue jobs |
| `metrics-prometheus`, `metrics-opentelemetry` | Metrics export |
| `async-graphql`, `utoipa`, `vespera` | GraphQL and `OpenAPI` integrations |
| `mcp` | Model Context Protocol servers with the `rmcp` SDK (experimental) |
| `compio` | The Compio runtime next to Tokio: `io_uring` on Linux, IOCP on Windows, kqueue elsewhere |
| `local-router` | `Router::local()`, whose `!Send` futures thread-per-core servers run; nightly only |

The [feature reference](https://tako.rust-dd.com/docs/v3/reference/features)
lists every flag.

# Learn more

- [Guide](https://tako.rust-dd.com/docs/v3), also as
  [llms.txt](https://tako.rust-dd.com/v3/llms.txt) for AI assistants
- [Runnable examples](https://github.com/rust-dd/tako/tree/main/examples)
- [Coming from Axum](https://tako.rust-dd.com/docs/v3/getting-started/coming-from-axum)

# Crate layout

This crate re-exports the workspace crates:

- `tako-rs-core`: routing, handlers, middleware and plugin traits, state,
  signals, queue, SSE, file streaming, static file serving, and the `OpenAPI`
  and MCP integrations
- `tako-rs-ws`, `tako-rs-grpc` and `tako-rs-graphql`: the protocol of that name,
  with its feature
- `tako-rs-extractors`: concrete request extractors (cookies, form, query,
  path, JWT, multipart, SIMD JSON, …)
- `tako-rs-server`: the server builder and its listeners for HTTP/1.1, HTTP/2,
  TLS, HTTP/3, WebTransport, raw TCP, UDP, QUIC and Unix sockets, and the PROXY
  protocol, on Tokio and Compio
- `tako-rs-io`: bodies, timers and file reads on Tokio and Compio, and the
  HTTP/1.1 and HTTP/2 connections
- `tako-rs-proto`: the HTTP/1.1, HTTP/2, HTTP/3 and PROXY protocol engines,
  without I/O
- `tako-rs-plugins`: built-in middleware (auth, CSRF, sessions, …) and plugins
  (CORS, compression, rate limiting, idempotency, metrics)
- `tako-rs-macros`: the `#[tako::route]` attribute family and `#[tako::handler]`

Public APIs are re-exported under `tako::*` according to the selected features.
