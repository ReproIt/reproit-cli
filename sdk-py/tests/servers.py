"""Database servers for the driver tests: a URL from the environment, or a
container in Docker that the session removes at its end. A test that needs
a server skips without either, and a compat run fails on a skip."""

from __future__ import annotations

import os
import shutil
import subprocess
import time
import uuid

import pytest

MONGO_IMAGE = "mongo:7"
WAIT_S = 120
COMMAND_S = 60


def _docker(*args: str, check: bool = True) -> str:
    done = subprocess.run(
        ["docker", *args], capture_output=True, text=True, timeout=COMMAND_S, check=False
    )
    if check and done.returncode != 0:
        raise AssertionError(f"docker {' '.join(args)}: {done.stdout}{done.stderr}")
    return done.stdout.strip()


def _docker_runs() -> bool:
    if shutil.which("docker") is None:
        return False
    done = subprocess.run(["docker", "info"], capture_output=True, timeout=COMMAND_S, check=False)
    return done.returncode == 0


def _mongo_ready(name: str) -> bool:
    """Starts the replica set once, then waits for its primary."""
    script = (
        "try { rs.status() } catch (e) {"
        " rs.initiate({_id: 'rs0', members: [{_id: 0, host: '127.0.0.1:27017'}]}) }"
        " print(db.hello().isWritablePrimary)"
    )
    found = _docker("exec", name, "mongosh", "--quiet", "--eval", script, check=False)
    return found.endswith("true")


def mongodb():
    """Yields the URL of a MongoDB replica set of one node. Transactions need
    a replica set. The URL connects directly, because the member's name is
    its address in the container."""
    given = os.environ.get("REPROIT_TEST_MONGODB_URL")
    if given:
        yield given
        return
    if not _docker_runs():
        pytest.skip("no Docker and no REPROIT_TEST_MONGODB_URL")
    name = f"reproit-pytest-python-pymongo-{uuid.uuid4().hex[:12]}"
    _docker(
        "run", "-d", "--name", name, "-p", "127.0.0.1::27017", MONGO_IMAGE,
        "--replSet", "rs0", "--bind_ip_all",
    )  # fmt: skip
    try:
        deadline = time.monotonic() + WAIT_S
        while not _mongo_ready(name):
            assert time.monotonic() < deadline, f"MongoDB in {name} did not start"
            time.sleep(1)
        port = _docker("port", name, "27017/tcp").splitlines()[0].rsplit(":", 1)[1]
        yield f"mongodb://127.0.0.1:{port}/?directConnection=true"
    finally:
        _docker("rm", "-f", "-v", name, check=False)
