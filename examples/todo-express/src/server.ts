import "@reproit/sdk/register";
import * as reproit from "@reproit/sdk";
import express from "express";
import { connectAuth, requireAuth } from "./auth.ts";
import { connectCache } from "./cache.ts";
import { connectDb } from "./db.ts";
import { errorHandler } from "./errors.ts";
import { startWorker } from "./jobs.ts";
import { connectMail } from "./mail.ts";
import * as routes from "./routes.ts";
import { connectStorage, ensureBucket } from "./storage.ts";
import { addCrashRoutes } from "./crash.ts";

// The only module that reads the environment. Everything else receives its
// configuration through the connect functions called from here.
function envVar(name: string, fallback?: string): string {
  const value = process.env[name] ?? fallback;
  if (value === undefined || value === "") throw new Error(`${name} is not set`);
  return value;
}

// In replay every value is a mask, so a port that does not parse falls back to
// the default. Replay listens on no port anyway.
function port(): number {
  const value = Number(envVar("PORT", "8080"));
  return Number.isInteger(value) ? value : 8080;
}

// Attachment uploads are mounted before express.json so the JSON parser never
// consumes a raw upload body, whatever its Content-Type.
function buildApp(crashRoutes: boolean): express.Express {
  const app = express();
  // First, so every request is an operation.
  app.use(reproit.express());
  if (crashRoutes) addCrashRoutes(app);
  app.get("/health", routes.health);
  app.post(
    "/todos/:id/attachments",
    requireAuth,
    express.raw({ type: () => true, limit: "1mb" }),
    routes.uploadAttachment,
  );
  app.use(express.json());
  app.post("/register", routes.register);
  app.post("/login", routes.login);
  app.post("/logout", requireAuth, routes.logout);
  app.post("/coupons/apply", routes.applyCoupon);
  app.get("/todos", requireAuth, routes.getTodos);
  app.post("/todos", requireAuth, routes.createTodo);
  app.post("/todos/import", requireAuth, routes.importTodos);
  app.patch("/todos/:id", requireAuth, routes.patchTodo);
  app.post("/todos/undo-archive", requireAuth, routes.undoArchive);
  app.post("/todos/:id/archive", requireAuth, routes.archiveTodo);
  app.get("/stats", requireAuth, routes.stats);
  app.get("/items", requireAuth, routes.getItems);
  app.post("/orders", requireAuth, routes.createOrder);
  app.get("/summary", requireAuth, routes.summary);
  app.get("/todos/:id/attachments/:aid", requireAuth, routes.downloadAttachment);
  app.use(errorHandler);
  return app;
}

async function main(): Promise<void> {
  const listenPort = port();
  const crashRoutes = process.env.EXAMPLE_CRASH_ROUTES !== undefined;
  await connectDb(envVar("DATABASE_URL"));
  await connectCache(envVar("REDIS_URL"));
  connectStorage({
    endpoint: envVar("S3_ENDPOINT"),
    region: envVar("S3_REGION"),
    accessKey: envVar("S3_ACCESS_KEY"),
    secretKey: envVar("S3_SECRET_KEY"),
    bucket: envVar("S3_BUCKET"),
  });
  await ensureBucket();
  connectMail(envVar("MAIL_URL"));
  connectAuth(envVar("JWT_SECRET"));
  startWorker();
  buildApp(crashRoutes).listen(listenPort, () => console.log(`listening on ${listenPort}`));
}

main().catch((err: unknown) => {
  console.error("startup failed:", err);
  process.exit(1);
});
