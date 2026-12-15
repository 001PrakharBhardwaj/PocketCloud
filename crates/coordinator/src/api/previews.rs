//! Preview tickets. Previews (small pictures of stored photos) are made and
//! kept by the storage device that holds the photo, and travel directly
//! between devices like files do. The coordinator only says who may fetch them.

use super::devices::{check_node_id, device_address, device_for_user};
use crate::auth::{self, DeviceCtx, UserCtx};
use crate::error::{AppError, AppResult};
use crate::AppState;
use axum::extract::{Path, State};
use axum::Json;
use pocketcloud_proto::*;

/// How long a preview ticket works.
pub const PREVIEW_TICKET_SECS: i64 = 30 * 60;

/// Permission for one device (by network identity) to fetch the previews of
/// the files on one of the user's storage devices.
pub(crate) async fn create_preview_ticket(
    State(st): State<AppState>,
    user: UserCtx,
    Path(device_id): Path<String>,
    Json(req): Json<CreatePreviewTicketRequest>,
) -> AppResult<Json<PreviewTicket>> {
    check_node_id(&req.client_node_id)?;
    let device = device_for_user(&st, &user.user_id, &device_id).await?;
    if !device.online {
        return Err(AppError::conflict(format!("'{}' is offline", device.name)));
    }
    let (node_id, node_addr) = {
        let mut conn = st.pool.acquire().await?;
        device_address(&mut conn, &device.id, &device.name).await?
    };
    let ticket = auth::new_token();
    sqlx::query(
        "INSERT INTO preview_tickets (token_hash, device_id, peer_node_id, expires_at) VALUES (?, ?, ?, ?)",
    )
    .bind(auth::hash_token(&ticket))
    .bind(&device.id)
    .bind(&req.client_node_id)
    .bind(now_secs() + PREVIEW_TICKET_SECS)
    .execute(&st.pool)
    .await?;
    Ok(Json(PreviewTicket {
        device_id: device.id,
        ticket,
        node_id,
        node_addr,
        expires_in: PREVIEW_TICKET_SECS as u64,
    }))
}

/// A storage device checks that a preview ticket is genuine, meant for it and
/// presented by the device it was issued to.
pub(crate) async fn redeem_preview_ticket(
    State(st): State<AppState>,
    device: DeviceCtx,
    Json(req): Json<RedeemPreviewTicketRequest>,
) -> AppResult<Json<RedeemPreviewTicketResponse>> {
    let now = now_secs();
    let row: Option<(i64,)> = sqlx::query_as(
        "SELECT expires_at FROM preview_tickets
         WHERE token_hash = ? AND device_id = ? AND peer_node_id = ? AND expires_at > ?",
    )
    .bind(auth::hash_token(&req.ticket))
    .bind(&device.device_id)
    .bind(&req.peer_node_id)
    .bind(now)
    .fetch_optional(&st.pool)
    .await?;
    let Some((expires_at,)) = row else {
        return Err(AppError::forbidden("preview ticket is invalid or expired"));
    };
    Ok(Json(RedeemPreviewTicketResponse {
        expires_in: (expires_at - now).max(0) as u64,
    }))
}
