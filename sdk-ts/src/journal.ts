// The crash journal for Node.js. The engine (journal.rs) creates the
// memory-mapped file, redacts and seals each record, and reads the journal
// after a crash. Records are sealed at rest (decision 176), and sealing in
// JavaScript cost more than an addon call, so the SDK sends the records of
// each event loop turn to the engine in one call (decision 209).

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

/** The queue bound: at either, the queue is written at once. */
export const BATCH_RECORDS = 256;
export const BATCH_CHARS = 1 << 20;

/** Captured before any hook replaces it: a hooked timer would be recorded. */
const realSetImmediate = globalThis.setImmediate;

/** Queues records and sends them to the engine in one addon call per event
 * loop turn. One call per record cost more, mostly in cold caches
 * (decision 209). The engine still redacts each record before it writes it.
 * A SIGKILL or an out-of-memory kill loses the records of the current turn. */
export class JournalWriter {
  private jsons: string[] = [];
  private hows: How[] = [];
  private chars = 0;
  private scheduled = false;

  /** Queues one record. A fatal record is written at once, with the queue. */
  append(record: { t: string; call?: unknown; error?: unknown }, json: string): void {
    this.queue(json, howToWrite(record));
    if (record.t === "fatal") this.flush();
  }

  /** Queues a record that holds no text a rule masks, such as the begin
   * record of a request that was not sampled. */
  appendPlain(json: string): void {
    this.queue(json, How.Plain);
  }

  /** Writes the queued records, in order. */
  flush(): void {
    this.scheduled = false;
    if (this.jsons.length === 0) return;
    const [jsons, hows] = [this.jsons, this.hows];
    [this.jsons, this.hows, this.chars] = [[], [], 0];
    native.journalRecords(jsons, hows);
  }

  /** The startup operation ended: later records go to the ring. */
  endStartup(): void {
    this.flush();
    native.journalEndStartup();
  }

  private queue(json: string, how: How): void {
    this.jsons.push(json);
    this.hows.push(how);
    this.chars += json.length;
    if (this.jsons.length >= BATCH_RECORDS || this.chars >= BATCH_CHARS) this.flush();
    else if (!this.scheduled) {
      this.scheduled = true;
      realSetImmediate(() => this.flush());
    }
  }
}

/** The writer of this process's journal, or null when there is none yet. A
 * memory pressure report first writes the queued records of the current
 * turn, so its captures hold them (decision 216). */
export function openJournal(): JournalWriter | null {
  if (!native.journalReady()) return null;
  const writer = new JournalWriter();
  native.journalOnPressure(() => writer.flush());
  return writer;
}
