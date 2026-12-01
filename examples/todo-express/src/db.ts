import pg from "pg";

// Every SQL statement lives in this module. Timestamps are passed in as
// parameters (from clock.ts) instead of SQL NOW(), so one clock governs
// every row.

export type User = { id: number; email: string; passwordHash: string };
export type Todo = { id: number; userId: number; title: string; done: boolean; createdAt: Date };
export type Attachment = { id: number; objectKey: string; contentType: string | null };
export type JobTodo = { email: string; title: string };
export type Stats = { total: number; done: number };
export type Coupon = { code: string; discount: number | null };
export type Item = { id: number; name: string; stock: number };

const MIGRATION = `
CREATE TABLE IF NOT EXISTS users (
  id BIGSERIAL PRIMARY KEY,
  email TEXT NOT NULL UNIQUE,
  password_hash TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL
);
CREATE TABLE IF NOT EXISTS todos (
  id BIGSERIAL PRIMARY KEY,
  user_id BIGINT NOT NULL REFERENCES users(id),
  title TEXT NOT NULL,
  done BOOLEAN NOT NULL DEFAULT FALSE,
  archived BOOLEAN NOT NULL DEFAULT FALSE,
  created_at TIMESTAMPTZ NOT NULL
);
CREATE TABLE IF NOT EXISTS attachments (
  id BIGSERIAL PRIMARY KEY,
  todo_id BIGINT NOT NULL REFERENCES todos(id),
  object_key TEXT NOT NULL,
  content_type TEXT,
  size BIGINT NOT NULL
);
CREATE TABLE IF NOT EXISTS coupons (code TEXT PRIMARY KEY, discount INTEGER);
INSERT INTO coupons (code, discount) VALUES ('SAVE10', 10), ('SAVE20', 20), ('LEGACY', NULL), ('SPRING', NULL) ON CONFLICT (code) DO NOTHING;
CREATE TABLE IF NOT EXISTS items (
  id BIGSERIAL PRIMARY KEY,
  name TEXT NOT NULL,
  stock INTEGER NOT NULL
);
INSERT INTO items (id, name, stock)
SELECT n, 'item ' || n, 1 FROM generate_series(1, 20) AS n
ON CONFLICT (id) DO NOTHING;
`;

// Not atomic with the stock check: two orders can both pass the check and
// both subtract.
const TAKE_STOCK = "UPDATE items SET stock = stock - $1 WHERE id = $2 RETURNING stock"; // BUG E

// Postgres returns BIGINT and COUNT as strings. Ids cross the API as numbers.
function toNumber(value: string | number): number {
  return Number(value);
}

let pool: pg.Pool | undefined;

function client(): pg.Pool {
  if (!pool) throw new Error("db not connected");
  return pool;
}

export async function connectDb(databaseUrl: string): Promise<void> {
  pool = new pg.Pool({ connectionString: databaseUrl });
  await pool.query(MIGRATION);
}

export async function insertUser(
  email: string,
  passwordHash: string,
  createdAt: Date,
): Promise<{ id: number; email: string } | null> {
  try {
    const result = await client().query<{ id: string }>(
      "INSERT INTO users (email, password_hash, created_at) VALUES ($1, $2, $3) RETURNING id",
      [email, passwordHash, createdAt],
    );
    return { id: toNumber(result.rows[0].id), email };
  } catch (err) {
    if (isUniqueViolation(err)) return null;
    throw err;
  }
}

function isUniqueViolation(err: unknown): boolean {
  return (err as { code?: unknown }).code === "23505";
}

export async function findUserByEmail(email: string): Promise<User | null> {
  const result = await client().query<{ id: string; email: string; password_hash: string }>(
    "SELECT id, email, password_hash FROM users WHERE email = $1",
    [email],
  );
  const row = result.rows[0];
  if (!row) return null;
  return { id: toNumber(row.id), email: row.email, passwordHash: row.password_hash };
}

type TodoRow = { id: string; user_id: string; title: string; done: boolean; created_at: Date };

function toTodo(row: TodoRow): Todo {
  return {
    id: toNumber(row.id),
    userId: toNumber(row.user_id),
    title: row.title,
    done: row.done,
    createdAt: row.created_at,
  };
}

export async function listTodos(userId: number): Promise<Todo[]> {
  const result = await client().query<TodoRow>(
    "SELECT id, user_id, title, done, created_at FROM todos " +
      "WHERE user_id = $1 AND archived = FALSE ORDER BY id",
    [userId],
  );
  return result.rows.map(toTodo);
}

export async function insertTodo(userId: number, title: string, createdAt: Date): Promise<Todo> {
  const result = await client().query<TodoRow>(
    "INSERT INTO todos (user_id, title, created_at) VALUES ($1, $2, $3) " +
      "RETURNING id, user_id, title, done, created_at",
    [userId, title, createdAt],
  );
  return toTodo(result.rows[0]);
}

export async function setTodoDone(
  userId: number,
  todoId: number,
  done: boolean,
): Promise<Todo | null> {
  const result = await client().query<TodoRow>(
    "UPDATE todos SET done = $3 WHERE id = $2 AND user_id = $1 " +
      "RETURNING id, user_id, title, done, created_at",
    [userId, todoId, done],
  );
  return result.rows[0] ? toTodo(result.rows[0]) : null;
}

export async function archiveTodo(userId: number, todoId: number): Promise<boolean> {
  const result = await client().query(
    "UPDATE todos SET archived = TRUE WHERE id = $2 AND user_id = $1",
    [userId, todoId],
  );
  return (result.rowCount ?? 0) > 0;
}

export async function unarchiveTodo(userId: number, todoId: number): Promise<boolean> {
  const result = await client().query(
    "UPDATE todos SET archived = FALSE WHERE id = $2 AND user_id = $1",
    [userId, todoId],
  );
  return (result.rowCount ?? 0) > 0;
}

export async function todoStats(userId: number): Promise<Stats> {
  const result = await client().query<{ done: boolean; archived: boolean }>(
    "SELECT done, archived FROM todos WHERE user_id = $1",
    [userId],
  );
  const total = result.rows.filter((todo) => !todo.archived).length;
  const done = result.rows.filter((todo) => todo.done).length; // BUG B
  return { total, done };
}

export async function todoExists(userId: number, todoId: number): Promise<boolean> {
  const result = await client().query(
    "SELECT 1 FROM todos WHERE id = $2 AND user_id = $1",
    [userId, todoId],
  );
  return (result.rowCount ?? 0) > 0;
}

export async function insertAttachment(
  todoId: number,
  objectKey: string,
  contentType: string | null,
  size: number,
): Promise<number> {
  const result = await client().query<{ id: string }>(
    "INSERT INTO attachments (todo_id, object_key, content_type, size) " +
      "VALUES ($1, $2, $3, $4) RETURNING id",
    [todoId, objectKey, contentType, size],
  );
  return toNumber(result.rows[0].id);
}

// The ownership join keeps one user from reading another user's attachment.
export async function findAttachment(
  userId: number,
  todoId: number,
  attachmentId: number,
): Promise<Attachment | null> {
  const result = await client().query<{
    id: string;
    object_key: string;
    content_type: string | null;
  }>(
    "SELECT a.id, a.object_key, a.content_type FROM attachments a " +
      "JOIN todos t ON t.id = a.todo_id " +
      "WHERE a.id = $3 AND a.todo_id = $2 AND t.user_id = $1",
    [userId, todoId, attachmentId],
  );
  const row = result.rows[0];
  if (!row) return null;
  return { id: toNumber(row.id), objectKey: row.object_key, contentType: row.content_type };
}

// Read by the job worker, which runs outside any request, so the owner is
// checked here rather than by the caller.
export async function findJobTodo(todoId: number, userId: number): Promise<JobTodo | null> {
  const result = await client().query<{ email: string; title: string }>(
    "SELECT u.email, t.title FROM todos t JOIN users u ON u.id = t.user_id " +
      "WHERE t.id = $1 AND t.user_id = $2",
    [todoId, userId],
  );
  return result.rows[0] ?? null;
}

export async function findCoupon(code: string): Promise<Coupon | null> {
  const result = await client().query<Coupon>(
    "SELECT code, discount FROM coupons WHERE code = $1",
    [code],
  );
  return result.rows[0] ?? null;
}

// Every item. No filter, so a capture of this query holds the whole table.
export async function listItems(): Promise<Item[]> {
  const result = await client().query<{ id: string; name: string; stock: number }>(
    "SELECT id, name, stock FROM items ORDER BY id",
  );
  return result.rows.map((row) => ({ id: toNumber(row.id), name: row.name, stock: row.stock }));
}

export async function findItem(itemId: number): Promise<{ id: number; stock: number } | null> {
  const result = await client().query<{ id: string; stock: number }>(
    "SELECT id, stock FROM items WHERE id = $1",
    [itemId],
  );
  const row = result.rows[0];
  return row ? { id: toNumber(row.id), stock: row.stock } : null;
}

// The stock after the order, or null when the update matched no row.
export async function takeStock(itemId: number, quantity: number): Promise<number | null> {
  const result = await client().query<{ stock: number }>(TAKE_STOCK, [quantity, itemId]);
  return result.rows[0]?.stock ?? null;
}

export async function totalStock(): Promise<number> {
  const result = await client().query<{ total: string | null }>(
    "SELECT sum(stock) AS total FROM items",
  );
  // sum of an empty table is NULL.
  return toNumber(result.rows[0]?.total ?? 0);
}
