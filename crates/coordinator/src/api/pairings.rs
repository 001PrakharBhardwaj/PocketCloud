//! Invitations: adding a device without typing the cloud address or a password.
//!
//! A signed-in device asks for a code (`POST /api/pairings`) and shows it, with
//! the cloud address, as a link and a QR code. The new device presents the
//! code with its name and identity (`POST /api/pairings/redeem`) and joins the
//! account the code is from. A code works once, for [`PAIRING_SECS`], and only
//! its hash is stored. Redeeming is rate-limited per source like signing in.

use super::accounts::too_many;
use super::devices::{check_new_device, insert_device};
use crate::auth::{self, Source, UserCtx};
use crate::error::{AppError, AppResult};
use crate::AppState;
use axum::extract::State;
use axum::Json;
use pocketcloud_proto::*;

/// At most this many unused invitations per account at once.
const MAX_OPEN_PAIRINGS: i64 = 10;

pub(crate) async fn create_pairing(
    State(st): State<AppState>,
    user: UserCtx,
) -> AppResult<Json<PairingCode>> {
    let now = now_secs();
    let mut tx = crate::write_tx(&st.pool).await?;
    sqlx::query("DELETE FROM pairings WHERE expires_at <= ?")
        .bind(now)
        .execute(&mut *tx)
        .await?;
    let (open,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM pairings WHERE user_id = ?")
        .bind(&user.user_id)
        .fetch_one(&mut *tx)
        .await?;
    if open >= MAX_OPEN_PAIRINGS {
        return Err(AppError::conflict(format!(
            "there are already {open} unused invitations; use one, or wait a few minutes for them to expire"
        )));
    }
    let code = auth::new_token();
    sqlx::query("INSERT INTO pairings (code_hash, user_id, expires_at) VALUES (?, ?, ?)")
        .bind(auth::hash_token(&code))
        .bind(&user.user_id)
        .bind(now + PAIRING_SECS as i64)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(PairingCode {
        code,
        expires_in: PAIRING_SECS,
    }))
}

pub(crate) async fn redeem_pairing(
    State(st): State<AppState>,
    Source(source): Source,
    Json(req): Json<PairRequest>,
) -> AppResult<Json<RegisterDeviceResponse>> {
    let device = RegisterDeviceRequest {
        name: req.name,
        platform: req.platform,
        quota_bytes: req.quota_bytes,
        node_id: req.node_id,
    };
    check_new_device(&device)?;
    // Counted before checking, so parallel guesses can't exceed the limit.
    let attempt = st
        .limiter
        .attempt(&[(format!("pair-from:{source}"), st.settings.max_failures_per_ip)])
        .map_err(|wait| too_many(wait, "too many attempts to join with an invitation"))?;
    let mut tx = crate::write_tx(&st.pool).await?;
    let code_hash = auth::hash_token(req.code.trim());
    let owner: Option<(String,)> =
        sqlx::query_as("SELECT user_id FROM pairings WHERE code_hash = ? AND expires_at > ?")
            .bind(&code_hash)
            .bind(now_secs())
            .fetch_optional(&mut *tx)
            .await?;
    let Some((user_id,)) = owner else {
        return Err(AppError::forbidden(
            "this invitation doesn't work: it was already used, or it expired (they last 10 \
             minutes). Make a new one on a device that's signed in",
        ));
    };
    st.limiter.succeeded(attempt);
    // If the device can't join (say, its name is taken), the invitation
    // stays usable: nothing here is committed.
    let response = insert_device(&mut tx, &user_id, &device).await?;
    sqlx::query("DELETE FROM pairings WHERE code_hash = ?")
        .bind(&code_hash)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    tracing::info!(device = %device.name, "device joined with an invitation");
    Ok(Json(response))
}
