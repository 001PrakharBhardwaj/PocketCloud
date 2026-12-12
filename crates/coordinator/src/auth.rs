//! Bearer-token authentication for users and devices.

use crate::error::AppError;
use crate::AppState;
use argon2::password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::FromRequestParts;
use axum::http::header::{AUTHORIZATION, USER_AGENT};
use axum::http::request::Parts;
use axum::http::HeaderMap;
use rand::RngCore;
use sqlx::SqlitePool;
use std::sync::OnceLock;

/// Where a request came from, for per-source limits: the IP address of an HTTP
/// request, or the identity that opened an encrypted (iroh) connection.
pub struct Source(pub String);

impl FromRequestParts<AppState> for Source {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &AppState) -> Result<Self, Self::Rejection> {
        if let Some(crate::remote::Peer(id)) = parts.extensions.get() {
            return Ok(Source(format!("node:{id}")));
        }
        let ip = parts
            .extensions
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|info| info.0.ip().to_string())
            .unwrap_or_else(|| "unknown".into());
        Ok(Source(format!("ip:{ip}")))
    }
}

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

fn hash_password_now(password: &str) -> anyhow::Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| anyhow::anyhow!("password hashing failed: {e}"))
}

fn verify_password_now(password: &str, stored: &str) -> bool {
    PasswordHash::new(stored)
        .map(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
        .unwrap_or(false)
}

/// Hash a password (slow on purpose, so it runs off the async workers).
pub async fn hash_password(password: &str) -> anyhow::Result<String> {
    let password = password.to_string();
    tokio::task::spawn_blocking(move || hash_password_now(&password)).await?
}

/// Check a password against a stored hash. With no stored hash (unknown
/// account), the same work is done against a dummy, so the response time
/// doesn't reveal which emails have accounts.
pub async fn verify_password(password: &str, stored: Option<String>) -> bool {
    static DUMMY: OnceLock<String> = OnceLock::new();
    let password = password.to_string();
    tokio::task::spawn_blocking(move || match stored {
        Some(hash) => verify_password_now(&password, &hash),
        None => {
            let dummy = DUMMY.get_or_init(|| hash_password_now("not a real password").unwrap_or_default());
            let _ = verify_password_now(&password, dummy);
            false
        }
    })
    .await
    .unwrap_or(false)
}

/// How a client describes itself (its User-Agent), for the sessions list.
pub fn client_label(headers: &HeaderMap) -> String {
    let label: String = headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(100)
        .collect();
    let label = label.trim();
    if label.is_empty() {
        "unknown app".into()
    } else {
        label.into()
    }
}

pub async fn create_session(pool: &SqlitePool, user_id: &str, client: &str) -> anyhow::Result<String> {
    let token = new_token();
    let now = pocketcloud_proto::now_secs();
    sqlx::query(
        "INSERT INTO sessions (token_hash, user_id, created_at, id, last_used_at, client) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(hash_token(&token))
    .bind(user_id)
    .bind(now)
    .bind(&new_token()[..16])
    .bind(now)
    .bind(client)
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
        let user: Option<(String, i64, i64)> = sqlx::query_as(
            "SELECT user_id, 1, last_used_at FROM sessions WHERE token_hash = ?
             UNION ALL
             SELECT user_id, 0, 0 FROM devices WHERE token_hash = ? AND removed_at IS NULL
             LIMIT 1",
        )
        .bind(&hash)
        .bind(&hash)
        .fetch_optional(&state.pool)
        .await?;
        let Some((user_id, is_session, last_used)) = user else {
            return Err(AppError::unauthorized(
                "you're not signed in (or this device was removed from your cloud)",
            ));
        };
        if is_session == 0 {
            return Ok(UserCtx {
                user_id,
                session_hash: None,
            });
        }
        let now = pocketcloud_proto::now_secs();
        let idle = state.settings.session_idle_secs;
        if now - last_used > idle {
            sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
                .bind(&hash)
                .execute(&state.pool)
                .await?;
            return Err(AppError::unauthorized(format!(
                "your sign-in expired after {} without use; sign in again with `pocketcloud login`",
                pocketcloud_proto::human_duration(idle)
            )));
        }
        // Keep the session alive while it's used (without a write on every request).
        if now - last_used >= (idle / 10).clamp(0, 60) {
            sqlx::query("UPDATE sessions SET last_used_at = ? WHERE token_hash = ?")
                .bind(now)
                .bind(&hash)
                .execute(&state.pool)
                .await?;
        }
        Ok(UserCtx {
            user_id,
            session_hash: Some(hash),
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
