// Secrets in free text: the rules of scan.ts, and `name: "value"` pairs with a blocked name. The
// port of crates/capsule/src/redact/text.rs.
import { type Range, type Reader, find, replace } from './scan.ts';

export const MASK = '[REDACTED]';
export const FIELDS = ['password', 'passwd', 'secret', 'token', 'apikey', 'accesskey', 'privatekey',
  'credential', 'authorization', 'cardnumber', 'cvv', 'ssn'];
// Values with a secret name in a text that is only read, such as an error message: a number, a
// value without quotes, and the value of a unique column in a driver error. Record time leaves
// them, because in the code or the markup of a reply they are most often no secrets. The last two
// take the rest of the line when they fail, since no later start in it can succeed.
const NUMBER = /(?<![A-Za-z0-9_.-])(?<name>[A-Za-z0-9_.-]+)(?:\\*["'])?\p{White_Space}*[:=]\p{White_Space}*(?<value>-?[0-9][0-9.]*)/dgu;
const BARE = /(?<![A-Za-z0-9_.-])(?<name>[A-Za-z0-9_.-]+)=(?<value>\\*[^\p{White_Space}&;"'\\][^\p{White_Space}&;"']*)/dgu;
const DRIVER = [
  /Key \((?:(?<name>[^\r\n=]+)\)=\((?<value>[^\r\n]+?)\) (?:already|is not|conflicts)|[^\r\n]*)/dg,
  /Duplicate entry '(?:(?<value>[^\r\n]+?)' for key '(?<name>[^'\r\n]+)'|[^\r\n]*)/dg,
];
/** Bytes in hex, as `reproit show` (`0x`) and Postgres (`\x`) write them. */
const HEX = /(?:0x|\\x)((?:[0-9A-Fa-f]{2}){4,})/g;
// A name, then `:` or `=`, up to the opening quote: `name='`, `"name": "`, and escaped forms.
const QUOTED = /(?<![A-Za-z0-9_.-])([A-Za-z0-9_.-]+)(?:\\*["'])?\]?[ \t]*[:=][ \t]*(\\*)(["'])/g;
// A whole backslash run is one step, so that a long run is not scanned again from each of them.
const VALUE_STOP = /\\+["']?|["'\r\n]/g;

export type Json = unknown;

export const fieldForm = (name: string): string => name.replace(/[-_.]/g, '').toLowerCase();

export const isBlocked = (fields: string[], name: string): boolean => {
  const form = fieldForm(name);
  return fields.some((f) => form.includes(f));
};

/** A count such as `max_tokens: 100` or `token_version: 1`, which only the built-in `token`
 *  matches. A name that ends in `token` can hold a one-time code, so it stays blocked. */
export function isTokenCount(fields: string[], name: string, value: Json): boolean {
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

export const isSecretName = (fields: string[], name: string): boolean => {
  const form = fieldForm(name);
  return isBlocked(fields, name) || form.endsWith('pwd') || form === 'reproitkey';
};
/** Record time leaves a PIN, because `pin` can also be a place on a map. */
const isPin = (name: string): boolean => fieldForm(name).endsWith('pin');

/** The quoted values of the names that `isSecret` takes, such as `password='a b'` or
 *  `{"token":"x"}`. */
function quotedValues(text: string, isSecret: (name: string) => boolean): Range[] {
  const out: Range[] = [];
  QUOTED.lastIndex = 0;
  for (let m = QUOTED.exec(text); m; m = QUOTED.exec(text)) {
    const [head, name = '', slashes = '', quote = ''] = m;
    if (!isSecret(name)) continue;
    const start = m.index + head.length;
    const end = valueEnd(text, start, quote, slashes.length);
    if (end > start) out.push([start, end]);
    QUOTED.lastIndex = end;
  }
  return out;
}

/** Where the secrets of `text` are. */
export const findSecrets = (text: string, fields: string[], reader: Reader): Range[] =>
  quotedValues(text, (name) => isSecretName(fields, name)).concat(find(text, reader));
const maskPerson = (text: string, fields: string[]): string =>
  replace(text, findSecrets(text, fields, 'person'), () => MASK);

/** Masks bytes in hex that name a secret or hold a token, because no pattern can read them. */
export function maskHex(text: string, fields: string[]): string {
  return text.replace(HEX, (whole, digits: string) => {
    const bytes = Uint8Array.from(digits.match(/../g) ?? [], (pair) => parseInt(pair, 16));
    const plain = new TextDecoder().decode(bytes);
    const named = plain.split(/[^\p{L}\p{N}_-]/u).some((w) => isSecretName(fields, w) || isPin(w));
    const hides = named || maskPerson(plain, fields) !== plain;
    return hides ? whole.slice(0, -digits.length) + MASK : whole;
  });
}

function maskNamed(text: string, re: RegExp, isSecret: (name: string, value: string) => boolean): string {
  let out = '';
  let last = 0;
  for (const m of text.matchAll(re)) {
    const { name, value } = m.groups ?? {};
    const span = m.indices?.groups?.['value'];
    if (name === undefined || value === undefined || !span || !isSecret(name, value)) continue;
    out += text.slice(last, span[0]) + MASK;
    last = span[1];
  }
  return out + text.slice(last);
}

/** Masks the secrets of a free text that is only read, for example in a failure notice. */
export function maskText(text: string): string {
  let out = maskHex(maskPerson(text, FIELDS), FIELDS);
  out = replace(out, quotedValues(out, isPin), () => MASK);
  const named = (name: string, value: string): boolean =>
    !(/^-?[0-9][0-9.]*$/.test(value) && isTokenCount(FIELDS, name, 0))
    && (isSecretName(FIELDS, name) || isPin(name));
  out = maskNamed(out, NUMBER, named);
  out = maskNamed(out, BARE, (name) => {
    const form = fieldForm(name);
    return isSecretName([], form) || isPin(form) || FIELDS.some((f) => form.endsWith(f));
  });
  return DRIVER.reduce((all, re) => maskNamed(all, re, named), out);
}

/** The other forms of a secret: in JSON, in JSON inside JSON, and percent encoded. An app that got
 *  it in one form can send it in another. */
export function encodings(secret: string): string[] {
  // Half of a surrogate pair has no percent encoding.
  if (/^[A-Za-z0-9_.~-]*$/.test(secret) || /[\uD800-\uDFFF]/u.test(secret)) return [];
  const json = (text: string): string => JSON.stringify(text).slice(1, -1);
  const script = encodeURIComponent(secret);
  const strict = script.replace(/[!'()*]/g, (c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`);
  const percent = [...new Set([strict, script, strict.replaceAll('%2F', '/')])]
    .flatMap((t) => [t, t.replace(/%../g, (pair) => pair.toLowerCase())])
    .flatMap((t) => [t, t.replaceAll('%20', '+')]);
  return [...new Set([json(secret), json(json(secret)), ...percent])].filter((t) => t !== secret);
}
