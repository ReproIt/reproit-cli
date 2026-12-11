"""The fixture app of the PyMongo seeded replay test (decision 228). The items
come from outside the app, as in production, and the app makes its own
index at startup. The planted bug: a reservation adds the quantity to the
stock instead of taking it away, so the check after the update fails. The
test writes the database name in place of __DB__. The async routes use the
async client on the same items."""

import os

from bson import ObjectId
from fastapi import FastAPI, HTTPException
from pydantic import BaseModel
from pymongo import AsyncMongoClient, MongoClient

URL = os.environ.get("MONGO_URL", "mongodb://127.0.0.1:27017")
client = MongoClient(URL, serverSelectionTimeoutMS=30_000)
items = client["__DB__"].items
items.create_index("sku", unique=True)
aitems = AsyncMongoClient(URL, serverSelectionTimeoutMS=30_000)["__DB__"].items

app = FastAPI()


class Reserve(BaseModel):
    quantity: int


def checked(before: dict, after: dict, quantity: int) -> dict:
    if after["stock"] != before["stock"] - quantity:
        raise RuntimeError(f"the stock is {after['stock']}, not {before['stock'] - quantity}")
    return {"sku": after["sku"], "stock": after["stock"]}


@app.get("/health")
async def health():
    return {"ok": True}


@app.get("/items")
def all_items():
    found = items.find({}).sort("sku", 1).batch_size(2)
    return [{"sku": item["sku"], "stock": item["stock"]} for item in found]


@app.post("/reserve/{item_id}")
def reserve(item_id: str, body: Reserve):
    key = {"_id": ObjectId(item_id)}
    before = items.find_one(key)
    if before is None:
        raise HTTPException(404, "no such item")
    items.update_one(key, {"$inc": {"stock": body.quantity}})  # BUG
    return checked(before, items.find_one(key), body.quantity)


@app.post("/async/reserve/{item_id}")
async def reserve_async(item_id: str, body: Reserve):
    key = {"_id": ObjectId(item_id)}
    before = await aitems.find_one(key)
    if before is None:
        raise HTTPException(404, "no such item")
    await aitems.update_one(key, {"$inc": {"stock": body.quantity}})  # ASYNC BUG
    return checked(before, await aitems.find_one(key), body.quantity)
