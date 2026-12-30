"""The same routes without a framework, as ASGI and as Granian's RSGI."""

import asyncio

import orjson

TEXT = "text/plain; charset=utf-8"
JSON = "application/json"


async def answer(path, read):
    if path == "/async":
        return TEXT, b"Hello, World!"
    if path.startswith("/users/"):
        return JSON, orjson.dumps(
            {"id": path[7:], "name": "Ada", "active": True, "tags": ["a", "b", "c"]}
        )
    if path == "/items":
        item = orjson.loads(await read())
        return JSON, orjson.dumps({"name": item["name"], "total": item["price"] * item["count"]})
    await asyncio.sleep(0.01)
    return TEXT, b"Hello, World!"


async def asgi(scope, receive, send):
    if scope["type"] == "lifespan":
        while (await receive())["type"] != "lifespan.shutdown":
            await send({"type": "lifespan.startup.complete"})
        return await send({"type": "lifespan.shutdown.complete"})

    async def read():
        body = b""
        while True:
            message = await receive()
            body += message["body"]
            if not message.get("more_body"):
                return body

    kind, body = await answer(scope["path"], read)
    headers = [(b"content-type", kind.encode()), (b"content-length", str(len(body)).encode())]
    await send({"type": "http.response.start", "status": 200, "headers": headers})
    await send({"type": "http.response.body", "body": body})


async def rsgi(scope, protocol):
    kind, body = await answer(scope.path, protocol.read)
    protocol.write_bytes(200, [("content-type", kind)], body)
