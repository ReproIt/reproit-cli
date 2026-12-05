// Reads a secret from the environment and exits in the same event loop
// turn, so the journal holds the record only if the exit flushes the queue.
import "../../src/register.ts";

if (!process.env.EXIT_SECRET) throw new Error("no secret");
process.exit(0);
