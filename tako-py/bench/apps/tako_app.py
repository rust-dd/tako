import asyncio
import sys

from tako import App

app = App()


@app.get("/sync")
def plain():
    return "Hello, World!"


@app.get("/async")
async def plain_async():
    return "Hello, World!"


@app.get("/users/{id}")
async def user(req):
    return {"id": req.params["id"], "name": "Ada", "active": True, "tags": ["a", "b", "c"]}


@app.post("/items")
async def items(req):
    item = req.json()
    return {"name": item["name"], "total": item["price"] * item["count"]}


@app.get("/wait")
async def wait():
    await asyncio.sleep(0.01)
    return "Hello, World!"


if __name__ == "__main__":
    app.run(
        f"127.0.0.1:{sys.argv[1]}",
        workers=int(sys.argv[2]),
        io_threads=int(sys.argv[3]) if len(sys.argv) > 3 else 1,
    )
