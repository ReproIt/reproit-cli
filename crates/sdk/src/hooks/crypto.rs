//! Secret-based crypto. Replaces `jsonwebtoken::encode`/`decode` and argon2
//! hash and verify, also by the names of those crates (`encode`, `decode`,
//! `EncodingKey`, `DecodingKey`, `Argon2`).
//!
//! In replay each call returns the recorded result, so the real key and the
//! real password are never needed. The call key holds digests of the input
//! and the key. A masked value from a redacted capture is its own digest, so
//! the replayed app makes the same call key with only masks.

use argon2::Argon2 as Argon2Hasher;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{
    self, PasswordHash, PasswordHashString, PasswordHasher, PasswordVerifier, Salt, SaltString,
};
use jsonwebtoken::{Header, TokenData, Validation};
use reproit_engine::buffer::{Recorder, rules_redactor};
use reproit_engine::redact::crypto_digest;
use reproit_record::Call;
use reproit_record::encode::to_canonical;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::mode::{self, HookError};

#[derive(Clone, Debug, thiserror::Error)]
#[error("crypto {operation} failed: {message}")]
pub struct Error {
    operation: &'static str,
    message: String,
}

impl Error {
    fn from_hook(operation: &'static str, error: HookError) -> Error {
        let message = match error {
            HookError::Failed(value) => value.as_str().unwrap_or("failed").to_owned(),
            HookError::Diverged(reason) => format!("reproit replay diverged: {reason}"),
        };
        Error { operation, message }
    }
}

fn crypto_call(operation: &str, input: &[u8], key: &[u8]) -> Call {
    Call::Crypto {
        op: operation.into(),
        input_digest: crypto_digest(input),
        key_digest: crypto_digest(key),
    }
}

/// Signs a JWT. In replay it returns the recorded token.
pub fn jwt_encode<T: Serialize>(header: &Header, claims: &T, key: &[u8]) -> Result<String, Error> {
    let signed = to_canonical(&json!({ "header": header, "claims": claims })).unwrap_or_default();
    let redactor = mode::recorder().map_or_else(rules_redactor, Recorder::redactor);
    let call = || Call::Crypto {
        op: "jwt_sign".into(),
        input_digest: redactor.crypto_json_digest(&signed),
        key_digest: crypto_digest(key),
    };
    let live = || {
        jsonwebtoken::encode(header, claims, &jsonwebtoken::EncodingKey::from_secret(key))
            .map(|token| json!({ "output": token }))
            .map_err(|error| json!(error.to_string()))
    };
    let result = mode::effect_sync(call, live).map_err(|e| Error::from_hook("jwt_sign", e))?;
    Ok(result["output"].as_str().unwrap_or_default().to_owned())
}

/// Verifies a JWT and returns its claims. In replay it returns the recorded
/// claims or the recorded rejection.
pub fn jwt_decode<T: DeserializeOwned>(
    token: &str,
    key: &[u8],
    validation: &Validation,
) -> Result<T, Error> {
    let call = || crypto_call("jwt_verify", token.as_bytes(), key);
    let live = || {
        jsonwebtoken::decode::<Value>(
            token,
            &jsonwebtoken::DecodingKey::from_secret(key),
            validation,
        )
        .map(|data| json!({ "claims": data.claims }))
        .map_err(|error| json!(error.to_string()))
    };
    let result = mode::effect_sync(call, live).map_err(|e| Error::from_hook("jwt_verify", e))?;
    serde_json::from_value(result["claims"].clone()).map_err(|error| Error {
        operation: "jwt_verify",
        message: error.to_string(),
    })
}

/// Hashes a password with argon2id and a random salt. In replay it returns
/// the recorded hash.
pub fn argon2_hash(password: &str) -> Result<String, Error> {
    let call = || crypto_call("argon2_hash", password.as_bytes(), b"");
    let live = || {
        let salt = SaltString::generate(&mut OsRng);
        Argon2Hasher::default()
            .hash_password(password.as_bytes(), &salt)
            .map(|hash| json!({ "output": hash.to_string() }))
            .map_err(|error| json!(error.to_string()))
    };
    let result = mode::effect_sync(call, live).map_err(|e| Error::from_hook("argon2_hash", e))?;
    Ok(result["output"].as_str().unwrap_or_default().to_owned())
}

/// Checks a password against an argon2 hash. In replay it returns the
/// recorded answer.
pub fn argon2_verify(password: &str, hash: &str) -> Result<bool, Error> {
    let call = || crypto_call("argon2_verify", password.as_bytes(), hash.as_bytes());
    let live = || {
        let parsed = PasswordHash::new(hash).map_err(|error| json!(error.to_string()))?;
        match Argon2Hasher::default().verify_password(password.as_bytes(), &parsed) {
            Ok(()) => Ok(json!({ "valid": true })),
            Err(argon2::password_hash::Error::Password) => Ok(json!({ "valid": false })),
            Err(error) => Err(json!(error.to_string())),
        }
    };
    let result = mode::effect_sync(call, live).map_err(|e| Error::from_hook("argon2_verify", e))?;
    Ok(result["valid"] == json!(true))
}

/// A JWT signing secret, like `jsonwebtoken::EncodingKey`. Only HMAC secrets.
#[derive(Clone)]
pub struct EncodingKey(Vec<u8>);

impl EncodingKey {
    pub fn from_secret(secret: &[u8]) -> EncodingKey {
        EncodingKey(secret.to_vec())
    }
}

/// A JWT verifying secret, like `jsonwebtoken::DecodingKey`. Only HMAC secrets.
#[derive(Clone)]
pub struct DecodingKey(Vec<u8>);

impl DecodingKey {
    pub fn from_secret(secret: &[u8]) -> DecodingKey {
        DecodingKey(secret.to_vec())
    }
}

/// `jsonwebtoken::encode`.
pub fn encode<T: Serialize>(
    header: &Header,
    claims: &T,
    key: &EncodingKey,
) -> Result<String, Error> {
    jwt_encode(header, claims, &key.0)
}

/// `jsonwebtoken::decode`. The header comes from the token itself. A masked
/// token in replay has none, so it gets the default header.
pub fn decode<T: DeserializeOwned>(
    token: &str,
    key: &DecodingKey,
    validation: &Validation,
) -> Result<TokenData<T>, Error> {
    let claims = jwt_decode(token, &key.0, validation)?;
    let header = jsonwebtoken::decode_header(token).unwrap_or_default();
    Ok(TokenData { header, claims })
}

/// argon2 through the method names of `argon2::Argon2`. Only the default
/// parameters (argon2id).
#[derive(Clone, Copy, Debug, Default)]
pub struct Argon2(());

impl Argon2 {
    /// Hashes with the app's salt. In replay it returns the recorded hash.
    pub fn hash_password<'a>(
        &self,
        password: &[u8],
        salt: impl Into<Salt<'a>>,
    ) -> Result<PasswordHashString, password_hash::Error> {
        let salt = salt.into();
        let call = || crypto_call("argon2_hash", password, b"");
        let live = || {
            Argon2Hasher::default()
                .hash_password(password, salt)
                .map(|hash| json!({ "output": hash.to_string() }))
                .map_err(|error| json!(error.to_string()))
        };
        let result = mode::effect_sync(call, live).map_err(|_| password_hash::Error::Crypto)?;
        PasswordHashString::new(result["output"].as_str().unwrap_or_default())
    }

    /// `Err(password_hash::Error::Password)` for a wrong password.
    pub fn verify_password(
        &self,
        password: &[u8],
        hash: &PasswordHash<'_>,
    ) -> Result<(), password_hash::Error> {
        let password = std::str::from_utf8(password).map_err(|_| password_hash::Error::Password)?;
        match argon2_verify(password, &hash.to_string()) {
            Ok(true) => Ok(()),
            Ok(false) => Err(password_hash::Error::Password),
            Err(_) => Err(password_hash::Error::Crypto),
        }
    }
}
