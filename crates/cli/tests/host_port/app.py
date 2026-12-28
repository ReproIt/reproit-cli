"""A real app that names Postgres, MySQL, and Redis only with host and port variables."""

import os
import sys
from wsgiref.simple_server import WSGIRequestHandler, make_server

import reproit

reproit.install()

import pymysql  # noqa: E402
import redis  # noqa: E402
from dotenv import load_dotenv  # noqa: E402

# A loader that puts the file over the environment, the hardest case for replay.
load_dotenv(".env", override=True)

done = []


def handle(environ, start_response):
    env = os.environ
    with reproit.PgConnection.connect("", autocommit=True) as pg:
        total = pg.execute("SELECT 41 + 1").fetchone()[0]
    my = pymysql.connect(
        host=env["DB_HOST"],
        port=int(env["DB_PORT"]),
        user=env.get("MYSQL_USER", "root"),
        password=env.get("MYSQL_PASSWORD", ""),
    )
    with my.cursor() as cursor:
        cursor.execute("SELECT 6 * 7")
        product = cursor.fetchone()[0]
    my.close()
    cache = redis.Redis(host=env["REDIS_HOST"], port=int(env["REDIS_PORT"]), protocol=2)
    cache.set("greeting", "hello")
    greeting = cache.get("greeting").decode()
    cache.close()
    done.append(True)
    # `T_FIXED` stands for the fix of the bug.
    status = "200 OK" if env.get("T_FIXED") else "500 Internal Server Error"
    start_response(status, [("content-type", "text/plain")])
    return [f"{total} {product} {greeting}".encode()]


class Quiet(WSGIRequestHandler):
    def log_message(self, *args):
        pass


app = reproit.ReproItWsgiMiddleware(handle)
with make_server("127.0.0.1", int(os.environ["PORT"]), app, handler_class=Quiet) as server:
    print("ready", file=sys.stderr, flush=True)
    while not done:
        server.handle_request()
