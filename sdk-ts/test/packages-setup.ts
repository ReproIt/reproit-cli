// The global setup of `npm test`: one folder for the shared package folders
// of all test files (project.ts), removed when the run ends.
import { mkdtempSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

/** The folder of this run, unset when a test file runs alone. */
export const RUN_ROOTS = "REPROIT_TEST_PACKAGE_ROOTS";

export function globalSetup(): void {
  process.env[RUN_ROOTS] = realpathSync(mkdtempSync(join(tmpdir(), "rsg-")));
}

export function globalTeardown(): void {
  const run = process.env[RUN_ROOTS];
  if (run) rmSync(run, { recursive: true, force: true, maxRetries: 5 });
}
