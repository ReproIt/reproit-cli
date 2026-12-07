// Express: the middleware that turns each request into an `http` operation.
// Put it first: `app.use(reproit.express())`. Record mode watches each request
// body from its arrival, so a body parser before it still works (decision 264).
//
// Record mode begins the operation when the request arrives and ends it when
// the response finishes, with the request body the parser received and the
// response body the app sent. Replay mode takes the operation from the
// request the replay dispatcher sends and reports the outcome back to it.

import type { IncomingMessage, ServerResponse } from "node:http";

import { fits, probe } from "../drift.ts";
import {
  beginUnsampled,
  currentMode,
  endUnsampled,
  failureFor,
  finishOperation,
  markIncomplete,
  newContext,
  nextHttpId,
  noteError,
  operations,
  sampleRequest,
} from "../mode.ts";
import { OPERATION_HEADER, NAME_HEADER, reportOutcome } from "../serve.ts";
import { httpInput, httpOutcome, journalBegin, READ_EARLY, readTooEarly, unwatchBody, watchBody } from "./begin.ts";

interface ExpressRequest extends IncomingMessage {
  route?: { path?: string };
  baseUrl?: string;
  originalUrl?: string;
}

type Next = (error?: unknown) => void;

/** Watches the response: every chunk the app writes. */
/** Keeps the bytes the app sends. An event stream keeps none: it can run for
 * hours, and its capture is `unsupported`, so its body is never compared. */
export function watchResponse(response: ServerResponse): Buffer[] {
  const chunks: Buffer[] = [];
  const keep = (chunk: unknown, encoding?: unknown): void => {
    if (/^\s*text\/event-stream\b/i.test(String(response.getHeader("content-type") ?? ""))) return;
    if (typeof chunk === "string") chunks.push(Buffer.from(chunk, (encoding as BufferEncoding) ?? "utf8"));
    else if (chunk instanceof Uint8Array) chunks.push(Buffer.from(chunk));
  };
  const write = response.write.bind(response) as (...a: unknown[]) => boolean;
  const end = response.end.bind(response) as (...a: unknown[]) => ServerResponse;
  response.write = ((chunk: unknown, ...rest: unknown[]) => {
    keep(chunk, rest[0]);
    return write(chunk, ...rest);
  }) as typeof response.write;
  response.end = ((chunk?: unknown, ...rest: unknown[]) => {
    if (typeof chunk !== "function") keep(chunk, rest[0]);
    return end(chunk, ...rest);
  }) as typeof response.end;
  return chunks;
}

function routeName(request: ExpressRequest): string {
  const path = request.route?.path ? `${request.baseUrl ?? ""}${request.route.path}` : (request.originalUrl ?? request.url ?? "/").split("?")[0];
  return `${request.method ?? "GET"} ${path}`;
}

export function express(): (request: ExpressRequest, response: ServerResponse, next: Next) => void {
  return function reproit(request, response, next): void {
    const mode = currentMode();
    if (mode === "off") return next();
    if (mode === "record" && !sampleRequest(startName(request))) return notSampled(request, response, next);
    const replayed = mode === "replay" ? request.headers[OPERATION_HEADER] : undefined;
    const id = typeof replayed === "string" ? replayed : nextHttpId();
    const name = String(request.headers[NAME_HEADER] ?? `${request.method} ${request.url}`);
    const context = newContext(id, name);
    const early = mode === "record" && readTooEarly(request);
    const received = mode === "record" ? watchBody(request) : [];
    // Headers are read once, for the journal and for the finished operation.
    const path = request.originalUrl ?? request.url ?? "/";
    const begun = mode === "record" ? httpInput(request.method ?? "GET", path, request.headers) : null;
    if (begun) journalBegin(context, begun, request, received);
    if (early) markIncomplete(context, READ_EARLY);
    const sent = watchResponse(response);
    response.once("finish", () => {
      context.handled = request.route !== undefined;
      if (mode === "record") context.name = routeName(request);
      const sentBytes = Buffer.concat(sent);
      const outcome = httpOutcome(context, response, sentBytes, mode === "replay");
      if (mode === "replay") return reportOutcome(id, outcome, context.handled);
      // Record mode made the input when the request arrived.
      if (!begun) return;
      const input = { kind: "http", input: begun };
      finishOperation(context, input, outcome, Buffer.concat(received), sentBytes);
    });
    operations.run(context, () => next());
  };
}

/** The method and the path without the query. The route is known only at the
 * end of a request, so `[record] sample` decides on this name. */
function startName(request: ExpressRequest): string {
  const url = request.originalUrl ?? request.url ?? "/";
  const query = url.indexOf("?");
  return `${request.method ?? "GET"} ${query < 0 ? url : url.slice(0, query)}`;
}

/** A request that `[record] sample` left out. It runs as in off mode, in a
 * context, so a thrown error, an error log, or `reproit.fail` still fails it.
 * Its body and response are not watched. */
function notSampled(request: ExpressRequest, response: ServerResponse, next: Next): void {
  unwatchBody(request);
  const context = newContext(nextHttpId(), startName(request), null, false);
  beginUnsampled(context, request.method ?? "GET");
  response.once("finish", () => {
    context.name = routeName(request);
    const status = response.statusCode;
    endUnsampled(context, status, failureFor(context, status), () => {
      const requestId = request.headers["x-request-id"];
      const path = request.originalUrl ?? request.url ?? "/";
      return { method: request.method ?? "GET", path, request_id: typeof requestId === "string" ? requestId : null };
    });
  });
  operations.run(context, () => next());
}

type Patchable = { prototype?: Record<string, unknown> };
type Method = (...args: unknown[]) => unknown;

/** Express 5 passes a thrown error to the error handlers through the
 * router's Layer, and to its final handler when no layer is left (an error in
 * the last route). Noting it in both places gives the failure its error type
 * and the app frame that threw. */
export function install(require: NodeJS.Require): void {
  let express: string;
  try {
    express = require.resolve("express");
  } catch {
    return;
  }
  // Express 4 has no `router` package, so it gets the warning too.
  const router = probe(() => require.resolve("router", { paths: [express] }));
  const Router = router ? probe(() => (require(router) as Patchable).prototype) : undefined;
  const Layer = router ? probe(() => (require(router.replace(/index\.js$/, "lib/layer.js")) as Patchable).prototype) : undefined;
  const realHandle = Router?.handle as Method | undefined;
  const realHandleError = Layer?.handleError as Method | undefined;
  const shape = { "router Router.prototype.handle": realHandle, "router Layer.prototype.handleError": realHandleError };
  if (!fits(require, "express", shape, "Its errors are not noted") || !Router || !Layer || !realHandle || !realHandleError) return;
  Router.handle = function handle(this: unknown, req: unknown, res: unknown, done: unknown): unknown {
    if (typeof done !== "function") return realHandle.call(this, req, res, done);
    return realHandle.call(this, req, res, (error?: unknown) => {
      const context = error ? operations.getStore() : undefined;
      if (context) noteError(context, error);
      return (done as (error?: unknown) => unknown)(error);
    });
  };
  Layer.handleError = function handleError(this: unknown, error: unknown, ...rest: unknown[]): unknown {
    const context = operations.getStore();
    if (context) noteError(context, error);
    return realHandleError.call(this, error, ...rest);
  };
}
