"""The asyncpg fixture app: FastAPI with a pool on Postgres. A file named
`fixed` in the working directory turns on the fixes, so replay of the same
source runs the new code."""

import json
import os
from contextlib import asynccontextmanager
from pathlib import Path

import asyncpg
from fastapi import FastAPI
from fastapi.responses import JSONResponse
from pydantic import BaseModel

DSN = os.environ.get("DATABASE_URL", "")
SCHEMA = """
CREATE TABLE IF NOT EXISTS items (sku text PRIMARY KEY, name text NOT NULL,
  price numeric(10, 2) NOT NULL, discount int NOT NULL, id uuid NOT NULL,
  added timestamptz NOT NULL, made date NOT NULL, opens time NOT NULL,
  shelf_life interval NOT NULL, tags int[] NOT NULL, meta jsonb NOT NULL,
  photo bytea NOT NULL, ratio float8 NOT NULL, active bool NOT NULL);
CREATE SCHEMA IF NOT EXISTS audit;
CREATE TABLE IF NOT EXISTS audit.notes (sku text, note text, PRIMARY KEY (sku, note));
CREATE TABLE IF NOT EXISTS customers (id serial PRIMARY KEY, email text UNIQUE NOT NULL,
  full_name text NOT NULL);
CREATE TABLE IF NOT EXISTS members (id serial PRIMARY KEY, name text NOT NULL);
CREATE TABLE IF NOT EXISTS member_orders (id serial PRIMARY KEY, member_id int NOT NULL,
  total_cents int NOT NULL, currency text NOT NULL);
CREATE TABLE IF NOT EXISTS resets (token uuid PRIMARY KEY, email text NOT NULL,
  birth_date date NOT NULL);
"""
POOL: list = []


async def _codecs(connection) -> None:
    # A pool `init` is driver work, and a codec sets how values decode.
    await connection.set_type_codec(
        "jsonb", encoder=json.dumps, decoder=json.loads, schema="pg_catalog"
    )


@asynccontextmanager
async def lifespan(_app):
    pool = await asyncpg.create_pool(DSN, min_size=1, max_size=4, init=_codecs)
    await pool.execute(SCHEMA)
    POOL.append(pool)
    yield


app = FastAPI(lifespan=lifespan)


def fixed() -> bool:
    return Path("fixed").exists()


class Customer(BaseModel):
    email: str
    full_name: str


class Order(BaseModel):
    member_id: int
    cents: int
    currency: str


class Reset(BaseModel):
    token: str


@app.get("/health")
async def health():
    return {"ok": True}


@app.get("/items/{sku}")
async def item(sku: str):
    async with POOL[0].acquire() as connection:
        async with connection.transaction():
            row = await connection.fetchrow("SELECT * FROM items WHERE sku = $1", sku)
            status = await connection.execute("UPDATE items SET active = true WHERE sku = $1", sku)
        count = await connection.fetchval("SELECT count(*) AS n FROM items")
        notes = await connection.fetch(
            "SELECT i.name, n.sku, n.note FROM items i JOIN audit.notes n ON n.sku = i.sku"
            " WHERE i.sku = $1 ORDER BY n.note",
            sku,
        )
    return {
        "types": {key: type(value).__name__ for key, value in row.items()},
        "values": {key: repr(value) for key, value in row.items()},
        "record": type(row).__name__,
        "status": status,
        "count": count,
        "notes": [list(note) for note in notes],
        "keys": list(row.keys()),
    }


@app.get("/price/{sku}")
async def price(sku: str):
    row = await POOL[0].fetchrow("SELECT price, discount FROM items WHERE sku = $1", sku)
    if fixed():
        total = row["price"] * (100 - row["discount"]) / 100
    else:
        total = row["price"] * 100 / row["discount"]  # BUG
    return {"sku": sku, "total": str(total)}


@app.post("/customers")
async def customer(body: Customer):
    try:
        made = await POOL[0].fetchval(
            "INSERT INTO customers (email, full_name) VALUES ($1, $2) RETURNING id",
            body.email,
            body.full_name,
        )
    except asyncpg.UniqueViolationError as error:
        kind = type(error).__name__
        return JSONResponse({"error": kind, "sqlstate": error.sqlstate}, status_code=409)
    return {"id": made}


@app.get("/customers/{customer_id}")
async def find_customer(customer_id: int):
    row = await POOL[0].fetchrow(
        "SELECT id, email, full_name FROM customers WHERE id = $1", customer_id
    )
    return {"found": row is not None}


@app.get("/point")
async def point():
    # asyncpg gives its own Point type, which the capture does not hold.
    value = await POOL[0].fetchval("SELECT point(1, 2)")
    return {"x": value.x}


async def _member(member_id):
    return await POOL[0].fetchrow("SELECT id, name FROM members WHERE id = $1", member_id)


@app.get("/members/{member_id}")
async def member(member_id: str):
    found = await _member(int(member_id) if member_id.isdigit() else None)
    if found is None:
        return JSONResponse({"error": "no such member"}, status_code=404)
    return dict(found)


@app.post("/orders", status_code=201)
async def order(body: Order):
    if await _member(body.member_id) is None:
        return JSONResponse({"error": "no such member"}, status_code=404)
    if fixed():
        sql = "INSERT INTO member_orders (member_id, total_cents, currency) VALUES ($1, $2, $3)"
        made = await POOL[0].fetchval(
            sql + " RETURNING id", body.member_id, body.cents, body.currency
        )
    else:
        sql = "INSERT INTO member_orders (member_id, total_cents) VALUES ($1, $2) RETURNING id"
        made = await POOL[0].fetchval(sql, body.member_id, body.cents)  # BUG: no currency
    return {"id": made}


@app.post("/reset")
async def reset(body: Reset):
    sql = "SELECT token, email, birth_date FROM resets WHERE token = $1::uuid"
    rows = await POOL[0].fetch(sql, body.token)
    if not rows:
        return JSONResponse({"error": "no such reset"}, status_code=404)
    if not fixed():
        raise RuntimeError("the reset failed")
    return {"ok": True}


# SQLAlchemy runs every statement as an asyncpg prepared statement (decision 432).
ENGINE: list = []


def _engine():
    if not ENGINE:
        from sqlalchemy.ext.asyncio import create_async_engine

        url = "postgresql+asyncpg://" + DSN.split("://", 1)[1]
        ENGINE.append(create_async_engine(url, pool_size=2))
    return ENGINE[0]


@app.post("/sa/customers/{email}/rename")
async def sa_rename(email: str, name: str):
    from sqlalchemy import text

    async with _engine().begin() as connection:
        renamed = await connection.execute(
            text("UPDATE customers SET full_name = :name WHERE email = :email"),
            {"name": name, "email": email},
        )
        found = await connection.execute(
            text("SELECT id, full_name AS shown FROM customers WHERE email = :email"),
            {"email": email},
        )
        row = found.mappings().one()
        # The same text again: SQLAlchemy reuses its prepared statement.
        again = await connection.execute(
            text("SELECT id, full_name AS shown FROM customers WHERE email = :email"),
            {"email": email},
        )
        assert again.mappings().one() == row
    return {"rowcount": renamed.rowcount, "keys": list(row.keys()), "shown": row["shown"]}


@app.get("/sa/customers/{email}")
async def sa_customer(email: str):
    from sqlalchemy import text

    good = "SELECT full_name FROM customers WHERE email = :email"
    bad = "SELECT full_name FROM customers WHERE mail = :email"  # BUG: no such column
    async with _engine().connect() as connection:
        found = await connection.execute(text(good if fixed() else bad), {"email": email})
        row = found.first()
    if row is None:
        return JSONResponse({"error": "no such customer"}, status_code=404)
    return {"name": row.full_name}
