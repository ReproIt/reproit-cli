// Fastify: the plugin that turns each request into an `http` operation.
// Register it first: `app.register(reproit.fastify)`. It applies to every
// route, like a plugin wrapped with fastify-plugin.

import type { IncomingMessage, ServerResponse } from "node:http";

import { chunkBytes } from "../hooks/http.ts";
import { hookLogger } from "../hooks/log.ts";
import {
  beginUnsampled,
  currentMode,
  endUnsampled,
  failureFor,
  finishOperation,
  guarded,
  newContext,
  nextHttpId,
  noteError,
  type OpContext,
  operations,
  sampleRequest,
} from "../mode.ts";
import { markAppServer, NAME_HEADER, OPERATION_HEADER, reportOutcome } from "../serve.ts";
import { type HttpInput, httpInput, httpOutcome, journalBegin, unwatchBody, watchBody } from "./begin.ts";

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
  log?: unknown;
  server?: unknown;
}

interface State {
  context: OpContext;
  /** Made once in onRequest: the journal and the capture share it. */
  input: HttpInput | null;
  received: Buffer[];
  sent: Buffer;
}

const states = new WeakMap<object, State>();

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
  const recording = mode === "record" && sampled;
  const received = recording ? watchBody(request.raw) : [];
  if (!sampled) beginUnsampled(context, request.method);
  if (!recording) unwatchBody(request.raw);
  const made = recording ? httpInput(request.method, request.url, request.headers) : null;
  if (made) journalBegin(context, made, request.raw, received);
  states.set(request, { context, input: made, received, sent: Buffer.alloc(0) });
  // The rest of this request's lifecycle runs in the operation.
  operations.enterWith(context);
  done();
}

function onSend(request: FastifyRequest, _reply: FastifyReply, payload: unknown, done: Done): void {
  const state = states.get(request);
  if (state?.context.sampled) state.sent = chunkBytes(payload);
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
  const outcome = httpOutcome(context, reply, state.sent, currentMode() === "replay");
  if (currentMode() === "replay") {
    reportOutcome(context.id, outcome, context.handled);
  } else if (state.input) {
    // Record mode made the input when the request arrived.
    const finished = { kind: "http", input: state.input };
    finishOperation(context, finished, outcome, Buffer.concat(state.received), state.sent);
  }
  done();
}

export function fastify(instance: FastifyInstance, _options: unknown, done: (error?: Error) => void): void {
  instance.addHook("onRequest", onRequest);
  instance.addHook("onSend", onSend);
  instance.addHook("onError", onError);
  instance.addHook("onResponse", onResponse);
  // Replay sends each operation to this server, not to another one in the
  // process that listened first (decision 331).
  markAppServer(instance.server);
  // `Fastify({ logger: true })` logs with the pino of Fastify's own
  // dependency. Its request loggers are children of this one.
  guarded(() => hookLogger(instance.log));
  done();
}

// Like fastify-plugin: the hooks apply to every route, not to a child scope.
Object.assign(fastify, { [Symbol.for("skip-override")]: true });
