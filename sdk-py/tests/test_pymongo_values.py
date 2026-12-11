"""The value form of the PyMongo adapter: each BSON type comes back with the
same bytes, and a masked value gives the mask (see the Node.js tests of
the same form)."""

from __future__ import annotations

import json
import uuid
from datetime import datetime, timezone

import pytest

bson = pytest.importorskip("bson")
pymongo = pytest.importorskip("pymongo")

from reproit.drivers import pymongo as adapter  # noqa: E402 - after the skip

adapter._set_lib(adapter._parts())


def _document() -> dict:
    return {
        "zebra": 1,
        "id": bson.ObjectId("65a1b2c3d4e5f6a7b8c9d0e1"),
        "when": datetime(2024, 1, 2, 3, 4, 5, 6000, tzinfo=timezone.utc),
        "early": datetime(1969, 12, 31, tzinfo=timezone.utc),
        "late": bson.DatetimeMS(253_402_300_800_000),
        "amount": bson.Decimal128("19.990"),
        "big": bson.Int64(9007199254740993),
        "bytes": b"bytes",
        "uuid": bson.Binary(uuid.uuid4().bytes, 4),
        "ts": bson.Timestamp(1_700_000_000, 3),
        "pattern": bson.Regex("ab+c", "i"),
        "int": -7,
        "whole": 3.0,
        "zero": -0.0,
        "nan": float("nan"),
        "half": 0.5,
        "max": bson.MaxKey(),
        "code": bson.Code("x", {"y": 1}),
        "ref": bson.DBRef("orders", 5),
        "nothing": None,
        "list": [1, "two", {"b": 2, "a": 1}],
        "\U0001f600": "emoji key",
    }


def test_each_bson_type_comes_back_with_the_same_bytes():
    raw = bson.encode(_document())
    form = adapter.to_json(bson.decode(raw, adapter._Lib.lossless))
    text = json.dumps(form)
    assert '"when": {"$date": "2024-01-02T03:04:05.006Z"}' in text
    assert '"int": -7,' in text and '"half": 0.5' in text
    assert form["list"][2]["$keys"] == ["b", "a"]
    assert bson.encode(adapter.from_json(json.loads(text))) == raw


def test_a_masked_cursor_id_is_a_long_that_does_not_end_the_cursor():
    mask = "redacted-0123456789abcdef0123456789abcdef"
    found = adapter.from_json({"$numberLong": mask})
    assert isinstance(found, bson.Int64) and found != 0
    assert adapter.from_json({"$date": mask}) == mask


def test_the_call_leaves_out_the_fields_of_the_session_and_the_cluster():
    from pymongo import message

    command = {
        "find": "orders",
        "filter": {"customer": "ann"},
        "lsid": {"id": bson.Binary(uuid.uuid4().bytes, 4)},
        "txnNumber": bson.Int64(3),
        "$clusterTime": {"clusterTime": bson.Timestamp(1, 1)},
        "readConcern": {"afterClusterTime": bson.Timestamp(1, 1)},
    }
    _, request, *_ = message._op_msg(0, command, "shop", None, bson.codec_options.CodecOptions())
    call = adapter.statement(request)
    assert call["call"]["sql"] == '{"collection":"orders","db":"shop","op":"find"}'
    params = {"find": "orders", "filter": {"customer": "ann"}, "$keys": ["find", "filter"]}
    assert call["call"]["params"] == [params]
