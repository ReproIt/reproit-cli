"""The Repro It SDK for Python.

Flow: `import reproit.register` (or `python -m reproit.serve MODULE:APP`)
chooses the mode and installs the hooks: the clock, timers, randomness, the
environment, and logs. A driver adapter in `reproit.drivers` installs when
the app loads its library, through `reproit.hook`. The ASGI middleware
turns each request into an operation. In record mode uvicorn serves, and in
replay mode `reproit.serve` runs the recorded operations that the CLI sends.

Importing this package starts nothing.
"""

from ._mode import SDK_VERSION as __version__  # noqa: N811
from ._mode import capturing, fail, mode
from .asgi import Middleware

__all__ = ["Middleware", "__version__", "capturing", "fail", "mode"]
