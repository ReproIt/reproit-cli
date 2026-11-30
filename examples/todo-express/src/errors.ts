import type { NextFunction, Request, Response } from "express";

// An error with a status and a stable machine-readable code for the body.
export class HttpError extends Error {
  status: number;
  code: string;

  constructor(status: number, code: string) {
    super(code);
    this.status = status;
    this.code = code;
  }
}

// Client errors raised by body parsing carry a numeric `status`. Anything
// else is a server fault and is logged, then answered without detail.
function clientStatus(err: unknown): number | undefined {
  if (typeof err !== "object" || err === null) return undefined;
  const status = (err as { status?: unknown }).status;
  return typeof status === "number" && status >= 400 && status < 500 ? status : undefined;
}

export function errorHandler(
  err: unknown,
  _req: Request,
  res: Response,
  _next: NextFunction,
): void {
  if (err instanceof HttpError) {
    res.status(err.status).json({ error: err.code });
    return;
  }
  const status = clientStatus(err);
  if (status !== undefined) {
    const code = status === 413 ? "payload_too_large" : "bad_request";
    res.status(status).json({ error: code });
    return;
  }
  console.error("request failed:", err);
  res.status(500).json({ error: "internal" });
}
