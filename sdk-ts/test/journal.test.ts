import assert from "node:assert/strict";
import { test } from "node:test";

import { JournalWriter } from "../src/journal.ts";

// A small journal: 32-byte header, 32-byte startup area, two 24-byte halves.
const layout = { state_at: 8, active_at: 12, lossy_at: 16, header_bytes: 32, startup_bytes: 32, ring_at: 64, half_bytes: 24, clean: 1 };

void test("the journal writer follows the engine layout", () => {
  const memory = Buffer.alloc(112, 0xff);
  const writer = new JournalWriter(memory, layout);
  writer.append('"é"');
  // The JSON, then its byte length, then a zero length after it.
  assert.equal(memory.readUInt32LE(32), 4);
  assert.equal(memory.subarray(36, 40).toString(), '"é"');
  assert.equal(memory.readUInt32LE(40), 0);
  writer.endStartup();
  assert.equal(memory.readUInt32LE(layout.active_at), 0);
  writer.append("[1,2,3,4,5,6,7,8]");
  assert.equal(memory.readUInt32LE(64), 17);
  // The next record does not fit in half 0, so half 1 starts.
  writer.append("[1,2]");
  assert.equal(memory.readUInt32LE(layout.active_at), 1);
  assert.equal(memory.readUInt32LE(88), 5);
  assert.equal(memory.readUInt32LE(layout.lossy_at), 0xffffffff);
  // A record larger than a half is dropped, and the journal is lossy.
  writer.append("x".repeat(40));
  assert.equal(memory.readUInt32LE(layout.lossy_at), 1);
  writer.markClean();
  assert.equal(memory.readUInt32LE(layout.state_at), 1);
});
