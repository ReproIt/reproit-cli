// Record-time redaction, the same rules as crates/capsule/src/redact.rs: blocked headers, blocked
// JSON fields, and secret patterns become `tok_<16 hex>` (HMAC-SHA256 under a key that lives for
// one capture), the same secret gets the same placeholder everywhere, and call keys are
// computed again.
import { hmac } from '@noble/hashes/hmac.js';
import { sha256 } from '@noble/hashes/sha2.js';
import { callKey } from './calls.ts';
import { type Body, type Capture, type Effect, type Headers, hex } from './capsule.ts';

const MASK = '[REDACTED]';
const MIN_SPREAD = 8;
/** With more secrets than this, one pass over a text finds those that occur in it. */
const MAX_SEARCHES = 32;
export const NO_LIMIT = Infinity;
const HEADERS = ['authorization', 'cookie', 'set-cookie', 'proxy-authorization', 'x-api-key',
  'x-auth-token', 'x-csrf-token', 'x-amz-security-token'];
const FIELDS = ['password', 'passwd', 'secret', 'token', 'apikey', 'accesskey', 'privatekey',
  'credential', 'authorization', 'cardnumber', 'cvv', 'ssn'];
// Exact names, so that a setting such as `cookieConsent` stays.
const COOKIE_FIELDS = ['cookie', 'cookies', 'setcookie'];
// Group 1, when present, is the secret part of the match.
const PATTERNS = [
  /[?&](?:x-amz-[a-z0-9-]+|signature|expires|awsaccesskeyid|sig|token|access_token)=([^&\s"']+)/dgi,
  /:\/\/([^/\s@"']+)@/dg,
  /\breproit_live_[A-Za-z0-9_-]+/dg,
  /-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----/dg,
  /\bbearer\s+([A-Za-z0-9._~+/=-]+)/dgi,
  /\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*/dg,
  /\bAKIA[0-9A-Z]{16}\b/dg,
  /\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9_-]+/dg,
  /\bsk-[A-Za-z0-9_-]{8,}/dg,
  /\bcookie:\s*([^\r\n]+)/dgi,
  /\b(?:password|passwd|pwd|secret|api_key|apikey|token|reproit_key)\s*=\s*([^\s&;"']+)/dgi,
];

export interface RedactOptions { headers?: string[]; fields?: string[] }
type Json = unknown;

const fieldForm = (name: string): string => name.replace(/[-_.]/g, '').toLowerCase();

function replacePatterns(text: string, with_: (secret: string) => string): string {
  let out = text;
  for (const re of PATTERNS) {
    let next = '';
    let last = 0;
    for (const m of out.matchAll(re)) {
      const g = m.indices?.[1];
      const [from, to] = g ?? m.indices?.[0] ?? [0, 0];
      next += out.slice(last, from) + with_(out.slice(from, to));
      last = to;
    }
    out = next + out.slice(last);
  }
  return out;
}

/** Masks secret patterns in free text, for example in a failure notice. */
export const maskText = (text: string): string => replacePatterns(text, () => MASK);

function cookie(pair: string, with_: (s: string) => string): string {
  const at = pair.indexOf('=');
  if (at < 0 || !pair.slice(at + 1).trim()) return pair;
  return `${pair.slice(0, at)}=${with_(pair.slice(at + 1).trim())}`;
}

/** A blocked header value with each secret part rewritten: cookie values, the credential after
 *  an auth scheme, or else the whole value. */
function blockedHeader(name: string, value: string, with_: (s: string) => string): string {
  if (name === 'cookie') return value.split(';').map((p) => cookie(p, with_)).join(';');
  if (name === 'set-cookie') {
    const at = value.indexOf(';');
    return at < 0 ? cookie(value, with_) : `${cookie(value.slice(0, at), with_)}${value.slice(at)}`;
  }
  const at = value.indexOf(' ');
  const cred = at < 0 ? '' : value.slice(at + 1).trim();
  if (at > 0 && /^[A-Za-z]+$/.test(value.slice(0, at)) && cred) return `${value.slice(0, at)} ${with_(cred)}`;
  return with_(value);
}

/** The value of a cookie field: header text, a list of it, or values by cookie name. */
function cookieField(form: string, value: Json, with_: (s: string) => string): Json {
  if (typeof value === 'string') {
    if (!value.trim()) return value;
    return value.includes('=') ? blockedHeader(form === 'setcookie' ? 'set-cookie' : 'cookie', value, with_) : with_(value);
  }
  if (Array.isArray(value)) return value.map((v) => cookieField(form, v, with_));
  return stringsIn(value, (text) => (text ? with_(text) : text));
}

function stringsIn(value: Json, f: (text: string) => string): Json {
  if (typeof value === 'string') return f(value);
  if (Array.isArray(value)) return value.map((v) => stringsIn(v, f));
  if (value && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, stringsIn(v, f)]));
  }
  return value;
}

const byLength = (secrets: Iterable<string>): string[] => [...secrets].sort((a, b) => b.length - a.length);

export class Redactor {
  private readonly headers: string[];
  private readonly fields: string[];
  private readonly key = crypto.getRandomValues(new Uint8Array(32));
  /** Each secret and its placeholder. */
  private readonly found = new Map<string, string>();
  private spreadList: string[] = [];
  private spreadHeads = new Map<string, string[]>();
  private readonly until: number;

  /** `redact` throws at `until`, a `performance.now()`: a function that waits for its capture must
   *  not wait for an input with very many secrets. */
  constructor(opts: RedactOptions = {}, until: number = NO_LIMIT) {
    this.until = until;
    this.headers = [...HEADERS, ...(opts.headers ?? []).map((h) => h.toLowerCase())];
    this.fields = [...FIELDS, ...(opts.fields ?? []).map(fieldForm).filter(Boolean)];
  }

  private token(secret: string): string {
    this.checkTime();
    let token = this.found.get(secret);
    if (token === undefined) {
      const mac = hmac(sha256, this.key, new TextEncoder().encode(secret));
      token = `tok_${hex(mac.slice(0, 8))}`;
      this.found.set(secret, token);
    }
    return token;
  }

  private checkTime(): void {
    if (performance.now() >= this.until) throw new Error('redaction took too long');
  }

  private free(text: string): string {
    this.checkTime();
    return replacePatterns(text, (s) => this.token(s));
  }

  private blockedFields(value: Json): boolean {
    let changed = false;
    const walk = (v: Json): void => {
      if (Array.isArray(v)) return v.forEach(walk);
      if (!v || typeof v !== 'object') return;
      const obj = v as Record<string, Json>;
      for (const [k, x] of Object.entries(obj)) {
        const form = fieldForm(k);
        if (COOKIE_FIELDS.includes(form)) {
          const clean = cookieField(form, x, (s) => this.token(s));
          changed ||= JSON.stringify(clean) !== JSON.stringify(x);
          obj[k] = clean;
        } else if (!this.fields.some((f) => form.includes(f))) walk(x);
        else if (x !== null && x !== '') {
          obj[k] = this.token(typeof x === 'string' ? x : JSON.stringify(x));
          changed = true;
        }
      }
    };
    walk(value);
    return changed;
  }

  private headerList(headers: Headers): void {
    for (const h of headers) {
      const name = h[0].toLowerCase();
      h[1] = this.headers.includes(name) ? blockedHeader(name, h[1], (s) => this.token(s)) : this.free(h[1]);
    }
  }

  private bodyText(body: Body): void {
    if (!('text' in body)) return;
    try {
      const json = JSON.parse(body.text) as Json;
      if (this.blockedFields(json)) body.text = JSON.stringify(json);
    } catch {
      // Not JSON: only the patterns apply.
    }
    body.text = this.free(body.text);
  }

  /** A job payload. A queue event holds each message as a JSON string, whose fields count too. */
  private payload(body: Body): void {
    if (!('text' in body)) return;
    const json = this.nested(JSON.parse(body.text) as Json);
    this.blockedFields(json);
    body.text = this.free(JSON.stringify(json));
  }

  private nested(value: Json): Json {
    return stringsIn(value, (text) => {
      if (!/^\s*[[{]/.test(text)) return text;
      try {
        const inner = JSON.parse(text) as Json;
        const clean = this.nested(inner);
        const changed = this.blockedFields(clean) || JSON.stringify(clean) !== JSON.stringify(inner);
        return changed ? JSON.stringify(clean) : text;
      } catch {
        return text;
      }
    });
  }

  private spread(text: string): string {
    let out = text;
    for (const s of this.occurring(text)) {
      this.checkTime();
      if (out.includes(s)) out = out.replaceAll(s, this.token(s));
    }
    return out;
  }

  /** The secrets to look for in `text`, longest first. A search for each one is too slow for a body
   *  with thousands of secrets, so then their first characters are looked up at each position. */
  private occurring(text: string): string[] {
    if (this.spreadList.length <= MAX_SEARCHES) return this.spreadList;
    const hits = new Set<string>();
    for (let at = 0; at + MIN_SPREAD <= text.length; at++) {
      if (at % 65_536 === 0) this.checkTime();
      const same = this.spreadHeads.get(text.slice(at, at + MIN_SPREAD));
      for (const s of same ?? []) if (!hits.has(s) && text.startsWith(s, at)) hits.add(s);
    }
    return byLength(hits);
  }

  private spreadHeaders(headers: Headers): void {
    for (const h of headers) h[1] = this.spread(h[1]);
  }

  private spreadBody(body: Body): void {
    if ('text' in body) body.text = this.spread(body.text);
  }

  /** Sets the secrets to spread, longest first, so that a secret that holds another goes whole. */
  private collect(): void {
    this.spreadList = byLength([...this.found.keys()].filter((s) => s.length >= MIN_SPREAD));
    this.spreadHeads = new Map();
    for (const s of this.spreadList) {
      const head = s.slice(0, MIN_SPREAD);
      const same = this.spreadHeads.get(head);
      if (same) same.push(s);
      else this.spreadHeads.set(head, [s]);
    }
  }

  private effect(e: Effect): void {
    const { call, reply } = e;
    if ('http' in call) {
      this.headerList(call.http.headers);
      this.spreadHeaders(call.http.headers);
      call.http.url = this.spread(call.http.url);
      this.spreadBody(call.http.body);
    } else if ('postgres' in call) {
      for (const step of call.postgres.steps) {
        step.sql = this.spread(step.sql);
        for (const p of step.params) if (p) this.spreadBody(p);
      }
    } else call.redis.args.forEach((arg) => this.spreadBody(arg));
    // Database and cache replies stay exact: encryption covers their wire bytes.
    if ('http' in reply) {
      this.spreadHeaders(reply.http.headers);
      this.spreadBody(reply.http.body);
    }
    e.key = callKey(call);
  }

  /** Replaces the secrets of `c` with placeholders. */
  redact(c: Capture): void {
    const { request: req } = c;
    this.headerList(req.headers);
    this.bodyText(req.body);
    if (c.job) this.payload(c.job.payload);
    req.target = this.free(req.target);
    const effects = [...c.effects, ...c.boot, ...c.support];
    for (const { reply } of effects) {
      if (!('http' in reply)) continue;
      this.headerList(reply.http.headers);
      this.bodyText(reply.http.body);
    }
    // Replay gives recorded values and auth claims to the app as it gives replies.
    const values = [...Object.values(c.ticks.values), c.ticks.auth];
    for (const list of values) {
      list.forEach((v, i) => {
        this.blockedFields(v);
        list[i] = stringsIn(v, (t) => this.free(t));
      });
    }
    this.collect();
    this.spreadHeaders(req.headers);
    this.spreadBody(req.body);
    if (c.job) this.spreadBody(c.job.payload);
    req.target = this.spread(req.target);
    effects.forEach((e) => this.effect(e));
    for (const list of values) list.forEach((v, i) => { list[i] = stringsIn(v, (t) => this.spread(t)); });
    // The error text and the assert reason reach Cloud and notices in clear.
    this.collect();
    const { error } = c.outcome;
    if (error) {
      error.message = this.free(this.spread(error.message));
      if (error.frame !== null) error.frame = this.free(this.spread(error.frame));
    }
    if (c.outcome.capture_reason !== undefined) {
      c.outcome.capture_reason = this.free(this.spread(c.outcome.capture_reason));
    }
  }
}
