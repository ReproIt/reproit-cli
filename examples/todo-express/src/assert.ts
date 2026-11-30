// Reports a violated invariant. It does not stop the request: the planted
// bug is observable as a log line while the response still succeeds.
export function fail(message: string): void {
  console.error(`assertion failed: ${message}`);
}
