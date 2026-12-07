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

const watched = new WeakMap<IncomingMessage, Buffer[]>();

/** Watches the request stream: every chunk the HTTP parser pushes. Record
 * mode starts it as each request arrives (`serve.ts`), so a body parser
 * before the middleware cannot hide the body (decision 264). */
export function watchBody(request: IncomingMessage): Buffer[] {
  const known = watched.get(request);
  if (known) return known;
  const chunks: Buffer[] = [];
  watched.set(request, chunks);
  const push = request.push.bind(request);
  request.push = ((chunk: unknown, encoding?: BufferEncoding) => {
    if (chunk !== null && chunk !== undefined && watched.has(request)) chunks.push(Buffer.from(chunk as Uint8Array));
    return push(chunk, encoding);
  }) as typeof request.push;
  return chunks;
}

/** Keeps no more of the body of a request that is not recorded. */
export function unwatchBody(request: IncomingMessage): void {
  watched.get(request)?.splice(0);
  watched.delete(request);
}

/** Why a capture is incomplete: an HTTP server that `serve.ts` does not
 * watch (such as `https`), and a body parser before the middleware. */
export const READ_EARLY =
  "a body parser read the request body before app.use(reproit.express()), so the capture has no request body";

let warnedRead = false;

/** True when the body was read before the middleware saw the request, and
 * nothing watched it. Warns once with the fix. */
export function readTooEarly(request: IncomingMessage): boolean {
  const { "content-length": length, "transfer-encoding": chunked } = request.headers;
  if (watched.has(request) || !request.readableEnded || ((length ?? "0") === "0" && !chunked)) return false;
  if (!warnedRead) process.stderr.write(`reproit: warning: ${READ_EARLY}. Put it before express.json() and the other body parsers.\n`);
  warnedRead = true;
  return true;
}

/** Journals the request when it arrives, and again with its body once the
 * body is read, so a crash in the handler keeps the input. `received` fills
 * with the body chunks as the server reads them. The second record has no
 * headers: the journal reader keeps those of the first, and redacting them
 * twice cost about 10 us per request (decision 209). */
export function journalBegin(context: OpContext, input: HttpInput, request: IncomingMessage, received: Buffer[]): void {
  beginOperation(context, { kind: "http", input: { ...input, body: { ...input.body, raw: "" } } });
  const withBody = (): void => {
    if (received.length === 0) return;
    const body = { ...input.body, raw: Buffer.concat(received).toString("base64") };
    journalInput(context, { kind: "http", input: { ...input, headers: [], body } });
  };
  // A body parser before the middleware has read the whole body already.
  if (request.readableEnded) withBody();
  else request.once("end", withBody);
}
