// The call shapes the SDK sends for a success must equal the engine's
// `Call::shape`. The cases are the ones in crates/record/src/effect.rs.
import assert from "node:assert/strict";
import { test } from "node:test";

import { callShape, pathShapes } from "../src/buffer.ts";

void test("a shape drops values, as Call::shape does", () => {
  const query = (id: number): string => callShape("database", { sql: "SELECT *\n FROM todos WHERE id = $1", params: [id] });
  assert.equal(query(1), query(2));
  assert.equal(query(1), "database SELECT * FROM todos WHERE id = $1");
  const get = (url: string): string => callShape("http", { method: "get", url, headers: [], body: { encoding: "empty" } });
  const shape = get("http://s3.test/b/todos/12/a1b2?x=1");
  assert.equal(shape, "http GET http://s3.test/b/todos/*/*");
  assert.equal(get("http://s3.test/b/todos/7/c3"), shape);
  assert.equal(callShape("cache", { command: "get", args: ["session:1"] }), "cache GET");
});

void test("the other kinds follow Call::shape", () => {
  assert.equal(callShape("http", { method: "put", url: "http://s3.test:9000/b/k#frag" }), "http PUT http://s3.test:9000/b/k");
  assert.equal(callShape("http", { method: "GET", url: "/todos/42" }), "http GET /todos/*");
  assert.equal(callShape("http", { method: "GET", url: "http://s3.test" }), "http GET http://s3.test");
  assert.equal(callShape("database", { sql: "  SELECT\t1\u00a0 " }), "database SELECT 1");
  assert.equal(callShape("env", { name: "DATABASE_URL" }), "env DATABASE_URL");
  assert.equal(callShape("crypto", { op: "jwt_verify", input_digest: "a", key_digest: "b" }), "crypto jwt_verify");
  assert.equal(callShape("clock", { source: "wall" }), "clock");
  assert.equal(callShape("timer", { delay_ms: 5 }), "timer");
});

void test("the path of an operation is one shape per line", () => {
  const effects = [
    { kind: "clock", call: { source: "wall" }, result: { ok: 1 } },
    { kind: "database", call: { sql: "SELECT 1", params: [] }, result: { ok: null } },
  ];
  assert.equal(pathShapes(effects), "clock\ndatabase SELECT 1");
  assert.equal(pathShapes([]), "");
});
