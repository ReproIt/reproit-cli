"""A real Postgres 17 for the asyncpg tests, and a project with the asyncpg
fixture app. The server comes from REPROIT_TEST_POSTGRES_URL, else from
Docker with a port that Docker picks. Each test gets its own database."""

from __future__ import annotations

import asyncio
import json
import os
import shutil
import subprocess
import time
import uuid
from pathlib import Path
from urllib.parse import urlsplit, urlunsplit

import asyncpg
import pytest
from conftest import CLI, HERE, PYPROJECT, Project

IMAGE = "docker.io/library/postgres:17-alpine"
READY_S = 60
DOCKER_S = 120


def _docker(*args: str) -> str:
    done = subprocess.run(
        ["docker", *args], capture_output=True, text=True, timeout=DOCKER_S, check=False
    )
    assert done.returncode == 0, f"docker {' '.join(args)}: {done.stderr}"
    return done.stdout.strip()


async def _wait(url: str) -> None:
    deadline = time.monotonic() + READY_S
    while True:
        try:
            connection = await asyncpg.connect(url, timeout=5)
        except (OSError, asyncpg.PostgresError, asyncio.TimeoutError):
            if time.monotonic() > deadline:
                raise
            await asyncio.sleep(0.5)
            continue
        await connection.close()
        return


# The URL of the server that this session started. Each test module that
# imports the fixture gets its own copy of it, and they share one server.
_STARTED: dict = {}


@pytest.fixture(scope="session")
def postgres():
    """The URL of the server's `postgres` database."""
    given = os.environ.get("REPROIT_TEST_POSTGRES_URL") or _STARTED.get("url")
    if given:
        yield given
        return
    if shutil.which("docker") is None:
        pytest.skip("no Postgres: set REPROIT_TEST_POSTGRES_URL or install Docker")
    name = f"reproit-pytest-python-asyncpg-{os.getpid()}"
    # The data folder is in memory, as in seeded replay.
    _docker(
        "run", "-d", "--name", name, "-e", "POSTGRES_PASSWORD=test-only",
        "-p", "127.0.0.1::5432", "--tmpfs", "/var/lib/postgresql/data", IMAGE,
    )  # fmt: skip
    try:
        port = _docker("port", name, "5432").splitlines()[0].rsplit(":", 1)[1]
        url = f"postgres://postgres:test-only@127.0.0.1:{port}/postgres"
        asyncio.run(_wait(url))
        _STARTED["url"] = url
        yield url
    finally:
        subprocess.run(["docker", "rm", "-f", "-v", name], capture_output=True, timeout=DOCKER_S)


async def _create(url: str, database: str) -> None:
    connection = await asyncpg.connect(url)
    try:
        await connection.execute(f"CREATE DATABASE {database}")
    finally:
        await connection.close()


async def run_sql(url: str, sql: str, *args) -> None:
    """Runs SQL from outside the app, as another client in production does."""
    connection = await asyncpg.connect(url)
    try:
        await connection.execute(sql, *args)
    finally:
        await connection.close()


@pytest.fixture
def database(postgres):
    """The URL of a new database for one test."""
    name = f"t{uuid.uuid4().hex[:12]}"
    asyncio.run(_create(postgres, name))
    parts = urlsplit(postgres)
    return urlunsplit(parts._replace(path=f"/{name}"))


@pytest.fixture
def pg_project(tmp_path: Path, database: str):
    """A temporary project with the asyncpg fixture app, and the URL of its database."""
    assert CLI.is_file(), f"build the CLI first: {CLI}"
    root = tmp_path / "pgshop"
    root.mkdir()
    shutil.copy(HERE / "fixtures" / "pgshop" / "main.py", root / "main.py")
    (root / "pyproject.toml").write_text(PYPROJECT, encoding="utf-8")
    config = tmp_path / "config"
    env = {key: value for key, value in os.environ.items() if not key.startswith("REPROIT_")}
    env.update(HOME=str(config), XDG_CONFIG_HOME=str(config), APPDATA=str(config))
    env.update(REPROIT_REDACT_KEY=os.urandom(32).hex(), REPROIT_JOURNAL_KEY=os.urandom(32).hex())
    made = Project(root, env)
    made.cli("init", "--yes", "--dir", str(root))
    yield made, database
    for app in made.apps:
        if app.process.poll() is None:
            app.process.kill()
            app.process.wait(timeout=30)


def kept(project: Project, capture_id: str) -> tuple[dict, str]:
    """The kept check of a capture, as JSON and as text, after `keep`."""
    project.cli("keep", capture_id)
    text = (project.dir / "reproit" / "kept" / f"{capture_id}.json").read_text(encoding="utf-8")
    return json.loads(text), text


def database_effects(capture: dict) -> list[dict]:
    """Every database effect of a kept check, in any operation."""
    found: list[dict] = []

    def walk(value) -> None:
        if isinstance(value, dict):
            if value.get("kind") == "database" and "result" in value:
                found.append(value)
            for item in value.values():
                walk(item)
        elif isinstance(value, list):
            for item in value:
                walk(item)

    walk(capture)
    return found
