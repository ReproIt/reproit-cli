// The engine seals each capture to `[sink] public_key` (age with ML-KEM-768
// and X25519), and the CLI opens them with REPROIT_PRIVATE_KEY. Each test
// process makes its own key pair, so the repository holds no private key.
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
