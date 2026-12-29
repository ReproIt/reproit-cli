// Record-time redaction, the same rules as crates/capsule/src/redact.rs: blocked headers, blocked
// JSON fields, and secret patterns become `tok_<16 hex>` (HMAC-SHA256 under a key that lives for
// one capture), the same secret gets the same placeholder everywhere, and call keys are
// computed again.
import { hmac } from '@noble/hashes/hmac.js';
import { sha256 } from '@noble/hashes/sha2.js';
import { callKey } from './calls.ts';
import { type Reading, UNREADABLE, unread } from './compressed.ts';
import { type Body, type Capture, type Effect, type Headers, hex } from './capsule.ts';
import { editJson } from './redact-json.ts';
import {
  FIELDS, type Json, MASK, encodings, fieldForm, findSecrets, isBlocked, isSecretName, isTokenCount, maskHex,
} from './redact-text.ts';
import { type Range, replace } from './scan.ts';

export { maskText } from './redact-text.ts';

const PLACEHOLDER = /^tok_[0-9a-f]{16}$/;
const MIN_SPREAD = 8;
/** A shorter secret is masked only as a whole word. Inside other words it is most often chance. */
const MIN_INSIDE = 4;
/** With more secrets than this, one pass over a text replaces those that occur in it. */
const MAX_SEARCHES = 32;
export const NO_LIMIT = Infinity;
const HEADERS = ['authorization', 'cookie', 'set-cookie', 'proxy-authorization', 'x-api-key',
  'x-auth-token', 'x-csrf-token', 'x-amz-security-token'];
// Exact names, so that a setting such as `cookieConsent` stays.
const COOKIE_FIELDS = ['cookie', 'cookies', 'setcookie'];

export interface RedactOptions { headers?: string[]; fields?: string[] }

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
/** Text has at least as many UTF-8 bytes as code units, so a long secret needs no copy. */
const canSpread = (text: string): boolean => text.length >= MIN_SPREAD || utf8Length(text) >= MIN_SPREAD;
const isWord = (c: string | undefined): boolean => /[\p{L}\p{N}]/u.test(c ?? '');

const byLength = (secrets: Iterable<string>): string[] => [...secrets].sort((a, b) => b.length - a.length);

export class Redactor {
  private readonly headers: string[];
  private readonly fields: string[];
  private readonly key = crypto.getRandomValues(new Uint8Array(32));
  /** Each secret and its placeholder. */
  private readonly found = new Map<string, string>();
  /** Where the secrets of a text are, because the second pass sees most texts again. */
  private readonly places = new Map<string, Range[]>();
  /** The placeholders given out, which a later rule must not take for a secret. */
  private readonly issued = new Set<string>();
  /** An encoded secret and its decoded form, which share one placeholder. */
  private readonly alias = new Map<string, string>();
  /** The secrets whose other forms are in `found`. A secret can be as long as a body. */
  private readonly encoded = new Set<string>();
  /** Secrets inside a text that holds JSON, which stay there. The app can use that text as it is,
   *  so a rewrite would break replay. Only the outcome text loses them. */
  private readonly inner = new Set<string>();
  /** The first pass finds the secrets and leaves each text as it is. */
  private collecting = false;
  private spreadList: string[] = [];
  private whole = new Set<string>();
  /** The lengths of the secrets with the same start, longest first. */
  private spreadHeads = new Map<string, number[]>();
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
    return this.collecting ? secret : token;
  }

  private note(secret: string): string {
    if (!this.issued.has(secret)) this.inner.add(secret);
    return secret;
  }

  private encodedToken(raw: string, secret: string): string {
    if (secret === raw || this.issued.has(raw)) return this.token(raw);
    // The rule that found it first knows best what a `+` means.
    if (this.collecting && this.alias.has(raw)) return raw;
    const token = this.token(secret);
    this.alias.set(raw, secret);
    this.found.set(raw, this.found.get(secret) ?? secret);
    return this.collecting ? raw : token;
  }

  private pairs(text: string): string {
    // The app decodes each value, so the decoded value is the secret that later calls hold.
    return maskPairs(text, this.fields, (raw) => this.encodedToken(raw, percentDecode(raw)));
  }

  private query(target: string): string {
    const at = target.indexOf('?');
    return at < 0 ? target : `${target.slice(0, at)}?${this.pairs(target.slice(at + 1))}`;
  }

  private checkTime(): void {
    if (performance.now() >= this.until) throw new Error('redaction took too long');
  }

  /** Replaces the secret patterns in `text`, and in JSON also the texts of the blocked fields.
   *  `nested` is for a queue event, whose messages are JSON in strings: there each scalar under a
   *  blocked name is replaced. Elsewhere the numbers and lists in such a string stay. */
  private free(text: string, nested = false): string {
    this.checkTime();
    const edited = editJson(text, (names, value, isNumber, inList) => {
      const hide = (s: string): string => (nested ? this.token(s) : this.note(s));
      const name = names.at(-1) ?? '';
      const cookie = names.map(fieldForm).find((form) => COOKIE_FIELDS.includes(form));
      let hidden = value;
      if (cookie) hidden = cookieField(cookie, value, hide) as string;
      else if (value && !(isNumber && isTokenCount(this.fields, name, Number(value)))) {
        if (!isNumber && !inList && isSecretName(this.fields, name)) return this.token(value);
        if ((nested ? names : [name]).some((n) => isBlocked(this.fields, n))) hidden = hide(value);
      }
      return hidden !== value || isNumber ? hidden : this.free(value, nested);
    });
    if (edited !== null) return edited;
    const places = this.places.get(text) ?? findSecrets(text, this.fields, 'app');
    this.places.set(text, places);
    // In a URL, a `+` of a token stays or is encoded. It is never a space.
    return replace(text, places, (s) =>
      this.encodedToken(s, percentDecode(s.replaceAll('+', '%2B'))));
  }

  /** Rewrites the blocked fields in place. */
  private blockedFields(value: Json, fields: string[] = this.fields): boolean {
    if (!value || typeof value !== 'object') return false;
    let changed = false;
    const obj = value as Record<string, Json>;
    for (const [k, x] of Object.entries(obj)) {
      const form = fieldForm(k);
      if (COOKIE_FIELDS.includes(form)) {
        const clean = cookieField(form, x, (s) => this.token(s));
        changed ||= JSON.stringify(clean) !== JSON.stringify(x);
        obj[k] = clean;
      } else if (!isBlocked(fields, k)) {
        if (this.blockedFields(x, fields)) changed = true;
      } else if (x !== null && x !== '' && !isTokenCount(fields, k, x)) {
        this.listSecrets(x);
        obj[k] = this.token(typeof x === 'string' ? x : JSON.stringify(x));
        changed = true;
      }
    }
    return changed;
  }

  /** Finds each secret inside the list or object of a blocked field. The field goes whole, but the
   *  app uses the values one by one. */
  private listSecrets(value: Json): void {
    if (!Array.isArray(value)) {
      if (value && typeof value === 'object') this.blockedFields(structuredClone(value));
      return;
    }
    for (const item of value) {
      if (typeof item === 'number' || (item && typeof item === 'string')) this.token(String(item));
      else this.listSecrets(item);
    }
  }

  private headerList(headers: Headers): void {
    for (const h of headers) {
      const name = h[0].toLowerCase();
      h[1] = this.headers.includes(name) ? blockedHeader(name, h[1], (s) => this.token(s)) : this.free(h[1]);
    }
  }

  private bodyText(headers: Headers, body: Body, nested = false): void {
    const kind = bodyKind(headers);
    if (!('text' in body) || kind === 'opaque') return;
    try {
      const json = JSON.parse(body.text) as Json;
      if (this.blockedFields(json)) body.text = JSON.stringify(json);
    } catch {
      // A JSON body under a form content type, as `curl -d` sends it, is JSON above.
      if (kind === 'form') body.text = this.pairs(body.text);
    }
    body.text = this.free(body.text, nested);
  }

  /** Replaces the found secrets. The app can send on a string of a body as it is, so a string has
   *  the same result inside the body and alone. */
  private spread(text: string): string {
    // A secret can be a JSON text itself, which goes whole.
    if (this.whole.has(text)) return this.found.get(text)!;
    const edited = editJson(text, (_names, value) => this.spread(value));
    if (edited !== null) return edited;
    if (this.spreadList.length > MAX_SEARCHES) return this.scan(text);
    let out = text;
    for (const s of this.spreadList) {
      this.checkTime();
      if (out.includes(s)) out = out.replaceAll(s, this.found.get(s)!);
    }
    return out;
  }

  /** Replaces many secrets in one pass, the longest one at each place. Thousands of secrets can
   *  have the same start, but they have few lengths. */
  private scan(text: string): string {
    let out = '';
    let copied = 0;
    for (let at = 0; at < text.length;) {
      if (at % 1024 === 0) this.checkTime();
      let end = at;
      for (const head of this.headLengths) {
        const lengths = this.spreadHeads.get(text.slice(at, at + head));
        const length = lengths?.find((n) => this.whole.has(text.slice(at, at + n)));
        if (!length) continue;
        end = at + length;
        out += text.slice(copied, at) + this.found.get(text.slice(at, end))!;
        copied = end;
        break;
      }
      at = Math.max(end, at + 1);
    }
    return out + text.slice(copied);
  }

  private spreadValue(value: Json): Json {
    if (typeof value === 'number') {
      const text = this.spread(String(value));
      return text === String(value) ? value : text;
    }
    if (typeof value === 'string') return this.spread(value);
    if (Array.isArray(value)) return value.map((v) => this.spreadValue(v));
    if (!value || typeof value !== 'object') return value;
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, this.spreadValue(v)]));
  }

  private spreadHeaders(headers: Headers): void {
    for (const h of headers) h[1] = this.spread(h[1]);
  }

  private spreadBody(body: Body, headers: Headers = []): void {
    if ('text' in body && bodyKind(headers) !== 'opaque') body.text = this.spread(body.text);
  }

  /** Sets the secrets to spread, longest first, so that a secret that holds another goes whole. */
  private collect(outcome = false, left = new Set<string>()): void {
    for (const s of [...this.found.keys()]) {
      // The forms of an encoded secret come from its decoded form.
      if (this.alias.has(s) || this.encoded.has(s)) continue;
      this.encoded.add(s);
      for (const form of encodings(s)) {
        if (this.found.has(form)) continue;
        this.alias.set(form, s);
        this.found.set(form, this.found.get(s)!);
      }
    }
    // The minimum counts UTF-8 bytes, as in Rust, so a head can be shorter than the minimum.
    // An app gets a short secret decoded, where it stays, so its longer encoded form stays too,
    // except in the outcome text.
    const long = [...this.found.keys()].filter((s) => canSpread(s)
      && !left.has(this.alias.get(s) ?? s)
      && (outcome || canSpread(this.alias.get(s) ?? s)));
    this.spreadList = byLength(long);
    this.whole = new Set(long);
    this.spreadHeads = new Map();
    this.headLengths = new Set();
    for (const s of this.spreadList) {
      const head = s.slice(0, MIN_SPREAD);
      this.headLengths.add(head.length);
      const same = this.spreadHeads.get(head);
      if (!same) this.spreadHeads.set(head, [s.length]);
      else if (!same.includes(s.length)) same.push(s.length);
    }
  }

  /** The outcome text, which leaves the sealed bytes. Secrets that are too short to spread get one
   *  fixed mask, because the hash of an assert reason must not change with the key of a capture. */
  private outcomeText(input: string): string {
    // Hex goes first, because a short secret can match a part of it by chance.
    const clean = maskHex(this.free(this.spread(input)), this.fields);
    const short = new Set([...this.found.keys()].filter((s) => s && !canSpread(s)));
    if (!short.size) return clean;
    const text = [...clean];
    const lengths = [...new Set([...short].map((s) => [...s].length))].sort((a, b) => b - a);
    let out = '';
    for (let at = 0; at < text.length;) {
      if (at % 65_536 === 0) this.checkTime();
      // The digits of a placeholder can hold a short number by chance.
      const placeholder = text[at] === 't' ? text.slice(at, at + 20).join('') : '';
      if (PLACEHOLDER.test(placeholder)) {
        out += placeholder;
        at += 20;
        continue;
      }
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

  /** Applies the field and pattern rules to all that replay gives the app. */
  private received(c: Capture): void {
    const { request: req } = c;
    this.headerList(req.headers);
    this.bodyText(req.headers, req.body);
    if (c.job) this.bodyText([], c.job.payload, true);
    req.target = this.free(this.query(req.target));
    for (const { reply } of [...c.effects, ...c.boot, ...c.support]) {
      if (!('http' in reply)) continue;
      this.headerList(reply.http.headers);
      this.bodyText(reply.http.headers, reply.http.body);
    }
    // Replay gives recorded values to the app as it gives replies.
    for (const list of Object.values(c.ticks.values)) {
      this.blockedFields(list);
      list.forEach((v, i) => { list[i] = stringsIn(v, (t) => this.free(t)); });
    }
  }

  /** The claims that `verify_auth` returned. The app compares them, and a name such as
   *  `authTokenType` does not say that its value is a secret, so a value under a blocked name
   *  stays in the claims. It still leaves every other part of the capture and every output. A
   *  secret pattern, and a field that the user configured, are replaced in the claims too. */
  private claims(auth: Json[]): void {
    this.blockedFields(auth, this.fields.slice(FIELDS.length));
    auth.forEach((v, i) => { auth[i] = stringsIn(v, (t) => this.free(t)); });
    if (this.collecting) this.blockedFields(structuredClone(auth));
  }

  /** Finds the secrets inside compressed bodies. The bytes stay as they are, so these secrets
   *  are `inner` ones: only the texts that leave the sealed bytes lose them. */
  private compressed({ texts }: Reading): void {
    for (const [headers, text] of texts) {
      const reader = new Redactor({ headers: this.headers, fields: this.fields }, this.until);
      reader.bodyText(headers, { text });
      for (const secret of [...reader.found.keys(), ...reader.inner]) this.inner.add(secret);
      for (const [raw, secret] of reader.alias) this.alias.set(raw, secret);
    }
  }

  /** Replaces the secrets of `c` with placeholders. `reading` holds its decoded compressed bodies.
   *  Without one, a compressed body counts as unreadable. */
  redact(c: Capture, reading: Reading = unread(c)): void {
    // First only find the secrets. All texts then lose them in the same order, so a text that the
    // app got and sent on is the same in both places, also when two secrets overlap.
    this.collecting = true;
    this.received(structuredClone(c));
    const others = new Set(this.found.keys());
    this.claims(structuredClone(c.ticks.auth));
    // Secrets that only a claim name gave away stay in the claims.
    const claimOnly = new Set([...this.found.keys()].filter((s) => !others.has(s)));
    this.collecting = false;
    this.collect();
    const { request: req } = c;
    this.spreadHeaders(req.headers);
    this.spreadBody(req.body, req.headers);
    if (c.job) this.spreadBody(c.job.payload);
    req.target = this.spread(req.target);
    [...c.effects, ...c.boot, ...c.support].forEach((e) => this.effect(e));
    for (const list of Object.values(c.ticks.values)) {
      list.forEach((v, i) => { list[i] = this.spreadValue(v); });
    }
    this.collect(false, claimOnly);
    c.ticks.auth.forEach((v, i) => { c.ticks.auth[i] = this.spreadValue(v); });
    this.collect();
    this.received(c);
    this.claims(c.ticks.auth);
    // The error text and the assert reason reach Cloud and notices in clear.
    this.compressed(reading);
    for (const secret of this.inner) this.token(secret);
    this.collect(true);
    const { error } = c.outcome;
    if (error) {
      error.message = this.outcomeText(error.message);
      // A frame is a place in the code and part of the fingerprint, so a short match is chance.
      if (error.frame !== null) error.frame = this.free(this.spread(error.frame));
    }
    if (c.outcome.capture_reason !== undefined) {
      c.outcome.capture_reason = this.outcomeText(c.outcome.capture_reason);
    }
    if (reading.unreadable) {
      if (error) error.message = UNREADABLE;
      if (c.outcome.capture_reason !== undefined) c.outcome.capture_reason = UNREADABLE;
    }
  }
}
