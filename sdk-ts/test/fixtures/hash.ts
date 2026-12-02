// An app that hashes and verifies a password with argon2 or bcrypt, named
// by the first argument, for the compat tests. The response holds the salted hash,
// so a replay that ran the real library would answer differently.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";

type Hash = (password: string, settings?: unknown) => Promise<string>;
type Check = (first: string, second: string) => Promise<boolean>;

// From argv: replay returns a mask for every env value.
const name = process.argv[2] === "bcrypt" ? "bcrypt" : "argon2";
const library = ((await import(name)) as { default: Record<string, unknown> }).default;

const app = express();
app.use(reproit.express());
app.get("/hash", async (_req, res) => {
  if (name === "argon2") {
    const hash = await (library.hash as Hash)("hunter22");
    res.json({ hash, valid: await (library.verify as Check)(hash, "hunter22") });
  } else {
    const hash = await (library.hash as Hash)("hunter22", 4);
    res.json({ hash, valid: await (library.compare as Check)("hunter22", hash) });
  }
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
