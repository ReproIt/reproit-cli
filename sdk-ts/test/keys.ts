// The engine seals each capture to `[sink] public_key` (age with ML-KEM-768
// and X25519), and the CLI opens them with REPROIT_PRIVATE_KEY. Each test
// process makes its own key pair, so the repository holds no private key.
import { createDecipheriv, createHmac, randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";

import { Decrypter, generateHybridIdentity, identityToRecipient } from "age-encryption";

export const AGE_HEADER = "age-encryption.org/v1\n";

/** The private key of this test process. */
export const identity = await generateHybridIdentity();
/** The public key that `[sink] public_key` holds. */
export const publicKey = await identityToRecipient(identity);
/** The `public_key` line for an existing `[sink]` table. */
export const sinkKey = `public_key = "${publicKey}"\n`;
/** A `[sink]` table with only the key: the local store `.reproit/`. */
export const localSink = `[sink]\n${sinkKey}`;
/** A whole `reproit.toml` for an app that keeps captures in the local store.
 * Record mode needs `[app]`, though it does not start the app. */
export const localConfig = `[app]\nstart = "node app.ts"\n${localSink}`;

// Every CLI process that a test starts must open the sealed captures.
process.env.REPROIT_PRIVATE_KEY = identity;

/** The plaintext of the age file `sealed`. */
export async function openSealed(sealed: Uint8Array, key = identity): Promise<string> {
  const decrypter = new Decrypter();
  decrypter.addIdentity(key);
  return decrypter.decrypt(sealed, "text");
}

/** The JSON text of the stored capture file at `path`. */
export async function readCapture(path: string): Promise<string> {
  return openSealed(readFileSync(path));
}

/** The JSON text of a spool file: the sink key on the first line, then the
 * sealed capture. */
export async function readSpooled(bytes: Buffer): Promise<string> {
  const end = bytes.indexOf(0x0a);
  if (end < 0) throw new Error("a spool file has no key line");
  return openSealed(bytes.subarray(end + 1));
}

// The engine seals each journal record with the key in REPROIT_JOURNAL_KEY,
// or with a random key when it is not set (decision 176). Each test process makes its own key, so
// a test can open the journals that its app processes write.
export const journalKey = randomBytes(32).toString("hex");
process.env.REPROIT_JOURNAL_KEY = journalKey;

// Record mode stays off without REPROIT_REDACT_KEY (decision 222). Each test
// process makes its own key, and every app it starts records with it.
export const redactKey = randomBytes(32).toString("hex");
process.env.REPROIT_REDACT_KEY = redactKey;

// The journal layout of `crates/engine/src/journal.rs`.
const JOURNAL = { headerBytes: 4096, startupBytes: 1024 * 1024, activeAt: 12, saltAt: 20, saltBytes: 16 };

/** The JSON text of each record of a sealed journal file, opened with
 * `journalKey`, in the order they were written. An area ends at its first
 * empty or damaged record. */
export function readJournal(bytes: Buffer, key = journalKey): string[] {
  return journalRecords(bytes, key).map((record) => record.text);
}

/** `readJournal` with the offset of each record in the file. */
export function journalRecords(bytes: Buffer, key = journalKey): { at: number; text: string }[] {
  if (bytes.subarray(0, 8).toString("latin1") !== "RPITJNL2") throw new Error("not a sealed journal");
  const { headerBytes, startupBytes, activeAt, saltAt, saltBytes } = JOURNAL;
  const salt = bytes.subarray(saltAt, saltAt + saltBytes);
  const recordKey = createHmac("sha256", Buffer.from(key, "hex")).update("reproit journal record key").update(salt).digest();
  const ringAt = headerBytes + startupBytes;
  const half = Math.floor((bytes.length - ringAt) / 2);
  const active = Math.min(bytes.readUInt32LE(activeAt), 1);
  const areas = [
    [headerBytes, startupBytes],
    [ringAt + (1 - active) * half, half],
    [ringAt + active * half, half],
  ] as const;
  const records: { at: number; text: string }[] = [];
  for (const [start, size] of areas) {
    for (let at = start; at + 4 <= start + size; ) {
      const length = bytes.readUInt32LE(at);
      if (length < 27 || at + 4 + length > start + size) break;
      const record = bytes.subarray(at + 4, at + 4 + length);
      // The clear frame: kind, token length, token, subject count, subjects.
      const tokenEnd = 2 + record[1]!;
      const frameLength = tokenEnd + 1 + 16 * record[tokenEnd]!;
      if (frameLength + 24 > length) break;
      const nonce = Buffer.concat([Buffer.alloc(4), record.subarray(frameLength, frameLength + 8)]);
      const decipher = createDecipheriv("aes-256-gcm", recordKey, nonce, { authTagLength: 16 });
      decipher.setAAD(record.subarray(0, frameLength));
      decipher.setAuthTag(record.subarray(length - 16));
      try {
        const text = Buffer.concat([decipher.update(record.subarray(frameLength + 8, length - 16)), decipher.final()]).toString("utf8");
        records.push({ at, text });
      } catch {
        break;
      }
      at += 4 + length;
    }
  }
  return records;
}
