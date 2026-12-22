// The HTTP request inside a Lambda event, and the event back from the replayed request. A saved
// event keeps the shape and the platform fields. The values that the request already holds are
// blank in it, so no secret of a header, query, or body escapes the redaction of the request.
import { type Capture, bodyBytes, bodyOf } from '../edge/capsule.ts';

type Fields = Record<string, unknown>;
export type LambdaEvent = Fields;
type Request = Capture['request'];

const record = (v: unknown): Fields => (typeof v === 'object' && v !== null ? v as Fields : {});
const isV2 = (e: LambdaEvent): boolean => e['version'] === '2.0' && 'http' in record(e['requestContext']);

/** True for API Gateway REST and HTTP APIs, Function URLs, and load balancers. */
export const isHttpEvent = (e: unknown): e is LambdaEvent =>
  isV2(record(e)) || (typeof record(e)['httpMethod'] === 'string' && 'requestContext' in record(e));

function query(e: LambdaEvent): string {
  if (typeof e['rawQueryString'] === 'string') return e['rawQueryString'];
  const out = new URLSearchParams();
  const multi = record(e['multiValueQueryStringParameters']);
  const single = record(e['queryStringParameters']);
  for (const [k, v] of Object.entries(Object.keys(multi).length ? multi : single)) {
    for (const x of Array.isArray(v) ? v : [v]) out.append(k, String(x));
  }
  return out.toString();
}

/** The request of an HTTP event. */
export function requestOf(e: LambdaEvent): Request {
  const headers: [string, string][] = [];
  const multi = record(e['multiValueHeaders']);
  for (const [k, v] of Object.entries(Object.keys(multi).length ? multi : record(e['headers']))) {
    for (const x of Array.isArray(v) ? v : [v]) headers.push([k.toLowerCase(), String(x)]);
  }
  if (Array.isArray(e['cookies']) && !headers.some(([k]) => k === 'cookie')) {
    headers.push(['cookie', e['cookies'].join('; ')]);
  }
  const http = record(record(e['requestContext'])['http']);
  const path = String(e['rawPath'] ?? e['path'] ?? '/');
  const search = query(e);
  const text = typeof e['body'] === 'string' ? e['body'] : '';
  return {
    method: String(http['method'] ?? e['httpMethod']).toUpperCase(),
    target: `${path.startsWith('/') ? path : `/${path}`}${search ? `?${search}` : ''}`,
    headers,
    body: e['isBase64Encoded'] === true ? bodyOf(Buffer.from(text, 'base64')) : { text },
  };
}

/** `fields` with each value blank and each name kept. */
const blank = (fields: unknown, empty: unknown): unknown =>
  fields && typeof fields === 'object' ? Object.fromEntries(Object.keys(fields).map((k) => [k, empty])) : fields;

/** The event without the values that its request holds. */
export function savedEvent(e: LambdaEvent): LambdaEvent {
  const out = { ...e };
  if (typeof e['body'] === 'string') out['body'] = '';
  if (Array.isArray(e['cookies'])) out['cookies'] = [];
  if ('rawQueryString' in e) out['rawQueryString'] = '';
  for (const name of ['headers', 'queryStringParameters']) if (name in e) out[name] = blank(e[name], '');
  for (const name of ['multiValueHeaders', 'multiValueQueryStringParameters']) {
    if (name in e) out[name] = blank(e[name], []);
  }
  return out;
}

/** A saved event with the values of the replayed request. */
export function restoredEvent(saved: LambdaEvent, req: Request): LambdaEvent {
  const e = structuredClone(saved);
  const at = req.target.indexOf('?');
  const search = at < 0 ? '' : req.target.slice(at + 1);
  const params = new URLSearchParams(search);
  const header = (k: string): string[] => req.headers.filter(([h]) => h === k.toLowerCase()).map(([, v]) => v);
  const fill = (name: string, value: (k: string) => unknown): void => {
    if (e[name] && typeof e[name] === 'object') {
      e[name] = Object.fromEntries(Object.keys(e[name]).map((k) => [k, value(k)]));
    }
  };
  if (typeof e['body'] === 'string') {
    e['body'] = Buffer.from(bodyBytes(req.body)).toString(e['isBase64Encoded'] === true ? 'base64' : 'utf8');
  }
  if (e['cookies']) e['cookies'] = header('cookie').flatMap((c) => c.split('; '));
  if ('rawQueryString' in e) e['rawQueryString'] = search;
  // REST events hold the last value of a repeated name, and HTTP API events hold all of them.
  const last = !isV2(e);
  fill('headers', (k) => (last ? header(k).at(-1) : header(k).join(',')) ?? '');
  fill('multiValueHeaders', header);
  fill('queryStringParameters', (k) => (last ? params.getAll(k).at(-1) : params.getAll(k).join(',')) ?? '');
  fill('multiValueQueryStringParameters', (k) => params.getAll(k));
  return e;
}
