// Redaction of journal records. The rules live in the engine (redact.rs).
// The SDK writes most records into the journal itself (decision 82), so it
// sends a record through the engine only when the record can hold a secret:
// always a begin, input, environment, or HTTP record, and any other record
// when this scan finds a pattern the engine gave: a known secret, its digest,
// a `"field"` key from `[redact] fields`, a secret header name, or a part of
// a secret name. The engine parses an environment, HTTP, or crypto record in
// full: the value is new, a Node.js header name can have capitals, and a
// signed token is a secret. The scan is the engine's: a rolling hash of the
// last four UTF-16 units, with `| 32` as the case fold, selects the few
// patterns to compare, so a record costs one pass. A pattern matches in any
// case: a name is secret in any case, and a rare extra hit only costs an
// engine call. A long record goes to the engine
// without the scan, because the engine scans long text faster than this
// loop, also with the call.

import { native } from "./engine.ts";

const BITS = 18;
const MASK = (1 << BITS) - 1;
/** UTF-16 units above which the engine scans a record. */
const LONG = 256;
/** One bit for each hash that a pattern starts with. A bitmap stays in the
 * CPU cache, which a table of counts did not. */
const starts = new Uint8Array(1 << (BITS - 3));
const buckets = new Map<number, string[]>();
/** Calls that hold no text: the engine never changes them. */
const PLAIN = new Set(["clock", "random", "timer", "spawn"]);
/** False until the engine gave the first patterns: every record goes to it. */
let synced = false;

/** A UTF-16 unit with ASCII letters in lower case. */
function lower(unit: number): number {
  return unit >= 65 && unit <= 90 ? unit | 32 : unit;
}

function hashOf(pattern: string): number {
  let hash = 0;
  for (let index = 0; index < 4; index += 1) hash = ((hash << 5) ^ (pattern.charCodeAt(index) | 32)) & MASK;
  return hash;
}

function matches(json: string, at: number, pattern: string): boolean {
  if (at + pattern.length > json.length) return false;
  for (let index = 0; index < pattern.length; index += 1) {
    if (lower(json.charCodeAt(at + index)) !== lower(pattern.charCodeAt(index))) return false;
  }
  return true;
}

/** Applies `+pattern` and `-pattern` changes from the engine. */
function apply(changes: string[]): void {
  for (const change of changes) {
    const pattern = change.slice(1);
    if (pattern.length < 4) continue;
    const hash = hashOf(pattern);
    const bucket = buckets.get(hash) ?? [];
    const at = bucket.indexOf(pattern);
    if (change.startsWith("+") && at < 0) bucket.push(pattern);
    if (change.startsWith("-") && at >= 0) bucket.splice(at, 1);
    buckets.set(hash, bucket);
    const bit = 1 << (hash & 7);
    starts[hash >> 3] = bucket.length > 0 ? (starts[hash >> 3] ?? 0) | bit : (starts[hash >> 3] ?? 0) & ~bit;
  }
}

/** True when `json` holds any pattern. */
export function found(json: string): boolean {
  let hash = 0;
  for (let index = 0; index < json.length; index += 1) {
    hash = ((hash << 5) ^ (json.charCodeAt(index) | 32)) & MASK;
    if (index < 3 || ((starts[hash >> 3] ?? 0) & (1 << (hash & 7))) === 0) continue;
    for (const pattern of buckets.get(hash) ?? []) if (matches(json, index - 3, pattern)) return true;
  }
  return false;
}

/** The record as it may be written to the journal, or null when it must not
 * be written. */
export function redacted(record: { t: string; call?: unknown; error?: unknown }, json: string): string | null {
  const kind = (record.call as { kind?: string } | undefined)?.kind;
  if (synced && ((kind !== undefined && PLAIN.has(kind)) || (record.t === "end" && record.error === null))) return json;
  const force = kind === "env" || kind === "http" || kind === "crypto";
  const always = force || record.t === "begin" || record.t === "input" || json.length > LONG;
  if (synced && !always && !found(json)) return json;
  let written = native.redactRecord(json, force);
  synced = true;
  if (written.charCodeAt(0) === 1) {
    const end = written.indexOf("\u0001", 1);
    apply(written.slice(1, end).split("\n"));
    written = written.slice(end + 1);
  }
  if (written === "=") return json;
  return written === "" ? null : written;
}
