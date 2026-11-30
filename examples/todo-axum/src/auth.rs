use axum::extract::FromRequestParts;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use jsonwebtoken::{Algorithm, Header, Validation};
use reproit::crypto;
use serde::{Deserialize, Serialize};

use crate::cache::{self, SESSION_TTL_SECS};
use crate::clock;
use crate::error::AppError;
use crate::state::AppState;

#[derive(Serialize, Deserialize)]
struct Claims {
    sub: String,
    sid: String,
    exp: i64,
}

/// The verified caller. Built only when the JWT is valid and its session is live.
pub struct AuthUser {
    pub user_id: i64,
    pub session_id: String,
}

pub fn hash_password(password: &str) -> Result<String, crypto::Error> {
    crypto::argon2_hash(password)
}

pub fn verify_password(password: &str, hash: &str) -> Result<bool, crypto::Error> {
    crypto::argon2_verify(password, hash)
}

pub fn issue_token(secret: &str, user_id: i64, session_id: &str) -> Result<String, crypto::Error> {
    let claims = Claims {
        sub: user_id.to_string(),
        sid: session_id.to_owned(),
        exp: clock::now().timestamp() + SESSION_TTL_SECS,
    };
    crypto::jwt_encode(&Header::new(Algorithm::HS256), &claims, secret.as_bytes())
}

fn verify_token(secret: &str, token: &str) -> Result<Claims, AppError> {
    let mut validation = Validation::new(Algorithm::HS256);
    // Expiry is checked below against the app clock, so every timestamp has one source.
    validation.validate_exp = false;
    let claims = crypto::jwt_decode::<Claims>(token, secret.as_bytes(), &validation)
        .map_err(|_| AppError::Unauthorized)?;
    if claims.exp <= clock::now().timestamp() {
        return Err(AppError::Unauthorized);
    }
    Ok(claims)
}

fn bearer_token(parts: &Parts) -> Option<&str> {
    parts
        .headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, AppError> {
        let token = bearer_token(parts).ok_or(AppError::Unauthorized)?;
        let claims = verify_token(&state.jwt_secret, token)?;
        let user_id = claims
            .sub
            .parse::<i64>()
            .map_err(|_| AppError::Unauthorized)?;
        // A valid JWT is not enough: logout deletes the session, which must
        // revoke the token before it expires.
        let mut conn = state.redis.clone();
        let live = cache::session_user(&mut conn, &claims.sid).await?;
        if live.as_deref() != Some(claims.sub.as_str()) {
            return Err(AppError::Unauthorized);
        }
        Ok(Self {
            user_id,
            session_id: claims.sid,
        })
    }
}
