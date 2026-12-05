// A fetch with a string or byte body is recorded without a `Request`, which
// costs CPU on every call. Its call must equal the one a `Request` gives, or
// replay of older captures would not match. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { test } from "node:test";

import { captureBody, native } from "../src/engine.ts";
import { fetchCall } from "../src/hooks/http.ts";

void test("an empty body is the engine's empty body, with no call into the addon", () => {
  for (const type of [undefined, "application/json"]) {
    assert.deepEqual(captureBody(new Uint8Array(0), type), JSON.parse(native.captureBody(Buffer.alloc(0), type ?? null)));
  }
});

void test("a plain fetch call is normalized as a Request normalizes it", async () => {
  const cases: [string | URL, RequestInit | undefined][] = [
    ["HTTP://Pay.Example.TEST:80/a b?x=1#frag", { method: "patch", headers: { "X-Api-Key": "k", Accept: "a" }, body: "hi" }],
    ["http://pay.test/text", { method: "POST", body: "no type", headers: [["X-Two", "1"], ["x-two", "2"]] }],
    [new URL("http://pay.test/p"), { method: "POST", headers: { "content-type": "application/json" }, body: new TextEncoder().encode("{}") }],
    ["http://pay.test/", undefined],
    // The plain-object path: case, HTTP whitespace, a name twice, no type.
    ["http://pay.test/w", { method: "POST", headers: { Zeta: " \t z \r", "X-A": "a b ", Alpha: "1" }, body: "t" }],
    ["http://pay.test/dup", { method: "POST", headers: { "X-Dup": "1", "x-dup": "2" }, body: "d" }],
    ["http://pay.test/none", { method: "POST", headers: {}, body: "n" }],
    ["http://pay.test/headers", { headers: new Headers({ B: "2", a: "1" }) }],
  ];
  for (const [input, init] of cases) {
    const request = new Request(input, init);
    const { call } = await fetchCall(input, init);
    const body = await request.clone().arrayBuffer();
    const { call: expected } = await fetchCall(request.url, { method: request.method, headers: request.headers, body });
    assert.equal(call.call.url, request.url);
    assert.equal(call.call.method, request.method.toUpperCase());
    assert.deepEqual(call.call.headers, [...request.headers]);
    assert.deepEqual(call.call.body, expected.call.body);
  }
});
