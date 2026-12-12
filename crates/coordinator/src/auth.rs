//! Bearer-token authentication for users and devices.

use crate::error::AppError;
use crate::AppState;
use argon2::password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::FromRequestParts;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use rand::RngCore;
use sqlx::SqlitePool;

/// The caller acts for a user: a user session token, or any of the user's device tokens.
pub struct UserCtx {
    pub user_id: String,
    /// Hash of the sign-in session used, or `None` when a device token was used.
    pub session_hash: Option<String>,
}

/// The caller is a specific registered device.
pub struct DeviceCtx {
    pub device_id: String,
    #[allow(dead_code)]
    pub user_id: String,
}

/// Random 256-bit token, hex encoded. Only its hash is stored.
pub fn new_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn hash_token(token: &str) -> String {
    blake3::hash(token.as_bytes()).to_hex().to_string()
}

pub fn hash_password(password: &str) -> anyhow::Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| anyhow::anyhow!("password hashing failed: {e}"))
}

pub fn verify_password(password: &str, stored: &str) -> bool {
    PasswordHash::new(stored)
        .map(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
        .unwrap_or(false)
}

pub async fn create_session(pool: &SqlitePool, user_id: &str) -> anyhow::Result<String> {
    let token = new_token();
    sqlx::query("INSERT INTO sessions (token_hash, user_id, created_at) VALUES (?, ?, ?)")
        .bind(hash_token(&token))
        .bind(user_id)
        .bind(pocketcloud_proto::now_secs())
        .execute(pool)
        .await?;
    Ok(token)
}

fn bearer(parts: &Parts) -> Result<String, AppError> {
    parts
        .headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| AppError::unauthorized("missing bearer token"))
}

impl FromRequestParts<AppState> for UserCtx {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let hash = hash_token(&bearer(parts)?);
        let user: Option<(String, i64)> = sqlx::query_as(
            "SELECT user_id, 1 FROM sessions WHERE token_hash = ?
             UNION ALL
             SELECT user_id, 0 FROM devices WHERE token_hash = ? AND removed_at IS NULL
             LIMIT 1",
        )
        .bind(&hash)
        .bind(&hash)
        .fetch_optional(&state.pool)
        .await?;
        user.map(|(user_id, is_session)| UserCtx {
            user_id,
            session_hash: (is_session == 1).then_some(hash),
        })
        .ok_or_else(|| {
            AppError::unauthorized("you're not signed in (or this device was removed from your cloud)")
        })
    }
}

impl FromRequestParts<AppState> for DeviceCtx {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let hash = hash_token(&bearer(parts)?);
        let device: Option<(String, String)> =
            sqlx::query_as("SELECT id, user_id FROM devices WHERE token_hash = ? AND removed_at IS NULL")
                .bind(&hash)
                .fetch_optional(&state.pool)
                .await?;
        device
            .map(|(device_id, user_id)| DeviceCtx { device_id, user_id })
            .ok_or_else(|| {
                AppError::unauthorized("this device is not part of the cloud (it may have been removed)")
            })
    }
}
