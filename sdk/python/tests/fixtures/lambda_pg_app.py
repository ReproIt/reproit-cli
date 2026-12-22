"""E2E Lambda function on harder psycopg paths: a warm open transaction, a server error, a
multiple statement query, binary results, and paths that cannot be recorded."""

import os

import reproit

database = reproit.PgConnection.connect(os.environ["DATABASE_URL"])


def app(event, context):
    if event["mode"] == "many":
        database.cursor().executemany("SELECT %s::int", [(1,), (2,)])
        raise KeyError("after executemany")
    if event["mode"] == "copy":
        with database.cursor().copy("COPY orders TO STDOUT") as copy:
            list(copy)
        raise KeyError("after copy")
    if event["mode"] == "server":
        with database.cursor("named") as cursor:
            cursor.execute("SELECT 1")
        raise KeyError("after a server cursor")
    database.execute("SELECT 1; SELECT 2")
    database.cursor(binary=True).execute("SELECT id FROM orders WHERE id = %s", (8,)).fetchone()
    if event["mode"] == "read":
        return "ok"  # No commit: the warm connection stays in its transaction.
    database.execute("INSERT INTO orders VALUES (%s, %s, %s)", (event["id"], "rug", 1))  # BUG
    database.rollback()
    return "ok"


handler = reproit.wrap_lambda(app, cooldown_secs=0)
