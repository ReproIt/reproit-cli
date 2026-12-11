"""The fixture app of the psycopg and SQLAlchemy tests: FastAPI over
Postgres through psycopg and SQLAlchemy, each sync and async. Each read
returns the Python type of each value, so a replay that loses a type gives
another response."""

import contextlib
import os
from datetime import datetime
from decimal import Decimal
from uuid import UUID

import psycopg
from fastapi import FastAPI, HTTPException
from psycopg.rows import dict_row
from pydantic import BaseModel
from sqlalchemy import DateTime, Numeric, create_engine, select
from sqlalchemy.dialects.postgresql import JSONB
from sqlalchemy.exc import IntegrityError
from sqlalchemy.ext.asyncio import AsyncSession, create_async_engine
from sqlalchemy.orm import DeclarativeBase, Mapped, Session, mapped_column

URL = os.environ["DATABASE_URL"]
SA_URL = URL.replace("postgresql://", "postgresql+psycopg://", 1)
ITEM = "SELECT id, name, price, stock, tags, meta, created, uid, data, ok, ratio FROM items"
SCHEMA = (
    """CREATE TABLE IF NOT EXISTS items (
        id int PRIMARY KEY, name text NOT NULL, price numeric(10, 2) NOT NULL,
        stock int NOT NULL, tags text[] NOT NULL, meta jsonb, created timestamptz NOT NULL,
        uid uuid NOT NULL, data bytea, ok boolean NOT NULL, ratio double precision)""",
    """CREATE TABLE IF NOT EXISTS customers (
        id serial PRIMARY KEY, email text UNIQUE NOT NULL, name text NOT NULL)""",
    """CREATE TABLE IF NOT EXISTS orders (
        id serial PRIMARY KEY, item int NOT NULL, qty int NOT NULL)""",
    """INSERT INTO items VALUES
        (1, 'pen', 1.50, 100, '{blue,"fine tip"}', '{"b": 2, "a": [1, "x"]}',
         '2026-03-04 05:06:07.123456+00', '3b241101-e2bb-4255-8caf-4136c566a962',
         '\\x00ff10', true, 0.25),
        (2, 'mug', 9.00, 3, '{}', NULL, '2026-01-02 03:04:05+00',
         '6f1d5a10-2c3b-4d4e-9f00-0123456789ab', NULL, false, NULL)
       ON CONFLICT DO NOTHING""",
)


class Base(DeclarativeBase):
    pass


class Item(Base):
    __tablename__ = "items"
    id: Mapped[int] = mapped_column(primary_key=True)
    name: Mapped[str]
    price: Mapped[Decimal] = mapped_column(Numeric(10, 2))
    stock: Mapped[int]
    meta: Mapped[dict | None] = mapped_column(JSONB)
    created: Mapped[datetime] = mapped_column(DateTime(timezone=True))
    uid: Mapped[UUID]


class Customer(Base):
    __tablename__ = "customers"
    id: Mapped[int] = mapped_column(primary_key=True)
    email: Mapped[str]
    name: Mapped[str]


engine = create_engine(SA_URL)
async_engine = create_async_engine(SA_URL)


@contextlib.asynccontextmanager
async def lifespan(_app):
    with psycopg.connect(URL, autocommit=True) as conn:
        for sql in SCHEMA:
            conn.execute(sql)
    yield
    await async_engine.dispose()
    engine.dispose()


app = FastAPI(lifespan=lifespan)


class NewCustomer(BaseModel):
    email: str
    name: str


class Order(BaseModel):
    item: int
    qty: int


def typed(row: dict) -> dict:
    return {key: [type(value).__name__, str(value)] for key, value in row.items()}


@app.get("/health")
async def health():
    return {"ok": True}


@app.get("/items/{item_id}")
def item(item_id: int):
    with psycopg.connect(URL) as conn, conn.cursor(row_factory=dict_row) as cur:
        row = cur.execute(f"{ITEM} WHERE id = %s", (item_id,)).fetchone()
        return {"row": typed(row), "rowcount": cur.rowcount, "status": cur.statusmessage}


@app.get("/price/{item_id}")
async def price(item_id: int, discount: int = 0):
    async with await psycopg.AsyncConnection.connect(URL) as conn:
        cur = await conn.execute("SELECT price FROM items WHERE id = %(id)s", {"id": item_id})
        (base,) = await cur.fetchone()
    total = base * 100 // discount  # BUG
    return {"item": item_id, "total": str(total)}


@app.post("/orders", status_code=201)
async def order(body: Order):
    async with await psycopg.AsyncConnection.connect(URL) as conn:
        cur = await conn.execute("SELECT stock FROM items WHERE id = %s FOR UPDATE", (body.item,))
        (stock,) = await cur.fetchone()
        if stock < body.qty:
            await conn.rollback()
            raise HTTPException(409, "out of stock")
        await conn.execute(
            "UPDATE items SET stock = stock - %s WHERE id = %s", (body.qty, body.item)
        )
        cur = await conn.execute(
            "INSERT INTO orders (item, qty) VALUES (%s, %s) RETURNING id", (body.item, body.qty)
        )
        (order_id,) = await cur.fetchone()
        await conn.commit()
    return {"order": order_id, "left": stock - body.qty}


@app.post("/customers")
def customer(body: NewCustomer):
    with psycopg.connect(URL) as conn:
        try:
            cur = conn.execute(
                "INSERT INTO customers (email, name) VALUES (%s, %s) RETURNING id",
                (body.email, body.name),
            )
            conn.commit()
        except psycopg.errors.UniqueViolation as error:
            raise HTTPException(
                409, {"type": type(error).__name__, "sqlstate": error.sqlstate}
            ) from None
        return {"id": cur.fetchone()[0], "status": cur.statusmessage}


@app.get("/customers")
def customers():
    with psycopg.connect(URL) as conn, conn.cursor(row_factory=dict_row) as cur:
        return cur.execute("SELECT email, name FROM customers ORDER BY id").fetchall()


@app.post("/bulk")
async def bulk():
    async with await psycopg.AsyncConnection.connect(URL) as conn:
        cur = conn.cursor()
        rows = [(10, 1), (11, 2), (12, 3)]
        await cur.executemany("INSERT INTO orders (item, qty) VALUES (%s, %s)", rows)
        count = cur.rowcount
        await cur.executemany(
            "UPDATE orders SET qty = qty + 1 WHERE item = %s RETURNING qty",
            [(10,), (11,)],
            returning=True,
        )
        returned = [(await cur.fetchone())[0]]
        while cur.nextset():
            returned.append((await cur.fetchone())[0])
        await conn.commit()
    return {"inserted": count, "returned": returned}


@app.get("/sa/items/{item_id}")
def sa_item(item_id: int):
    with Session(engine) as session:
        found = session.get(Item, item_id)
        return typed({key: getattr(found, key) for key in ("name", "price", "meta", "created")})


@app.post("/sa/customers")
def sa_customer(body: NewCustomer):
    with Session(engine) as session:
        session.add(Customer(email=body.email, name=body.name))
        try:
            session.commit()
        except IntegrityError as error:
            raise HTTPException(409, type(error.orig).__name__) from None
        return {"ok": True}


@app.get("/saa/items")
async def saa_items():
    async with AsyncSession(async_engine) as session:
        found = (await session.scalars(select(Item).order_by(Item.id))).all()
        return [typed({"id": each.id, "uid": each.uid, "stock": each.stock}) for each in found]


@app.get("/saa/price/{item_id}")
async def saa_price(item_id: int, discount: int = 0):
    async with AsyncSession(async_engine) as session:
        base = await session.scalar(select(Item.price).where(Item.id == item_id))
    total = base * 100 // discount  # BUG
    return {"item": item_id, "total": str(total)}
