//! The file index, transfers between devices and housekeeping.

use super::devices::device_for_user;
use super::ok;
use crate::auth::{self, DeviceCtx, UserCtx};
use crate::error::{AppError, AppResult};
use crate::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use pocketcloud_proto::*;
use sqlx::SqlitePool;
use uuid::Uuid;

const UPLOAD_TICKET_SECS: i64 = 3600;
const DOWNLOAD_TICKET_SECS: i64 = 600;

#[derive(sqlx::FromRow)]
struct FileRow {
    id: String,
    name: String,
    size: i64,
    blake3: String,
    state: String,
    host_device_id: String,
    host_device_name: String,
    host_last_seen: i64,
    host_signed_off: i64,
    created_at: i64,
}

impl FileRow {
    fn into_info(self, st: &AppState, now: i64) -> FileInfo {
        let state = FileState::parse(&self.state).unwrap_or(FileState::Pending);
        let host_online = st.online(self.host_last_seen, self.host_signed_off, now);
        FileInfo {
            id: self.id,
            name: self.name,
            size: self.size.max(0) as u64,
            blake3: self.blake3,
            state,
            host_device_id: self.host_device_id,
            host_device_name: self.host_device_name,
            host_online,
            host_last_seen: self.host_last_seen,
            available: state == FileState::Available && host_online,
            created_at: self.created_at,
        }
    }
}

const FILE_SELECT: &str = "
    SELECT f.id, f.name, f.size, f.blake3, f.state, f.host_device_id, f.created_at,
           d.name AS host_device_name, d.last_seen AS host_last_seen, d.signed_off AS host_signed_off
    FROM files f JOIN devices d ON d.id = f.host_device_id";

pub(crate) async fn file_for_user(st: &AppState, user_id: &str, file_id: &str) -> AppResult<FileInfo> {
    let sql = format!("{FILE_SELECT} WHERE f.user_id = ? AND f.id = ?");
    let row: Option<FileRow> = sqlx::query_as(&sql)
        .bind(user_id)
        .bind(file_id)
        .fetch_optional(&st.pool)
        .await?;
    row.map(|r| r.into_info(st, now_secs()))
        .ok_or_else(|| AppError::not_found("file not found"))
}

/// The unified library: every file on every device, online or not.
pub(crate) async fn list_files(State(st): State<AppState>, user: UserCtx) -> AppResult<Json<Vec<FileInfo>>> {
    let sql = format!(
        "{FILE_SELECT} WHERE f.user_id = ? AND f.state != 'deleting' ORDER BY f.created_at DESC, f.name"
    );
    let rows: Vec<FileRow> = sqlx::query_as(&sql)
        .bind(&user.user_id)
        .fetch_all(&st.pool)
        .await?;
    let now = now_secs();
    Ok(Json(rows.into_iter().map(|r| r.into_info(&st, now)).collect()))
}

pub(crate) async fn issue_ticket(
    pool: &SqlitePool,
    file_id: &str,
    device_id: &str,
    kind: TicketKind,
    ttl: i64,
) -> anyhow::Result<String> {
    let ticket = auth::new_token();
    sqlx::query(
        "INSERT INTO tickets (token_hash, file_id, device_id, kind, expires_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(auth::hash_token(&ticket))
    .bind(file_id)
    .bind(device_id)
    .bind(kind.as_str())
    .bind(now_secs() + ttl)
    .execute(pool)
    .await?;
    Ok(ticket)
}

/// Step 1 of an upload: check the chosen device, reserve space, issue a ticket.
pub(crate) async fn create_upload(
    State(st): State<AppState>,
    user: UserCtx,
    Json(req): Json<CreateUploadRequest>,
) -> AppResult<Json<TransferTicket>> {
    let name = req.name.trim();
    if name.is_empty() || name.len() > 255 || name.contains(['/', '\\']) {
        return Err(AppError::bad_request(
            "file name must be 1-255 characters without slashes",
        ));
    }
    if !is_valid_hash(&req.blake3) {
        return Err(AppError::bad_request(
            "blake3 must be 64 lowercase hex characters",
        ));
    }
    if req.size > i64::MAX as u64 {
        return Err(AppError::bad_request("file too large"));
    }
    let device = device_for_user(&st, &user.user_id, &req.target_device_id).await?;
    if !device.online {
        return Err(AppError::conflict(format!(
            "'{}' is offline, so it can't receive files right now",
            device.name
        )));
    }
    if req.size > device.free_bytes {
        return Err(AppError::new(
            StatusCode::INSUFFICIENT_STORAGE,
            format!(
                "not enough space on '{}': the file needs {}, but only {} is free for PocketCloud",
                device.name,
                human_bytes(req.size),
                human_bytes(device.free_bytes)
            ),
        ));
    }
    let file_id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO files (id, user_id, name, size, blake3, host_device_id, state, created_at)
         VALUES (?, ?, ?, ?, ?, ?, 'pending', ?)",
    )
    .bind(&file_id)
    .bind(&user.user_id)
    .bind(name)
    .bind(req.size as i64)
    .bind(&req.blake3)
    .bind(&device.id)
    .bind(now_secs())
    .execute(&st.pool)
    .await?;
    let ticket = issue_ticket(
        &st.pool,
        &file_id,
        &device.id,
        TicketKind::Upload,
        UPLOAD_TICKET_SECS,
    )
    .await?;
    tracing::info!(file = name, device = %device.name, size = req.size, "upload reserved");
    Ok(Json(TransferTicket {
        file_id,
        ticket,
        endpoint: device.endpoint,
        device_name: device.name,
    }))
}

/// Step 3 of an upload: the storage device confirms it holds the verified bytes.
pub(crate) async fn commit_file(
    State(st): State<AppState>,
    device: DeviceCtx,
    Path(file_id): Path<String>,
    Json(req): Json<CommitRequest>,
) -> AppResult<Json<OkResponse>> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT blake3, state FROM files WHERE id = ? AND host_device_id = ?")
            .bind(&file_id)
            .bind(&device.device_id)
            .fetch_optional(&st.pool)
            .await?;
    let Some((expected, state)) = row else {
        return Err(AppError::not_found("no such upload for this device"));
    };
    if state != "pending" {
        return Err(AppError::conflict("this upload is no longer pending"));
    }
    if expected != req.blake3 {
        return Err(AppError::bad_request("content hash does not match the upload"));
    }
    sqlx::query("UPDATE files SET state = 'available' WHERE id = ?")
        .bind(&file_id)
        .execute(&st.pool)
        .await?;
    sqlx::query("DELETE FROM tickets WHERE file_id = ? AND kind = 'upload'")
        .bind(&file_id)
        .execute(&st.pool)
        .await?;
    Ok(ok())
}

pub(crate) async fn create_download(
    State(st): State<AppState>,
    user: UserCtx,
    Path(file_id): Path<String>,
) -> AppResult<Json<TransferTicket>> {
    let file = file_for_user(&st, &user.user_id, &file_id).await?;
    if file.state != FileState::Available {
        return Err(AppError::conflict("this file has not finished uploading"));
    }
    if !file.host_online {
        return Err(AppError::conflict(format!(
            "'{}' is stored on '{}', which is offline (last seen {})",
            file.name,
            file.host_device_name,
            human_ago(file.host_last_seen, now_secs())
        )));
    }
    let device = device_for_user(&st, &user.user_id, &file.host_device_id).await?;
    let ticket = issue_ticket(
        &st.pool,
        &file.id,
        &device.id,
        TicketKind::Download,
        DOWNLOAD_TICKET_SECS,
    )
    .await?;
    Ok(Json(TransferTicket {
        file_id: file.id,
        ticket,
        endpoint: device.endpoint,
        device_name: device.name,
    }))
}

/// Deleting works even when the storage device is offline: the file disappears
/// from the library now, and the device removes the bytes when it reconnects.
pub(crate) async fn delete_file(
    State(st): State<AppState>,
    user: UserCtx,
    Path(file_id): Path<String>,
) -> AppResult<Json<OkResponse>> {
    let file = file_for_user(&st, &user.user_id, &file_id).await?;
    if file.state == FileState::Deleting {
        return Ok(ok());
    }
    let mut tx = st.pool.begin().await?;
    sqlx::query("UPDATE files SET state = 'deleting' WHERE id = ?")
        .bind(&file.id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM tickets WHERE file_id = ?")
        .bind(&file.id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO pending_ops (device_id, kind, file_id, created_at) VALUES (?, 'delete', ?, ?)")
        .bind(&file.host_device_id)
        .bind(&file.id)
        .bind(now_secs())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(ok())
}

/// A storage device checks that a ticket presented to it is genuine and meant for it.
pub(crate) async fn redeem_ticket(
    State(st): State<AppState>,
    device: DeviceCtx,
    Json(req): Json<RedeemTicketRequest>,
) -> AppResult<Json<RedeemTicketResponse>> {
    let row: Option<(String, String, i64, String, String)> = sqlx::query_as(
        "SELECT t.file_id, t.kind, f.size, f.blake3, f.state
         FROM tickets t JOIN files f ON f.id = t.file_id
         WHERE t.token_hash = ? AND t.device_id = ? AND t.expires_at > ?",
    )
    .bind(auth::hash_token(&req.ticket))
    .bind(&device.device_id)
    .bind(now_secs())
    .fetch_optional(&st.pool)
    .await?;
    let Some((file_id, kind, size, blake3, state)) = row else {
        return Err(AppError::forbidden("ticket is invalid or expired"));
    };
    let kind = match (kind.as_str(), state.as_str()) {
        ("upload", "pending") => TicketKind::Upload,
        ("download", "available") => TicketKind::Download,
        _ => return Err(AppError::forbidden("ticket no longer applies to this file")),
    };
    Ok(Json(RedeemTicketResponse {
        file_id,
        kind,
        size: size.max(0) as u64,
        blake3,
    }))
}

/// Periodic housekeeping: drop expired tickets and abandoned uploads.
pub async fn janitor(st: AppState) {
    let pool = st.pool.clone();
    const ABANDON_AFTER_SECS: i64 = 2 * UPLOAD_TICKET_SECS;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        let now = now_secs();
        let result: anyhow::Result<()> = async {
            sqlx::query("DELETE FROM tickets WHERE expires_at <= ?").bind(now).execute(&pool).await?;
            let stale: Vec<(String, String)> =
                sqlx::query_as("SELECT id, host_device_id FROM files WHERE state = 'pending' AND created_at < ?")
                    .bind(now - ABANDON_AFTER_SECS)
                    .fetch_all(&pool)
                    .await?;
            for (file_id, device_id) in stale {
                // Mark as deleting so the device cleans up any partial bytes.
                sqlx::query("UPDATE files SET state = 'deleting' WHERE id = ?").bind(&file_id).execute(&pool).await?;
                sqlx::query("INSERT INTO pending_ops (device_id, kind, file_id, created_at) VALUES (?, 'delete', ?, ?)")
                    .bind(&device_id)
                    .bind(&file_id)
                    .bind(now)
                    .execute(&pool)
                    .await?;
                tracing::info!(file_id, "abandoned upload cleaned up");
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            tracing::warn!("janitor failed: {e:#}");
        }
    }
}
