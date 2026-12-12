//! Device registry, presence and the queue of work for offline devices.

use super::{is_unique_violation, ok};
use crate::auth::{self, DeviceCtx, UserCtx};
use crate::error::{AppError, AppResult};
use crate::AppState;
use axum::extract::State;
use axum::Json;
use pocketcloud_proto::*;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct DeviceRow {
    id: String,
    name: String,
    platform: String,
    endpoint: String,
    quota_bytes: i64,
    disk_free_bytes: i64,
    last_seen: i64,
    signed_off: i64,
    used_bytes: i64,
    reserved_bytes: i64,
}

impl DeviceRow {
    fn into_info(self, st: &AppState, now: i64) -> DeviceInfo {
        let quota = self.quota_bytes.max(0) as u64;
        let used = self.used_bytes.max(0) as u64;
        let reserved = self.reserved_bytes.max(0) as u64;
        let disk_free = self.disk_free_bytes.max(0) as u64;
        // Respect both the user's quota and what the disk really has left.
        let free = quota
            .saturating_sub(used + reserved)
            .min(disk_free.saturating_sub(reserved));
        DeviceInfo {
            id: self.id,
            name: self.name,
            platform: self.platform,
            online: st.online(self.last_seen, self.signed_off, now),
            last_seen: self.last_seen,
            endpoint: self.endpoint,
            quota_bytes: quota,
            used_bytes: used,
            reserved_bytes: reserved,
            free_bytes: free,
        }
    }
}

const DEVICE_SELECT: &str = "
    SELECT d.id, d.name, d.platform, d.endpoint, d.quota_bytes, d.disk_free_bytes, d.last_seen, d.signed_off,
      COALESCE((SELECT SUM(size) FROM files f WHERE f.host_device_id = d.id
                AND f.state IN ('available', 'deleting')), 0) AS used_bytes,
      COALESCE((SELECT SUM(size) FROM files f WHERE f.host_device_id = d.id
                AND f.state = 'pending'), 0) AS reserved_bytes
    FROM devices d";

pub(crate) async fn device_for_user(st: &AppState, user_id: &str, device_id: &str) -> AppResult<DeviceInfo> {
    let sql = format!("{DEVICE_SELECT} WHERE d.user_id = ? AND d.id = ?");
    let row: Option<DeviceRow> = sqlx::query_as(&sql)
        .bind(user_id)
        .bind(device_id)
        .fetch_optional(&st.pool)
        .await?;
    row.map(|r| r.into_info(st, now_secs()))
        .ok_or_else(|| AppError::not_found("device not found"))
}

pub(crate) async fn list_devices(
    State(st): State<AppState>,
    user: UserCtx,
) -> AppResult<Json<Vec<DeviceInfo>>> {
    let sql = format!("{DEVICE_SELECT} WHERE d.user_id = ? ORDER BY d.created_at");
    let rows: Vec<DeviceRow> = sqlx::query_as(&sql)
        .bind(&user.user_id)
        .fetch_all(&st.pool)
        .await?;
    let now = now_secs();
    Ok(Json(rows.into_iter().map(|r| r.into_info(&st, now)).collect()))
}

pub(crate) async fn register_device(
    State(st): State<AppState>,
    user: UserCtx,
    Json(req): Json<RegisterDeviceRequest>,
) -> AppResult<Json<RegisterDeviceResponse>> {
    let name = req.name.trim();
    if name.is_empty() || name.len() > 64 {
        return Err(AppError::bad_request("device name must be 1-64 characters"));
    }
    if !(req.endpoint.starts_with("http://") || req.endpoint.starts_with("https://")) {
        return Err(AppError::bad_request("endpoint must be an http(s) URL"));
    }
    let device_id = Uuid::new_v4().to_string();
    let token = auth::new_token();
    let res = sqlx::query(
        "INSERT INTO devices (id, user_id, name, platform, token_hash, endpoint, quota_bytes, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&device_id)
    .bind(&user.user_id)
    .bind(name)
    .bind(req.platform.trim())
    .bind(auth::hash_token(&token))
    .bind(&req.endpoint)
    .bind(req.quota_bytes.min(i64::MAX as u64) as i64)
    .bind(now_secs())
    .execute(&st.pool)
    .await;
    match res {
        Err(e) if is_unique_violation(&e) => Err(AppError::conflict(format!(
            "you already have a device named '{name}'"
        ))),
        Err(e) => Err(e.into()),
        Ok(_) => {
            tracing::info!(device = name, "device registered");
            Ok(Json(RegisterDeviceResponse {
                device_id,
                device_token: token,
            }))
        }
    }
}

pub(crate) async fn heartbeat(
    State(st): State<AppState>,
    device: DeviceCtx,
    Json(req): Json<HeartbeatRequest>,
) -> AppResult<Json<HeartbeatResponse>> {
    sqlx::query(
        "UPDATE devices SET endpoint = ?, disk_free_bytes = ?, last_seen = ?, signed_off = 0 WHERE id = ?",
    )
    .bind(&req.endpoint)
    .bind(req.disk_free_bytes.min(i64::MAX as u64) as i64)
    .bind(now_secs())
    .bind(&device.device_id)
    .execute(&st.pool)
    .await?;
    let rows: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT id, kind, file_id FROM pending_ops WHERE device_id = ? ORDER BY id")
            .bind(&device.device_id)
            .fetch_all(&st.pool)
            .await?;
    let ops = rows
        .into_iter()
        .filter_map(|(id, kind, file_id)| match kind.as_str() {
            "delete" => Some(PendingOp {
                id,
                kind: OpKind::Delete,
                file_id,
            }),
            _ => None,
        })
        .collect();
    Ok(Json(HeartbeatResponse { ops }))
}

pub(crate) async fn go_offline(State(st): State<AppState>, device: DeviceCtx) -> AppResult<Json<OkResponse>> {
    sqlx::query("UPDATE devices SET signed_off = 1, last_seen = ? WHERE id = ?")
        .bind(now_secs())
        .bind(&device.device_id)
        .execute(&st.pool)
        .await?;
    Ok(ok())
}

pub(crate) async fn ack_ops(
    State(st): State<AppState>,
    device: DeviceCtx,
    Json(req): Json<AckOpsRequest>,
) -> AppResult<Json<OkResponse>> {
    let mut tx = crate::write_tx(&st.pool).await?;
    for op_id in req.op_ids {
        let op: Option<(String, String)> =
            sqlx::query_as("SELECT kind, file_id FROM pending_ops WHERE id = ? AND device_id = ?")
                .bind(op_id)
                .bind(&device.device_id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((kind, file_id)) = op else { continue };
        if kind == "delete" {
            // The bytes are gone from the device; now forget the file entirely.
            sqlx::query("DELETE FROM files WHERE id = ? AND state = 'deleting'")
                .bind(&file_id)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("DELETE FROM pending_ops WHERE id = ?")
            .bind(op_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(ok())
}
