//! Reference todo backend: startup, router, and serve. Every other module owns
//! one dependency, so the SDK conversion can swap them one at a time.

mod assert;
mod auth;
mod cache;
mod clock;
mod db;
mod error;
mod ids;
mod jobs;
mod mail;
mod routes;
mod state;
mod storage;

use std::error::Error;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, patch, post};
use tower_http::catch_panic::CatchPanicLayer;

use crate::mail::Mailer;
use crate::state::AppState;
use crate::storage::Storage;

const ATTACHMENT_LIMIT_BYTES: usize = 1024 * 1024;

/// The only place that reads the environment.
fn env_var(name: &str) -> Result<String, std::env::VarError> {
    std::env::var(name)
}

struct Config {
    port: u16,
    database_url: String,
    redis_url: String,
    s3_endpoint: String,
    s3_bucket: String,
    s3_region: String,
    s3_access_key: String,
    s3_secret_key: String,
    mail_url: String,
    jwt_secret: String,
}

impl Config {
    fn from_env() -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            port: env_var("PORT")
                .unwrap_or_else(|_| "8080".to_owned())
                .parse()?,
            database_url: env_var("DATABASE_URL")?,
            redis_url: env_var("REDIS_URL")?,
            s3_endpoint: env_var("S3_ENDPOINT")?,
            s3_bucket: env_var("S3_BUCKET")?,
            s3_region: env_var("S3_REGION")?,
            s3_access_key: env_var("S3_ACCESS_KEY")?,
            s3_secret_key: env_var("S3_SECRET_KEY")?,
            mail_url: env_var("MAIL_URL")?,
            jwt_secret: env_var("JWT_SECRET")?,
        })
    }
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(routes::health))
        .route("/register", post(routes::register))
        .route("/login", post(routes::login))
        .route("/logout", post(routes::logout))
        .route("/stats", get(routes::stats))
        .route("/todos", get(routes::list_todos).post(routes::create_todo))
        .route("/todos/undo-archive", post(routes::undo_archive))
        .route("/todos/{id}", patch(routes::set_done))
        .route("/todos/{id}/archive", post(routes::archive))
        .route(
            "/todos/{id}/attachments",
            post(routes::upload_attachment).layer(DefaultBodyLimit::max(ATTACHMENT_LIMIT_BYTES)),
        )
        .route(
            "/todos/{id}/attachments/{aid}",
            get(routes::download_attachment),
        )
        // A panic in a handler becomes a 500 instead of a dropped connection.
        .layer(CatchPanicLayer::new())
        .with_state(state)
}

async fn shutdown() {
    if let Err(err) = tokio::signal::ctrl_c().await {
        // Without a signal handler the server must keep running, not exit.
        eprintln!("ctrl-c handler unavailable: {err}");
        std::future::pending::<()>().await;
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let cfg = Config::from_env()?;
    let pool = db::connect(&cfg.database_url).await?;
    db::migrate(&pool).await?;
    let redis = redis::Client::open(cfg.redis_url.as_str())?;
    let app_conn = redis.get_multiplexed_async_connection().await?;
    // BRPOP holds the reply for up to a second, longer than the default response
    // timeout, so the worker connection must not time out replies.
    let worker_config = redis::AsyncConnectionConfig::new().set_response_timeout(None);
    let worker_conn = redis
        .get_multiplexed_async_connection_with_config(&worker_config)
        .await?;
    let storage = Storage::new(
        &cfg.s3_endpoint,
        &cfg.s3_bucket,
        &cfg.s3_region,
        &cfg.s3_access_key,
        &cfg.s3_secret_key,
    )?;
    storage.create_bucket().await?;
    let mailer = Mailer::new(cfg.mail_url)?;
    let state = AppState::new(pool.clone(), app_conn, storage, &cfg.jwt_secret);
    tokio::spawn(jobs::run(pool, worker_conn, mailer));
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", cfg.port)).await?;
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}
