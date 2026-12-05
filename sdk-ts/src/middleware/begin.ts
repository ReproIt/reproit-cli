// The parts of an HTTP operation that the Express and Fastify middleware
// share: the request and response as the record format holds them, and the
// begin record. Without the begin record, a crash during the request leaves
// effects with no operation, so the journal gives no crash capture (trial 12,
// Fastify).

import type { IncomingMessage } from "node:http";

import { deferredBody, type RawBody, rawBody, type RawOutcome } from "../engine.ts";
import { beginOperation, failureFor, journalInput, type OpContext } from "../mode.ts";

/** An HTTP input as the journal stores it. */
export interface HttpInput {
  method: string;
  path: string;
  headers: [string, string][];
  body: RawBody;
}

export function headerPairs(headers: Record<string, unknown>): [string, string][] {
  return Object.entries(headers)
    .filter(([, value]) => value !== undefined)
    .map(([name, value]) => [name.toLowerCase(), Array.isArray(value) ? value.join(", ") : String(value)]);
}

export function httpInput(method: string, path: string, headers: Record<string, unknown>): HttpInput {
  const pairs = headerPairs(headers);
  const contentType = pairs.find(([name]) => name === "content-type")?.[1];
  return { method, path, headers: pairs, body: deferredBody(contentType) };
}

/** The outcome. In record mode the body bytes go to the engine as a buffer;
 * in replay they go back to the dispatcher inline. */
export function httpOutcome(
  context: OpContext,
  response: { statusCode: number; getHeaders(): Record<string, unknown> },
  sent: Buffer,
  inline: boolean,
): RawOutcome {
  const headers = headerPairs(response.getHeaders());
  const contentType = headers.find(([name]) => name === "content-type")?.[1];
  const status = response.statusCode;
  const body = inline ? rawBody(sent, contentType) : deferredBody(contentType);
  return { status, headers, body, error: failureFor(context, status) };
}

/** Watches the request stream: every chunk the HTTP parser pushes. */
export function watchBody(request: IncomingMessage): Buffer[] {
  const chunks: Buffer[] = [];
  const push = request.push.bind(request);
  request.push = ((chunk: unknown, encoding?: BufferEncoding) => {
    if (chunk !== null && chunk !== undefined) chunks.push(Buffer.from(chunk as Uint8Array));
    return push(chunk, encoding);
  }) as typeof request.push;
  return chunks;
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
