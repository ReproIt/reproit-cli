// The begin record of an HTTP request, shared by the Express and Fastify
// middleware. Without it, a crash during the request leaves effects with no
// operation, so the journal gives no crash capture (trial 12, Fastify).

import type { RawBody } from "../engine.ts";
import { beginOperation, journalInput, type OpContext } from "../mode.ts";

/** An HTTP input as the journal stores it. */
export interface HttpInput {
  method: string;
  path: string;
  headers: [string, string][];
  body: RawBody;
}

/** Journals the request when it arrives, and again with its body once the
 * body is read, so a crash in the handler keeps the input. `received` fills
 * with the body chunks as the server reads them. The second record has no
 * headers: the journal reader keeps those of the first, and redacting them
 * twice cost about 10 us per request (decision 209). */
export function journalBegin(
  context: OpContext,
  input: HttpInput,
  request: { once(event: "end", listener: () => void): unknown },
  received: Buffer[],
): void {
  beginOperation(context, { kind: "http", input: { ...input, body: { ...input.body, raw: "" } } });
  request.once("end", () => {
    if (received.length === 0) return;
    const body = { ...input.body, raw: Buffer.concat(received).toString("base64") };
    journalInput(context, { kind: "http", input: { ...input, headers: [], body } });
  });
}
