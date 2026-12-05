// The crash journal for Node.js. The engine (journal.rs) creates the
// memory-mapped file, redacts and seals each record, and reads the journal
// after a crash. Records are sealed at rest (decision 176), and sealing in
// JavaScript cost more than one addon call per record, so the SDK sends each
// record to the engine before the hook returns.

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

export class JournalWriter {
  /** Redacts, seals, and appends one record. */
  append(record: { t: string; call?: unknown; error?: unknown }, json: string): void {
    native.journalRecord(json, howToWrite(record));
  }

  /** Seals and appends a record that holds no text a rule masks, such as
   * the begin record of a request that was not sampled. */
  appendPlain(json: string): void {
    native.journalRecord(json, How.Plain);
  }

  /** The startup operation ended: later records go to the ring. */
  endStartup(): void {
    native.journalEndStartup();
  }
}

/** The writer of this process's journal, or null when there is none yet. */
export function openJournal(): JournalWriter | null {
  return native.journalReady() ? new JournalWriter() : null;
}
