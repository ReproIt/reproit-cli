// The crash journal for Node.js. The engine (journal.rs) creates the
// memory-mapped file, redacts and seals each record, and reads the journal
// after a crash. Records are sealed at rest (decision 176). The SDK encodes
// each record into a staging buffer in native memory, and the engine drains
// it once per event loop turn, so a record costs no addon call (decisions
// 209 and 232). The redaction and the seal run on the engine's journal
// thread, not on the event loop (decision 258). A memory pressure report
// and a fatal signal drain it from another thread.

import { native } from "./engine.ts";

/** How the engine writes a record: as it is, redacted when its scan finds a
 * hit, or always parsed and redacted. */
const How = { Plain: 0, Scanned: 1, Forced: 2 } as const;
type How = (typeof How)[keyof typeof How];

/** Calls that hold no text: the engine never changes them. */
const PLAIN = new Set(["clock", "random", "timer", "spawn"]);

/** How the engine must redact `record`. An environment or crypto record is
 * parsed in full: the value is new, and a signed token is a secret. An HTTP
 * record is scanned like an inbound request, as in the Rust SDK: the scan
 * ignores case and finds every secret header and secret name, and a parse
 * follows a hit (decision 209). */
export function howToWrite(record: { t: string; call?: unknown; error?: unknown }): How {
  const kind = (record.call as { kind?: string } | undefined)?.kind;
  if ((kind !== undefined && PLAIN.has(kind)) || (record.t === "end" && record.error === null)) return How.Plain;
  return kind === "env" || kind === "crypto" ? How.Forced : How.Scanned;
}

/** The staging buffer layout of `native/src/staging.rs`: the end offset in
 * word 0, then frames of the `How` byte, the length of the JSON (u32,
 * little-endian), and the UTF-8 JSON. */
const HEADER = 8;
const FRAME = 5;

/** Captured before any hook replaces it: a hooked timer would be recorded. */
const realSetImmediate = globalThis.setImmediate;

/** Encodes records into the staging buffer and publishes each with an atomic
 * store of its end, so another thread of the engine sees only whole records.
 * The engine drains the buffer once per event loop turn, when it is full,
 * and before a fatal record. A SIGKILL or an out-of-memory kill loses the
 * records of the current turn and those that the journal thread has not
 * written yet. A fatal signal does not (decisions 232 and 258). */
export class JournalWriter {
  private readonly bytes: Buffer;
  private readonly end: Int32Array;
  private at = HEADER;
  private scheduled = false;

  /** With no staging buffer, each record goes to the engine in its own call. */
  constructor(staging: ArrayBuffer | null) {
    this.bytes = Buffer.from(staging ?? new ArrayBuffer(0));
    this.end = new Int32Array(staging ?? new ArrayBuffer(HEADER), 0, 1);
  }

  /** Stages one record. A fatal record is written at once, with the rest. */
  append(record: { t: string; call?: unknown; error?: unknown }, json: string): void {
    this.stage(json, howToWrite(record));
    if (record.t === "fatal") this.flush(true);
  }

  /** Stages a record that holds no text a rule masks, such as the begin
   * record of a request that was not sampled. */
  appendPlain(json: string): void {
    this.stage(json, How.Plain);
  }

  /** Empties the buffer: the engine writes the staged records, in order. With
   * `now` (a fatal record and the exit) they are in the journal on return. */
  flush(now = false): void {
    this.scheduled = false;
    if (this.at === HEADER && !now) return;
    this.at = HEADER;
    native.journalDrain(now);
  }

  /** The startup operation ended: later records go to the ring. */
  endStartup(): void {
    this.flush();
    native.journalEndStartup();
  }

  private stage(json: string, how: How): void {
    // A UTF-16 unit is at most 3 bytes of UTF-8.
    const room = FRAME + 3 * json.length;
    if (this.at + room > this.bytes.length) {
      this.flush();
      if (HEADER + room > this.bytes.length) {
        native.journalRecord(json, how);
        return;
      }
    }
    const length = this.bytes.write(json, this.at + FRAME);
    this.bytes[this.at] = how;
    this.bytes.writeUInt32LE(length, this.at + 1);
    this.at += FRAME + length;
    Atomics.store(this.end, 0, this.at);
    if (!this.scheduled) {
      this.scheduled = true;
      realSetImmediate(() => this.flush());
    }
  }
}

/** The staging buffer: the engine gives it once. */
let staging: ArrayBuffer | null | undefined;

/** The writer of this process's journal, or null when there is none yet. */
export function openJournal(): JournalWriter | null {
  if (!native.journalReady()) return null;
  staging ??= native.journalBuffer();
  return new JournalWriter(staging);
}
