import asyncio
import os
import sys

port = int(sys.argv.pop(1))
os.environ["ROBYN_PORT"] = str(port)

from robyn import Request, Robyn

app = Robyn(__file__)


@app.get("/sync")
def plain():
    return "Hello, World!"


@app.get("/async")
async def plain_async():
    return "Hello, World!"


@app.get("/users/:id")
async def user(request: Request):
    return {"id": request.path_params["id"], "name": "Ada", "active": True, "tags": ["a", "b", "c"]}


@app.post("/items")
async def items(request: Request):
    item = request.json()
    return {"name": item["name"], "total": float(item["price"]) * int(item["count"])}


@app.get("/wait")
async def wait():
    await asyncio.sleep(0.01)
    return "Hello, World!"


if __name__ == "__main__":
    app.start(host="127.0.0.1", port=port)
