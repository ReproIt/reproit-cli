// An event stream can run for hours. The Express middleware must not keep
// its bytes, or a record-mode app grows without bound.
import assert from "node:assert/strict";
import { createServer, type ServerResponse } from "node:http";
import { test } from "node:test";

import { watchResponse } from "../src/middleware/express.ts";

async function sent(contentType: string): Promise<Buffer[]> {
  let kept: Buffer[] = [];
  const server = createServer((_request, response: ServerResponse) => {
    kept = watchResponse(response);
    response.setHeader("content-type", contentType);
    for (let event = 0; event < 100; event += 1) response.write(`data: ${event}\n\n`);
    response.end("data: end\n\n");
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  const port = typeof address === "object" && address ? address.port : 0;
  await (await fetch(`http://127.0.0.1:${port}/`)).text();
  await new Promise((resolve) => server.close(resolve));
  return kept;
}

void test("an event stream keeps no bytes, any other response keeps them all", async () => {
  assert.equal((await sent("Text/Event-Stream; charset=utf-8")).length, 0);
  const plain = Buffer.concat(await sent("text/plain"));
  assert.ok(plain.toString().startsWith("data: 0\n\ndata: 1"));
  assert.ok(plain.toString().endsWith("data: end\n\n"));
});
