import asyncio
from collections.abc import Callable, Iterable, Iterator, Mapping
from typing import Any, overload

class Headers:
    """The headers of a request or a response, by name in any case."""

    def __getitem__(self, name: str) -> str:
        """The value of `name`; those of a repeated header are joined with a comma."""
    def __setitem__(self, name: str, value: str) -> None: ...
    def __delitem__(self, name: str) -> None: ...
    def __contains__(self, name: str) -> bool: ...
    def __iter__(self) -> Iterator[str]: ...
    def __len__(self) -> int: ...
    @overload
    def get(self, name: str, default: None = None) -> str | None: ...
    @overload
    def get[T](self, name: str, default: T) -> str | T: ...
    def get_all(self, name: str) -> list[str]:
        """Every value of `name`, in order."""
    def add(self, name: str, value: str) -> None:
        """Adds a value next to those `name` has."""
    def keys(self) -> list[str]:
        """The names in lowercase, each once."""
    def items(self) -> list[tuple[str, str]]:
        """`(name, value)` pairs, one for each value of a repeated header."""

class Request:
    """A request with its whole body; only the server makes one."""

    @property
    def method(self) -> str: ...
    @property
    def url(self) -> str:
        """The path and the query string as they were sent."""
    @property
    def http_version(self) -> str:
        """`"1.0"`, `"1.1"`, `"2"` or `"3"`."""
    @property
    def client(self) -> tuple[str, int] | None:
        """The host and port of the other end of the connection."""
    @property
    def path(self) -> str:
        """The path without the query string, as it was sent."""
    @property
    def params(self) -> dict[str, str]:
        """The path parameters, percent-decoded."""
    @property
    def query(self) -> dict[str, str]:
        """The query parameters, decoded; the last of repeated names wins."""
    def query_all(self, name: str) -> list[str]:
        """Every value of the query parameter `name`, in order."""
    @property
    def headers(self) -> Headers: ...
    @property
    def cookies(self) -> dict[str, str]: ...
    @property
    def state(self) -> dict[Any, Any]:
        """A dict for what middleware hands to the handler, such as the user."""
    @property
    def body(self) -> bytes: ...
    def text(self) -> str:
        """The body as text; one that is not UTF-8 raises `HTTPError(400)`."""
    def json(self) -> Any:
        """The body parsed as JSON; one that is not JSON raises `HTTPError(400)`."""
    @property
    def _allow(self) -> str | None: ...

class Response:
    """The body is `str`, `bytes`, `None`, an iterator to stream, or anything to send as JSON."""

    def __init__(
        self,
        body: Any = None,
        status: int = 200,
        headers: Headers | Mapping[str, str] | Iterable[tuple[str, str]] | None = None,
    ) -> None: ...
    body: Any
    status: int
    @property
    def headers(self) -> Headers: ...
    @headers.setter
    def headers(self, headers: Headers | Mapping[str, str] | Iterable[tuple[str, str]]) -> None: ...
    def set_cookie(
        self,
        name: str,
        value: str,
        *,
        max_age: int | None = None,
        path: str = "/",
        domain: str | None = None,
        secure: bool = False,
        httponly: bool = False,
        samesite: str | None = "lax",
    ) -> None:
        """Adds a `set-cookie` header; `max_age=0` deletes the cookie."""

class RouteTable:
    def add(self, method: str, path: str) -> None: ...

class Server:
    def __init__(
        self,
        app: Any,
        options: Any,
        event_loop: asyncio.AbstractEventLoop,
        fd: int,
        stopped: asyncio.Future[bool],
    ) -> None: ...
    def fileno(self) -> int: ...
    def drain(self) -> None: ...
    def tasks(self) -> list[asyncio.Task[Any]]: ...
    def submit(self, function: Callable[[], Any], future: asyncio.Future[Any]) -> None: ...
    def trigger(self) -> None: ...
    def close(self, future: asyncio.Future[None]) -> None: ...

class Sink:
    def send(self, chunk: bytes | str) -> asyncio.Future[None] | None: ...
    def finish(self) -> None: ...
    def fail(self, error: BaseException) -> None: ...

def check_tls(cert: str, key: str) -> None: ...
def respond(value: Any) -> Response: ...
