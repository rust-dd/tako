"""The application: routes, middleware, exception handlers and the lifespan."""

import inspect
from collections.abc import Callable
from contextlib import AbstractAsyncContextManager
from os import PathLike, fspath
from typing import Any

from . import _serving
from ._pipeline import ExceptionHandler, Middleware
from .routing import Router


class App(Router):
    """A router that serves.

    A worker enters `lifespan(app)` before it accepts and leaves it after the last request.
    """

    def __init__(
        self, *, lifespan: Callable[["App"], AbstractAsyncContextManager[Any]] | None = None
    ) -> None:
        super().__init__()
        self._lifespan = lifespan
        self._middleware: list[Middleware] = []
        self._exception_handlers: dict[type[Exception], ExceptionHandler] = {}
        self.address: str | None = None
        """What the app listens on as `host:port`, known from the start of the lifespan."""

    def middleware[F: Middleware](self, func: F) -> F:
        """Runs `async def func(request, call_next)` around every request; the first is outermost.

        `await call_next(request)` gives a `Response` and raises only exceptions without a handler.
        """
        is_async = inspect.iscoroutinefunction(func)
        if not is_async:
            raise TypeError(f"the middleware {func!r} has to be an async def function")
        self._middleware.append(func)
        return func

    def exception_handler[F: ExceptionHandler](self, kind: type[Exception]) -> Callable[[F], F]:
        """Answers exceptions of `kind` and its subclasses with what `func(request, error)` returns.

        It runs where the exception came from: on the event loop, or on the thread of a handler.
        """
        if not (isinstance(kind, type) and issubclass(kind, Exception)):
            raise TypeError(f"{kind!r} is not a subclass of Exception")

        def register(func: F) -> F:
            self._exception_handlers[kind] = func
            return func

        return register

    def run(
        self,
        address: str = "127.0.0.1:8000",
        *,
        workers: int = 1,
        io_threads: int = 1,
        threads: int = 40,
        max_body: int | None = 2 * 1024 * 1024,
        drain_timeout: float = 30.0,
        tls: tuple[str | PathLike[str], str | PathLike[str]] | None = None,
        http3: bool = False,
    ) -> None:
        """Serves until Ctrl+C or SIGTERM, then answers the open requests and returns.

        Raises `OSError` for a taken address, `ValueError` for bad options, and what lifespan does.
        """
        options = _serving.Options(
            io_threads=io_threads,
            threads=threads,
            max_body=max_body,
            drain_timeout=drain_timeout,
            tls=(fspath(tls[0]), fspath(tls[1])) if tls else None,
            http3=http3,
        )
        _serving.run(self, address, workers, options)
