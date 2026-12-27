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
/** A shorter secret is masked only as a whole word. Inside other words it is most often chance. */
const MIN_INSIDE = 4;
/** With more secrets than this, one pass over a text finds those that occur in it. */
const MAX_SEARCHES = 32;
export const NO_LIMIT = Infinity;
const HEADERS = ['authorization', 'cookie', 'set-cookie', 'proxy-authorization', 'x-api-key',
  'x-auth-token', 'x-csrf-token', 'x-amz-security-token'];
const FIELDS = ['password', 'passwd', 'secret', 'token', 'apikey', 'accesskey', 'privatekey',
  'credential', 'authorization', 'cardnumber', 'cvv', 'ssn'];
// Exact names, so that a setting such as `cookieConsent` stays.
const COOKIE_FIELDS = ['cookie', 'cookies', 'setcookie'];
// Group 1, when present, is the secret part of the match. This engine backtracks, so a pattern
// with an `end` group always matches, up to where no later start can succeed, and counts only
// when `end` is set. That keeps it linear.
const PATTERNS = [
  /[?&](?:x-amz-[a-z0-9-]+|signature|expires|awsaccesskeyid|sig|token|access_token)=([^&\s"']+)/dgi,
  /:\/\/([^/\s@"']+)@/dg,
  /\breproit_live_[A-Za-z0-9_-]+/dg,
  /-----BEGIN [A-Z ]*PRIVATE KEY-----(?:[\s\S]*?(?<end>-----END [A-Z ]*PRIVATE KEY-----)|[\s\S]*)/dg,
  /\bbearer\s+([A-Za-z0-9._~+/=-]+)/dgi,
  /\beyJ[A-Za-z0-9_-]+(?<end>\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*)?/dg,
  // Vendor prefixes: text that sticks to the front must not hide the token.
  /\b(?:AKIA|ASIA)[0-9A-Z]{16}/dg,
  /(?:gh[pousr]_|github_pat_)[A-Za-z0-9_]{16,}(?:\.[A-Za-z0-9_-]+)*/dg,
  /(?:xox[abp]|xapp)-[A-Za-z0-9-]{10,}/dg,
  /AIza[A-Za-z0-9_-]{30,}/dg,
  /glpat-[A-Za-z0-9_-]{16,}(?:\.[A-Za-z0-9_-]+)*/dg,
  /npm_[A-Za-z0-9]{30,}/dg,
  /whsec_[A-Za-z0-9+/=]{16,}/dg,
  /\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9_-]+/dg,
  /\bsk-[A-Za-z0-9_-]{8,}/dg,
  /\bcookie:\s*([^\r\n]+)/dgi,
  // `_` also starts a name, as in `client_secret=`. A leading backslash is an escaped quote.
  /(?:\b|_)(?:password|passwd|pwd|secret|api_key|apikey|token|reproit_key)\s*=\s*(\\*[^\s&;"'\\][^\s&;"']*)/dgi,
];
// A name, then `:` or `=`, up to the opening quote: `name='`, `"name": "`, and escaped forms.
const QUOTED = /(?<![A-Za-z0-9_.-])([A-Za-z0-9_.-]+)(?:\\*["'])?\]?[ \t]*[:=][ \t]*(\\*)(["'])/g;
// A whole backslash run is one step, so that a long run is not scanned again from each of them.
const VALUE_STOP = /\\+["']?|["'\r\n]/g;

export interface RedactOptions { headers?: string[]; fields?: string[] }
type Json = unknown;

const fieldForm = (name: string): string => name.replace(/[-_.]/g, '').toLowerCase();

const isBlocked = (fields: string[], name: string): boolean => {
  const form = fieldForm(name);
  return fields.some((f) => form.includes(f));
};

/** A count such as `max_tokens: 100` or `token_version: 1`, which only the built-in `token`
 *  matches. A name that ends in `token` can hold a one-time code, so it stays blocked. */
function isTokenCount(fields: string[], name: string, value: Json): boolean {
  const form = fieldForm(name);
  const hits = fields.filter((f) => form.includes(f));
  return typeof value === 'number' && !form.endsWith('token') && hits.length === 1 && hits[0] === 'token';
}

/** The end of a quoted value whose opening quote follows `depth` backslashes: the quote with the
 *  same escaping, a quote of an outer string, or the end of the line, so an unterminated value is
 *  masked too. */
function valueEnd(text: string, from: number, quote: string, depth: number): number {
  VALUE_STOP.lastIndex = from;
  for (let m = VALUE_STOP.exec(text); m; m = VALUE_STOP.exec(text)) {
    const last = m[0].at(-1);
    if (last === '\r' || last === '\n') return m.index;
    if (last !== quote) continue;
    const slashes = m[0].length - 1;
    if (slashes < depth) return m.index;
    if (slashes % (2 * depth + 2) === depth) return m.index + slashes - depth;
  }
  return text.length;
}

/** Quoted values of blocked names, such as `password='a b'` or `{"token":"x"}`. */
function replaceQuoted(text: string, fields: string[], with_: (secret: string) => string): string {
  let out = '';
  let copied = 0;
  QUOTED.lastIndex = 0;
  for (let m = QUOTED.exec(text); m; m = QUOTED.exec(text)) {
    const [head, name = '', slashes = '', quote = ''] = m;
    const form = fieldForm(name);
    if (!isBlocked(fields, name) && !form.endsWith('pwd') && form !== 'reproitkey') continue;
    const start = m.index + head.length;
    const end = valueEnd(text, start, quote, slashes.length);
    if (end > start) {
      out += text.slice(copied, start) + with_(text.slice(start, end));
      copied = end;
    }
    QUOTED.lastIndex = end;
  }
  return out + text.slice(copied);
}

function replacePatterns(text: string, fields: string[], with_: (secret: string) => string): string {
  let out = replaceQuoted(text, fields, with_);
  for (const re of PATTERNS) {
    let next = '';
    let last = 0;
    for (const m of out.matchAll(re)) {
      if (m.groups && m.groups['end'] === undefined) continue;
      const [from, to] = (m.groups ? undefined : m.indices?.[1]) ?? m.indices?.[0] ?? [0, 0];
      next += out.slice(last, from) + with_(out.slice(from, to));
      last = to;
    }
    out = next + out.slice(last);
  }
  return out;
}

/** Masks secret patterns in free text, for example in a failure notice. */
export const maskText = (text: string): string => replacePatterns(text, FIELDS, () => MASK);

/** Form decoding: `+` is a space, and a `%` with no two hex digits stays. */
const percentDecode = (text: string): string => text.replaceAll('+', ' ')
  .replace(/(?:%[0-9a-fA-F]{2})+/g, (run) =>
    new TextDecoder().decode(Uint8Array.from(run.slice(1).split('%'), (h) => parseInt(h, 16))));

/** `name=value` pairs joined by `&` (a query or a form body) with the values of blocked names
 *  rewritten. Every other byte stays. */
function maskPairs(text: string, fields: string[], with_: (raw: string) => string): string {
  return text.split('&').map((pair) => {
    const at = pair.indexOf('=');
    const blocked = at >= 0 && at < pair.length - 1
      && isBlocked(fields, percentDecode(pair.slice(0, at)));
    return blocked ? `${pair.slice(0, at)}=${with_(pair.slice(at + 1))}` : pair;
  }).join('&');
}

/** `opaque` is gRPC or protobuf: length prefixed bytes that a rewrite would break. */
function bodyKind(headers: Headers): 'opaque' | 'form' | 'other' {
  const value = headers.find(([name]) => name.toLowerCase() === 'content-type')?.[1] ?? '';
  const mime = (value.split(';')[0] ?? '').trim().toLowerCase();
  if (mime === 'application/x-www-form-urlencoded') return 'form';
  const opaque = mime.startsWith('application/grpc') || mime.endsWith('+proto')
    || /^application\/(x-|vnd\.google\.)?protobuf$/.test(mime);
  return opaque ? 'opaque' : 'other';
}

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

const utf8 = new TextEncoder();
const utf8Length = (text: string): number => utf8.encode(text).length;
const isWord = (c: string | undefined): boolean => /[\p{L}\p{N}]/u.test(c ?? '');

const byLength = (secrets: Iterable<string>): string[] => [...secrets].sort((a, b) => b.length - a.length);

export class Redactor {
  private readonly headers: string[];
  private readonly fields: string[];
  private readonly key = crypto.getRandomValues(new Uint8Array(32));
  /** Each secret and its placeholder. */
  private readonly found = new Map<string, string>();
  /** The placeholders given out, which a later rule must not take for a secret. */
  private readonly issued = new Set<string>();
  /** A percent encoded secret and its decoded form, which share one placeholder. */
  private readonly alias = new Map<string, string>();
  private spreadList: string[] = [];
  private spreadHeads = new Map<string, string[]>();
  private headLengths = new Set<number>();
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
    if (this.issued.has(secret)) return secret;
    let token = this.found.get(secret);
    if (token === undefined) {
      const mac = hmac(sha256, this.key, new TextEncoder().encode(secret));
      token = `tok_${hex(mac.slice(0, 8))}`;
      this.found.set(secret, token);
      this.issued.add(token);
    }
    return token;
  }

  /** The placeholder of a query or form value. The app decodes it, so the decoded value is the
   *  secret that later calls hold. */
  private pairToken(raw: string): string {
    const secret = percentDecode(raw);
    const token = this.token(secret);
    if (secret !== raw && !this.issued.has(raw)) {
      this.alias.set(raw, secret);
      this.found.set(raw, token);
    }
    return token;
  }

  private pairs(text: string): string {
    return maskPairs(text, this.fields, (raw) => this.pairToken(raw));
  }

  private query(target: string): string {
    const at = target.indexOf('?');
    return at < 0 ? target : `${target.slice(0, at)}?${this.pairs(target.slice(at + 1))}`;
  }

  private checkTime(): void {
    if (performance.now() >= this.until) throw new Error('redaction took too long');
  }

  private free(text: string): string {
    this.checkTime();
    return replacePatterns(text, this.fields, (s) => this.token(s));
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
        } else if (!isBlocked(this.fields, k)) walk(x);
        else if (x !== null && x !== '' && !isTokenCount(this.fields, k, x)) {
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

  private bodyText(headers: Headers, body: Body): void {
    const kind = bodyKind(headers);
    if (!('text' in body) || kind === 'opaque') return;
    try {
      const json = JSON.parse(body.text) as Json;
      if (this.blockedFields(json)) body.text = JSON.stringify(json);
    } catch {
      // A JSON body under a form content type, as `curl -d` sends it, is JSON above.
      if (kind === 'form') body.text = this.pairs(body.text);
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
      if (out.includes(s)) out = out.replaceAll(s, this.token(this.alias.get(s) ?? s));
    }
    return out;
  }

  /** The secrets to look for in `text`, longest first. A search for each one is too slow for a body
   *  with thousands of secrets, so then their first characters are looked up at each position. */
  private occurring(text: string): string[] {
    if (this.spreadList.length <= MAX_SEARCHES) return this.spreadList;
    const hits = new Set<string>();
    for (let at = 0; at < text.length; at++) {
      if (at % 65_536 === 0) this.checkTime();
      for (const length of this.headLengths) {
        const same = this.spreadHeads.get(text.slice(at, at + length));
        if (!same) continue;
        this.checkTime();
        for (const s of same) if (!hits.has(s) && text.startsWith(s, at)) hits.add(s);
      }
    }
    return byLength(hits);
  }

  private spreadHeaders(headers: Headers): void {
    for (const h of headers) h[1] = this.spread(h[1]);
  }

  private spreadBody(body: Body, headers: Headers = []): void {
    if ('text' in body && bodyKind(headers) !== 'opaque') body.text = this.spread(body.text);
  }

  /** Sets the secrets to spread, longest first, so that a secret that holds another goes whole. */
  private collect(): void {
    // The minimum counts UTF-8 bytes, as in Rust, so a head can be shorter than the minimum.
    const long = [...this.found.keys()].filter((s) => utf8Length(s) >= MIN_SPREAD);
    this.spreadList = byLength(long);
    this.spreadHeads = new Map();
    this.headLengths = new Set();
    for (const s of this.spreadList) {
      const head = s.slice(0, MIN_SPREAD);
      this.headLengths.add(head.length);
      const same = this.spreadHeads.get(head);
      if (same) same.push(s);
      else this.spreadHeads.set(head, [s]);
    }
  }

  /** The outcome text, which leaves the sealed bytes. Secrets that are too short to spread get one
   *  fixed mask, because the hash of an assert reason must not change with the key of a capture. */
  private outcomeText(input: string): string {
    const clean = this.free(this.spread(input));
    const short = new Set([...this.found.keys()].filter((s) => s && utf8Length(s) < MIN_SPREAD));
    if (!short.size) return clean;
    const text = [...clean];
    const lengths = [...new Set([...short].map((s) => [...s].length))].sort((a, b) => b - a);
    let out = '';
    for (let at = 0; at < text.length;) {
      if (at % 65_536 === 0) this.checkTime();
      const hit = lengths.find((length) => {
        const word = text.slice(at, at + length).join('');
        if (!short.has(word)) return false;
        const end = at + length;
        return utf8Length(word) >= MIN_INSIDE
          || (!(isWord(text[at]) && isWord(text[at - 1])) && !(isWord(text[end - 1]) && isWord(text[end])));
      });
      out += hit ? MASK : text[at];
      at += hit ?? 1;
    }
    return out;
  }

  private effect(e: Effect): void {
    const { call, reply } = e;
    if ('http' in call) {
      this.headerList(call.http.headers);
      this.spreadHeaders(call.http.headers);
      call.http.url = this.spread(call.http.url);
      this.spreadBody(call.http.body, call.http.headers);
    } else if ('postgres' in call) {
      for (const step of call.postgres.steps) {
        step.sql = this.spread(step.sql);
        for (const p of step.params) if (p) this.spreadBody(p);
      }
    } else call.redis.args.forEach((arg) => this.spreadBody(arg));
    // Database and cache replies stay exact: encryption covers their wire bytes.
    if ('http' in reply) {
      this.spreadHeaders(reply.http.headers);
      this.spreadBody(reply.http.body, reply.http.headers);
    }
    e.key = callKey(call);
  }

  /** Replaces the secrets of `c` with placeholders. */
  redact(c: Capture): void {
    const { request: req } = c;
    this.headerList(req.headers);
    this.bodyText(req.headers, req.body);
    if (c.job) this.payload(c.job.payload);
    req.target = this.free(this.query(req.target));
    const effects = [...c.effects, ...c.boot, ...c.support];
    for (const { reply } of effects) {
      if (!('http' in reply)) continue;
      this.headerList(reply.http.headers);
      this.bodyText(reply.http.headers, reply.http.body);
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
    this.spreadBody(req.body, req.headers);
    if (c.job) this.spreadBody(c.job.payload);
    req.target = this.spread(req.target);
    effects.forEach((e) => this.effect(e));
    for (const list of values) list.forEach((v, i) => { list[i] = stringsIn(v, (t) => this.spread(t)); });
    // The error text and the assert reason reach Cloud and notices in clear.
    this.collect();
    const { error } = c.outcome;
    if (error) {
      error.message = this.outcomeText(error.message);
      // A frame is a place in the code and part of the fingerprint, so a short match is chance.
      if (error.frame !== null) error.frame = this.free(this.spread(error.frame));
    }
    if (c.outcome.capture_reason !== undefined) {
      c.outcome.capture_reason = this.outcomeText(c.outcome.capture_reason);
    }
  }
}
