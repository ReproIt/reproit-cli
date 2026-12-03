// Fastify: the plugin that turns each request into an `http` operation.
// Register it first: `app.register(reproit.fastify)`. It applies to every
// route, like a plugin wrapped with fastify-plugin.

import type { IncomingMessage, ServerResponse } from "node:http";

import { deferredBody, rawBody, type RawBody, type RawOutcome } from "../engine.ts";
import {
  beginOperation,
  beginUnsampled,
  currentMode,
  endUnsampled,
  failureFor,
  finishOperation,
  journalInput,
  newContext,
  nextHttpId,
  noteError,
  type OpContext,
  operations,
  sampleRequest,
} from "../mode.ts";
import { NAME_HEADER, OPERATION_HEADER, reportOutcome } from "../serve.ts";

interface FastifyRequest {
  raw: IncomingMessage;
  method: string;
  url: string;
  headers: Record<string, unknown>;
  is404?: boolean;
  routeOptions?: { url?: string };
}

interface FastifyReply {
  raw: ServerResponse;
  statusCode: number;
  getHeaders(): Record<string, unknown>;
}

type Done = (error?: Error | null, value?: unknown) => void;

interface FastifyInstance {
  addHook(name: string, hook: (...args: never[]) => void): void;
}

interface HttpInput {
  method: string;
  path: string;
  headers: [string, string][];
  body: RawBody;
}

interface State {
  context: OpContext;
  /** Record mode: the input as the begin record holds it. Headers are read
   * once, for the journal and for the finished operation. */
  begun: HttpInput | null;
  received: Buffer[];
  sent: Buffer;
}

const states = new WeakMap<object, State>();

function pairs(headers: Record<string, unknown>): [string, string][] {
  return Object.entries(headers)
    .filter(([, value]) => value !== undefined)
    .map(([name, value]) => [name.toLowerCase(), Array.isArray(value) ? value.join(", ") : String(value)]);
}

function payloadBytes(payload: unknown): Buffer {
  if (typeof payload === "string") return Buffer.from(payload);
  if (payload instanceof Uint8Array) return Buffer.from(payload);
  return Buffer.alloc(0);
}

function input(request: FastifyRequest): HttpInput {
  const headers = pairs(request.headers);
  const contentType = headers.find(([name]) => name === "content-type")?.[1];
  return { method: request.method, path: request.url, headers, body: deferredBody(contentType) };
}

function outcomeOf(state: State, reply: FastifyReply): RawOutcome {
  const headers = pairs(reply.getHeaders());
  const contentType = headers.find(([name]) => name === "content-type")?.[1];
  const status = reply.statusCode;
  const { context } = state;
  const error = failureFor(context, status);
  // Record mode sends the bytes as a buffer; replay sends them back inline.
  const body = currentMode() === "replay" ? rawBody(state.sent, contentType) : deferredBody(contentType);
  return { status, headers, body, error };
}

function onRequest(request: FastifyRequest, _reply: FastifyReply, done: Done): void {
  const mode = currentMode();
  if (mode === "off") return done();
  const replayed = mode === "replay" ? request.headers[OPERATION_HEADER] : undefined;
  const id = typeof replayed === "string" ? replayed : nextHttpId();
  const recordedName = request.headers[NAME_HEADER];
  const name = typeof recordedName === "string" ? recordedName : `${request.method} ${request.routeOptions?.url ?? request.url}`;
  // Fastify knows the route before this hook, so the sample decides on it.
  const sampled = sampleRequest(name);
  const context = newContext(id, name, null, sampled);
  const received: Buffer[] = [];
  if (!sampled) beginUnsampled(context, request.method);
  let begun: HttpInput | null = null;
  if (mode === "record" && sampled) {
    const push = request.raw.push.bind(request.raw);
    request.raw.push = ((chunk: unknown, encoding?: BufferEncoding) => {
      if (chunk !== null && chunk !== undefined) received.push(Buffer.from(chunk as Uint8Array));
      return push(chunk, encoding);
    }) as typeof request.raw.push;
    // Journaled when the request arrives, so a crash in a later hook or the
    // handler gives a capture, as in Express. The body follows when read.
    begun = input(request);
    beginOperation(context, { kind: "http", input: { ...begun, body: { ...begun.body, raw: "" } } });
  }
  states.set(request, { context, begun, received, sent: Buffer.alloc(0) });
  // The rest of this request's lifecycle runs in the operation.
  operations.enterWith(context);
  done();
}

/** Record mode: Fastify has read the body before validation, so the
 * journal gets the input again with its body, before the handler runs. */
function preValidation(request: FastifyRequest, _reply: FastifyReply, done: Done): void {
  const state = states.get(request);
  if (state?.begun && state.received.length > 0) {
    const body = { ...state.begun.body, raw: Buffer.concat(state.received).toString("base64") };
    journalInput(state.context, { kind: "http", input: { ...state.begun, body } });
  }
  done();
}

function onSend(request: FastifyRequest, _reply: FastifyReply, payload: unknown, done: Done): void {
  const state = states.get(request);
  if (state?.context.sampled) state.sent = payloadBytes(payload);
  done(null, payload);
}

function onError(request: FastifyRequest, _reply: FastifyReply, error: Error, done: Done): void {
  const state = states.get(request);
  if (state) noteError(state.context, error);
  done();
}

function onResponse(request: FastifyRequest, reply: FastifyReply, done: Done): void {
  const state = states.get(request);
  if (!state) return done();
  const { context } = state;
  if (!context.sampled) {
    const status = reply.statusCode;
    endUnsampled(context, status, failureFor(context, status), () => {
      const requestId = request.headers["x-request-id"];
      return { method: request.method, path: request.url, request_id: typeof requestId === "string" ? requestId : null };
    });
    return done();
  }
  context.handled = request.is404 !== true;
  const outcome = outcomeOf(state, reply);
  if (currentMode() === "replay") {
    reportOutcome(context.id, outcome, context.handled);
  } else {
    const finished = { kind: "http", input: state.begun ?? input(request) };
    finishOperation(context, finished, outcome, Buffer.concat(state.received), state.sent);
  }
  done();
}

export function fastify(instance: FastifyInstance, _options: unknown, done: (error?: Error) => void): void {
  instance.addHook("onRequest", onRequest);
  instance.addHook("preValidation", preValidation);
  instance.addHook("onSend", onSend);
  instance.addHook("onError", onError);
  instance.addHook("onResponse", onResponse);
  done();
}

// Like fastify-plugin: the hooks apply to every route, not to a child scope.
Object.assign(fastify, { [Symbol.for("skip-override")]: true });
