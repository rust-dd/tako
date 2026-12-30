import asyncio

from fastapi import FastAPI
from fastapi.responses import PlainTextResponse
from pydantic import BaseModel

app = FastAPI()


class Item(BaseModel):
    name: str
    price: float
    count: int


@app.get("/sync", response_class=PlainTextResponse)
def plain():
    return "Hello, World!"


@app.get("/async", response_class=PlainTextResponse)
async def plain_async():
    return "Hello, World!"


@app.get("/users/{id}")
async def user(id: str):
    return {"id": id, "name": "Ada", "active": True, "tags": ["a", "b", "c"]}


@app.post("/items")
async def items(item: Item):
    return {"name": item.name, "total": item.price * item.count}


@app.get("/wait", response_class=PlainTextResponse)
async def wait():
    await asyncio.sleep(0.01)
    return "Hello, World!"
