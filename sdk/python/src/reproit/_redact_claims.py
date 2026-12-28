"""The claims that `verify_auth` returned. The app compares them, and a name such as
`authTokenType` does not say that its value is a secret."""

from __future__ import annotations

import copy
from typing import TYPE_CHECKING, Any

from ._redact_text import FIELDS, strings

if TYPE_CHECKING:
    from ._redact import Redactor


def claims(redactor: Redactor, auth: list[Any]) -> None:
    """A value under a blocked name stays in the claims. It still leaves every other part of the
    capture and every output. A secret pattern, and a field that the user configured, are replaced
    in the claims too."""
    redactor._blocked(auth, redactor._fields[len(FIELDS) :])
    auth[:] = strings(auth, redactor._free)
    if redactor._collecting:
        redactor._blocked(copy.deepcopy(auth))
