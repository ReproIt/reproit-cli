import type { Request, Response } from "express";
import {
  archiveTodo as archiveTodoRow,
  findAttachment,
  findCoupon,
  findItem,
  findUserByEmail,
  insertAttachment,
  insertTodo,
  insertUser,
  listItems,
  listTodos,
  setTodoDone,
  takeStock,
  todoExists,
  todoStats,
  totalStock,
  type Todo,
  unarchiveTodo,
} from "./db.ts";
import {
  deleteSession,
  deleteSummary,
  getSummary,
  setSession,
  setSummary,
} from "./cache.ts";
import { getObject, putObject } from "./storage.ts";
import { now } from "./clock.ts";
import { HttpError } from "./errors.ts";
import { fail } from "./assert.ts";
import { newUuid } from "./ids.ts";
import { enqueueTodoCreated } from "./jobs.ts";
import { pushUndo, undoLists } from "./state.ts";
import {
  currentUser,
  hashPassword,
  newSessionId,
  signToken,
  verifyPassword,
} from "./auth.ts";

const MIN_PASSWORD_LENGTH = 8;
const MAX_IMPORT_TITLES = 100;
const MAX_TITLE_CHARS = 200;

// Ids come from the URL as text. Anything that is not a plausible id is a
// 404 before it reaches SQL.
function parseId(raw: string | string[] | undefined): number | null {
  return typeof raw === "string" && /^[1-9]\d{0,14}$/.test(raw) ? Number(raw) : null;
}

// Express 5 leaves req.body undefined when the request has no body.
function jsonBody(req: Request): Record<string, unknown> {
  const body: unknown = req.body ?? {};
  return typeof body === "object" && body !== null ? (body as Record<string, unknown>) : {};
}

function todoJson(todo: Todo): object {
  return {
    id: todo.id,
    title: todo.title,
    done: todo.done,
    created_at: todo.createdAt.toISOString(),
  };
}

export function health(_req: Request, res: Response): void {
  res.json({ ok: true });
}

export async function register(req: Request, res: Response): Promise<void> {
  const { email, password } = jsonBody(req);
  if (typeof email !== "string" || !email.includes("@")) {
    throw new HttpError(400, "bad_request");
  }
  if (typeof password !== "string" || password.length < MIN_PASSWORD_LENGTH) {
    throw new HttpError(400, "bad_request");
  }
  const created = await insertUser(email, await hashPassword(password), now());
  if (!created) throw new HttpError(409, "conflict");
  res.status(201).json(created);
}

export async function login(req: Request, res: Response): Promise<void> {
  const { email, password } = jsonBody(req);
  if (typeof email !== "string" || typeof password !== "string") {
    throw new HttpError(400, "bad_request");
  }
  const user = await findUserByEmail(email);
  if (!user || !(await verifyPassword(user.passwordHash, password))) {
    throw new HttpError(401, "unauthorized");
  }
  const sid = newSessionId();
  await setSession(sid, user.id);
  res.json({ token: signToken(user.id, sid) });
}

export async function logout(_req: Request, res: Response): Promise<void> {
  await deleteSession(currentUser(res).sid);
  res.status(204).end();
}

export async function getTodos(_req: Request, res: Response): Promise<void> {
  const todos = await listTodos(currentUser(res).id);
  res.json(todos.map(todoJson));
}

export async function createTodo(req: Request, res: Response): Promise<void> {
  const { title } = jsonBody(req);
  if (typeof title !== "string" || title.trim() === "") {
    throw new HttpError(400, "bad_request");
  }
  const user = currentUser(res);
  const todo = await insertTodo(user.id, title, now());
  await enqueueTodoCreated(todo.id, user.id);
  res.status(201).json(todoJson(todo));
}

export async function patchTodo(req: Request, res: Response): Promise<void> {
  const todoId = parseId(req.params.id);
  const { done } = jsonBody(req);
  if (typeof done !== "boolean") throw new HttpError(400, "bad_request");
  const todo = todoId === null ? null : await setTodoDone(currentUser(res).id, todoId, done);
  if (!todo) throw new HttpError(404, "not_found");
  res.json(todoJson(todo));
}

export async function archiveTodo(req: Request, res: Response): Promise<void> {
  const todoId = parseId(req.params.id);
  const user = currentUser(res);
  if (todoId === null || !(await archiveTodoRow(user.id, todoId))) {
    throw new HttpError(404, "not_found");
  }
  pushUndo(user.id, todoId);
  res.json({ archived: todoId });
}

export async function undoArchive(_req: Request, res: Response): Promise<void> {
  const user = currentUser(res);
  const list = undoLists.get(user.id);
  if (!list) throw new HttpError(404, "not_found");
  const todoId = list.pop();
  if (todoId === undefined) throw new Error("empty undo list"); // BUG C
  if (!(await unarchiveTodo(user.id, todoId))) throw new HttpError(404, "not_found");
  res.json({ restored: todoId });
}

export async function stats(_req: Request, res: Response): Promise<void> {
  const counts = await todoStats(currentUser(res).id);
  const open = counts.total - counts.done;
  if (open < 0) fail("negative open count");
  res.json({ total: counts.total, done: counts.done, open });
}

export async function getItems(_req: Request, res: Response): Promise<void> {
  res.json(await listItems());
}

// The stock check and the update are separate statements, so two orders at
// the same time can both pass the check.
export async function createOrder(req: Request, res: Response): Promise<void> {
  const { item_id: itemId, quantity } = jsonBody(req);
  if (typeof itemId !== "number" || !Number.isSafeInteger(itemId)) {
    throw new HttpError(400, "bad_request");
  }
  if (typeof quantity !== "number" || !Number.isSafeInteger(quantity) || quantity < 1) {
    throw new HttpError(400, "bad_request");
  }
  const item = await findItem(itemId);
  if (!item) throw new HttpError(404, "not_found");
  // INCOMPLETE: examples/seeded.sh adds a read here that no capture made.
  if (item.stock < quantity) throw new HttpError(409, "conflict");
  const stock = await takeStock(item.id, quantity);
  if (stock === null) throw new HttpError(409, "conflict");
  if (stock < 0) fail("stock went negative");
  // BUG F: the cached summary is not deleted, so it goes stale.
  res.status(201).json({ item_id: item.id, quantity, stock });
}

// The total stock, cached for a minute.
export async function summary(_req: Request, res: Response): Promise<void> {
  const cached = await getSummary();
  if (cached !== null) {
    const parsed = JSON.parse(cached) as { total_stock: number };
    // The cache must follow the table. A difference means that a write did
    // not reach the cache.
    if ((await totalStock()) !== parsed.total_stock) fail("summary is stale");
    res.json(parsed);
    return;
  }
  const fresh = { total_stock: await totalStock() };
  await setSummary(JSON.stringify(fresh));
  res.json(fresh);
}

export async function uploadAttachment(req: Request, res: Response): Promise<void> {
  const todoId = parseId(req.params.id);
  const user = currentUser(res);
  if (todoId === null || !(await todoExists(user.id, todoId))) {
    throw new HttpError(404, "not_found");
  }
  const body = Buffer.isBuffer(req.body) ? req.body : Buffer.alloc(0);
  const contentType = req.get("content-type") ?? null;
  const objectKey = `todos/${todoId}/${newUuid()}`;
  await putObject(objectKey, body, contentType ?? undefined);
  const id = await insertAttachment(todoId, objectKey, contentType, body.length);
  res.status(201).json({ id, size: body.length });
}

export async function downloadAttachment(req: Request, res: Response): Promise<void> {
  const todoId = parseId(req.params.id);
  const attachmentId = parseId(req.params.aid);
  const user = currentUser(res);
  const row = todoId === null || attachmentId === null
    ? null
    : await findAttachment(user.id, todoId, attachmentId);
  if (!row) throw new HttpError(404, "not_found");
  const bytes = await getObject(row.objectKey);
  res.setHeader("Content-Type", row.contentType!.toLowerCase()); // BUG A
  res.send(bytes);
}

export async function applyCoupon(req: Request, res: Response): Promise<void> {
  const { code, amount, email } = jsonBody(req);
  // The email is the receipt address. It is not used yet.
  if (typeof code !== "string" || typeof email !== "string") {
    throw new HttpError(400, "bad_request");
  }
  if (typeof amount !== "number" || !Number.isSafeInteger(amount) || amount < 0) {
    throw new HttpError(400, "bad_request");
  }
  const coupon = await findCoupon(code);
  if (!coupon) throw new HttpError(404, "not_found");
  const discount = coupon.discount!.valueOf(); // BUG D
  const price = amount - Math.floor((amount * discount) / 100);
  res.json({ code, price });
}

// Counted in characters, as the Rust example counts them.
function validateTitle(title: string): void {
  if (title.trim() === "" || [...title].length > MAX_TITLE_CHARS) {
    throw new HttpError(400, "bad_title");
  }
}

export async function importTodos(req: Request, res: Response): Promise<void> {
  const { titles } = jsonBody(req);
  if (!Array.isArray(titles) || titles.length > MAX_IMPORT_TITLES) {
    throw new HttpError(400, "bad_request");
  }
  if (!titles.every((title): title is string => typeof title === "string")) {
    throw new HttpError(400, "bad_request");
  }
  const user = currentUser(res);
  let imported = 0;
  let skipped = 0;
  for (const title of titles) {
    try {
      validateTitle(title);
    } catch (error) {
      if (!(error instanceof HttpError)) throw error;
      console.error(`import skipped a todo: ${error.message}`); // ERROR LOG
      skipped += 1;
      continue;
    }
    await insertTodo(user.id, title, now());
    imported += 1;
  }
  res.json({ imported, skipped });
}
