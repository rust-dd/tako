"""Server-sent events."""

from collections.abc import AsyncIterable, AsyncIterator, Iterable, Iterator
from dataclasses import dataclass
from typing import Any

import orjson

from ._native import Response


@dataclass(slots=True)
class Event:
    """One event; `data` is text, or anything else to send as JSON."""

    data: Any = ""
    event: str | None = None
    id: str | None = None
    retry: int | None = None

    def encode(self) -> str:
        fields = [("event", self.event), ("id", self.id), ("retry", self.retry)]
        for name, value in fields:
            if value is not None and any(end in str(value) for end in "\r\n\0"):
                raise ValueError(f"the {name} of an event has to fit on one line")
        data = self.data if isinstance(self.data, str) else orjson.dumps(self.data).decode()
        lines = data.replace("\r\n", "\n").replace("\r", "\n").split("\n")
        fields += [("data", line) for line in lines]
        return "".join(f"{name}: {value}\n" for name, value in fields if value is not None) + "\n"


def event_stream(events: Iterable[Any] | AsyncIterable[Any]) -> Response:
    """Sends what a sync or async generator yields as events: an `Event`, or only its data."""
    headers = {"content-type": "text/event-stream", "cache-control": "no-cache"}
    encoded = _encode_async(events) if isinstance(events, AsyncIterable) else _encode(events)
    return Response(encoded, headers=headers)


def _text(event: Any) -> str:
    return (event if isinstance(event, Event) else Event(event)).encode()


def _encode(events: Iterable[Any]) -> Iterator[str]:
    try:
        for event in events:
            yield _text(event)
    finally:
        if close := getattr(events, "close", None):
            close()


async def _encode_async(events: AsyncIterable[Any]) -> AsyncIterator[str]:
    try:
        async for event in events:
            yield _text(event)
    finally:
        if aclose := getattr(events, "aclose", None):
            await aclose()
