# tako-fuzz

`cargo-fuzz` harness for Tako parsers and deserializers.

## Targets

| Target | Feeds arbitrary input to |
| --- | --- |
| `content_negotiation` | The `Accept` and `Accept-Language` extractors, and `Accept-Encoding` for the compression plugin |
| `cookies` | `CookieJar::from_headers` |
| `forwarded_ip` | `IpAddr::resolve` with `Forwarded` and `X-Forwarded-For` from a trusted proxy |
| `grpc_timeout_parser` | `parse_grpc_timeout` |
| `multipart_body` | `TakoMultipart` and the fields of the form |
| `path_params_deserializer` | `Params<T>`, with arbitrary names and values |
| `proxy_protocol_parser` | `read_proxy_protocol`, versions 1 and 2 |
| `query_multi` | `QueryMulti<T>` with a comma-separated key |
| `range_header` | `Range::from_headers` and the ranges it resolves to |
| `sse_encoder` | `SseEvent::encode` |
| `ws_frame` | The WebSocket frame decoder |

A target fails when the code panics or a check in the target does not hold.

## Running locally

```bash
# install once
cargo install cargo-fuzz

# run a target until it fails
cargo +nightly fuzz run proxy_protocol_parser

# stop after 5 minutes
cargo +nightly fuzz run proxy_protocol_parser -- -max_total_time=300
```

`cargo-fuzz` requires the **nightly** toolchain because the harness depends on
`libfuzzer_sys`.

## In CI

- `fuzz-build` compiles every target on each pull request.
- `fuzz-smoke` runs each target for 60 seconds, every Monday and on pull requests
  with the label `run-fuzz`.

## Adding a target

1. Add a binary entry to `Cargo.toml`:
   ```toml
   [[bin]]
   name = "my_target"
   path = "fuzz_targets/my_target.rs"
   test = false
   doc = false
   bench = false
   ```
2. Create `fuzz_targets/my_target.rs` using the `libfuzzer_sys::fuzz_target!`
   macro. Keep the inner closure side-effect-free apart from the parser
   call you are exercising.
3. Add the target to the `fuzz-smoke` matrix in `.github/workflows/ci.yml`.

## Triaging crashes

`cargo-fuzz` writes a reproducer file to `fuzz/artifacts/<target>/`. Check it
into a private branch (do NOT push corpus files to a public branch — they
may contain malicious input). Reproduce locally with:

```bash
cargo +nightly fuzz run <target> fuzz/artifacts/<target>/<file>
```

Then write a regression unit test against the same input and fix the parser.
