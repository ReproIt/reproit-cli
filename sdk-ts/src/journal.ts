// The crash journal writer for Node.js. The engine (journal.rs) creates the
// memory-mapped file and reads it after a crash. This writer appends each
// record into the same memory with the engine's layout, because an addon call
// per record costs more than the record (decision 82). A record is a 4-byte
// little-endian length and then JSON. The JSON is written first, then a zero
// length after it, then its length, so a reader never sees a partial record.

import { native } from "./engine.ts";

interface Layout {
  state_at: number;
  active_at: number;
  lossy_at: number;
  header_bytes: number;
  startup_bytes: number;
  ring_at: number;
  half_bytes: number;
  clean: number;
}

export class JournalWriter {
  private readonly memory: Buffer;
  private readonly layout: Layout;
  private end: number;
  private position: number;
  /** The ring half being written, or -1 while startup records are written. */
  private half = -1;

  constructor(memory: Buffer, layout: Layout) {
    this.memory = memory;
    this.layout = layout;
    this.end = layout.header_bytes + layout.startup_bytes;
    this.position = layout.header_bytes;
  }

  /** Appends one record. One that does not fit marks the journal lossy. */
  append(json: string): void {
    // A UTF-8 byte is at most 3 per UTF-16 unit, so most records skip the
    // extra pass that counts their bytes.
    const most = 4 + json.length * 3;
    const needed = this.position + most <= this.end ? most : 4 + Buffer.byteLength(json);
    if (this.position + needed > this.end) {
      if (this.half < 0 || needed > this.layout.half_bytes) {
        this.memory.writeUInt32LE(1, this.layout.lossy_at);
        return;
      }
      this.startHalf(1 - this.half);
    }
    const at = this.position;
    const bytes = this.memory.write(json, at + 4);
    const written = 4 + bytes;
    if (at + written + 4 <= this.end) this.memory.writeUInt32LE(0, at + written);
    this.memory.writeUInt32LE(bytes, at);
    this.position = at + written;
  }

  /** The startup operation ended: later records go to the ring. */
  endStartup(): void {
    if (this.half < 0) this.startHalf(0);
  }

  /** The process ends with no unfinished work to report. */
  markClean(): void {
    this.memory.writeUInt32LE(this.layout.clean, this.layout.state_at);
  }

  private startHalf(half: number): void {
    const start = this.layout.ring_at + half * this.layout.half_bytes;
    this.memory.writeUInt32LE(0, start);
    this.memory.writeUInt32LE(half, this.layout.active_at);
    this.end = start + this.layout.half_bytes;
    this.position = start;
    this.half = half;
  }
}

/** The writer over this process's journal, or null when there is none. */
export function openJournal(): JournalWriter | null {
  const memory = native.journalBuffer();
  return memory ? new JournalWriter(memory, JSON.parse(native.journalLayout()) as Layout) : null;
}
