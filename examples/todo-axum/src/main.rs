//! Reference todo backend: startup, router, and serve. Every other module owns
//! one dependency, so the SDK conversion can swap them one at a time.

mod assert;
mod auth;
mod cache;
mod clock;
mod crash;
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
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::mail::Mailer;
use crate::state::AppState;
use crate::storage::Storage;

const ATTACHMENT_LIMIT_BYTES: usize = 1024 * 1024;

/// The only place that reads the environment.
fn env_var(name: &str) -> Result<String, std::env::VarError> {
    reproit::env::var(name)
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
            // In replay every value is a mask, so a port that does not parse falls
            // back to the default. Replay listens on no port anyway.
            port: env_var("PORT")
                .ok()
                .and_then(|port| port.parse().ok())
                .unwrap_or(8080),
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

fn router(state: AppState, crash_routes: bool) -> Router {
    let crash = if crash_routes {
        crash::routes()
    } else {
        Router::new()
    };
    Router::new()
        .merge(crash)
        .route("/health", get(routes::health))
        .route("/register", post(routes::register))
        .route("/login", post(routes::login))
        .route("/logout", post(routes::logout))
        .route("/stats", get(routes::stats))
        .route("/todos", get(routes::list_todos).post(routes::create_todo))
        .route("/todos/undo-archive", post(routes::undo_archive))
        .route("/todos/import", post(routes::import_todos))
        .route("/coupons/apply", post(routes::apply_coupon))
        .route("/separator/{system}", get(routes::separator))
        .route("/items", get(routes::list_items))
        .route("/orders", post(routes::create_order))
        .route("/summary", get(routes::summary))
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
        // Outermost, so it sees the final response of every route.
        .layer(reproit::Layer::new())
        .with_state(state)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    reproit::init!();
    // Error-level logs of a request are failures too, and the log lines are
    // masked as the captures are.
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer().with_writer(|| reproit::log::Mask(std::io::stdout())),
        )
        .with(reproit::log::Layer)
        .init();
    let cfg = Config::from_env()?;
    let crash_routes = env_var("EXAMPLE_CRASH_ROUTES").is_ok();
    let pool = db::connect(&cfg.database_url).await?;
    db::migrate(&pool).await?;
    let redis = reproit::redis::Client::open(&cfg.redis_url)?;
    let app_conn = redis.connection().await?;
    // BRPOP holds the reply for up to a second, longer than the default reply
    // timeout, so the worker connection must not time out replies.
    let worker_conn = redis.connection_with_timeout(None).await?;
    let storage = Storage::new(
        &cfg.s3_endpoint,
        &cfg.s3_bucket,
        &cfg.s3_region,
        &cfg.s3_access_key,
        &cfg.s3_secret_key,
    )?;
    storage.create_bucket().await?;
    let mailer = Mailer::new(cfg.mail_url)?;
    jobs::register(pool.clone(), mailer);
    let state = AppState::new(pool, app_conn, storage, &cfg.jwt_secret);
    reproit::job::spawn_worker(jobs::run(worker_conn));
    // Stops on SIGTERM or Ctrl-C and drains the capture uploads.
    reproit::serve(("0.0.0.0", cfg.port), router(state, crash_routes)).await?;
    Ok(())
}
