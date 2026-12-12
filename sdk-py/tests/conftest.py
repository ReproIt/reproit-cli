"""A temporary project with the fixture app, the real CLI, and the app in its
own process. Needs `cargo build -p reproit-cli`, or REPROIT_CLI."""

from __future__ import annotations

import contextlib
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path

import pytest
import servers

HERE = Path(__file__).parent
REPO = HERE.parent.parent
WINDOWS = sys.platform == "win32"
# The app gets its own process group on Windows, so Ctrl+Break reaches only the app.
GROUP = subprocess.CREATE_NEW_PROCESS_GROUP if WINDOWS else 0
EXE = "reproit.exe" if WINDOWS else "reproit"
CLI = Path(
    os.environ.get("REPROIT_CLI")
    or Path(os.environ.get("CARGO_TARGET_DIR") or REPO / "target") / "debug" / EXE
)
WAIT_S = 30
PYPROJECT = '[project]\nname = "shop"\nversion = "0.1.0"\ndependencies = ["reproit-sdk"]\n'
FIX = ("    total = base * 100 // discount  # BUG", "    total = base * (100 - discount) // 100")


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


@dataclass
class App:
    process: subprocess.Popen
    port: int
    log: Path

    def stderr(self) -> str:
        return self.log.read_text(encoding="utf-8", errors="replace")

    def request(self, path: str, body: dict | None = None, timeout: float = 10) -> tuple[int, str]:
        data = None if body is None else json.dumps(body).encode()
        headers = {"content-type": "application/json"} if body is not None else {}
        request = urllib.request.Request(f"http://127.0.0.1:{self.port}{path}", data, headers)
        try:
            with urllib.request.urlopen(request, timeout=timeout) as response:
                return response.status, response.read().decode()
        except urllib.error.HTTPError as error:
            return error.code, error.read().decode()

    def stop(self, sig: int = signal.SIGTERM) -> None:
        """Asks the app to stop with SIGTERM or SIGINT. Windows has neither for
        another process: there the app gets Ctrl+Break in its own process
        group, which uvicorn stops on as it does on SIGINT."""
        if self.process.poll() is None:
            self.process.send_signal(signal.CTRL_BREAK_EVENT if WINDOWS else sig)
        self.process.wait(timeout=WAIT_S)

    def kill(self) -> None:
        """Ends the app with no chance to clean up: SIGKILL, or on Windows
        TerminateProcess, which the uv launcher passes to the interpreter."""
        self.process.kill()
        self.process.wait(timeout=WAIT_S)


@dataclass
class Project:
    dir: Path
    env: dict = field(default_factory=dict)
    apps: list[App] = field(default_factory=list)
    # uvicorn options of the start command in record mode.
    options: tuple = ()

    def cli(self, *args: str, ok: bool = True) -> subprocess.CompletedProcess:
        done = subprocess.run(
            [str(CLI), *args],
            cwd=self.dir,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=300,
            check=False,
        )
        if ok:
            assert done.returncode == 0, f"reproit {' '.join(args)}: {done.stdout}{done.stderr}"
        return done

    def json(self, *args: str) -> object:
        return json.loads(self.cli(*args, "--json").stdout)

    def start(self, extra: dict | None = None, ready: bool = True) -> App:
        port = free_port()
        log = self.dir / f"app-{len(self.apps)}.log"
        env = {**self.env, "REPROIT_MODE": "record", "REPROIT_REVISION": "abcdef0", **(extra or {})}
        command = [
            sys.executable,
            "-m",
            "reproit.serve",
            "main:app",
            "--port",
            str(port),
            *self.options,
        ]
        with log.open("wb") as out:
            process = subprocess.Popen(
                command, cwd=self.dir, env=env, stdout=out, stderr=out, creationflags=GROUP
            )
        app = App(process, port, log)
        self.apps.append(app)
        if ready:
            wait_until("the app serves", lambda: _serves(app))
        return app

    def captures(self, count: int, label: str | None = None) -> list[dict]:
        """The stored captures, once there are `count` of them."""

        def found():
            rows = self.json("bugs", "--captures")
            rows = [row for row in rows if label is None or row["label"] == label]
            return rows if len(rows) >= count else None

        return wait_until(f"{count} captures", found)

    def capture_of(self, route: str) -> dict:
        """The first stored capture of `route`, once there is one."""

        def found():
            rows = self.json("bugs", "--captures")
            return next((row for row in rows if row["route"] == route), None)

        return wait_until(f"a capture of {route}", found)

    def fix(self, old: str = FIX[0], new: str = FIX[1]) -> None:
        path = self.dir / "main.py"
        text = path.read_text(encoding="utf-8")
        assert old in text
        path.write_text(text.replace(old, new), encoding="utf-8")


def _serves(app: App) -> bool:
    if app.process.poll() is not None:
        raise AssertionError(f"the app exited with {app.process.returncode}: {app.stderr()}")
    try:
        return app.request("/health", timeout=1)[0] == 200
    except OSError:
        return False


def wait_until(what: str, done):
    deadline = time.monotonic() + WAIT_S
    while time.monotonic() < deadline:
        found = done()
        if found:
            return found
        time.sleep(0.1)
    raise AssertionError(f"timed out: {what}")


@contextlib.contextmanager
def made_project(
    tmp_path: Path, fixture: str, extra: dict | None = None, names: dict | None = None
):
    """A project with the fixture app `fixture`, its keys, and `init` done.
    Each key of `names` in the app text is replaced by its value."""
    assert CLI.is_file(), f"build the CLI first: {CLI}"
    root = tmp_path / fixture
    root.mkdir()
    text = (HERE / "fixtures" / fixture / "main.py").read_text(encoding="utf-8")
    for name, value in (names or {}).items():
        text = text.replace(name, value)
    (root / "main.py").write_text(text, encoding="utf-8")
    (root / "pyproject.toml").write_text(PYPROJECT, encoding="utf-8")
    config = tmp_path / "config"
    env = {key: value for key, value in os.environ.items() if not key.startswith("REPROIT_")}
    # The CLI keeps the private keys in the user config folder.
    env.update(HOME=str(config), XDG_CONFIG_HOME=str(config), APPDATA=str(config))
    env.update(REPROIT_REDACT_KEY=os.urandom(32).hex(), REPROIT_JOURNAL_KEY=os.urandom(32).hex())
    made = Project(root, {**env, **(extra or {})})
    made.cli("init", "--yes", "--dir", str(root))
    try:
        yield made
    finally:
        for app in made.apps:
            if app.process.poll() is None:
                app.process.kill()
                app.process.wait(timeout=WAIT_S)


@pytest.fixture
def project(tmp_path: Path):
    with made_project(tmp_path, "shop") as made:
        yield made


# Postgres ---------------------------------------------------------------------

PG_IMAGE = "postgres:17-alpine"


def _connects(url: str) -> bool:
    import psycopg

    try:
        psycopg.connect(url, connect_timeout=2).close()
    except psycopg.Error:
        return False
    return True


def _docker(*args: str) -> str:
    done = subprocess.run(
        ["docker", *args], capture_output=True, text=True, timeout=300, check=True
    )
    return done.stdout.strip()


@pytest.fixture(scope="session")
def postgres_url():
    """REPROIT_TEST_POSTGRES_URL, or a Postgres 17 in Docker, which the
    session removes. The tests skip only when neither is there."""
    given = os.environ.get("REPROIT_TEST_POSTGRES_URL")
    if given:
        yield given
        return
    if shutil.which("docker") is None:
        pytest.skip("needs REPROIT_TEST_POSTGRES_URL or Docker")
    name = f"reproit-pytest-postgres-{os.getpid()}"
    env = ["-e", "POSTGRES_USER=shop", "-e", "POSTGRES_PASSWORD=pw", "-e", "POSTGRES_DB=shop"]
    _docker("run", "-d", "--rm", "--name", name, *env, "-p", "127.0.0.1::5432", PG_IMAGE)
    try:
        port = _docker("port", name, "5432").splitlines()[0].rsplit(":", 1)[1]
        url = f"postgresql://shop:pw@127.0.0.1:{port}/shop"
        wait_until("Postgres accepts connections", lambda: _connects(url))
        yield url
    finally:
        subprocess.run(["docker", "rm", "-f", name], capture_output=True, timeout=60, check=False)


@pytest.fixture
def database_url(postgres_url: str):
    """A new database for one test, dropped after it."""
    import psycopg

    name = f"t_{os.urandom(6).hex()}"
    with psycopg.connect(postgres_url, autocommit=True) as conn:
        conn.execute(f'CREATE DATABASE "{name}"')
    yield f"{postgres_url.rsplit('/', 1)[0]}/{name}"
    with psycopg.connect(postgres_url, autocommit=True) as conn:
        conn.execute(f'DROP DATABASE "{name}" WITH (FORCE)')


@pytest.fixture
def pg_project(tmp_path: Path, database_url: str):
    """A project with the Postgres fixture app and its own database."""
    with made_project(tmp_path, "psyshop", {"DATABASE_URL": database_url}) as made:
        # The async mode of psycopg needs a selector loop, and on Windows uvicorn
        # picks the proactor loop. A Windows app with psycopg starts the same way.
        made.options = ("--loop", "asyncio:SelectorEventLoop")
        yield made


@pytest.fixture
def make_project(tmp_path: Path):
    """Makes projects of other fixture apps: `make_project(fixture, names)`."""
    stack = contextlib.ExitStack()
    count = 0

    def make(fixture: str, names: dict | None = None) -> Project:
        nonlocal count
        base = tmp_path / f"project-{count}"
        count += 1
        base.mkdir()
        return stack.enter_context(made_project(base, fixture, names=names))

    with stack:
        yield make


@pytest.fixture(scope="session")
def mongo_url():
    """A MongoDB 7 replica set of one node (REPROIT_TEST_MONGODB_URL, or
    Docker), for the PyMongo tests."""
    yield from servers.mongodb()
