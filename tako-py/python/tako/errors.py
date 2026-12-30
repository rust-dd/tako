"""Exceptions that are answers."""

from collections.abc import Iterable, Mapping
from http import HTTPStatus
from typing import Any


class HTTPError(Exception):
    """Ends the request with `status` and `{"detail": detail}`, or the name of the status."""

    def __init__(
        self,
        status: int,
        detail: Any = None,
        headers: Mapping[str, str] | Iterable[tuple[str, str]] | None = None,
    ) -> None:
        super().__init__(status, detail, headers)
        self.status = status
        self.detail = _phrase(status) if detail is None else detail
        self.headers = headers

    def __str__(self) -> str:
        return f"{self.status} {self.detail}"


def _phrase(status: int) -> str:
    try:
        return HTTPStatus(status).phrase
    except ValueError:
        return "Error"
