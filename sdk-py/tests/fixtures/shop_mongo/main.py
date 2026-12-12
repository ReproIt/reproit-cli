"""The fixture app of the PyMongo tests: FastAPI on MongoDB with the sync
client in sync routes and the async client in async routes. Each answer
shows the Python types that the driver gave, so `same` in replay proves
that the types came back. The planted bug: an order with no coupon fails
the total. The test writes the database name in place of __DB__."""

import os
from datetime import datetime, timezone

from bson import Decimal128, Int64, ObjectId, Regex, Timestamp
from fastapi import FastAPI
from fastapi.responses import JSONResponse
from pydantic import BaseModel
from pymongo import AsyncMongoClient, DeleteMany, InsertOne, MongoClient, ReturnDocument
from pymongo.errors import OperationFailure

URL = os.environ.get("MONGO_URL", "mongodb://127.0.0.1:27017")
KIND_ID = ObjectId("65a1b2c3d4e5f6a7b8c9d0e1")

client = MongoClient(URL, serverSelectionTimeoutMS=30_000)
db = client["__DB__"]
aclient = AsyncMongoClient(URL, serverSelectionTimeoutMS=30_000)
adb = aclient["__DB__"]

for name in ("orders", "users", "kinds", "accounts"):
    db[name].delete_many({})
db.orders.insert_many(
    [
        {"customer": "ann", "price": 10.5, "quantity": 2, "coupon": {"percent": 10}},
        {"customer": "ann", "price": 4, "quantity": 1, "coupon": {"percent": 0}},
        {"customer": "ann", "price": 0.5, "quantity": 3, "coupon": None},
        {"customer": "bob", "price": 3, "quantity": 1, "coupon": {"percent": 5}},
        {"customer": "bob", "price": 1, "quantity": 1, "coupon": {"percent": 50}},
    ]
)
carol = {"email": "carol.moss@corpmail.io", "password": "hunter2-secret", "name": "Carol"}
db.users.insert_one(carol)
db.kinds.insert_one(
    {
        "_id": KIND_ID,
        "when": datetime(2024, 1, 2, 3, 4, 5, 6000, tzinfo=timezone.utc),
        "early": datetime(1969, 12, 31, tzinfo=timezone.utc),
        "amount": Decimal128("19.990"),
        "big": Int64(9007199254740993),
        "bytes": b"bytes",
        "ts": Timestamp(1_700_000_000, 3),
        "pattern": Regex("ab+c", "i"),
        "int": 7,
        "whole": 3.0,
        "half": 0.5,
        "nothing": None,
        "list": [1, "two", {"three": 3}],
        "zebra": 1,
        "apple": 2,
    }
)
db.accounts.insert_many([{"_id": "ann", "balance": 10}, {"_id": "bob", "balance": 5}])

app = FastAPI()


class Order(BaseModel):
    customer: str


def percent(order: dict) -> float:
    coupon = order["coupon"]
    return coupon["percent"]  # BUG


def line(order: dict) -> float:
    return order["price"] * order["quantity"] * (1 - percent(order) / 100)


def kinds_of(doc: dict) -> dict:
    types = {key: type(value).__name__ for key, value in doc.items()}
    return {"keys": list(doc), "types": types, "big": str(doc["big"]), "when": str(doc["when"])}


def failure(error: OperationFailure, status: int) -> JSONResponse:
    return JSONResponse({"type": type(error).__name__, "code": error.code}, status_code=status)


@app.get("/health")
async def health():
    return {"ok": True}


@app.get("/total/{customer}")
def total(customer: str):
    found = db.orders.find({"customer": customer}).sort([("price", -1), ("_id", 1)]).batch_size(2)
    return {"total": sum(line(order) for order in found)}


@app.get("/kinds")
def kinds():
    return kinds_of(db.kinds.find_one({}))


@app.post("/orders")
def add_order(body: Order):
    inserted = db.orders.insert_one({"customer": body.customer, "price": 2, "quantity": 1})
    counted = db.orders.count_documents({"customer": body.customer})
    made = inserted.inserted_id
    return {"id": str(made), "type": type(made).__name__, "counted": counted}


@app.post("/writes")
def writes():
    orders = db.orders
    many = orders.insert_many([{"customer": "dan", "price": 1}, {"customer": "dan", "price": 2}])
    updated = orders.update_many({"customer": "dan"}, {"$inc": {"price": 1}})
    one = orders.update_one({"customer": "dan", "price": 2}, {"$set": {"quantity": 4}})
    replaced = orders.replace_one({"customer": "dan", "price": 3}, {"customer": "dan", "price": 9})
    bumped = orders.find_one_and_update(
        {"customer": "dan"},
        {"$set": {"seen": True}},
        sort=[("price", 1)],
        return_document=ReturnDocument.AFTER,
    )
    bulk = orders.bulk_write([InsertOne({"customer": "eve"}), DeleteMany({"customer": "eve"})])
    group = {"$group": {"_id": "$customer", "sum": {"$sum": "$price"}}}
    sums = list(orders.aggregate([{"$match": {"customer": "dan"}}, group]))
    deleted = orders.delete_one({"customer": "dan", "price": 9})
    gone = orders.delete_many({"customer": "dan"})
    counts = [len(many.inserted_ids), updated.modified_count, one.matched_count]
    counts += [replaced.modified_count, bulk.inserted_count, bulk.deleted_count]
    counts += [deleted.deleted_count, gone.deleted_count]
    return {"counts": counts, "bumped": bumped["seen"], "bulk": type(bulk).__name__, "sums": sums}


@app.get("/duplicate")
def duplicate():
    try:
        db.kinds.insert_one({"_id": KIND_ID})
    except OperationFailure as error:
        return failure(error, 409)
    return {"inserted": True}


@app.get("/bad-stage")
def bad_stage():
    try:
        list(db.orders.aggregate([{"$nope": {}}]))
    except OperationFailure as error:
        return failure(error, 400)
    return {"ok": True}


@app.get("/user")
def user(email: str):
    found = db.users.find_one({"email": email})
    return {"found": found is not None, "name": found and found["name"]}


@app.get("/async/total/{customer}")
async def total_async(customer: str):
    found = adb.orders.find({"customer": customer}).sort([("price", -1), ("_id", 1)])
    return {"total": sum([line(order) async for order in found.batch_size(2)])}


@app.get("/async/kinds")
async def kinds_async():
    return kinds_of(await adb.kinds.find_one({}))


@app.post("/async/orders")
async def add_order_async(body: Order):
    inserted = await adb.orders.insert_one({"customer": body.customer, "price": 2, "quantity": 1})
    counted = await adb.orders.count_documents({"customer": body.customer})
    made = inserted.inserted_id
    return {"id": str(made), "type": type(made).__name__, "counted": counted}


@app.get("/async/duplicate")
async def duplicate_async():
    try:
        await adb.kinds.insert_one({"_id": KIND_ID})
    except OperationFailure as error:
        return failure(error, 409)
    return {"inserted": True}


@app.post("/async/transfer")
async def transfer():
    async def move(session):
        accounts = adb.accounts
        await accounts.update_one({"_id": "ann"}, {"$inc": {"balance": -3}}, session=session)
        await accounts.update_one({"_id": "bob"}, {"$inc": {"balance": 3}}, session=session)
        return await accounts.find_one({"_id": "bob"}, session=session)

    async with aclient.start_session() as session:
        bob = await session.with_transaction(move)
    return {"bob": bob["balance"], "type": type(bob["balance"]).__name__}
