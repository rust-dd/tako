#!/usr/bin/env bash
# Runs the Autobahn fuzzingclient suite against `examples/autobahn-echo` on a runtime:
# run.sh [tokio|compio]. See ci/autobahn/README.md.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
RUNTIME="${1:-tokio}"
CONF_DIR="${ROOT_DIR}/ci/autobahn"
REPORT_DIR="${ROOT_DIR}/ci/autobahn/reports"

TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT_DIR}/examples/target}"

cd "${ROOT_DIR}"

echo "==> Building the echo server (release)"
cargo build --release --manifest-path examples/Cargo.toml -p autobahn-echo

echo "==> Starting it with ${RUNTIME} on 127.0.0.1:9001"
"${TARGET_DIR}/release/autobahn-echo" "${RUNTIME}" &
SERVER_PID=$!
trap 'kill $SERVER_PID 2>/dev/null || true' EXIT

for _ in $(seq 1 50); do
  if (echo > /dev/tcp/127.0.0.1/9001) 2>/dev/null; then
    break
  fi
  sleep 0.1
done
if ! (echo > /dev/tcp/127.0.0.1/9001) 2>/dev/null; then
  echo "the echo server did not bind 127.0.0.1:9001" >&2
  exit 1
fi
echo "==> server up, running fuzzingclient"

mkdir -p "${REPORT_DIR}"

CASES_OVERRIDE="${AUTOBAHN_CASES:-}"
if [[ -n "${CASES_OVERRIDE}" ]]; then
  IFS=',' read -ra CASE_ARR <<<"${CASES_OVERRIDE}"
  CASES_JSON=$(printf '"%s",' "${CASE_ARR[@]}")
  CASES_JSON="[${CASES_JSON%,}]"
  CONF_FILE="${REPORT_DIR}/fuzzingclient.local.json"
  python3 - "${CONF_DIR}/fuzzingclient.json" "${CONF_FILE}" "${CASES_JSON}" <<'PY'
import json, sys
src, dst, cases = sys.argv[1], sys.argv[2], sys.argv[3]
conf = json.load(open(src))
conf["cases"] = json.loads(cases)
open(dst, "w").write(json.dumps(conf, indent=2))
PY
else
  CONF_FILE="${CONF_DIR}/fuzzingclient.json"
fi

# Only on Linux does `--network host` let the container reach the host's loopback.
docker run --rm --network host \
  -v "${CONF_DIR}:/config:ro" \
  -v "${REPORT_DIR}:/reports" \
  -v "${CONF_FILE}:/config/fuzzingclient.json:ro" \
  crossbario/autobahn-testsuite \
  wstest -m fuzzingclient -s /config/fuzzingclient.json

# Stop the server before grading the report so any lingering output flushes.
kill "${SERVER_PID}" 2>/dev/null || true
wait "${SERVER_PID}" 2>/dev/null || true
trap - EXIT

INDEX="${REPORT_DIR}/clients/index.json"
if [[ ! -f "${INDEX}" ]]; then
  echo "report index missing: ${INDEX}" >&2
  exit 1
fi

python3 - "${INDEX}" <<'PY'
import json, sys
report = json.load(open(sys.argv[1]))
fail = 0
total = 0
for agent, cases in report.items():
    for case_id, info in cases.items():
        total += 1
        behavior = info.get("behavior", "UNKNOWN")
        # OK = passed the spec; NON-STRICT = passed with caveats; INFORMATIONAL = informational only.
        if behavior not in ("OK", "NON-STRICT", "INFORMATIONAL"):
            fail += 1
            print(f"FAIL  {agent}  {case_id}  {behavior}", file=sys.stderr)
print(f"==> Autobahn: {total - fail}/{total} passed")
sys.exit(1 if fail else 0)
PY
