#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "Usage: $0 <test|clippy> <default|transports|compio|tokio-rich|all-features>" >&2
}

if [[ $# -ne 2 ]]; then
  usage
  exit 2
fi

action=$1
profile=$2
case "$action" in
  test|clippy) ;;
  *) usage; exit 2 ;;
esac

cargo_args=(--workspace)
# What works on Linux, macOS and Windows alike.
transports="ws,sse,proxy-protocol,udp,tls,http2,http3,webtransport,plugins,signals,multipart,file-stream,grpc"
case "$profile" in
  default) ;;
  transports) cargo_args+=(--features "$transports") ;;
  compio) cargo_args+=(--features "compio,$transports") ;;
  tokio-rich)
    tokio_features="ws,sse,proxy-protocol,udp,tls,http2,http3,http3-qlog,webtransport,plugins,signals,multipart,simd,protobuf,ip-filter,hmac-signature,json-schema,zstd,validator,garde,typed-header,zero-copy-extractors,async-graphql,grpc,utoipa,vespera,metrics-prometheus,metrics-opentelemetry,tako-tracing,jwt-simple,file-stream,jemalloc,ahash,graphiql,queue-cron,socket-activation,vsock,utoipa-yaml"
    cargo_args+=(--features "$tokio_features")
    ;;
  all-features) cargo_args+=(--all-features) ;;
  *) usage; exit 2 ;;
esac

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo_root"
case "$action" in
  test) exec cargo test "${cargo_args[@]}" ;;
  clippy) exec cargo clippy "${cargo_args[@]}" --no-deps --tests --examples -- -D warnings ;;
esac
