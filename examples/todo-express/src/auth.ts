import argon2 from "argon2";
import jwt from "jsonwebtoken";
import type { NextFunction, Request, Response } from "express";
import { now } from "./clock.ts";
import { HttpError } from "./errors.ts";
import { newUuid } from "./ids.ts";
import { getSession } from "./cache.ts";

// Sessions last one hour, both as the Redis TTL and as the JWT expiry.
const SESSION_TTL_SECONDS = 3600;

export type AuthUser = { id: number; sid: string };

let jwtSecret: string | undefined;

export function connectAuth(secret: string): void {
  jwtSecret = secret;
}

function secret(): string {
  if (!jwtSecret) throw new Error("auth not connected");
  return jwtSecret;
}

function unixSeconds(date: Date): number {
  return Math.floor(date.getTime() / 1000);
}

export function hashPassword(password: string): Promise<string> {
  return argon2.hash(password, { type: argon2.argon2id });
}

export function verifyPassword(hash: string, password: string): Promise<boolean> {
  return argon2.verify(hash, password);
}

export function newSessionId(): string {
  return newUuid();
}

// `noTimestamp` keeps the claims to exactly sub, sid, and exp. Without it the
// library would add an iat read from the wall clock, bypassing clock.ts.
export function signToken(userId: number, sid: string): string {
  const nowSec = unixSeconds(now());
  return jwt.sign({ sub: String(userId), sid, exp: nowSec + SESSION_TTL_SECONDS }, secret(), {
    algorithm: "HS256",
    noTimestamp: true,
  });
}

type Claims = { sub: string; sid: string };

// Returns null for any invalid token. The caller treats null as 401, so no
// verification failure can pass through.
function verifyToken(token: string): Claims | null {
  try {
    const payload = jwt.verify(token, secret(), {
      algorithms: ["HS256"],
      clockTimestamp: unixSeconds(now()),
    });
    if (typeof payload === "string") return null;
    if (typeof payload.sub !== "string" || typeof payload.sid !== "string") return null;
    return { sub: payload.sub, sid: payload.sid };
  } catch {
    return null;
  }
}

function bearerToken(req: Request): string | null {
  const header = req.get("authorization") ?? "";
  return header.startsWith("Bearer ") ? header.slice("Bearer ".length) : null;
}

// Requires a valid JWT and a live Redis session with the same user.
export async function requireAuth(req: Request, res: Response, next: NextFunction): Promise<void> {
  const token = bearerToken(req);
  const claims = token ? verifyToken(token) : null;
  if (!claims) throw new HttpError(401, "unauthorized");
  const live = await getSession(claims.sid);
  if (live !== claims.sub) throw new HttpError(401, "unauthorized");
  res.locals.user = { id: Number(claims.sub), sid: claims.sid } satisfies AuthUser;
  next();
}

// Routes call this after requireAuth. A missing user means the middleware was
// not mounted, which is a wiring bug, so it fails loudly.
export function currentUser(res: Response): AuthUser {
  const user = res.locals.user as AuthUser | undefined;
  if (!user) throw new Error("requireAuth was not mounted on this route");
  return user;
}
