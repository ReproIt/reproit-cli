"""Logs, through the `logging` module, which every logger of the standard
library and uvicorn uses.

- An error-level record from the app's own code inside an operation fails
  the operation (see "Capture"). A library that logs an error it handles
  does not count. `[capture] error_logs = false` turns this off.
- Each record is masked before a handler formats it (decision 257): its
  message with its arguments, and the text of its exception. The masks are
  those of the captures. `[redact] app_logs = "raw"` turns this off.
"""

from __future__ import annotations

import logging

from .. import _mode

_RULES = {"notes": False, "masks": False}
_REAL_HANDLE = logging.Logger.handle


def _note(record: logging.LogRecord) -> None:
    operation = _mode.current()
    if operation is None or operation.logged is not None:
        return
    if not _mode.is_app_file(record.pathname):
        return
    place = _mode.place_at(record.pathname, record.lineno, record.funcName)
    message = record.getMessage()
    operation.logged = _mode.identity("error_log", place, operation.name, message)


def _mask(record: logging.LogRecord) -> None:
    engine = _mode.engine()
    masked = engine.mask_log(record.getMessage())
    if masked is not None:
        record.msg, record.args = masked, None
    if record.exc_info and not record.exc_text:
        record.exc_text = logging.Formatter().formatException(record.exc_info)
    if record.exc_text:
        text = engine.mask_log(record.exc_text)
        if text is not None:
            record.exc_text = text


def handle(self: logging.Logger, record: logging.LogRecord):
    if _RULES["notes"] and record.levelno >= logging.ERROR:
        _mode.guarded(lambda: _note(record))
    if _RULES["masks"]:
        # A fault writes the line as it is.
        _mode.guarded(lambda: _mask(record))
    return _REAL_HANDLE(self, record)


def install(notes: bool, masks: bool) -> None:
    _RULES["notes"], _RULES["masks"] = notes, masks
    logging.Logger.handle = handle
