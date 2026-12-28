# `reproit` puts this on PYTHONPATH for a replay. A read of `.env` or `.env.*` returns the replay
# values for the variables that replay controls, so that a loader cannot set a live server.
import builtins
import importlib.machinery
import importlib.util
import io
import json
import os
import re
import sys

# The start of an assignment, then its value. A quoted value can span lines, and a match takes
# it whole, so a line inside it is not read as an assignment.
_ASSIGNMENT = re.compile(
    rb"^((?:\xef\xbb\xbf)?[ \t]*(?:export[ \t]+)?(?:'([^'\r\n]*)'|([\w.-]+))[ \t]*"
    rb"(?:=|:(?=[ \t]))[ \t]*)"
    rb"""("(?:\\[\s\S]|[^"\\])*"|'(?:\\[\s\S]|[^'\\])*'|`(?:\\[\s\S]|[^`\\])*`|[^\r\n]*)""",
    re.MULTILINE,
)


# An object, not a function: a function that a class holds would take the instance as `file`.
class _Open:
    def __init__(self, real, values):
        self.real = real
        self.values = values

    def replace(self, found):
        value = self.values.get((found[2] or found[3]).decode("utf-8", "replace"))
        if value is None:
            return found[0]
        value = value.replace("\\", "\\\\").replace("'", "\\'")
        return found[1] + f"'{value}'".encode()

    def __call__(
        self,
        file,
        mode="r",
        buffering=-1,
        encoding=None,
        errors=None,
        newline=None,
        closefd=True,
        opener=None,
    ):
        if not isinstance(file, int) and set(mode) <= set("rbt"):
            name = os.path.basename(os.fsdecode(file))
            if name == ".env" or name.startswith(".env."):
                with self.real(file, "rb", opener=opener) as source:
                    data = io.BytesIO(_ASSIGNMENT.sub(self.replace, source.read()))
                data.name = file
                if "b" in mode:
                    return data
                return io.TextIOWrapper(data, encoding, errors, newline)
        return self.real(file, mode, buffering, encoding, errors, newline, closefd, opener)


def _run_the_next_sitecustomize():
    """Python imports only the first `sitecustomize`, which is this one."""
    here = os.path.dirname(os.path.abspath(__file__))
    paths = [path for path in sys.path if os.path.abspath(path or ".") != here]
    spec = importlib.machinery.PathFinder.find_spec("sitecustomize", paths)
    if spec is None or spec.loader is None:
        return
    module = importlib.util.module_from_spec(spec)
    sys.modules["sitecustomize"] = module
    spec.loader.exec_module(module)


builtins.open = io.open = _Open(io.open, json.loads(os.environ.get("REPROIT_ENV_GUARD") or "{}"))
_run_the_next_sitecustomize()
