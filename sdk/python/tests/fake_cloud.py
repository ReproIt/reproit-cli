"""A fake Repro It Cloud: the three upload calls, with the stored blobs and metadata."""

from __future__ import annotations

import http.server
import json
import threading
import time
from typing import Any

API_KEY = "reproit_live_test"


class FakeCloud:
    """`refuse` answers 503, and `hang_s` delays each answer."""

    def __init__(self) -> None:
        self.blobs: dict[str, bytes] = {}
        self.metas: list[dict[str, Any]] = []
        self.refuse = False
        self.hang_s = 0.0
        # A step ("upload-url", "PUT", "metadata") that gets this status and these headers.
        self.answers: dict[str, tuple[int, dict[str, str]]] = {}
        self.steps: list[str] = []
        cloud = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                body = self.rfile.read(int(self.headers["content-length"]))
                time.sleep(cloud.hang_s)
                reply: dict[str, Any] = {}
                step = "upload-url" if self.path.endswith("/upload-url") else "metadata"
                cloud.steps.append(step)
                if step in cloud.answers:
                    return self.reply(*cloud.answers[step])
                if cloud.refuse or self.headers["authorization"] != f"Bearer {API_KEY}":
                    return self.reply(503, {}, reply)
                if self.headers["user-agent"].startswith("Python-urllib"):
                    return self.reply(403, {}, reply)  # As the bot filter of the real Cloud does.
                if self.path == "/v1/captures/upload-url":
                    reply["url"] = f"{cloud.url}/blob/{json.loads(body)['id']}"
                else:
                    cloud.metas.append(json.loads(body))
                self.reply(200, {}, reply)

            def do_PUT(self) -> None:
                body = self.rfile.read(int(self.headers["content-length"]))
                cloud.steps.append("PUT")
                if "PUT" in cloud.answers:
                    return self.reply(*cloud.answers["PUT"])
                cloud.blobs[self.path.rsplit("/", 1)[1]] = body
                self.reply(200, {}, {"ok": True})

            def reply(
                self, status: int, headers: dict[str, str], body: dict[str, Any] | None = None
            ) -> None:
                data = json.dumps(body or {"error": "secret-reply-body"}).encode()
                self.send_response(status)
                for name, value in headers.items():
                    self.send_header(name, value)
                self.send_header("content-length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *args: Any) -> None:
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()
