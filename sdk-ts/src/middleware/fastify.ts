// Fastify: the plugin that turns each request into an `http` operation.
// Register it first: `app.register(reproit.fastify)`. It applies to every
// route, like a plugin wrapped with fastify-plugin.

import type { IncomingMessage, ServerResponse } from "node:http";

import { captureBody, makeOutcome, native, type Outcome } from "../engine.ts";
import { currentMode, failureFor, guarded, inputJson, newContext, nextHttpId, noteError, type OpContext, operations } from "../mode.ts";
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

interface State {
  context: OpContext;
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

function input(request: FastifyRequest, received: Buffer[]): unknown {
  const headers = pairs(request.headers);
  const contentType = headers.find(([name]) => name === "content-type")?.[1];
  return { method: request.method, path: request.url, headers, body: captureBody(Buffer.concat(received), contentType) };
}

function outcomeOf(state: State, reply: FastifyReply): Outcome {
  const headers = pairs(reply.getHeaders());
  const contentType = headers.find(([name]) => name === "content-type")?.[1];
  const status = reply.statusCode;
  const { context } = state;
  const error = failureFor(context, status);
  return makeOutcome(status, headers, captureBody(state.sent, contentType), error);
}

function onRequest(request: FastifyRequest, _reply: FastifyReply, done: Done): void {
  const mode = currentMode();
  if (mode === "off") return done();
  const replayed = mode === "replay" ? request.headers[OPERATION_HEADER] : undefined;
  const id = typeof replayed === "string" ? replayed : nextHttpId();
  const recordedName = request.headers[NAME_HEADER];
  const name = typeof recordedName === "string" ? recordedName : `${request.method} ${request.routeOptions?.url ?? request.url}`;
  const context = newContext(id, name);
  const received: Buffer[] = [];
  if (mode === "record") {
    const push = request.raw.push.bind(request.raw);
    request.raw.push = ((chunk: unknown, encoding?: BufferEncoding) => {
      if (chunk !== null && chunk !== undefined) received.push(Buffer.from(chunk as Uint8Array));
      return push(chunk, encoding);
    }) as typeof request.raw.push;
    guarded(() => native.begin(id, name, null, inputJson("http", input(request, []))));
  }
  states.set(request, { context, received, sent: Buffer.alloc(0) });
  // The rest of this request's lifecycle runs in the operation.
  operations.enterWith(context);
  done();
}

function onSend(request: FastifyRequest, _reply: FastifyReply, payload: unknown, done: Done): void {
  const state = states.get(request);
  if (state) state.sent = payloadBytes(payload);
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
  context.handled = request.is404 !== true;
  const outcome = outcomeOf(state, reply);
  if (currentMode() === "replay") {
    reportOutcome(context.id, outcome, context.handled);
  } else {
    guarded(() => native.setInput(context.id, context.name, inputJson("http", input(request, state.received))));
    guarded(() => native.end(context.id, JSON.stringify(outcome)));
  }
  done();
}

export function fastify(instance: FastifyInstance, _options: unknown, done: (error?: Error) => void): void {
  instance.addHook("onRequest", onRequest);
  instance.addHook("onSend", onSend);
  instance.addHook("onError", onError);
  instance.addHook("onResponse", onResponse);
  done();
}

// Like fastify-plugin: the hooks apply to every route, not to a child scope.
Object.assign(fastify, { [Symbol.for("skip-override")]: true });
