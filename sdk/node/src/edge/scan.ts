// The port of crates/capsule/src/redact/scan.rs. The rules of patterns.ts run over a view of the
// text with its escapes decoded. Offsets are UTF-16 indexes.
import patterns from './patterns.ts';

/** The replayed app needs all next to a secret, so there a control character ends a token. A
 *  person or a log does not, so there a token that a control character splits is still found. */
export type Reader = 'app' | 'person';
export type Range = [start: number, end: number];

interface RuleText {
  start: string; escapes?: string; ignore_case?: boolean; only?: string; head: string; tail: string;
}
const rules: readonly RuleText[] = patterns.rules;
/** `\s` as Rust reads it. In JavaScript it has U+FEFF and not U+0085. */
const spaces = (rule: string): string =>
  rule.replaceAll('\\s', '\\p{White_Space}').replaceAll('\\S', '\\P{White_Space}');
// The `u` flag folds case as Rust does.
const RULES = rules.filter((rule) => rule.only !== 'cloud').map((rule) => {
  const flags = rule.ignore_case ? 'iu' : 'u';
  return {
    start: rule.start,
    keep: rule.escapes === 'keep',
    head: new RegExp(spaces(rule.head), `g${flags}`),
    tail: new RegExp(spaces(rule.tail), `y${flags}`),
  };
});
// No names on the groups: with them, V8 makes one more object for each escape, and a text can be
// all escapes. The groups are a control, a mark, and a code.
const ESCAPE = new RegExp(patterns.escape.replaceAll(/\?<[a-z]+>/g, ''), 'gu');
/** Stands for an escape in the view that is no part of a token. */
const BREAK = '\u0001';
const TOKEN = /^[A-Za-z0-9+/=_.~-]$/;
/** The text with its escapes decoded. Escape `i` is at `from[i]..to[i]` in it, and at
 *  `textFrom[i]..textTo[i]` in the text. Numbers, not an object for each escape, because a text
 *  can be all escapes. `raw` and `codes` tell if it has a control character and an escaped one. */
interface View {
  text: string; from: number[]; to: number[]; textFrom: number[]; textTo: number[]; raw: boolean; codes: boolean;
}

/** The character of an escape when a token can hold it. */
function decoded(escape: string): string {
  if (escape === '\\/') return '/';
  // The digits follow `%`, or else `\u` or `\x`.
  const char = String.fromCharCode(parseInt(escape.slice(escape[0] === '%' ? 1 : 2), 16));
  return TOKEN.test(char) ? char : BREAK;
}

/** `keep` leaves escaped characters as they are. A raw control character goes in each view. */
function view(text: string, reader: Reader, keep: boolean): View {
  const seen: View = { text: '', from: [], to: [], textFrom: [], textTo: [], raw: false, codes: false };
  // Joined at the end, because V8 is slow to flatten a text that grew by very many small parts.
  const parts: string[] = [];
  let shorter = 0;
  let copied = 0;
  // `matchAll` copies the pattern at each call, and a redaction has a call for each JSON string.
  ESCAPE.lastIndex = 0;
  for (let found = ESCAPE.exec(text); found; found = ESCAPE.exec(text)) {
    const [raw, control, , code] = found;
    // The letter of `\n` can also be the first one of a token in a path: `C:\npm_x`.
    let as = raw;
    if (control !== undefined) {
      as = reader === 'app' ? BREAK : '';
      seen.raw = true;
    } else if (code !== undefined) {
      if (!keep) as = decoded(raw);
      seen.codes = true;
    }
    const from = found.index - shorter;
    seen.from.push(from);
    seen.to.push(from + as.length);
    seen.textFrom.push(found.index);
    seen.textTo.push(found.index + raw.length);
    // Most escapes stay, and a text full of them must not become very many parts.
    if (as === raw) continue;
    parts.push(text.slice(copied, found.index), as);
    copied = found.index + raw.length;
    shorter += raw.length - as.length;
  }
  parts.push(text.slice(copied));
  seen.text = parts.join('');
  return seen;
}

/** How many of the first `places` `holds` takes. It takes none after the first that it rejects. */
function count(places: number[], holds: (place: number) => boolean): number {
  let low = 0;
  let high = places.length;
  while (low < high) {
    const middle = (low + high) >> 1;
    if (holds(places[middle]!)) low = middle + 1;
    else high = middle;
  }
  return low;
}

/** True when a token can start at `at`. A word also starts after an escape, whose last letter
 *  sticks to it. */
function starts({ text, to }: View, start: string, at: number): boolean {
  // No regular expression, because a text can be all heads of a rule.
  const before = text[at - 1] ?? '';
  const inWord = (before >= '0' && before <= '9') || (before >= 'A' && before <= 'Z')
    || (before >= 'a' && before <= 'z') || before === '_';
  return start === 'any' || !inWord
    || (start === 'part' && before === '_') || to[count(to, (end) => end < at)] === at;
}

function inText({ from, to, textFrom, textTo }: View, range: Range): Range {
  const map = (at: number, before: number): number => {
    const i = before - 1;
    if (i < 0) return at;
    // An end can be inside an escape that the view holds as it is.
    return at < to[i]! ? at + textFrom[i]! - from[i]! : at - to[i]! + textTo[i]!;
  };
  // An escape right before the secret, or right after it, is no part of it.
  const [start, end] = range;
  return [map(start, count(to, (p) => p <= start)), map(end, count(from, (p) => p < end))];
}

/** Where the secrets of `text` are, rule by rule. Two of them can overlap. */
export function find(text: string, reader: Reader): Range[] {
  const clean = view(text, reader, false);
  // Most texts need no second pass for the kept view: it is the same, or it is the text.
  const { textFrom, textTo } = clean;
  const kept: View = !clean.codes ? clean : clean.raw ? view(text, reader, true)
    : { ...clean, text, from: textFrom, to: textTo };
  const out: Range[] = [];
  for (const { start, keep, head, tail } of RULES) {
    const seen = keep ? kept : clean;
    head.lastIndex = 0;
    for (let found = head.exec(seen.text); found; found = head.exec(seen.text)) {
      head.lastIndex = found.index + 1;
      if (!starts(seen, start, found.index)) continue;
      tail.lastIndex = found.index + found[0].length;
      const rest = tail.exec(seen.text);
      if (!rest) continue;
      head.lastIndex = tail.lastIndex;
      if (rest.groups?.['no'] !== undefined) continue;
      const secret = rest.groups?.['secret'];
      // The secret is at one end of the tail. The `d` flag gives its place too, but it is slow.
      const from = rest.index + rest[0].lastIndexOf(secret ?? '');
      out.push(inText(seen, secret === undefined ? [found.index, tail.lastIndex]
        : [from, from + secret.length]));
    }
  }
  return out;
}

/** Replaces `found` in `text`. `with_` gets each secret, also one inside another. Secrets that
 *  overlap go as one. */
export function replace(text: string, found: Range[], with_: (secret: string) => string): string {
  const sorted = found.toSorted((a, b) => a[0] - b[0] || a[1] - b[1]);
  let out = '';
  let copied = 0;
  for (let at = 0; at < sorted.length;) {
    const [from] = sorted[at]!;
    let to = sorted[at]![1];
    let next = at + 1;
    for (; next < sorted.length && sorted[next]![0] < to; next++) {
      to = Math.max(to, sorted[next]![1]);
    }
    for (; at < next; at++) {
      const [a, b] = sorted[at]!;
      if (a !== from || b !== to) with_(text.slice(a, b));
    }
    out += text.slice(copied, from) + with_(text.slice(from, to));
    copied = to;
  }
  return out + text.slice(copied);
}
