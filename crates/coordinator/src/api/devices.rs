//! Device registry, presence, device management and the queue of work for offline devices.

use super::{is_unique_violation, ok};
use crate::auth::{self, DeviceCtx, UserCtx};
use crate::error::{AppError, AppResult};
use crate::AppState;
use axum::extract::{Path, Query, State};
use axum::Json;
use pocketcloud_proto::*;
use serde::Deserialize;
use sqlx::SqliteConnection;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct DeviceRow {
    id: String,
    name: String,
    platform: String,
    node_id: Option<String>,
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
            .saturating_sub(used.saturating_add(reserved))
            .min(disk_free.saturating_sub(reserved));
        DeviceInfo {
            id: self.id,
            name: self.name,
            platform: self.platform,
            online: st.online(self.last_seen, self.signed_off, now),
            last_seen: self.last_seen,
            node_id: self.node_id,
            quota_bytes: quota,
            used_bytes: used,
            reserved_bytes: reserved,
            free_bytes: free,
        }
    }
}

/// Active (not removed) devices, with the space their files use and reserve.
const DEVICE_SELECT: &str = "
    SELECT d.id, d.name, d.platform, d.node_id, d.quota_bytes, d.disk_free_bytes, d.last_seen, d.signed_off,
      COALESCE((SELECT SUM(size) FROM files f WHERE f.host_device_id = d.id
                AND f.state IN ('available', 'missing', 'deleting')), 0) AS used_bytes,
      COALESCE((SELECT SUM(size) FROM files f WHERE f.host_device_id = d.id
                AND f.state = 'pending'), 0)
      + COALESCE((SELECT SUM(size) FROM relocations r WHERE r.target_device_id = d.id
                AND r.state = 'pending'), 0) AS reserved_bytes
    FROM devices d
    WHERE d.removed_at IS NULL";

pub(crate) async fn device_for_user(st: &AppState, user_id: &str, device_id: &str) -> AppResult<DeviceInfo> {
    let sql = format!("{DEVICE_SELECT} AND d.user_id = ? AND d.id = ?");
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
    let sql = format!("{DEVICE_SELECT} AND d.user_id = ? ORDER BY d.created_at");
    let rows: Vec<DeviceRow> = sqlx::query_as(&sql)
        .bind(&user.user_id)
        .fetch_all(&st.pool)
        .await?;
    let now = now_secs();
    Ok(Json(rows.into_iter().map(|r| r.into_info(&st, now)).collect()))
}

/// How to reach a device over the network: its identity and its latest address.
/// Fails if the device has never reported one.
pub(crate) async fn device_address(
    conn: &mut SqliteConnection,
    device_id: &str,
    device_name: &str,
) -> AppResult<(String, String)> {
    let row: Option<(Option<String>, String)> =
        sqlx::query_as("SELECT node_id, node_addr FROM devices WHERE id = ?")
            .bind(device_id)
            .fetch_optional(&mut *conn)
            .await?;
    match row {
        Some((Some(id), addr)) if !addr.is_empty() => Ok((id, addr)),
        _ => Err(AppError::conflict(format!(
            "'{device_name}' hasn't connected since it was updated; start PocketCloud on it again"
        ))),
    }
}

/// A device's network identity, as sent by the device: 64 lowercase hex characters.
pub(crate) fn check_node_id(node_id: &str) -> AppResult<()> {
    if is_valid_hash(node_id) {
        Ok(())
    } else {
        Err(AppError::bad_request("invalid device network identity"))
    }
}

fn name_taken(name: &str) -> AppError {
    AppError::conflict(format!("you already have a device named '{name}'"))
}

pub(crate) async fn register_device(
    State(st): State<AppState>,
    user: UserCtx,
    Json(req): Json<RegisterDeviceRequest>,
) -> AppResult<Json<RegisterDeviceResponse>> {
    check_new_device(&req)?;
    let mut tx = crate::write_tx(&st.pool).await?;
    let response = insert_device(&mut tx, &user.user_id, &req).await?;
    // From now on the device signs in with its own token, which `device remove`
    // can revoke. The session used to register it is no longer needed.
    if let Some(session) = &user.session_hash {
        sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
            .bind(session)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    tracing::info!(device = %req.name, "device registered");
    Ok(Json(response))
}

/// Check what a new device says about itself.
pub(crate) fn check_new_device(req: &RegisterDeviceRequest) -> AppResult<()> {
    validate_device_name(&req.name).map_err(AppError::bad_request)?;
    check_node_id(&req.node_id)?;
    if req.quota_bytes > i64::MAX as u64 {
        return Err(AppError::bad_request("quota too large"));
    }
    Ok(())
}

/// Add a device to `user_id`'s account, with a new token of its own.
pub(crate) async fn insert_device(
    conn: &mut SqliteConnection,
    user_id: &str,
    req: &RegisterDeviceRequest,
) -> AppResult<RegisterDeviceResponse> {
    let device_id = Uuid::new_v4().to_string();
    let token = auth::new_token();
    let res = sqlx::query(
        "INSERT INTO devices (id, user_id, name, platform, token_hash, endpoint, node_id, quota_bytes, created_at)
         VALUES (?, ?, ?, ?, ?, '', ?, ?, ?)",
    )
    .bind(&device_id)
    .bind(user_id)
    .bind(&req.name)
    .bind(req.platform.trim())
    .bind(auth::hash_token(&token))
    .bind(&req.node_id)
    .bind(req.quota_bytes as i64)
    .bind(now_secs())
    .execute(&mut *conn)
    .await;
    match res {
        Err(e) if is_unique_violation(&e) => {
            let msg = e.to_string();
            if msg.contains("node_id") {
                return Err(AppError::conflict("this device is already part of a cloud"));
            }
            Err(name_taken(&req.name))
        }
        Err(e) => Err(e.into()),
        Ok(_) => Ok(RegisterDeviceResponse {
            device_id,
            device_token: token,
        }),
    }
}

/// Rename a device or change how much storage it lends to the cloud.
pub(crate) async fn update_device(
    State(st): State<AppState>,
    user: UserCtx,
    Path(id): Path<String>,
    Json(req): Json<UpdateDeviceRequest>,
) -> AppResult<Json<DeviceInfo>> {
    let device = device_for_user(&st, &user.user_id, &id).await?;
    let name = req.name.unwrap_or(device.name);
    validate_device_name(&name).map_err(AppError::bad_request)?;
    let quota = req.quota_bytes.unwrap_or(device.quota_bytes);
    if quota > i64::MAX as u64 {
        return Err(AppError::bad_request("quota too large"));
    }
    let res = sqlx::query("UPDATE devices SET name = ?, quota_bytes = ? WHERE id = ? AND removed_at IS NULL")
        .bind(&name)
        .bind(quota as i64)
        .bind(&device.id)
        .execute(&st.pool)
        .await;
    match res {
        Err(e) if is_unique_violation(&e) => return Err(name_taken(&name)),
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    Ok(Json(device_for_user(&st, &user.user_id, &device.id).await?))
}

#[derive(Deserialize)]
pub(crate) struct RemoveDeviceQuery {
    /// The device is gone for good (lost, stolen, broken): remove it even though
    /// it holds files, and mark those files lost.
    #[serde(default)]
    lost: bool,
}

/// Take a device out of the cloud and revoke its access.
pub(crate) async fn remove_device(
    State(st): State<AppState>,
    user: UserCtx,
    Path(id): Path<String>,
    Query(q): Query<RemoveDeviceQuery>,
) -> AppResult<Json<RemoveDeviceResponse>> {
    let mut tx = crate::write_tx(&st.pool).await?;
    let device: Option<(String,)> =
        sqlx::query_as("SELECT name FROM devices WHERE user_id = ? AND id = ? AND removed_at IS NULL")
            .bind(&user.user_id)
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((name,)) = device else {
        return Err(AppError::not_found("device not found"));
    };

    let (count, bytes): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM files
         WHERE host_device_id = ? AND state IN ('available', 'missing', 'pending')",
    )
    .bind(&id)
    .fetch_one(&mut *tx)
    .await?;
    if count > 0 && !q.lost {
        return Err(AppError::conflict(format!(
            "'{name}' still stores {count} file(s) ({}). Move them to another device first \
             (`pocketcloud device remove {name} --move-files-to <device>`), or if '{name}' is gone \
             for good, remove it with --lost",
            human_bytes(bytes.max(0) as u64)
        )));
    }

    let lost = forget_device_files(&mut tx, &id).await?;
    // Revoke: the stored hash can never match a real token again.
    sqlx::query(
        "UPDATE devices SET removed_at = ?, signed_off = 1, token_hash = 'revoked:' || id WHERE id = ?",
    )
    .bind(now_secs())
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    tracing::info!(device = %name, lost, "device removed");
    Ok(Json(RemoveDeviceResponse { lost_files: lost }))
}

/// Detach a departing device from every file and job. Returns how many files became lost.
async fn forget_device_files(conn: &mut SqliteConnection, device_id: &str) -> AppResult<u64> {
    super::relocations::cancel_for_device(conn, device_id, "a device in the move was removed").await?;
    // Its finished files can't be reached any more: keep them listed, marked lost.
    let lost = sqlx::query(
        "UPDATE files SET state = 'lost' WHERE host_device_id = ? AND state IN ('available', 'missing')",
    )
    .bind(device_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    // Unfinished uploads and files already being deleted simply disappear.
    sqlx::query("DELETE FROM tickets WHERE device_id = ? OR file_id IN (SELECT id FROM files WHERE host_device_id = ? AND state IN ('pending', 'deleting'))")
        .bind(device_id)
        .bind(device_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM files WHERE host_device_id = ? AND state IN ('pending', 'deleting')")
        .bind(device_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM pending_ops WHERE device_id = ?")
        .bind(device_id)
        .execute(&mut *conn)
        .await?;
    Ok(lost)
}

pub(crate) async fn heartbeat(
    State(st): State<AppState>,
    device: DeviceCtx,
    Json(req): Json<HeartbeatRequest>,
) -> AppResult<Json<HeartbeatResponse>> {
    check_node_id(&req.node_id)?;
    if req.node_addr.len() > MAX_NODE_ADDR_BYTES {
        return Err(AppError::bad_request("network address description too long"));
    }
    if req.receiving.len() > MAX_RECEIVING {
        return Err(AppError::bad_request("too many files in progress"));
    }
    // A device registered before identities existed adopts one on its first
    // heartbeat; after that, the identity can never change.
    let updated = sqlx::query(
        "UPDATE devices SET node_id = COALESCE(node_id, ?), node_addr = ?, disk_free_bytes = ?,
                last_seen = ?, signed_off = 0
         WHERE id = ? AND (node_id IS NULL OR node_id = ?)",
    )
    .bind(&req.node_id)
    .bind(&req.node_addr)
    .bind(req.disk_free_bytes.min(i64::MAX as u64) as i64)
    .bind(now_secs())
    .bind(&device.device_id)
    .bind(&req.node_id)
    .execute(&st.pool)
    .await;
    match updated {
        Ok(r) if r.rows_affected() == 1 => {}
        Ok(_) => {
            return Err(AppError::conflict(
                "this device's network identity doesn't match the one it joined with. \
                 Remove it from your cloud and register it again",
            ))
        }
        Err(e) if is_unique_violation(&e) => {
            return Err(AppError::conflict(
                "another device already uses this network identity",
            ))
        }
        Err(e) => return Err(e.into()),
    }
    if !req.receiving.is_empty() {
        super::files::touch_transfers(&st.pool, &device.device_id, &req.receiving).await?;
    }
    let rows: Vec<(i64, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, kind, file_id, relocation_id FROM pending_ops WHERE device_id = ? ORDER BY id",
    )
    .bind(&device.device_id)
    .fetch_all(&st.pool)
    .await?;
    let ops = rows
        .into_iter()
        .map(|(id, kind, file_id, relocation_id)| {
            let kind = match kind.as_str() {
                "delete" => OpKind::Delete,
                "fetch" => OpKind::Fetch,
                _ => OpKind::Unknown,
            };
            PendingOp {
                id,
                kind,
                file_id,
                relocation_id,
            }
        })
        .collect();
    let backup = match &st.backups {
        Some(backups) if is_owner(&st, &device.user_id).await? => backups.latest(),
        _ => None,
    };
    let copies = Some(super::copies::revisions(&st.pool, &device.user_id).await?);
    Ok(Json(HeartbeatResponse { ops, backup, copies }))
}

/// Whether `user_id` is the cloud's owner: the first account created. Only
/// the owner's devices hold backups of the coordinator's database (which holds
/// every account's data, as the owner's own machine already does).
pub(crate) async fn is_owner(st: &AppState, user_id: &str) -> AppResult<bool> {
    let owner: Option<(String,)> = sqlx::query_as("SELECT id FROM users ORDER BY created_at, rowid LIMIT 1")
        .fetch_optional(&st.pool)
        .await?;
    Ok(owner.is_some_and(|(id,)| id == user_id))
}

/// The latest backup of the coordinator's database, for a device of the owner.
pub(crate) async fn get_backup(
    State(st): State<AppState>,
    device: DeviceCtx,
) -> AppResult<axum::response::Response> {
    use axum::response::IntoResponse;
    if !is_owner(&st, &device.user_id).await? {
        return Err(AppError::forbidden("only the cloud owner's devices keep backups"));
    }
    let Some(backups) = &st.backups else {
        return Err(AppError::not_found("this coordinator doesn't make backups"));
    };
    let Some(info) = backups.latest() else {
        return Err(AppError::not_found("no backup has been taken yet"));
    };
    let bytes = tokio::fs::read(backups.latest_path())
        .await
        .map_err(|e| AppError::from(anyhow::anyhow!("reading the backup: {e}")))?;
    // A new snapshot may have replaced the file since `info` was read; say which this is.
    let blake3 = blake3::hash(&bytes).to_hex().to_string();
    let created_at = if blake3 == info.blake3 { info.created_at } else { 0 };
    Ok((
        [
            (
                axum::http::header::CONTENT_TYPE,
                "application/octet-stream".to_string(),
            ),
            (axum::http::HeaderName::from_static("x-blake3"), blake3),
            (
                axum::http::HeaderName::from_static("x-created-at"),
                created_at.to_string(),
            ),
        ],
        bytes,
    )
        .into_response())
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
            // The bytes are gone from this device; if the file was deleted, forget it entirely.
            sqlx::query("DELETE FROM files WHERE id = ? AND host_device_id = ? AND state = 'deleting'")
                .bind(&file_id)
                .bind(&device.device_id)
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
