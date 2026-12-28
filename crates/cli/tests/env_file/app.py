# The test app of env_file.rs. It loads `.env` as `python-dotenv` does, with the file read
# through `open`, then connects to each backend in `T_CONNECT`.
import json
import os
import re
import socket
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from urllib.parse import urlsplit

env = os.environ


def load(text):
    for line in text.lstrip("\ufeff").splitlines():
        found = re.match(r"\s*(?:export\s+)?([\w.-]+)\s*=\s*(.*)$", line)
        if not found:
            continue
        name, value = found.groups()
        if env.get("T_OVERRIDE") == "1" or name not in env:
            env[name] = re.sub(r"^(['\"`])(.*)\1.*$", r"\2", value)


with open(".env", encoding="utf-8", newline="") as stream:
    TEXT = stream.read()
with open(".env", "rb") as stream:
    SAME = stream.read().decode("utf-8") == TEXT
SAME = SAME and Path(".env").read_bytes().decode("utf-8") == TEXT
load(TEXT)


def reach(value):
    url = urlsplit(value if "://" in value else f"tcp://{value}")
    try:
        socket.create_connection((url.hostname, url.port), timeout=2).close()
    except OSError:
        pass


host, port = env["REPROIT_CONTROL"].split(":")
control = socket.create_connection((host, int(port))).makefile("rw", newline="\n")


def frame(value):
    control.write(json.dumps(value) + "\n")
    control.flush()
    return control.readline()


frame({"id": 1, "t": "hello", "sdk": "test", "version": "0"})


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        op = self.headers["x-reproit-op"]
        req = {"method": "GET", "target": "/x", "headers": [], "body": {"text": ""}}
        frame({"id": 2, "t": "start", "op": op, "req": req})
        for name in env["T_CONNECT"].split(","):
            if env.get(name):
                reach(env[name])
        seen = {name: env.get(name) for name in env["T_SEEN"].split(",")}
        Path("seen.json").write_text(json.dumps({**seen, "text": TEXT, "same": SAME}))
        outcome = {"status": 200, "error": None}
        frame({"id": 3, "t": "end", "op": op, "outcome": outcome, "ticks": {}})
        self.send_response(200)
        self.send_header("content-length", "0")
        self.send_header("connection", "close")
        self.end_headers()


HTTPServer(("127.0.0.1", int(env["PORT"])), Handler).serve_forever()
