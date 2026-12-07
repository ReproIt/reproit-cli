// `[capture] required` when the engine addon does not load (decision 267).
// The engine reads the request (decision 256), but without the addon the SDK
// reads it here, with the same raw rule: any value but `false` asks, and a
// file that the full parse refuses still asks when it has the key.

import { readFileSync } from "node:fs";
import { join } from "node:path";

/** The exit code of a start that `[capture] required` stops: `EX_CONFIG`. */
export const EXIT_CAPTURE_OFF = 78;

const KEY = "capture.required";

/** Whether the text of a reproit.toml sets `[capture] required` to a value
 * other than `false`: in the `[capture]` table, as the dotted key
 * `capture.required`, or in an inline table `capture = { required = ... }`.
 * It reads lines, not TOML: a line it does not know is skipped. */
export function captureRequired(text: string): boolean {
  let table = "";
  for (const raw of text.split("\n")) {
    const line = raw.replace(/#.*$/, "").trim();
    const header = /^\[\s*([^[\]]*?)\s*\]$/.exec(line);
    // An array of tables is not `[capture]`.
    if (header || line.startsWith("[[")) {
      table = header ? unquote(header[1] ?? "") : "[";
      if (table === KEY || table.startsWith(`${KEY}.`)) return true;
      continue;
    }
    const pair = /^([^=]+?)\s*=\s*(.*)$/.exec(line);
    if (!pair) continue;
    const key = [table, unquote(pair[1] ?? "")].filter(Boolean).join(".");
    const value = pair[2] ?? "";
    if ((key === KEY && value !== "false") || key.startsWith(`${KEY}.`)) return true;
    const inline = key === "capture" ? /[{,]\s*["']?required["']?\s*=\s*([^,}]*)/.exec(value) : null;
    if (inline && (inline[1] ?? "").trim() !== "false") return true;
  }
  return false;
}

/** A dotted name with no quotes and no spaces around its dots. */
function unquote(name: string): string {
  return name.split(".").map((part) => part.trim().replace(/^"(.*)"$|^'(.*)'$/, "$1$2")).join(".");
}

/** The text of `REPROIT_CONFIG`, or of `reproit.toml` in the working
 * directory, as the engine finds it. A file that cannot be read asks for
 * nothing, as with no file. */
export function configText(env: NodeJS.ProcessEnv = process.env): string {
  try {
    return readFileSync(env.REPROIT_CONFIG ?? join(process.cwd(), "reproit.toml"), "utf8");
  } catch {
    return "";
  }
}

/** The line of the engine's `required_failure`, for a start where record
 * mode cannot run for `reason`. */
export function requiredFailure(reason: string): string {
  return (
    `reproit: [capture] required is set, so the app does not start with capture off: ${reason}. ` +
    "To run without capture, set REPROIT_MODE=off"
  );
}
