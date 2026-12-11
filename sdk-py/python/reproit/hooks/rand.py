"""Randomness. Replaces `os.urandom` (which `uuid.uuid4` and `secrets` use),
and the functions of the `random` module. In replay each draw returns the
recorded bytes.

The `random` functions still draw from the same generator in record mode,
so an app that calls `random.seed` gets the same values as without the SDK.
A `random.Random` that the app makes itself is not hooked.
"""

from __future__ import annotations

import os
import random as _random

from .. import _mode, hook

REAL_URANDOM = os.urandom


def draw(count: int, api: str, live=REAL_URANDOM) -> bytes:
    """`count` random bytes, recorded or replayed. `api` names the caller, so
    `keep` can say which random value a check needs."""
    if count <= 0 or _mode.outside_operation_in_replay() or hook.passthrough():
        return live(count)

    def made():
        value = live(count)
        return value.hex(), value

    def replayed(recorded) -> bytes:
        value = bytes.fromhex(str(recorded))
        if len(value) != count:
            raise hook.Diverged(f"random {api}: the recorded length differs")
        return value

    call = {"kind": "random", "call": {"bytes": count, "api": api}}
    return hook.effect_sync(lambda: call, made, replayed)


def urandom(size: int) -> bytes:
    return draw(size, "os.urandom")


# A double of `random()` is k / 2**53: 53 bits in the top of 8 bytes.
_DOUBLE_SHIFT = 11


class Random(_random.Random):
    """The module generator. `random` and `getrandbits` are the two sources
    that every other function of the module draws from."""

    def random(self) -> float:
        def live(count: int) -> bytes:
            value = int(super(Random, self).random() * 2**53) << _DOUBLE_SHIFT
            return value.to_bytes(count, "little")

        value = int.from_bytes(draw(8, "random.random", live), "little") >> _DOUBLE_SHIFT
        return value / 2**53

    def getrandbits(self, k: int) -> int:
        if k <= 0:
            return super().getrandbits(k)

        def live(count: int) -> bytes:
            return super(Random, self).getrandbits(k).to_bytes(count, "little")

        value = int.from_bytes(draw((k + 7) // 8, "random.getrandbits", live), "little")
        # `keep` stores fresh bytes, which may hold more than k bits.
        return value & ((1 << k) - 1)


def install() -> None:
    os.urandom = urandom
    # SystemRandom, and so `secrets.randbelow`, reads this name at each call.
    _random._urandom = urandom
    old = _random._inst
    hooked = Random()
    hooked.setstate(old.getstate())
    for name in dir(_random):
        value = getattr(_random, name)
        if getattr(value, "__self__", None) is old:
            setattr(_random, name, getattr(hooked, name))
    _random._inst = hooked
