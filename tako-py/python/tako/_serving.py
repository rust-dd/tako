"""One serving process, from the socket to the end of the lifespan."""

import asyncio
import logging
import signal
import socket
from collections.abc import Callable
from contextlib import nullcontext
from dataclasses import dataclass
from typing import TYPE_CHECKING

from ._native import Server, check_tls
from ._pipeline import Pipeline
from ._workers import Supervisor

if TYPE_CHECKING:
    from .app import App

BACKLOG = 1024

logger = logging.getLogger("tako")


@dataclass(frozen=True, slots=True)
class Options:
    io_threads: int
    threads: int
    max_body: int | None
    drain_timeout: float
    tls: tuple[str, str] | None
    http3: bool

    def __post_init__(self) -> None:
        if self.io_threads < 1 or self.threads < 1:
            raise ValueError("io_threads and threads have to be positive")
        if self.max_body is not None and self.max_body < 0:
            raise ValueError("max_body is a number of bytes, or None for no limit")
        if not 0 <= self.drain_timeout < 1e9:
            raise ValueError("drain_timeout is a number of seconds")
        if self.http3 and not self.tls:
            raise ValueError("http3 needs tls=(cert, key)")


def run(app: "App", address: str, workers: int, options: Options) -> None:
    if workers < 1:
        raise ValueError("workers has to be positive")
    if options.http3 and workers > 1:
        raise ValueError("http3 needs workers=1, as processes cannot share its connections")
    if options.tls:
        check_tls(*options.tls)
    with _bind(address) as listener:
        host, port = listener.getsockname()[:2]
        app.address = f"[{host}]:{port}" if ":" in host else f"{host}:{port}"
        if workers == 1:
            _serve(app, listener, options)
        else:
            supervisor = Supervisor(
                lambda ready, parent: _serve(app, listener, options, ready, parent), listener
            )
            supervisor.run(workers)


def _bind(address: str) -> socket.socket:
    host, colon, port = address.rpartition(":")
    if not (host and colon and port.isdecimal()):
        raise ValueError(f"the address {address!r} is not host:port")
    found = socket.getaddrinfo(host.strip("[]"), int(port), type=socket.SOCK_STREAM)
    family, kind, protocol, _, place = found[0]
    listener = socket.socket(family, kind, protocol)
    try:
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind(place)
    except OSError as error:
        listener.close()
        raise OSError(error.errno, f"cannot listen on {address}: {error.strerror}") from None
    return listener


def _new_loop() -> asyncio.AbstractEventLoop:
    try:
        import uvloop
    except ImportError:
        return asyncio.new_event_loop()
    return uvloop.new_event_loop()


def _serve(
    app: "App",
    listener: socket.socket,
    options: Options,
    ready: Callable[[], object] | None = None,
    parent: int | None = None,
) -> None:
    process = Process(app, listener, options)
    interrupt = signal.getsignal(signal.SIGINT)
    try:
        with asyncio.Runner(loop_factory=_new_loop) as runner:
            runner.run(process.main(ready, parent))
    except asyncio.CancelledError:
        if not process.stopping:
            raise
    finally:
        signal.signal(signal.SIGINT, interrupt)


class Process:
    def __init__(self, app: "App", listener: socket.socket, options: Options) -> None:
        self.app = app
        self.listener = listener
        self.options = options
        self.server: Server | None = None
        self.stopping = False

    async def main(self, ready: Callable[[], object] | None, parent: int | None) -> None:
        """Serves until a signal, or until `parent`, a pipe of the parent process, ends."""
        loop = asyncio.get_running_loop()
        self.starting = asyncio.current_task()
        if parent is None:
            loop.add_signal_handler(signal.SIGINT, self.stop_once)
            loop.add_signal_handler(signal.SIGTERM, self.stop_once)
        else:
            loop.add_signal_handler(signal.SIGTERM, self.stop)
            loop.add_reader(parent, self.stop_orphan, parent)
        app = self.app
        async with app._lifespan(app) if app._lifespan else nullcontext():
            await self.serve(ready)

    def stop_once(self) -> None:
        """Stops; the next signal ends the process at once, without the end of the lifespan."""
        loop = asyncio.get_running_loop()
        for number in (signal.SIGINT, signal.SIGTERM):
            loop.remove_signal_handler(number)
            signal.signal(number, signal.SIG_DFL)
        self.stop()

    def stop_orphan(self, parent: int) -> None:
        asyncio.get_running_loop().remove_reader(parent)
        self.stop()

    def stop(self) -> None:
        if self.server:
            self.server.trigger()
        elif not self.stopping and self.starting:
            self.starting.cancel()
        self.stopping = True

    async def serve(self, ready: Callable[[], object] | None) -> None:
        loop = asyncio.get_running_loop()
        app = self.app
        pipeline = Pipeline(app._routes, app._exception_handlers, app._middleware)
        self.listener.listen(BACKLOG)
        stopped: asyncio.Future[bool] = loop.create_future()
        closed: asyncio.Future[None] = loop.create_future()
        server = Server(pipeline, self.options, loop, self.listener.detach(), stopped)
        pipeline.submit = server.submit
        self.server = server
        loop.add_reader(server.fileno(), server.drain)
        logger.info("listening on %s", app.address)
        if ready:
            ready()
        try:
            if await stopped:
                limit = self.options.drain_timeout
                logger.warning("dropped the requests still open after %g seconds", limit)
        finally:
            if tasks := server.tasks():
                await asyncio.wait(tasks)
            server.close(closed)
            await closed
            loop.remove_reader(server.fileno())
