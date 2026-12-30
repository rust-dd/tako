"""Routes and the decorators that register them."""

import inspect
from collections.abc import Callable, Iterable
from typing import Any, NamedTuple

from ._native import RouteTable


class Route(NamedTuple):
    method: str
    path: str
    func: Callable[..., Any]
    takes_request: bool
    is_async: bool


class Router:
    """Routes that an `App` or another router includes. `/files/{*path}` matches a whole rest.

    A handler takes the request or nothing. `async def` runs on the event loop, `def` on a thread.
    """

    def __init__(self) -> None:
        self._routes: list[Route] = []
        self._table = RouteTable()
        self._included = False

    def route[F: Callable[..., Any]](
        self, path: str, methods: Iterable[str] = ("GET",)
    ) -> Callable[[F], F]:
        """Registers a handler; raises `ValueError` for a path that is malformed or taken."""

        def register(func: F) -> F:
            handler, takes_request, is_async = _inspect(func)
            for method in methods:
                self._add(Route(method.upper(), path, handler, takes_request, is_async))
            return func

        return register

    def get[F: Callable[..., Any]](self, path: str) -> Callable[[F], F]:
        """Answers `HEAD` too, unless the path has a `head` route."""
        return self.route(path, ("GET",))

    def post[F: Callable[..., Any]](self, path: str) -> Callable[[F], F]:
        return self.route(path, ("POST",))

    def put[F: Callable[..., Any]](self, path: str) -> Callable[[F], F]:
        return self.route(path, ("PUT",))

    def patch[F: Callable[..., Any]](self, path: str) -> Callable[[F], F]:
        return self.route(path, ("PATCH",))

    def delete[F: Callable[..., Any]](self, path: str) -> Callable[[F], F]:
        return self.route(path, ("DELETE",))

    def head[F: Callable[..., Any]](self, path: str) -> Callable[[F], F]:
        return self.route(path, ("HEAD",))

    def options[F: Callable[..., Any]](self, path: str) -> Callable[[F], F]:
        return self.route(path, ("OPTIONS",))

    def include(self, router: "Router", prefix: str = "") -> None:
        """Adds the routes of `router` under `prefix`, whose own `/` becomes the prefix itself."""
        if prefix and (not prefix.startswith("/") or prefix.endswith("/")):
            raise ValueError(
                f"the prefix {prefix!r} has to start with a slash and not end with one"
            )
        for route in router._routes:
            path = prefix if prefix and route.path == "/" else prefix + route.path
            self._add(route._replace(path=path))
        router._included = True

    def _add(self, route: Route) -> None:
        if self._included:
            raise RuntimeError(
                f"{route.method} {route.path} came after its router was included; include it last"
            )
        self._table.add(route.method, route.path)
        self._routes.append(route)


def _inspect(func: Callable[..., Any]) -> tuple[Callable[..., Any], bool, bool]:
    """What to call, whether it takes the request, and whether that gives a coroutine."""
    parameters = list(inspect.signature(func).parameters.values())
    variadic = (inspect.Parameter.VAR_POSITIONAL, inspect.Parameter.VAR_KEYWORD)
    needed = [p for p in parameters if p.default is p.empty and p.kind not in variadic]
    if len(needed) > 1 or any(p.kind is p.KEYWORD_ONLY for p in needed):
        names = ", ".join(p.name for p in needed)
        raise TypeError(f"{func!r} takes ({names}), but a handler takes the request or nothing")
    takes_request = bool(needed) or any(p.kind is p.VAR_POSITIONAL for p in parameters)
    if inspect.isasyncgenfunction(func):

        async def stream(*request: Any) -> Any:
            return func(*request)

        return stream, takes_request, True
    is_async = inspect.iscoroutinefunction(func) or inspect.iscoroutinefunction(
        getattr(type(func), "__call__", None)
    )
    return func, takes_request, is_async
