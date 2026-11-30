// The only source of time. Every timestamp, including JWT expiry, comes from
// here so the SDK conversion can swap one function.
export function now(): Date {
  return new Date();
}
