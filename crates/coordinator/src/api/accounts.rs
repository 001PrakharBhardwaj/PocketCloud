//! Sign-up and sign-in.

use super::is_unique_violation;
use crate::auth::{self};
use crate::error::{AppError, AppResult};
use crate::AppState;
use axum::extract::State;
use axum::Json;
use pocketcloud_proto::*;
use uuid::Uuid;

pub(crate) async fn signup(
    State(st): State<AppState>,
    Json(req): Json<AuthRequest>,
) -> AppResult<Json<TokenResponse>> {
    let email = req.email.trim().to_lowercase();
    if !email.contains('@') || email.len() > 254 {
        return Err(AppError::bad_request("enter a valid email address"));
    }
    if req.password.len() < 8 {
        return Err(AppError::bad_request("password must be at least 8 characters"));
    }
    let hash = auth::hash_password(&req.password)?;
    let user_id = Uuid::new_v4().to_string();
    let res = sqlx::query("INSERT INTO users (id, email, password_hash, created_at) VALUES (?, ?, ?, ?)")
        .bind(&user_id)
        .bind(&email)
        .bind(&hash)
        .bind(now_secs())
        .execute(&st.pool)
        .await;
    match res {
        Err(e) if is_unique_violation(&e) => {
            return Err(AppError::conflict("an account with this email already exists"))
        }
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    let token = auth::create_session(&st.pool, &user_id).await?;
    Ok(Json(TokenResponse { token, user_id }))
}

pub(crate) async fn login(
    State(st): State<AppState>,
    Json(req): Json<AuthRequest>,
) -> AppResult<Json<TokenResponse>> {
    let email = req.email.trim().to_lowercase();
    let row: Option<(String, String)> = sqlx::query_as("SELECT id, password_hash FROM users WHERE email = ?")
        .bind(&email)
        .fetch_optional(&st.pool)
        .await?;
    match row {
        Some((user_id, hash)) if auth::verify_password(&req.password, &hash) => {
            let token = auth::create_session(&st.pool, &user_id).await?;
            Ok(Json(TokenResponse { token, user_id }))
        }
        _ => Err(AppError::unauthorized("wrong email or password")),
    }
}
