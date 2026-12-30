"""Makes the routes, middleware and exception handlers of an app what the native server calls."""

import asyncio
import inspect
from collections.abc import AsyncIterable, Awaitable, Callable, Sequence
from contextvars import copy_context
from functools import partial
from typing import Any

from ._native import Request, Response, Sink, respond
from .errors import HTTPError
from .routing import Route

type CallNext = Callable[[Request], Awaitable[Response]]
type Middleware = Callable[[Request, CallNext], Awaitable[Any]]
type ExceptionHandler = Callable[[Request, Any], Any]


class Pipeline:
    """What the server reads of an app. Without middleware it calls the handlers itself."""

    def __init__(
        self,
        routes: Sequence[Route],
        handlers: dict[type[Exception], ExceptionHandler],
        middleware: Sequence[Middleware],
    ) -> None:
        self._handlers: dict[type[Any], Callable[..., Any]] = {
            HTTPError: _answer_http_error,
            **handlers,
        }
        self._middleware = middleware
        self.recovery_needs_request = bool(handlers)
        self.pump = pump
        self.routes: Sequence[Route] = routes
        self.unrouted: CallNext | None = None
        if middleware:
            self.routes = [self._behind_middleware(route) for route in routes]
            self.unrouted = self._chain(self._answered(_unrouted))

    submit: Callable[[Callable[[], Any], asyncio.Future[Any]], None]
    """Runs a function on a thread of the server, which sets this when it has started."""

    def recover(self, request: Request | None, error: BaseException) -> Any:
        """What the handler for `error` returns, or `NotImplemented` if there is none."""
        kinds = type(error).__mro__
        handler = next((self._handlers[kind] for kind in kinds if kind in self._handlers), None)
        if handler is None:
            return NotImplemented
        try:
            answer = handler(request, error)
        except HTTPError as raised:
            if raised is error:
                raise
            return self.recover(request, raised)
        return (
            self._recover_later(request, error, answer) if inspect.isawaitable(answer) else answer
        )

    async def _recover_later(
        self, request: Request | None, error: BaseException, answer: Awaitable[Any]
    ) -> Any:
        try:
            return await answer
        except HTTPError as raised:
            if raised is error:
                raise
            recovered = self.recover(request, raised)
            return await recovered if inspect.isawaitable(recovered) else recovered

    def _behind_middleware(self, route: Route) -> Route:
        async def run(request: Request) -> Any:
            args = (request,) if route.takes_request else ()
            if route.is_async:
                return await route.func(*args)
            return await self._in_thread(partial(route.func, *args))

        return route._replace(
            func=self._chain(self._answered(run)), takes_request=True, is_async=True
        )

    def _chain(self, call: CallNext) -> CallNext:
        for middleware in reversed(self._middleware):
            call = self._layer(middleware, call)
        return call

    def _layer(self, middleware: Middleware, call_next: CallNext) -> CallNext:
        async def run(request: Request) -> Any:
            answer = await middleware(request, call_next)
            if answer is None:
                raise TypeError(f"{middleware!r} returned None; it has to return a response")
            return answer

        return self._answered(run)

    def _answered(self, run: Callable[[Request], Awaitable[Any]]) -> CallNext:
        """`run` with a `Response` for what it returns and for every exception with a handler."""

        async def call(request: Request) -> Response:
            try:
                return respond(await run(request))
            except Exception as error:
                answer = self.recover(request, error)
                if answer is NotImplemented:
                    raise
                return respond(await answer if inspect.isawaitable(answer) else answer)

        return call

    async def _in_thread(self, function: Callable[[], Any]) -> Any:
        future = asyncio.get_running_loop().create_future()
        self.submit(partial(copy_context().run, function), future)
        try:
            return await future
        finally:
            # An exception refers to this frame, and the future to the exception.
            del future


async def _unrouted(request: Request) -> Response:
    if request._allow is None:
        return Response({"detail": "Not Found"}, 404)
    return Response(None, 405, {"allow": request._allow})


def _answer_http_error(_: Request | None, error: HTTPError) -> Response:
    return Response({"detail": error.detail}, error.status, error.headers)


async def pump(chunks: AsyncIterable[bytes | str], sink: Sink) -> None:
    """Sends the chunks of an async iterator, as fast as the client takes them."""
    try:
        async for chunk in chunks:
            if (room := sink.send(chunk)) is not None:
                await room
        sink.finish()
    except Exception as error:
        sink.fail(error)
    except BaseException as error:
        sink.fail(error)
        raise
    finally:
        if aclose := getattr(chunks, "aclose", None):
            await aclose()
