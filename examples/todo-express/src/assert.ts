import * as reproit from "@reproit/sdk";

// Reports a violated invariant. The app keeps serving after a failed check,
// and Repro It captures the request as a failure.
export function fail(message: string): void {
  console.error(`assertion failed: ${message}`);
  reproit.fail(message);
}
