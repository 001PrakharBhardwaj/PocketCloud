//! Accounts and sign-in sessions: sign up, sign in and out, list and revoke
//! sessions, change password. Failed attempts are rate-limited.

use super::{is_unique_violation, ok};
use crate::auth::{self, UserCtx};
use crate::error::{AppError, AppResult};
use crate::limits::human_wait;
use crate::AppState;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use pocketcloud_proto::*;
use std::net::SocketAddr;
use std::time::Duration;
use uuid::Uuid;

fn too_many(wait: Duration, what: &str) -> AppError {
    AppError::new(
        StatusCode::TOO_MANY_REQUESTS,
        format!("{what}. Try again in {}", human_wait(wait)),
    )
}

pub(crate) async fn signup(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<AuthRequest>,
) -> AppResult<Json<TokenResponse>> {
    let email = req.email.trim().to_lowercase();
    if !email.contains('@') || email.len() > 254 {
        return Err(AppError::bad_request("enter a valid email address"));
    }
    validate_password(&req.password).map_err(AppError::bad_request)?;
    st.limiter
        .attempt(&[(format!("signup-ip:{}", peer.ip()), st.settings.max_signups_per_ip)])
        .map_err(|wait| too_many(wait, "too many new accounts from this network"))?;
    let hash = auth::hash_password(&req.password).await?;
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
    let token = auth::create_session(&st.pool, &user_id, &auth::client_label(&headers)).await?;
    Ok(Json(TokenResponse { token, user_id }))
}

pub(crate) async fn login(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<AuthRequest>,
) -> AppResult<Json<TokenResponse>> {
    let email = req.email.trim().to_lowercase();
    let account_key = format!("login:{email}");
    // Counted before checking, so parallel guesses can't exceed the limit.
    let attempt = st
        .limiter
        .attempt(&[
            (account_key.clone(), st.settings.max_failures_per_account),
            (format!("login-ip:{}", peer.ip()), st.settings.max_failures_per_ip),
        ])
        .map_err(|wait| too_many(wait, "too many failed sign-in attempts"))?;
    let row: Option<(String, String)> = sqlx::query_as("SELECT id, password_hash FROM users WHERE email = ?")
        .bind(&email)
        .fetch_optional(&st.pool)
        .await?;
    let (user_id, hash) = match row {
        Some((id, hash)) => (Some(id), Some(hash)),
        None => (None, None),
    };
    // Unknown emails take as long as wrong passwords.
    let valid = auth::verify_password(&req.password, hash).await;
    match user_id {
        Some(user_id) if valid => {
            st.limiter.succeeded(attempt);
            st.limiter.reset(&account_key);
            let token = auth::create_session(&st.pool, &user_id, &auth::client_label(&headers)).await?;
            Ok(Json(TokenResponse { token, user_id }))
        }
        _ => Err(AppError::unauthorized("wrong email or password")),
    }
}

/// End the sign-in session making the request.
pub(crate) async fn logout(State(st): State<AppState>, user: UserCtx) -> AppResult<Json<OkResponse>> {
    let Some(hash) = user.session_hash else {
        return Err(AppError::bad_request(
            "this request used a device's own credentials, which can't be signed out. \
             To take a device out of your cloud, use `pocketcloud device remove`",
        ));
    };
    sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
        .bind(&hash)
        .execute(&st.pool)
        .await?;
    Ok(ok())
}

pub(crate) async fn list_sessions(
    State(st): State<AppState>,
    user: UserCtx,
) -> AppResult<Json<Vec<SessionInfo>>> {
    let cutoff = now_secs() - st.settings.session_idle_secs;
    let rows: Vec<(String, String, String, i64, i64)> = sqlx::query_as(
        "SELECT id, token_hash, client, created_at, last_used_at FROM sessions
         WHERE user_id = ? AND last_used_at >= ? ORDER BY created_at, id",
    )
    .bind(&user.user_id)
    .bind(cutoff)
    .fetch_all(&st.pool)
    .await?;
    Ok(Json(
        rows.into_iter()
            .map(|(id, hash, client, created_at, last_used_at)| SessionInfo {
                id,
                client,
                created_at,
                last_used_at,
                current: user.session_hash.as_deref() == Some(hash.as_str()),
            })
            .collect(),
    ))
}

pub(crate) async fn revoke_session(
    State(st): State<AppState>,
    user: UserCtx,
    Path(id): Path<String>,
) -> AppResult<Json<OkResponse>> {
    let gone = sqlx::query("DELETE FROM sessions WHERE id = ? AND user_id = ?")
        .bind(&id)
        .bind(&user.user_id)
        .execute(&st.pool)
        .await?
        .rows_affected();
    if gone == 0 {
        return Err(AppError::not_found("no such sign-in session"));
    }
    Ok(ok())
}

/// Change the password. Every other sign-in session is signed out; devices
/// keep their own credentials and stay connected.
pub(crate) async fn change_password(
    State(st): State<AppState>,
    user: UserCtx,
    Json(req): Json<ChangePasswordRequest>,
) -> AppResult<Json<ChangePasswordResponse>> {
    validate_password(&req.new_password).map_err(AppError::bad_request)?;
    let attempt = st
        .limiter
        .attempt(&[(
            format!("password:{}", user.user_id),
            st.settings.max_failures_per_account,
        )])
        .map_err(|wait| too_many(wait, "too many wrong passwords"))?;
    let hash: Option<(String,)> = sqlx::query_as("SELECT password_hash FROM users WHERE id = ?")
        .bind(&user.user_id)
        .fetch_optional(&st.pool)
        .await?;
    if !auth::verify_password(&req.current_password, hash.map(|(h,)| h)).await {
        return Err(AppError::forbidden("your current password is wrong"));
    }
    st.limiter.succeeded(attempt);
    let new_hash = auth::hash_password(&req.new_password).await?;

    let mut tx = crate::write_tx(&st.pool).await?;
    sqlx::query("UPDATE users SET password_hash = ? WHERE id = ?")
        .bind(&new_hash)
        .bind(&user.user_id)
        .execute(&mut *tx)
        .await?;
    let signed_out = sqlx::query("DELETE FROM sessions WHERE user_id = ? AND token_hash != ?")
        .bind(&user.user_id)
        .bind(user.session_hash.as_deref().unwrap_or(""))
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    tracing::info!(user_id = %user.user_id, signed_out, "password changed");
    Ok(Json(ChangePasswordResponse {
        signed_out_sessions: signed_out,
    }))
}
