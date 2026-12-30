# tako-web

The tako router and server for Python: handlers are Python functions, and everything around them
runs in Rust.

> **This is an experimental project.** Its API can change without notice, and it is not on PyPI. It
> has been run on macOS and ARM64 Linux; for x86-64 Linux it is only compiled so far. Do not use it
> in production yet.

```python
import logging
from contextlib import asynccontextmanager

from tako import App, HTTPError, Response, Router, event_stream


@asynccontextmanager
async def lifespan(app):
    app.users = {"1": "Ada"}  # connect to a database here
    yield


app = App(lifespan=lifespan)
users = Router()


@users.get("/{id}")
async def user(req):
    return {"id": req.params["id"], "name": app.users[req.params["id"]]}


@users.post("/")
def create(req):  # a def handler runs on a thread and may block
    if "name" not in req.json():
        raise HTTPError(422, "name is missing")
    return Response({"created": True}, 201)


@app.exception_handler(KeyError)
def unknown(req, error):
    return Response({"unknown": error.args[0]}, 404)


@app.middleware
async def server_name(req, call_next):
    response = await call_next(req)
    response.headers["server"] = "tako"
    return response


@app.get("/count")
async def count():
    async def events():
        for number in range(3):
            yield {"number": number}

    return event_stream(events())


app.include(users, prefix="/users")

if __name__ == "__main__":
    logging.basicConfig(level=logging.INFO)
    app.run("127.0.0.1:8000")
```

The [documentation](https://tako.rust-dd.com/docs/v3/python) lists what works and what is missing,
and explains requests, responses, errors, middleware, streams and the options of `run`.

## How it works

The network threads read requests, match routes and write responses without the GIL. They put
requests on a lock-free queue and wake the asyncio loop at most once per batch. An `async def`
handler runs as an eager task, so one that does not wait finishes in its first step. `def` handlers
share one thread while they are short; more threads join when that one is stuck for a millisecond,
up to `threads`.

## Building

It needs Rust 1.95, CPython 3.12 or newer on macOS or Linux, and
[maturin](https://www.maturin.rs). In a virtual environment:

```sh
pip install maturin uvloop
maturin develop --release
```

uvloop is optional. The Python package is in `python/tako`, its native module in `src`.

## Numbers

One process of each server, medians of three runs of two seconds that took turns, on 2026-12-30:
CPython 3.13, macOS, an Apple M4 Max with other programs running. The request is
`GET /users/42`, answered with 59 bytes of JSON; `wrk` sent it over 64 connections, and `h2load`
32 at a time over each of 16 HTTP/2 connections.

| | HTTP/1.1 req/s | CPU per request | HTTP/2 req/s | CPU per request |
| --- | ---: | ---: | ---: | ---: |
| tako-web | 102,600 | 13.1 µs | 623,900 | 2.8 µs |
| tako-web, `io_threads=2` | | | 850,100 | 3.2 µs |
| Robyn 0.88 | 32,700 | 36.6 µs | | |
| FastAPI 0.170 on Granian 3.0 | 23,000 | 56.6 µs | 23,100 | 57.9 µs |
| FastAPI 0.170 on Uvicorn 0.58 | 18,500 | 53.6 µs | | |
| no framework, Granian RSGI | 104,300 | 17.2 µs | 183,400 | 9.0 µs |
| no framework, Uvicorn | 59,200 | 16.7 µs | | |

FastAPI validates and documents what it serves, which this package does not. About 100,000 requests
per second is what the loopback interface gave over HTTP/1.1, so compare the CPU time there. A
middleware that only calls the next one adds 1 µs to an `async def` handler and 6 µs to a `def` one.

To repeat it, install `wrk`, `h2load` and the packages of `bench/asgi.txt` and `bench/robyn.txt` in
the environments `.venv-asgi` and `.venv-robyn`, build this package into the first, and run:

```sh
.venv-asgi/bin/python bench/run.py 2 3 json
.venv-asgi/bin/python bench/run.py 2 3 h2
```
