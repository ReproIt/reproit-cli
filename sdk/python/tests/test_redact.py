"""The redactor on the cases of crates/capsule/tests/redaction.rs."""

import json
import re
import time
from importlib import resources
from pathlib import Path
from typing import Any

from reproit._redact import Redactor, mask

CAPSULE = Path(__file__).parents[3] / "crates/capsule"
CASES = json.loads((CAPSULE / "tests/redaction_cases.json").read_text(encoding="utf-8"))
# The third item of a case is the result of Cloud.
SECRETS = json.loads((CAPSULE / "tests/secret_cases.json").read_text(encoding="utf-8"))


def norm(text: str) -> str:
    return re.sub(r"tok_[0-9a-f]{16}", "tok_*", text)


def typed(content_type: str) -> list[list[str]]:
    return [["Content-Type", content_type]]


def capture(target: str, headers: list[list[str]], body: str) -> dict[str, Any]:
    request = {"method": "POST", "target": target, "headers": headers, "body": {"text": body}}
    return {
        "request": request,
        "outcome": {"status": 500, "error": None},
        "effects": [],
        "boot": [],
        "support": [],
        "ticks": {"auth": []},
    }


def http_effect(call: list[list[str]], sent: str, reply: list[list[str]], got: str) -> Any:
    request = {"method": "POST", "url": "http://rpc/S/M", "headers": call, "body": {"text": sent}}
    response = {"status": 200, "headers": reply, "body": {"text": got}}
    return {"call": {"http": request}, "reply": {"http": response}}


def test_quoted_json_and_escaped_secrets_leave_free_text() -> None:
    for text, want in CASES["text"]:
        assert mask(text) == want, text


def test_vendor_tokens_leave_free_text() -> None:
    # A `~` cuts each fake token, so that no whole key shape is in the file.
    for cut, masked in CASES["vendor"]:
        text, want = cut.replace("~", ""), masked.replace("~", "")
        assert mask(text) == want, cut
        failed = capture("/", [], text)
        Redactor().redact(failed)
        assert norm(failed["request"]["body"]["text"]) == want.replace("[REDACTED]", "tok_*"), cut


def test_the_shared_secret_corpus_is_masked_as_in_rust() -> None:
    for cut, masked, *_cloud in SECRETS:
        assert mask(cut.replace("~", "")) == masked.replace("~", ""), cut


def test_a_dotless_or_dotted_i_is_no_letter_of_a_rule_name() -> None:
    # Rust ignores case without these two, so the text stays there too.
    for text in ("?s\u0131g=abc", "Bearer \u0130", "Bearer \u0131"):
        assert mask(text) == text, ascii(text)


def test_the_rule_file_is_a_copy_of_the_canonical_one() -> None:
    copy = resources.files("reproit").joinpath("patterns.json").read_bytes()
    assert copy == (CAPSULE / "src/redact/patterns.json").read_bytes()


def test_a_quoted_secret_leaves_the_error_message() -> None:
    message = """login failed: password='s3cret pw' {"token": "s3cret-token"}"""
    failed = capture("/", [], "")
    failed["outcome"]["error"] = {"kind": "E", "message": message, "frame": None}
    Redactor().redact(failed)
    assert "s3cret" not in failed["outcome"]["error"]["message"]


def test_a_short_secret_leaves_the_error_message_and_the_reason() -> None:
    for body, message, want in CASES["short"]:
        failed = capture("/", [], body)
        failed["outcome"]["error"] = {"kind": "E", "message": message, "frame": None}
        failed["outcome"]["capture_reason"] = message
        Redactor().redact(failed)
        outcome = failed["outcome"]
        assert (outcome["error"]["message"], outcome["capture_reason"]) == (want, want), body


def test_form_bodies_and_queries_are_masked_by_field_name() -> None:
    for text, want in CASES["form"]:
        form = typed("application/x-www-form-urlencoded; charset=utf-8")
        target = "/" if text.startswith("{") else f"/cb?{text}"
        failed = capture(target, form, text)
        failed["effects"] = [http_effect([], "", form, text)]
        Redactor().redact(failed)
        assert norm(failed["request"]["body"]["text"]) == want, text
        assert norm(failed["effects"][0]["reply"]["http"]["body"]["text"]) == want, text
        if target != "/":
            assert norm(failed["request"]["target"]) == f"/cb?{want}", text


def test_a_form_secret_has_one_placeholder_encoded_and_decoded() -> None:
    failed = capture("/", typed("application/x-www-form-urlencoded"), "password=p%40ss+word-1")
    args = [{"text": "SET"}, {"text": "p@ss word-1"}, {"text": "p%40ss+word-1"}]
    reply = {"redis": {"wire": {"text": ""}}}
    failed["effects"] = [{"call": {"redis": {"args": args}}, "reply": reply}]
    Redactor().redact(failed)
    token = failed["request"]["body"]["text"].removeprefix("password=")
    assert re.fullmatch(r"tok_[0-9a-f]{16}", token)
    assert [a["text"] for a in args[1:]] == [token, token]


def test_an_echo_of_a_secret_has_a_placeholder_in_each_encoding() -> None:
    for body, echo in CASES["echo"]:
        failed = capture("/", [], body)
        args = [{"text": "GET"}, {"text": echo}]
        reply = {"redis": {"wire": {"text": ""}}}
        failed["effects"] = [{"call": {"redis": {"args": args}}, "reply": reply}]
        Redactor().redact(failed)
        assert norm(args[1]["text"]) == "tok_*", f"{body}: {echo}"


def test_json_in_a_string_is_the_same_in_the_body_and_in_a_call() -> None:
    """The app can store a queue message as it is, so the recorded call must hold the same bytes."""
    for case in CASES["inner"]:
        inner, want, secret = (text.replace("~", "") for text in case)
        body = json.dumps({"Records": [{"body": inner}]})
        for is_job in (False, True):
            failed = capture("/", [], "" if is_job else body)
            if is_job:
                failed["job"] = {"name": "j", "payload": {"text": body}}
            step = {"sql": "INSERT INTO q VALUES ($1)", "params": [{"text": inner}]}
            call = {"postgres": {"steps": [{**step, "execute": True}]}}
            failed["effects"] = [{"call": call, "reply": {"postgres": {"wire": {"text": ""}}}}]
            failed["outcome"]["error"] = {"kind": "E", "message": f"bad: {secret}", "frame": None}
            Redactor().redact(failed)
            sent = failed["job"]["payload"] if is_job else failed["request"]["body"]
            given = json.loads(sent["text"])["Records"][0]["body"]
            [param] = call["postgres"]["steps"][0]["params"]
            assert param["text"] == given, inner
            # In a job, the numbers and lists of a message are replaced too.
            assert secret not in given if is_job else norm(given) == want, inner
            assert secret not in failed["outcome"]["error"]["message"], inner


def test_grpc_and_protobuf_bodies_stay_exact_and_their_headers_do_not() -> None:
    body = "\0\0\0\0\x22sk-abcdefgh1234 password='p4ss-w0rd'"
    secret = "header-secret-123456"
    for content_type in CASES["opaque_types"]:
        head = [*typed(content_type), ["authorization", f"Bearer {secret}"]]
        headers = [[list(h) for h in head] for _ in range(3)]
        failed = capture("/S/M", headers[0], body)
        failed["effects"] = [http_effect(headers[1], body + secret, headers[2], body)]
        Redactor().redact(failed)
        [effect] = failed["effects"]
        call, reply = effect["call"]["http"], effect["reply"]["http"]
        bodies = [failed["request"]["body"], call["body"], reply["body"]]
        assert [b["text"] for b in bodies] == [body, body + secret, body], content_type
        assert all(h[1][1].startswith("Bearer tok_") for h in headers), content_type
    for content_type in CASES["rewritten_types"]:
        failed = capture("/", typed(content_type), body)
        Redactor().redact(failed)
        assert failed["request"]["body"]["text"] != body, content_type


def test_a_secret_counts_its_utf8_bytes_not_its_characters() -> None:
    # 6 characters and 12 bytes, alone and among more secrets than one search each handles.
    for others in (0, 40):
        items = [{"token": f"token-value-{n}"} for n in range(others)]
        failed = capture("/", [], json.dumps([*items, {"password": "пароль"}]))
        failed["outcome"]["error"] = {"kind": "E", "message": "wrong: пароль!", "frame": None}
        Redactor().redact(failed)
        assert re.fullmatch(r"wrong: tok_[0-9a-f]{16}!", failed["outcome"]["error"]["message"])


def test_adversarial_input_is_redacted_in_linear_time() -> None:
    pem = "-----BEGIN PRIVATE KEY-----"  # private-scan: allow (fake test fixture)
    units = ["-eyJ", pem, "-----BEGIN ", '"', "'", "\\", "password=", 'password="', "a:\\\\\\",
             "token: '\\", "-sk-", " cookie:", "ghp_", "xoxb-", "AIza", "glpat-", "glpat-.",
             "npm_", "whsec_", "sk-a-", "%0A", "bearer ", "://", "\x1b[", "cookie:",
             "?x-amz-"]  # fmt: skip
    for unit, size in [("-eyJ", 1 << 18), *((unit, 1 << 20) for unit in units)]:
        text = unit * (size // len(unit))
        start = time.monotonic()
        mask(text)
        Redactor().redact(capture("/", [], text))
        took = time.monotonic() - start
        assert took < 1.0, f"{unit} x {size}: {took}"


def test_a_token_count_stays_a_number_unless_a_configured_field_names_it() -> None:
    sent = {"token_count": 3, "max_tokens": 100, "token": True, "otp_token": 482913}
    for fields, kept in ((), ["token_count", "max_tokens"]), (["token_count"], ["max_tokens"]):
        failed = capture("/", [], json.dumps(sent))
        Redactor(fields=fields).redact(failed)
        got = json.loads(failed["request"]["body"]["text"])
        assert [name for name in sent if got[name] == sent[name]] == kept


def test_numbers_that_count_tokens_stay_and_one_time_codes_do_not() -> None:
    sent = (
        '{"access_token":"a-b-c","max_tokens":100,"password":123456,"token":482913,'
        '"token_count":3,"token_version":1.5}'
    )
    failed = capture("/", typed("application/x-www-form-urlencoded"), sent)
    Redactor().redact(failed)
    assert norm(failed["request"]["body"]["text"]) == (
        '{"access_token":"tok_*","max_tokens":100,"password":"tok_*","token":"tok_*",'
        '"token_count":3,"token_version":1.5}'
    )


def test_a_claim_keeps_a_value_that_only_its_name_marks() -> None:
    for body, claim, secret, want in CASES["claims"]:
        failed = capture("/", typed("application/json"), body)
        failed["ticks"]["auth"] = [json.loads(claim)]
        arg = {"text": secret}
        call, reply = {"redis": {"args": [arg]}}, {"redis": {"wire": {"text": ""}}}
        failed["effects"].append({"call": call, "reply": reply})
        Redactor().redact(failed)
        assert norm(json.dumps(failed["ticks"]["auth"][0])) == json.dumps(json.loads(want)), claim
        assert norm(failed["effects"][0]["call"]["redis"]["args"][0]["text"]) == "tok_*", claim


def test_a_field_that_the_user_configured_is_replaced_in_the_claims() -> None:
    failed = capture("/", [], "")
    failed["ticks"]["auth"] = [{"tenantCode": "acme-tenant-77"}]
    Redactor(fields=["tenantCode"]).redact(failed)
    assert norm(json.dumps(failed["ticks"]["auth"])) == '[{"tenantCode": "tok_*"}]'
