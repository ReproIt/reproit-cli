use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::postgres::{PgPool, PgPoolOptions, PgRow};
use sqlx::{Row, query, raw_sql};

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
";

const COUNT_TOTAL: &str = "SELECT COUNT(*) FROM todos WHERE user_id = $1 AND archived = FALSE";
const COUNT_DONE: &str = "SELECT COUNT(*) FROM todos WHERE user_id = $1 AND done = TRUE"; // BUG B

#[derive(Serialize)]
pub struct Todo {
    pub id: i64,
    pub title: String,
    pub done: bool,
    pub created_at: DateTime<Utc>,
}

pub struct User {
    pub id: i64,
    pub password_hash: String,
}

pub struct Attachment {
    pub object_key: String,
    pub content_type: Option<String>,
}

pub struct Counts {
    pub total: i64,
    pub done: i64,
}

/// What the worker needs to write a notification email.
pub struct TodoNotice {
    pub email: String,
    pub title: String,
}

fn todo_from_row(row: &PgRow) -> Todo {
    Todo {
        id: row.get("id"),
        title: row.get("title"),
        done: row.get("done"),
        created_at: row.get("created_at"),
    }
}

pub async fn connect(url: &str) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(5))
        .connect(url)
        .await
}

pub async fn migrate(pool: &PgPool) -> Result<(), sqlx::Error> {
    raw_sql(SCHEMA).execute(pool).await?;
    Ok(())
}

/// `None` means the email is already registered.
pub async fn insert_user(
    pool: &PgPool,
    email: &str,
    password_hash: &str,
    created_at: DateTime<Utc>,
) -> Result<Option<i64>, sqlx::Error> {
    let row = query(
        "INSERT INTO users (email, password_hash, created_at) VALUES ($1, $2, $3) \
         ON CONFLICT (email) DO NOTHING RETURNING id",
    )
    .bind(email)
    .bind(password_hash)
    .bind(created_at)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| r.get("id")))
}

pub async fn find_user_by_email(pool: &PgPool, email: &str) -> Result<Option<User>, sqlx::Error> {
    let row = query("SELECT id, password_hash FROM users WHERE email = $1")
        .bind(email)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|r| User {
        id: r.get("id"),
        password_hash: r.get("password_hash"),
    }))
}

pub async fn insert_todo(
    pool: &PgPool,
    user_id: i64,
    title: &str,
    created_at: DateTime<Utc>,
) -> Result<Todo, sqlx::Error> {
    let row = query(
        "INSERT INTO todos (user_id, title, created_at) VALUES ($1, $2, $3) \
         RETURNING id, title, done, created_at",
    )
    .bind(user_id)
    .bind(title)
    .bind(created_at)
    .fetch_one(pool)
    .await?;
    Ok(todo_from_row(&row))
}

pub async fn list_todos(pool: &PgPool, user_id: i64) -> Result<Vec<Todo>, sqlx::Error> {
    let rows = query(
        "SELECT id, title, done, created_at FROM todos \
         WHERE user_id = $1 AND archived = FALSE ORDER BY id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(todo_from_row).collect())
}

/// `None` means the todo does not exist or belongs to another user.
pub async fn set_done(
    pool: &PgPool,
    user_id: i64,
    todo_id: i64,
    done: bool,
) -> Result<Option<Todo>, sqlx::Error> {
    let row = query(
        "UPDATE todos SET done = $3 WHERE id = $1 AND user_id = $2 \
         RETURNING id, title, done, created_at",
    )
    .bind(todo_id)
    .bind(user_id)
    .bind(done)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(todo_from_row))
}

/// Returns whether a row was updated, so the route can answer 404.
pub async fn set_archived(
    pool: &PgPool,
    user_id: i64,
    todo_id: i64,
    archived: bool,
) -> Result<bool, sqlx::Error> {
    let result = query("UPDATE todos SET archived = $3 WHERE id = $1 AND user_id = $2")
        .bind(todo_id)
        .bind(user_id)
        .bind(archived)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn todo_belongs_to(
    pool: &PgPool,
    user_id: i64,
    todo_id: i64,
) -> Result<bool, sqlx::Error> {
    let row = query("SELECT EXISTS(SELECT 1 FROM todos WHERE id = $1 AND user_id = $2) AS found")
        .bind(todo_id)
        .bind(user_id)
        .fetch_one(pool)
        .await?;
    Ok(row.get("found"))
}

pub async fn todo_counts(pool: &PgPool, user_id: i64) -> Result<Counts, sqlx::Error> {
    let total: i64 = query(COUNT_TOTAL)
        .bind(user_id)
        .fetch_one(pool)
        .await?
        .get(0);
    let done: i64 = query(COUNT_DONE)
        .bind(user_id)
        .fetch_one(pool)
        .await?
        .get(0);
    Ok(Counts { total, done })
}

pub async fn insert_attachment(
    pool: &PgPool,
    todo_id: i64,
    object_key: &str,
    content_type: Option<&str>,
    size: i64,
) -> Result<i64, sqlx::Error> {
    let row = query(
        "INSERT INTO attachments (todo_id, object_key, content_type, size) \
         VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(todo_id)
    .bind(object_key)
    .bind(content_type)
    .bind(size)
    .fetch_one(pool)
    .await?;
    Ok(row.get("id"))
}

/// Joins through the todo so an attachment of another user's todo is not found.
pub async fn find_attachment(
    pool: &PgPool,
    user_id: i64,
    todo_id: i64,
    attachment_id: i64,
) -> Result<Option<Attachment>, sqlx::Error> {
    let row = query(
        "SELECT a.object_key, a.content_type FROM attachments a \
         JOIN todos t ON t.id = a.todo_id \
         WHERE a.id = $1 AND a.todo_id = $2 AND t.user_id = $3",
    )
    .bind(attachment_id)
    .bind(todo_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| Attachment {
        object_key: r.get("object_key"),
        content_type: r.get("content_type"),
    }))
}

pub async fn todo_notice(
    pool: &PgPool,
    todo_id: i64,
    user_id: i64,
) -> Result<Option<TodoNotice>, sqlx::Error> {
    let row = query(
        "SELECT u.email, t.title FROM todos t JOIN users u ON u.id = t.user_id \
         WHERE t.id = $1 AND t.user_id = $2",
    )
    .bind(todo_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| TodoNotice {
        email: r.get("email"),
        title: r.get("title"),
    }))
}
