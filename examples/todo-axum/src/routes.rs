use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::auth::{self, AuthUser};
use crate::error::AppError;
use crate::jobs::{self, Job};
use crate::state::{AppState, UndoPop};
use crate::{assert, cache, clock, db, ids};

const MIN_PASSWORD_CHARS: usize = 8;
const IMPORT_TITLES: usize = 100;
const TITLE_CHARS: usize = 200;

#[derive(Deserialize)]
pub struct Credentials {
    email: String,
    password: String,
}

#[derive(Deserialize)]
pub struct NewTodo {
    title: String,
}

#[derive(Deserialize)]
pub struct SetDone {
    done: bool,
}

/// The body also has the receipt `email`, which a later version mails.
#[derive(Deserialize)]
pub struct CouponRequest {
    code: String,
    amount: i64,
}

#[derive(Deserialize)]
pub struct Import {
    titles: Vec<String>,
}

#[derive(Deserialize)]
pub struct NewOrder {
    item_id: i64,
    quantity: i32,
}

#[derive(Serialize, Deserialize)]
pub struct Summary {
    total_stock: i64,
}

pub async fn health() -> impl IntoResponse {
    Json(json!({ "ok": true }))
}

pub async fn register(
    State(state): State<AppState>,
    Json(body): Json<Credentials>,
) -> Result<impl IntoResponse, AppError> {
    if !body.email.contains('@') || body.password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(AppError::BadRequest);
    }
    let hash = auth::hash_password(&body.password)?;
    let id = db::insert_user(&state.db, &body.email, &hash, clock::now())
        .await?
        .ok_or(AppError::Conflict)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "id": id, "email": body.email })),
    ))
}

pub async fn login(
    State(state): State<AppState>,
    Json(body): Json<Credentials>,
) -> Result<impl IntoResponse, AppError> {
    let user = db::find_user_by_email(&state.db, &body.email)
        .await?
        .ok_or(AppError::Unauthorized)?;
    if !auth::verify_password(&body.password, &user.password_hash)? {
        return Err(AppError::Unauthorized);
    }
    let session_id = ids::new_uuid().to_string();
    let mut conn = state.redis.clone();
    cache::create_session(&mut conn, &session_id, user.id).await?;
    let token = auth::issue_token(&state.jwt_secret, user.id, &session_id)?;
    Ok(Json(json!({ "token": token })))
}

pub async fn logout(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<impl IntoResponse, AppError> {
    let mut conn = state.redis.clone();
    cache::delete_session(&mut conn, &user.session_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list_todos(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<impl IntoResponse, AppError> {
    Ok(Json(db::list_todos(&state.db, user.user_id).await?))
}

pub async fn create_todo(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<NewTodo>,
) -> Result<impl IntoResponse, AppError> {
    if body.title.trim().is_empty() {
        return Err(AppError::BadRequest);
    }
    let todo = db::insert_todo(&state.db, user.user_id, &body.title, clock::now()).await?;
    let job = serde_json::to_value(Job::TodoCreated {
        todo_id: todo.id,
        user_id: user.user_id,
    })?;
    let payload = reproit::job::envelope(jobs::TODO_CREATED, &job).to_string();
    let mut conn = state.redis.clone();
    cache::enqueue_job(&mut conn, &payload).await?;
    Ok((StatusCode::CREATED, Json(todo)))
}

pub async fn set_done(
    State(state): State<AppState>,
    user: AuthUser,
    Path(todo_id): Path<i64>,
    Json(body): Json<SetDone>,
) -> Result<impl IntoResponse, AppError> {
    let todo = db::set_done(&state.db, user.user_id, todo_id, body.done)
        .await?
        .ok_or(AppError::NotFound)?;
    Ok(Json(todo))
}

pub async fn archive(
    State(state): State<AppState>,
    user: AuthUser,
    Path(todo_id): Path<i64>,
) -> Result<impl IntoResponse, AppError> {
    if !db::set_archived(&state.db, user.user_id, todo_id, true).await? {
        return Err(AppError::NotFound);
    }
    state.push_undo(user.user_id, todo_id);
    Ok(Json(json!({ "archived": todo_id })))
}

pub async fn undo_archive(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<impl IntoResponse, AppError> {
    let todo_id = match state.pop_undo(user.user_id) {
        UndoPop::NoList => return Err(AppError::NotFound),
        UndoPop::Empty => panic!("undo list is empty"), // BUG C
        UndoPop::Last(todo_id) => todo_id,
    };
    if !db::set_archived(&state.db, user.user_id, todo_id, false).await? {
        return Err(AppError::NotFound);
    }
    Ok(Json(json!({ "restored": todo_id })))
}

pub async fn apply_coupon(
    State(state): State<AppState>,
    Json(body): Json<CouponRequest>,
) -> Result<impl IntoResponse, AppError> {
    if body.amount < 0 {
        return Err(AppError::BadRequest);
    }
    let coupon = db::find_coupon(&state.db, &body.code)
        .await?
        .ok_or(AppError::NotFound)?;
    let discount = coupon.discount.expect("a coupon has a discount"); // BUG D
    let price = body.amount - body.amount * discount / 100;
    Ok(Json(json!({ "code": coupon.code, "price": price })))
}

/// The OS bug of the cross-OS matrix (examples/matrix.mjs): the path separator
/// of a client system. Only a client of the server's own system takes the native
/// branch, which has the bug, so a capture fails only on the system that served it.
pub async fn separator(Path(system): Path<String>) -> Result<impl IntoResponse, AppError> {
    let separator = if system == std::env::consts::OS {
        // OS BUG: the native separator is the first character, not the second.
        std::path::MAIN_SEPARATOR_STR
            .chars()
            .nth(1)
            .expect("a native separator")
    } else {
        match system.as_str() {
            "linux" | "macos" => '/',
            "windows" => '\\',
            _ => return Err(AppError::NotFound),
        }
    };
    Ok(Json(
        json!({ "system": system, "separator": separator.to_string() }),
    ))
}

/// Imports the valid titles. A bad title is logged and skipped, and the
/// request still succeeds.
pub async fn import_todos(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<Import>,
) -> Result<impl IntoResponse, AppError> {
    if body.titles.len() > IMPORT_TITLES {
        return Err(AppError::BadRequest);
    }
    let (mut imported, mut skipped) = (0, 0);
    for title in &body.titles {
        match valid_title(title) {
            Ok(title) => {
                db::insert_todo(&state.db, user.user_id, title, clock::now()).await?;
                imported += 1;
            }
            Err(error) => {
                tracing::error!(?error, "import skipped a todo"); // ERROR LOG
                skipped += 1;
            }
        }
    }
    Ok(Json(json!({ "imported": imported, "skipped": skipped })))
}

fn valid_title(title: &str) -> Result<&str, AppError> {
    let title = title.trim();
    if title.is_empty() || title.chars().count() > TITLE_CHARS {
        return Err(AppError::BadRequest);
    }
    Ok(title)
}

pub async fn stats(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<impl IntoResponse, AppError> {
    let counts = db::todo_counts(&state.db, user.user_id).await?;
    let open = counts.total - counts.done;
    if open < 0 {
        assert::fail("negative open count");
    }
    Ok(Json(
        json!({ "total": counts.total, "done": counts.done, "open": open }),
    ))
}

pub async fn list_items(
    State(state): State<AppState>,
    _user: AuthUser,
) -> Result<impl IntoResponse, AppError> {
    Ok(Json(db::list_items(&state.db).await?))
}

/// The stock check and the update are separate statements, so two orders at
/// the same time can both pass the check.
pub async fn create_order(
    State(state): State<AppState>,
    _user: AuthUser,
    Json(body): Json<NewOrder>,
) -> Result<impl IntoResponse, AppError> {
    if body.quantity < 1 {
        return Err(AppError::BadRequest);
    }
    let item = db::find_item(&state.db, body.item_id)
        .await?
        .ok_or(AppError::NotFound)?;
    // INCOMPLETE: examples/seeded.sh adds a read here that no capture made.
    if item.stock < body.quantity {
        return Err(AppError::Conflict);
    }
    let stock = db::take_stock(&state.db, item.id, body.quantity)
        .await?
        .ok_or(AppError::Conflict)?;
    if stock < 0 {
        assert::fail("stock went negative");
    }
    // BUG F: the cached summary is not deleted, so it goes stale.
    Ok((
        StatusCode::CREATED,
        Json(json!({ "item_id": item.id, "quantity": body.quantity, "stock": stock })),
    ))
}

/// The total stock, cached for a minute.
pub async fn summary(
    State(state): State<AppState>,
    _user: AuthUser,
) -> Result<impl IntoResponse, AppError> {
    let mut conn = state.redis.clone();
    if let Some(cached) = cache::summary(&mut conn).await? {
        let cached: Summary = serde_json::from_str(&cached)?;
        // The cache must follow the table. A difference means that a write
        // did not reach the cache.
        if db::total_stock(&state.db).await? != cached.total_stock {
            assert::fail("summary is stale");
        }
        return Ok(Json(cached));
    }
    let summary = Summary {
        total_stock: db::total_stock(&state.db).await?,
    };
    cache::set_summary(&mut conn, &serde_json::to_string(&summary)?).await?;
    Ok(Json(summary))
}

pub async fn upload_attachment(
    State(state): State<AppState>,
    user: AuthUser,
    Path(todo_id): Path<i64>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<impl IntoResponse, AppError> {
    if !db::todo_belongs_to(&state.db, user.user_id, todo_id).await? {
        return Err(AppError::NotFound);
    }
    let content_type = content_type_of(&headers)?;
    let object_key = format!("todos/{todo_id}/{}", ids::new_uuid());
    let size = i64::try_from(body.len())?;
    state.storage.put(&object_key, body.to_vec()).await?;
    let id = db::insert_attachment(
        &state.db,
        todo_id,
        &object_key,
        content_type.as_deref(),
        size,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": id, "size": size }))))
}

pub async fn download_attachment(
    State(state): State<AppState>,
    user: AuthUser,
    Path((todo_id, attachment_id)): Path<(i64, i64)>,
) -> Result<impl IntoResponse, AppError> {
    let attachment = db::find_attachment(&state.db, user.user_id, todo_id, attachment_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let bytes = state.storage.get(&attachment.object_key).await?;
    let content_type = attachment.content_type.unwrap(); // BUG A
    Ok(([(header::CONTENT_TYPE, content_type)], bytes))
}

/// Rejects a non-UTF-8 Content-Type with 400. An absent header is `None`,
/// which is stored as NULL.
fn content_type_of(headers: &HeaderMap) -> Result<Option<String>, AppError> {
    headers
        .get(header::CONTENT_TYPE)
        .map(|value| value.to_str().map(str::to_owned))
        .transpose()
        .map_err(|_| AppError::BadRequest)
}
