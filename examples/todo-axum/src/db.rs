use chrono::{DateTime, Utc};
use reproit::sqlx::postgres::PgArguments;
use reproit::sqlx::{Error, PgPool, query, query_as, query_as_with, query_scalar, raw_sql};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, Row};

// Idempotent, so every start can run it against a database that already exists.
const SCHEMA: &str = "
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
CREATE TABLE IF NOT EXISTS coupons (
  code TEXT PRIMARY KEY,
  discount INTEGER
);
INSERT INTO coupons (code, discount)
VALUES ('SAVE10', 10), ('SAVE20', 20), ('LEGACY', NULL), ('SPRING', NULL)
ON CONFLICT (code) DO NOTHING;
CREATE TABLE IF NOT EXISTS items (
  id BIGSERIAL PRIMARY KEY,
  name TEXT NOT NULL,
  stock INTEGER NOT NULL
);
INSERT INTO items (id, name, stock)
SELECT n, 'item ' || n, 1 FROM generate_series(1, 20) AS n
ON CONFLICT (id) DO NOTHING;
";

const TODO_FLAGS: &str = "SELECT done, archived FROM todos WHERE user_id = $1";
// Not atomic with the stock check: two orders can both pass the check and both
// subtract.
const TAKE_STOCK: &str = "UPDATE items SET stock = stock - $1 WHERE id = $2 RETURNING stock"; // BUG E

#[derive(Serialize, Deserialize, FromRow)]
pub struct Item {
    pub id: i64,
    pub name: String,
    pub stock: i32,
}

pub struct ItemStock {
    pub id: i64,
    pub stock: i32,
}

#[derive(Serialize, Deserialize, FromRow)]
pub struct Todo {
    pub id: i64,
    pub title: String,
    pub done: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(FromRow)]
pub struct User {
    pub id: i64,
    pub password_hash: String,
}

#[derive(FromRow)]
pub struct Attachment {
    pub object_key: String,
    pub content_type: Option<String>,
}

/// Old coupons have no discount: the column allows NULL.
pub struct Coupon {
    pub code: String,
    pub discount: Option<i64>,
}

pub struct Counts {
    pub total: i64,
    pub done: i64,
}

#[derive(FromRow)]
struct Flags {
    done: bool,
    archived: bool,
}

/// What the worker needs to write a notification email.
#[derive(FromRow)]
pub struct TodoNotice {
    pub email: String,
    pub title: String,
}

pub async fn connect(url: &str) -> Result<PgPool, Error> {
    PgPool::connect(url).await
}

pub async fn migrate(pool: &PgPool) -> Result<(), Error> {
    raw_sql(SCHEMA).execute(pool).await?;
    Ok(())
}

/// `None` means the email is already registered.
pub async fn insert_user(
    pool: &PgPool,
    email: &str,
    password_hash: &str,
    created_at: DateTime<Utc>,
) -> Result<Option<i64>, Error> {
    query_scalar(
        "INSERT INTO users (email, password_hash, created_at) VALUES ($1, $2, $3) \
         ON CONFLICT (email) DO NOTHING RETURNING id",
    )
    .bind(email)
    .bind(password_hash)
    .bind(created_at)
    .fetch_optional(pool)
    .await
}

/// A tuple, so the init test covers tuple decoding (trial 15). The argument
/// goes through `PgArguments` and `query_as_with`, which init also rewrites.
pub async fn find_coupon(pool: &PgPool, code: &str) -> Result<Option<Coupon>, Error> {
    let mut arguments = PgArguments::default();
    arguments.add(code).expect("a text argument encodes");
    let sql = "SELECT code, discount FROM coupons WHERE code = $1";
    let row = query_as_with::<_, (String, Option<i32>), _>(sql, arguments)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|(code, discount)| Coupon {
        code,
        discount: discount.map(i64::from),
    }))
}

pub async fn find_user_by_email(pool: &PgPool, email: &str) -> Result<Option<User>, Error> {
    query_as("SELECT id, password_hash FROM users WHERE email = $1")
        .bind(email)
        .fetch_optional(pool)
        .await
}

pub async fn insert_todo(
    pool: &PgPool,
    user_id: i64,
    title: &str,
    created_at: DateTime<Utc>,
) -> Result<Todo, Error> {
    query_as(
        "INSERT INTO todos (user_id, title, created_at) VALUES ($1, $2, $3) \
         RETURNING id, title, done, created_at",
    )
    .bind(user_id)
    .bind(title)
    .bind(created_at)
    .fetch_one(pool)
    .await
}

pub async fn list_todos(pool: &PgPool, user_id: i64) -> Result<Vec<Todo>, Error> {
    query_as(
        "SELECT id, title, done, created_at FROM todos \
         WHERE user_id = $1 AND archived = FALSE ORDER BY id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
}

/// `None` means the todo does not exist or belongs to another user.
pub async fn set_done(
    pool: &PgPool,
    user_id: i64,
    todo_id: i64,
    done: bool,
) -> Result<Option<Todo>, Error> {
    query_as(
        "UPDATE todos SET done = $3 WHERE id = $1 AND user_id = $2 \
         RETURNING id, title, done, created_at",
    )
    .bind(todo_id)
    .bind(user_id)
    .bind(done)
    .fetch_optional(pool)
    .await
}

/// Returns whether a row was updated, so the route can answer 404.
pub async fn set_archived(
    pool: &PgPool,
    user_id: i64,
    todo_id: i64,
    archived: bool,
) -> Result<bool, Error> {
    let updated = query("UPDATE todos SET archived = $3 WHERE id = $1 AND user_id = $2")
        .bind(todo_id)
        .bind(user_id)
        .bind(archived)
        .execute(pool)
        .await?;
    Ok(updated.rows_affected() > 0)
}

pub async fn todo_belongs_to(pool: &PgPool, user_id: i64, todo_id: i64) -> Result<bool, Error> {
    query_scalar("SELECT EXISTS(SELECT 1 FROM todos WHERE id = $1 AND user_id = $2) AS found")
        .bind(todo_id)
        .bind(user_id)
        .fetch_one(pool)
        .await
}

pub async fn todo_counts(pool: &PgPool, user_id: i64) -> Result<Counts, Error> {
    let flags: Vec<Flags> = query_as(TODO_FLAGS).bind(user_id).fetch_all(pool).await?;
    let total = flags.iter().filter(|todo| !todo.archived).count();
    let done = flags.iter().filter(|todo| todo.done).count(); // BUG B
    Ok(Counts {
        total: i64::try_from(total).unwrap_or(i64::MAX),
        done: i64::try_from(done).unwrap_or(i64::MAX),
    })
}

pub async fn insert_attachment(
    pool: &PgPool,
    todo_id: i64,
    object_key: &str,
    content_type: Option<&str>,
    size: i64,
) -> Result<i64, Error> {
    query_scalar(
        "INSERT INTO attachments (todo_id, object_key, content_type, size) \
         VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(todo_id)
    .bind(object_key)
    .bind(content_type)
    .bind(size)
    .fetch_one(pool)
    .await
}

/// Joins through the todo so an attachment of another user's todo is not found.
pub async fn find_attachment(
    pool: &PgPool,
    user_id: i64,
    todo_id: i64,
    attachment_id: i64,
) -> Result<Option<Attachment>, Error> {
    query_as(
        "SELECT a.object_key, a.content_type FROM attachments a \
         JOIN todos t ON t.id = a.todo_id \
         WHERE a.id = $1 AND a.todo_id = $2 AND t.user_id = $3",
    )
    .bind(attachment_id)
    .bind(todo_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await
}

pub async fn todo_notice(
    pool: &PgPool,
    todo_id: i64,
    user_id: i64,
) -> Result<Option<TodoNotice>, Error> {
    query_as(
        "SELECT u.email, t.title FROM todos t JOIN users u ON u.id = t.user_id \
         WHERE t.id = $1 AND t.user_id = $2",
    )
    .bind(todo_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await
}

/// Every item. No filter, so a capture of this query holds the whole table.
pub async fn list_items(pool: &PgPool) -> Result<Vec<Item>, Error> {
    query_as("SELECT id, name, stock FROM items ORDER BY id")
        .fetch_all(pool)
        .await
}

/// `Row::get` by index and by name, so the init test covers both.
pub async fn find_item(pool: &PgPool, item_id: i64) -> Result<Option<ItemStock>, Error> {
    let row = query("SELECT id, stock FROM items WHERE id = $1")
        .bind(item_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|row| ItemStock {
        id: row.get(0),
        stock: row.get("stock"),
    }))
}

/// The stock after the order. `None` means the update matched no row.
pub async fn take_stock(pool: &PgPool, item_id: i64, quantity: i32) -> Result<Option<i32>, Error> {
    query_scalar(TAKE_STOCK)
        .bind(quantity)
        .bind(item_id)
        .fetch_optional(pool)
        .await
}

/// `sum` of an empty table is NULL.
pub async fn total_stock(pool: &PgPool) -> Result<i64, Error> {
    let total: Option<i64> = query_scalar("SELECT sum(stock) AS total FROM items")
        .fetch_one(pool)
        .await?;
    Ok(total.unwrap_or(0))
}
