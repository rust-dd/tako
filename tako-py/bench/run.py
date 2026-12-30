"""Measures servers one after another, with wrk and h2load; the README tells what it needs."""

import argparse
import contextlib
import json
import os
import re
import signal
import socket
import statistics
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ASGI = Path(os.environ.get("BENCH_ASGI", ROOT / ".venv-asgi")) / "bin"
ROBYN = Path(os.environ.get("BENCH_ROBYN", ROOT / ".venv-robyn")) / "bin"
APPS = ROOT / "bench/apps"
PORT = 18431
THREADS = int(os.environ.get("LOAD_THREADS", 4))

# For HTTP/1.1 without the detection of HTTP/2 and WebSocket, which measured a little faster.
HTTP1 = "" if "h2" in sys.argv else "--http 1 --no-ws"
TAKO = f"{ASGI}/python tako_app.py {{port}} {{workers}}"
GRANIAN = (
    f"{ASGI}/granian --no-log --host 127.0.0.1 --port {{port}} --workers {{workers}} "
    f"--loop uvloop {HTTP1} --interface"
)
UVICORN = (
    f"{ASGI}/uvicorn --log-level critical --no-access-log --loop uvloop --http httptools "
    "--port {port} --workers {workers}"
)
SERVERS = {
    "tako": f"{TAKO} 1",
    "robyn": f"{ROBYN}/python robyn_app.py {{port}} --processes {{workers}} --workers 1 "
    "--log-level CRITICAL --disable-openapi",
    "fastapi+granian": f"{GRANIAN} asgi fastapi_app:app",
    "fastapi+uvicorn": f"{UVICORN} fastapi_app:app",
    "raw granian rsgi": f"{GRANIAN} rsgi raw:rsgi",
    "raw granian asgi": f"{GRANIAN} asgi raw:asgi",
    "raw uvicorn asgi": f"{UVICORN} raw:asgi",
}
MORE = {
    "tako 2 io threads": f"{TAKO} 2",
    "raw granian rsgi 2 rt": f"{GRANIAN} rsgi raw:rsgi --runtime-threads 2",
}
if "BASELINE" in os.environ:
    MORE["baseline"] = os.environ["BASELINE"] + " {port} {workers} 1"
POST = APPS.parent / "post.lua"
USER = '{"id":"42","name":"Ada","active":true,"tags":["a","b","c"]}'
SCENARIOS = {
    "sync": ("/sync", 64, [], "Hello, World!"),
    "async": ("/async", 64, [], "Hello, World!"),
    "json": ("/users/42", 64, [], USER),
    "post": ("/items", 64, ["-s", str(POST)], '{"name":"pen","total":7.5}'),
    "wait": ("/wait", 200, [], "Hello, World!"),
    "h2": ("/users/42", 16, ["-m", "32"], USER),
}
# What a run gives: the title and the decimals.
COLUMNS = {
    "rps": ("req/s", 0),
    "p50": ("p50 ms", 2),
    "p99": ("p99 ms", 2),
    "cpu_us": ("cpu us", 1),
    "cores": ("cores", 2),
    "rss": ("MiB", 0),
}
HTTP2 = ["tako", *MORE, "raw granian rsgi", "raw granian asgi", "fastapi+granian"]


def tree(root):
    """Pids of `root` and its descendants."""
    rows = [
        line.split()
        for line in subprocess.check_output(["ps", "-axo", "pid=,ppid="], text=True).splitlines()
    ]
    found = [root]
    for pid in found:
        found += [int(child) for child, parent in rows if int(parent) == pid]
    return found


def usage(root):
    """CPU seconds and resident MiB of the process tree."""
    out = subprocess.check_output(
        ["ps", "-o", "time=,rss=", "-p", ",".join(map(str, tree(root)))], text=True
    )
    seconds = rss = 0
    for line in out.splitlines():
        clock, kib = line.split()
        elapsed = 0
        for part in clock.split(":"):
            elapsed = elapsed * 60 + float(part)
        seconds += elapsed
        rss += int(kib)
    return seconds, rss / 1024


def listening():
    with socket.socket() as probe:
        probe.settimeout(0.2)
        return probe.connect_ex(("127.0.0.1", PORT)) == 0


class Running:
    def __init__(self, name, workers):
        assert not listening(), f"port {PORT} is taken"
        command = {**SERVERS, **MORE}[name].format(port=PORT, workers=workers)
        self.process = subprocess.Popen(
            command.split(),
            cwd=APPS,
            start_new_session=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )

    def __enter__(self):
        for _ in range(200):
            if listening():
                time.sleep(0.7)
                return self.process.pid
            if self.process.poll() is not None:
                raise SystemExit(self.process.stderr.read().decode()[-2000:])
            time.sleep(0.05)
        raise SystemExit("did not start")

    def __exit__(self, *_):
        os.killpg(self.process.pid, signal.SIGTERM)
        with contextlib.suppress(subprocess.TimeoutExpired):
            self.process.wait(3)
        with contextlib.suppress(ProcessLookupError, PermissionError):
            os.killpg(self.process.pid, signal.SIGKILL)
        self.process.wait()
        for _ in range(100):
            if not listening():
                return
            time.sleep(0.05)


def load(path, connections, extra, seconds):
    url = f"http://127.0.0.1:{PORT}{path}"
    if "-m" in extra:
        out = subprocess.check_output(
            ["h2load", f"-t{THREADS}", f"-c{connections}", f"-D{seconds}", *extra, url], text=True
        )
        done, good = (int(re.search(rf"(\d+) {word}", out)[1]) for word in ("done", "succeeded"))
        mean, unit = re.search(r"request\s*:\s+\S+\s+\S+\s+([\d.]+)(us|ms|s)", out).groups()
        mean = float(mean) * {"us": 1e-3, "ms": 1, "s": 1e3}[unit]
        errors = [] if done == good else [f"{done - good} failed"]
        return {
            "rps": done / seconds,
            "p50": mean,
            "p99": float("nan"),
            "total": done,
            "errors": errors,
        }
    command = ["wrk", f"-t{THREADS}", f"-c{connections}", f"-d{seconds}s", "--latency"]
    out = subprocess.check_output([*command, *extra, url], text=True)
    unit = {"us": 1e-3, "ms": 1, "s": 1e3}
    p50, p99 = (
        float(v) * unit[u]
        for v, u in (re.search(rf"{q}%\s+([\d.]+)(us|ms|s)\b", out).groups() for q in (50, 99))
    )
    total = int(re.search(r"(\d+) requests in", out)[1])
    errors = re.findall(r"(Non-2xx.*|Socket errors.*)", out)
    return {
        "rps": float(re.search(r"Requests/sec:\s+([\d.]+)", out)[1]),
        "p50": p50,
        "p99": p99,
        "total": total,
        "errors": errors,
    }


def verify(path, extra, want):
    data = (
        ["-d", '{"name":"pen","price":2.5,"count":3}', "-H", "content-type: application/json"]
        if "-s" in extra
        else []
    )
    got = subprocess.check_output(
        ["curl", "-s", *data, f"http://127.0.0.1:{PORT}{path}"], text=True
    )
    if got != want and (want[0] != "{" or json.loads(got) != json.loads(want)):
        raise SystemExit(f"{path}: {got!r}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("seconds", type=int, help="length of one run")
    parser.add_argument("rounds", type=int, help="runs of each server, of which the median counts")
    parser.add_argument("scenarios", nargs="*", help=", ".join(SCENARIOS))
    parser.add_argument("--workers", type=int, default=1, help="processes of each server")
    parser.add_argument("--only", help="servers, by comma: " + ", ".join({**SERVERS, **MORE}))
    args = parser.parse_args()
    default = HTTP2 if "h2" in args.scenarios else list(SERVERS)
    names = args.only.split(",") if args.only else default
    results = {}
    for turn in range(args.rounds):
        for name in names if turn % 2 == 0 else reversed(names):
            with Running(name, args.workers) as pid:
                for scenario in args.scenarios or list(SCENARIOS)[:5]:
                    path, connections, extra, want = SCENARIOS[scenario]
                    if name.startswith("raw") and scenario == "sync":
                        continue
                    verify(path, extra, want)
                    load(path, connections, extra, 1)
                    before, _ = usage(pid)
                    result = load(path, connections, extra, args.seconds)
                    after, result["rss"] = usage(pid)
                    result["cpu_us"] = (after - before) / result["total"] * 1e6
                    result["cores"] = (after - before) / args.seconds
                    results.setdefault(scenario, {}).setdefault(name, []).append(result)
    out = ROOT / "bench/results"
    out.mkdir(exist_ok=True)
    (out / f"{int(time.time())}-w{args.workers}.json").write_text(json.dumps(results, indent=1))
    for scenario, servers in results.items():
        print(f"\n{scenario:24}{'min..max':>17}", *(f"{title:>8}" for title, _ in COLUMNS.values()))
        rows = [
            (name, {key: statistics.median(run[key] for run in runs) for key in COLUMNS}, runs)
            for name, runs in servers.items()
        ]
        for name, row, runs in sorted(rows, key=lambda row: -row[1]["rps"]):
            speeds = [run["rps"] for run in runs]
            errors = {error for run in runs for error in run["errors"]}
            cells = (f"{row[key]:8.{digits}f}" for key, (_, digits) in COLUMNS.items())
            print(f"{name:24}{min(speeds):8.0f}..{max(speeds):<7.0f}", *cells, *errors)


main()
