// Logs an error from app code (the module in argv) inside an operation, after
// the one import, and prints what the operation noted.
import "../../src/register.ts";
import { pathToFileURL } from "node:url";

import { newContext, operations } from "../../src/mode.ts";

const app = process.argv[2] ?? "";
const { fromApp } = (await import(pathToFileURL(app).href)) as { fromApp: (work: () => void) => void };
const context = newContext("h0", "POST /todos/import");
const line = process.argv[3] ?? "import skipped a todo";
operations.run(context, () => fromApp(() => console.error(line)));
process.stdout.write(`${JSON.stringify(context.logged)}\n`);
