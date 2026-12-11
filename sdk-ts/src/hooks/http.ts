// Outbound HTTP. Replaces fetch (undici) and http.request, https.request,
// and their get forms, which also covers the AWS SDK.
//
// The request (method, URL, headers, body) is the call. The response is
// buffered and recorded. In replay a request never leaves the process: fetch
// gets a Response, and http.request gets a request object that emits the
// recorded response.

import type http from "node:http";
import { syncBuiltinESMExports } from "node:module";
import { Readable, Writable } from "node:stream";

import { bodyBytes, type Body, type Call, captureBody } from "../engine.ts";
import {
  appError,
  current,
  currentMode,
  errorJson,
  markIncomplete,
  passThrough,
  recordEffect,
  recordPending,
  replayLookup,
  type Started,
  suppressed,
} from "../mode.ts";
import { armTimeout } from "./time.ts";

/** The real request functions, for the replay dispatcher. */
// The SDK takes node:http with `getBuiltinModule`: an `import` of it makes its
// whole namespace, which loads undici, about 40 ms of each start on Windows
// (decision 357).
const nodeHttp = process.getBuiltinModule("node:http");
const nodeHttps = process.getBuiltinModule("node:https");
export const realHttp = { request: nodeHttp.request, get: nodeHttp.get };
const realHttps = { request: nodeHttps.request, get: nodeHttps.get };
// Reading `globalThis.fetch` makes Node.js load undici, about 40 ms of each
// start on Windows, so the real fetch is read at the first call (decision 357).
const fetchSlot = Object.getOwnPropertyDescriptor(globalThis, "fetch");
let loadedFetch: typeof fetch | undefined;
const realFetch = (input: string | URL | Request, init?: RequestInit): Promise<Response> => {
  loadedFetch ??= (fetchSlot?.get ? fetchSlot.get.call(globalThis) : fetchSlot?.value) as typeof fetch;
  return loadedFetch(input, init);
};

interface Recorded {
  status: number;
  headers: [string, string][];
  body: Body;
}

function httpCall(method: string, url: string, headers: [string, string][], body: Uint8Array): Call {
  const contentType = headers.find(([name]) => name === "content-type")?.[1];
  return { kind: "http", call: { method: method.toUpperCase(), url, headers, body: captureBody(body, contentType) } };
}

function sortedHeaders(entries: Iterable<[string, unknown]>): [string, string][] {
  const pairs: [string, string][] = [];
  for (const [name, value] of entries) {
    if (value === undefined) continue;
    const text = Array.isArray(value) ? value.join(", ") : typeof value === "string" ? value : JSON.stringify(value);
    pairs.push([name.toLowerCase(), text]);
  }
  return pairs.sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : a[1] < b[1] ? -1 : 1));
}

function recordResponse(status: number, headers: [string, string][], bytes: Uint8Array): Recorded {
  const contentType = headers.find(([name]) => name === "content-type")?.[1];
  const body = captureBody(bytes, contentType);
  const context = current();
  if (body.encoding === "digest" && context) markIncomplete(context, "an outbound response body is above its limit");
  return { status, headers, body };
}

// --- fetch -----------------------------------------------------------------

const NULL_BODY_STATUS = new Set([101, 204, 205, 304]);

function responseOf(recorded: Recorded): Response {
  const bytes = new Uint8Array(bodyBytes(recorded.body) ?? Buffer.alloc(0));
  const body = NULL_BODY_STATUS.has(recorded.status) ? null : bytes;
  return new Response(body, { status: recorded.status, headers: recorded.headers });
}

/** The bytes of a request body that the app gave as a string or as bytes,
 * read with no stream, or null for another kind of body. */
function plainBody(body: RequestInit["body"]): Uint8Array | null {
  if (body === undefined || body === null) return new Uint8Array(0);
  if (typeof body === "string") return Buffer.from(body, "utf8");
  if (body instanceof ArrayBuffer) return new Uint8Array(body.slice(0));
  if (ArrayBuffer.isView(body)) return new Uint8Array(body.buffer.slice(body.byteOffset, body.byteOffset + body.byteLength));
  return null;
}

/** The pairs that `Headers` gives for no headers or a plain object of
 * strings, made without one: a `Headers` and its iteration allocate about
 * 4 KB per call (decision 209). Null for another kind, or for a name given
 * twice in other case, which `Headers` joins. */
function plainHeaders(init: HeadersInit | undefined): [string, string][] | null {
  if (init === undefined) return [];
  if (init === null || typeof init !== "object" || Array.isArray(init) || init instanceof Headers) return null;
  const pairs: [string, string][] = [];
  for (const [name, value] of Object.entries(init)) {
    if (typeof value !== "string") return null;
    // `Headers` strips HTTP whitespace (tab, LF, CR, space) at both ends.
    pairs.push([name.toLowerCase(), value.replace(/^[\t\n\r ]+|[\t\n\r ]+$/g, "")]);
  }
  pairs.sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
  return pairs.some((pair, at) => at > 0 && pair[0] === pairs[at - 1]?.[0]) ? null : pairs;
}

/** The call and the send of a fetch. A string or byte body is read from
 * `init`, the URL and headers are normalized as `Request` does, and the
 * app's own arguments go to fetch, which checks them. A `Request` costs
 * about 4 us, and a clone of it and a read of its stream about 70 us of CPU
 * per call (trial 12), so only a stream, a form, or a Request input takes
 * that path. */
export async function fetchCall(input: string | URL | Request, init?: RequestInit): Promise<{ call: Call; send: () => Promise<Response> }> {
  const plain = input instanceof Request ? null : plainBody(init?.body);
  if (plain && !(input instanceof Request)) {
    let pairs = plainHeaders(init?.headers);
    if (!pairs) pairs = sortedHeaders(new Headers(init?.headers));
    // As `Request` adds it for a string body.
    if (typeof init?.body === "string" && !pairs.some(([name]) => name === "content-type")) {
      pairs.push(["content-type", "text/plain;charset=UTF-8"]);
      pairs.sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
    }
    const call = httpCall(init?.method ?? "GET", new URL(input).href, pairs, plain);
    return { call, send: () => realFetch(input, init) };
  }
  const request = new Request(input, init);
  const body = new Uint8Array(await request.clone().arrayBuffer());
  return { call: httpCall(request.method, request.url, sortedHeaders(request.headers), body), send: () => realFetch(request) };
}

/** A request pending at the crash ends only when its signal aborts, with the
 * signal's reason, as fetch rejects then (decision 240). */
function aborted(signal: AbortSignal | null | undefined): Promise<never> {
  return new Promise((_, reject) => {
    if (!signal) return;
    if (signal.aborted) {
      reject(signal.reason as Error);
      return;
    }
    signal.addEventListener("abort", () => reject(signal.reason as Error), { once: true });
    armTimeout(signal);
  });
}

async function hookedFetch(input: string | URL | Request, init?: RequestInit): Promise<Response> {
  const mode = currentMode();
  if (passThrough()) return realFetch(input, init);
  const { call, send } = await fetchCall(input, init);
  const context = current();
  if (mode === "replay" && !context?.suppressed) {
    try {
      const found = replayLookup(context, call);
      if (found.pending === true) return await aborted(init?.signal ?? (input instanceof Request ? input.signal : null));
      return responseOf(found.value as Recorded);
    } catch (error) {
      throw appError(error);
    }
  }
  if (!context || context.suppressed) return send();
  const started = recordPending(context, call);
  try {
    const response = await suppressed(context, send);
    const buffer = await response.arrayBuffer();
    const headers = sortedHeaders(response.headers);
    const recorded = recordResponse(response.status, headers, new Uint8Array(buffer));
    recordEffect(context, call, { ok: recorded }, started);
    // Pairs and an ArrayBuffer copy faster than a `Headers` and a view.
    return new Response(NULL_BODY_STATUS.has(response.status) ? null : buffer, {
      status: response.status,
      statusText: response.statusText,
      headers,
    });
  } catch (error) {
    recordEffect(context, call, { error: errorJson(error) }, started);
    throw error;
  }
}

// --- http.request ------------------------------------------------------------

type RequestFunction = typeof http.request;

/** The URL of a request from its options, as Node builds it. */
function requestUrl(options: http.RequestOptions, defaultProtocol: string): string {
  const protocol = options.protocol ?? defaultProtocol;
  const host = options.hostname ?? options.host ?? "localhost";
  const defaultPort = protocol === "https:" ? 443 : 80;
  const port = options.port && Number(options.port) !== defaultPort ? `:${options.port}` : "";
  return `${protocol}//${host}${port}${options.path ?? "/"}`;
}

/** Normalizes the (url, options, callback) forms of http.request. */
function requestArguments(args: unknown[]): { options: http.RequestOptions; callback?: (res: http.IncomingMessage) => void } {
  let options: http.RequestOptions = {};
  let callback: ((res: http.IncomingMessage) => void) | undefined;
  for (const arg of args) {
    if (typeof arg === "string" || arg instanceof URL) {
      const url = new URL(arg);
      options = { ...options, protocol: url.protocol, hostname: url.hostname, port: url.port, path: `${url.pathname}${url.search}` };
    } else if (typeof arg === "function") {
      callback = arg as (res: http.IncomingMessage) => void;
    } else if (arg && typeof arg === "object") {
      options = { ...options, ...(arg as http.RequestOptions) };
    }
  }
  return callback ? { options, callback } : { options };
}

export function chunkBytes(chunk: unknown, encoding?: unknown): Buffer {
  if (typeof chunk === "string") return Buffer.from(chunk, (encoding as BufferEncoding) ?? "utf8");
  if (chunk instanceof Uint8Array) return Buffer.from(chunk);
  return Buffer.alloc(0);
}

/** Record mode: the real request, watched. The body chunks and the response
 * are recorded when the response ends. */
function recordedRequest(real: RequestFunction, defaultProtocol: string, args: unknown[]): http.ClientRequest {
  const context = current();
  if (!context || context.suppressed || !context.sampled) return (real as (...a: unknown[]) => http.ClientRequest)(...args);
  const { options } = requestArguments(args);
  const request = suppressed(context, () => (real as (...a: unknown[]) => http.ClientRequest)(...args));
  const sent: Buffer[] = [];
  let started: Started | undefined;
  const write = request.write.bind(request) as (...a: unknown[]) => boolean;
  const end = request.end.bind(request) as (...a: unknown[]) => http.ClientRequest;
  request.write = ((chunk: unknown, encoding?: unknown, cb?: unknown) => {
    sent.push(chunkBytes(chunk, encoding));
    return write(chunk, encoding, cb);
  }) as typeof request.write;
  request.end = ((chunk?: unknown, encoding?: unknown, cb?: unknown) => {
    if (chunk && typeof chunk !== "function") sent.push(chunkBytes(chunk, encoding));
    started = recordPending(context, callOf());
    return end(chunk, encoding, cb);
  }) as typeof request.end;
  const callOf = (): Call =>
    httpCall(request.method, requestUrl(options, defaultProtocol), sortedHeaders(Object.entries(request.getHeaders())), Buffer.concat(sent));
  request.prependListener("response", (response: http.IncomingMessage) => {
    const received: Buffer[] = [];
    const emit = response.emit.bind(response);
    response.emit = ((event: string, ...rest: unknown[]) => {
      if (event === "data") received.push(chunkBytes(rest[0]));
      if (event === "end") {
        const headers = sortedHeaders(Object.entries(response.headers));
        const recorded = recordResponse(response.statusCode ?? 0, headers, Buffer.concat(received));
        recordEffect(context, callOf(), { ok: recorded }, started);
      }
      return emit(event, ...rest);
    }) as typeof response.emit;
  });
  request.prependListener("error", (error: Error) => {
    recordEffect(context, callOf(), { error: errorJson(error) }, started);
  });
  return request;
}

/** Replay mode: a request object that never connects. On end it emits the
 * recorded response or error. */
class ReplayRequest extends Writable {
  private readonly headers = new Map<string, string | string[]>();
  private readonly sent: Buffer[] = [];
  method: string;
  path: string;
  private readonly options: http.RequestOptions;
  private readonly defaultProtocol: string;
  private timeoutMs: number;
  constructor(options: http.RequestOptions, defaultProtocol: string) {
    // As a ClientRequest, it lives on after `end` until its response or
    // error. A pending one can still time out and be destroyed with an error.
    super({ autoDestroy: false });
    this.options = options;
    this.timeoutMs = Number(options.timeout) || 0;
    this.defaultProtocol = defaultProtocol;
    this.method = (options.method ?? "GET").toUpperCase();
    this.path = options.path ?? "/";
    for (const [name, value] of Object.entries(options.headers ?? {})) {
      if (value !== undefined) this.headers.set(name.toLowerCase(), value as string | string[]);
    }
  }
  setHeader(name: string, value: string | string[]): this {
    this.headers.set(name.toLowerCase(), value);
    return this;
  }
  getHeader(name: string): string | string[] | undefined {
    return this.headers.get(name.toLowerCase());
  }
  getHeaders(): Record<string, string | string[]> {
    return Object.fromEntries(this.headers);
  }
  hasHeader(name: string): boolean {
    return this.headers.has(name.toLowerCase());
  }
  removeHeader(name: string): void {
    this.headers.delete(name.toLowerCase());
  }
  setTimeout(ms: number, callback?: () => void): this {
    this.timeoutMs = Number(ms) || 0;
    if (callback) this.once("timeout", callback);
    return this;
  }
  setNoDelay(): void {}
  setSocketKeepAlive(): void {}
  flushHeaders(): void {}
  abort(): void {
    this.destroy();
  }
  override _write(chunk: Buffer, _encoding: BufferEncoding, done: (error?: Error | null) => void): void {
    this.sent.push(Buffer.from(chunk));
    done();
  }
  override _final(done: (error?: Error | null) => void): void {
    done();
    const call = httpCall(this.method, requestUrl(this.options, this.defaultProtocol), sortedHeaders(this.headers), Buffer.concat(this.sent));
    let recorded: Recorded;
    try {
      const found = replayLookup(current(), call);
      // A request pending at the crash never answers. Its timeout still
      // fires on a virtual timer, as the socket's does (decision 240).
      if (found.pending === true) {
        if (this.timeoutMs > 0) setTimeout(() => this.emit("timeout"), this.timeoutMs);
        return;
      }
      recorded = found.value as Recorded;
    } catch (error) {
      const thrown = appError(error);
      process.nextTick(() => this.destroy(thrown as Error));
      return;
    }
    const response = new Readable({ read() {} }) as Readable & Partial<http.IncomingMessage>;
    Object.assign(response, {
      statusCode: recorded.status,
      statusMessage: nodeHttp.STATUS_CODES[recorded.status] ?? "",
      headers: Object.fromEntries(recorded.headers),
      rawHeaders: recorded.headers.flat(),
      httpVersion: "1.1",
    });
    response.push(bodyBytes(recorded.body) ?? Buffer.alloc(0));
    response.push(null);
    process.nextTick(() => {
      this.emit("response", response);
      this.destroy();
    });
  }
}

function hookedRequest(real: RequestFunction, defaultProtocol: string): RequestFunction {
  return ((...args: unknown[]) => {
    if (currentMode() === "replay" && !current()?.suppressed) {
      const { options, callback } = requestArguments(args);
      const request = new ReplayRequest(options, defaultProtocol);
      if (callback) request.once("response", callback);
      return request;
    }
    if (currentMode() === "record") return recordedRequest(real, defaultProtocol, args);
    return (real as (...a: unknown[]) => http.ClientRequest)(...args);
  }) as RequestFunction;
}

function hookedGet(request: RequestFunction): RequestFunction {
  return ((...args: unknown[]) => {
    const made = (request as (...a: unknown[]) => http.ClientRequest)(...args);
    made.end();
    return made;
  });
}

export function install(): void {
  const plainRequest = hookedRequest(realHttp.request, "http:");
  const secureRequest = hookedRequest(realHttps.request, "https:");
  Object.assign(nodeHttp, { request: plainRequest, get: hookedGet(plainRequest) });
  Object.assign(nodeHttps, { request: secureRequest, get: hookedGet(secureRequest) });
  syncBuiltinESMExports();
  globalThis.fetch = hookedFetch;
}
