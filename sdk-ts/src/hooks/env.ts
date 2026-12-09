// Environment. Replaces process.env reads.
//
// Record mode returns the real value, and the capture stores its mask. Replay
// returns the mask, so an unhooked call never has a real host, password, or
// token. A read with no recording stops replay with `diverged: env NAME`.
// Writes, deletes, and key listing go to the real environment.

import { calledByRuntime, currentMode, effectSync, HookError, outsideOperationInReplay } from "../mode.ts";

function read(target: NodeJS.ProcessEnv, name: string): string | undefined {
  // Outside any operation nothing is recorded, and the replay environment is
  // the minimal one the CLI passes. Node.js reads variables depending on the
  // terminal, and `reproit <id> --debugger` runs the app on one, so its own reads are
  // not the app's calls.
  if (outsideOperationInReplay()) return target[name];
  if (currentMode() === "replay" && calledByRuntime(new Error().stack)) return target[name];
  return effectSync(
    () => ({ kind: "env", call: { name } }),
    () => {
      const value = target[name];
      if (value === undefined) throw new HookError("not_present");
      return { recorded: { value }, value };
    },
    (recorded) => {
      const value = (recorded as { value?: unknown }).value;
      return typeof value === "string" ? value : "";
    },
    () => "not_present",
  );
}

export function install(): void {
  const target = process.env;
  process.env = new Proxy(target, {
    get(env, name) {
      if (typeof name !== "string") return Reflect.get(env, name) as unknown;
      try {
        return read(env, name);
      } catch (error) {
        if (error instanceof HookError) return undefined;
        throw error;
      }
    },
  });
}
