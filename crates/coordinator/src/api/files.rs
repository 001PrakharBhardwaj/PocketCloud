//! The file index, transfers between devices and housekeeping.

use super::devices::{check_node_id, device_address, device_for_user};
use super::folders::{check_folder, ensure_name_free};
use super::{is_unique_violation, ok};
use crate::auth::{self, DeviceCtx, UserCtx};
use crate::error::{AppError, AppResult};
use crate::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use pocketcloud_proto::*;
use sqlx::{SqliteConnection, SqlitePool};
use uuid::Uuid;

const UPLOAD_TICKET_SECS: i64 = 3600;
const DOWNLOAD_TICKET_SECS: i64 = 600;

#[derive(sqlx::FromRow)]
pub(crate) struct FileRow {
    id: String,
    name: String,
    size: i64,
    blake3: String,
    state: String,
    folder_id: String,
    host_device_id: String,
    host_device_name: String,
    host_last_seen: i64,
    host_signed_off: i64,
    moving_to: Option<String>,
    created_at: i64,
}

impl FileRow {
    pub(crate) fn into_info(self, st: &AppState, now: i64) -> FileInfo {
        let state = FileState::parse(&self.state).unwrap_or(FileState::Pending);
        let host_online = st.online(self.host_last_seen, self.host_signed_off, now);
        FileInfo {
            id: self.id,
            name: self.name,
            size: self.size.max(0) as u64,
            blake3: self.blake3,
            state,
            folder_id: self.folder_id,
            host_device_id: self.host_device_id,
            host_device_name: self.host_device_name,
            host_online,
            host_last_seen: self.host_last_seen,
            available: state == FileState::Available && host_online,
            moving_to: self.moving_to,
            created_at: self.created_at,
        }
    }
}

pub(crate) const FILE_SELECT: &str = "
    SELECT f.id, f.name, f.size, f.blake3, f.state, f.folder_id, f.host_device_id, f.created_at,
           d.name AS host_device_name, d.last_seen AS host_last_seen, d.signed_off AS host_signed_off,
           t.name AS moving_to
    FROM files f
    JOIN devices d ON d.id = f.host_device_id
    LEFT JOIN relocations r ON r.file_id = f.id AND r.state = 'pending'
    LEFT JOIN devices t ON t.id = r.target_device_id";

/// A file the user can see (deleted files are gone from their point of view).
pub(crate) async fn file_for_user(st: &AppState, user_id: &str, file_id: &str) -> AppResult<FileInfo> {
    let sql = format!("{FILE_SELECT} WHERE f.user_id = ? AND f.id = ? AND f.state != 'deleting'");
    let row: Option<FileRow> = sqlx::query_as(&sql)
        .bind(user_id)
        .bind(file_id)
        .fetch_optional(&st.pool)
        .await?;
    row.map(|r| r.into_info(st, now_secs()))
        .ok_or_else(|| AppError::not_found("file not found"))
}

/// Every file the user can see, on every device, online or not.
pub(crate) async fn all_files(st: &AppState, user_id: &str) -> AppResult<Vec<FileInfo>> {
    let mut conn = st.pool.acquire().await?;
    all_files_in(&mut conn, st, user_id).await
}

/// [`all_files`], read on `conn` (in a transaction, for a consistent view).
pub(crate) async fn all_files_in(
    conn: &mut SqliteConnection,
    st: &AppState,
    user_id: &str,
) -> AppResult<Vec<FileInfo>> {
    let sql = format!("{FILE_SELECT} WHERE f.user_id = ? AND f.state != 'deleting' ORDER BY f.name, f.id");
    let rows: Vec<FileRow> = sqlx::query_as(&sql).bind(user_id).fetch_all(&mut *conn).await?;
    let now = now_secs();
    Ok(rows.into_iter().map(|r| r.into_info(st, now)).collect())
}

pub(crate) async fn get_file(
    State(st): State<AppState>,
    user: UserCtx,
    Path(file_id): Path<String>,
) -> AppResult<Json<FileInfo>> {
    Ok(Json(file_for_user(&st, &user.user_id, &file_id).await?))
}

pub(crate) async fn list_files(State(st): State<AppState>, user: UserCtx) -> AppResult<Json<Vec<FileInfo>>> {
    Ok(Json(all_files(&st, &user.user_id).await?))
}

/// Permission for the device with network identity `peer_node_id` to send
/// (`Upload`) or fetch (`Download`) one file to or from the storage device `device_id`.
pub(crate) async fn issue_ticket(
    pool: &SqlitePool,
    file_id: &str,
    device_id: &str,
    peer_node_id: &str,
    kind: TicketKind,
    ttl: i64,
) -> anyhow::Result<String> {
    let ticket = auth::new_token();
    sqlx::query(
        "INSERT INTO tickets (token_hash, file_id, device_id, peer_node_id, kind, expires_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(auth::hash_token(&ticket))
    .bind(file_id)
    .bind(device_id)
    .bind(peer_node_id)
    .bind(kind.as_str())
    .bind(now_secs() + ttl)
    .execute(pool)
    .await?;
    Ok(ticket)
}

/// Step 1 of an upload: check the chosen device and folder, reserve space, issue a ticket.
///
/// Asking again for the same file (same name, folder, size, content and device)
/// while an earlier upload of it is unfinished continues that upload: the
/// device keeps the bytes it already has, and the client sends the rest.
pub(crate) async fn create_upload(
    State(st): State<AppState>,
    user: UserCtx,
    Json(req): Json<CreateUploadRequest>,
) -> AppResult<Json<TransferTicket>> {
    validate_name(&req.name).map_err(AppError::bad_request)?;
    if !is_valid_hash(&req.blake3) {
        return Err(AppError::bad_request(
            "blake3 must be 64 lowercase hex characters",
        ));
    }
    if req.size > i64::MAX as u64 {
        return Err(AppError::bad_request("file too large"));
    }
    check_node_id(&req.client_node_id)?;
    let device = device_for_user(&st, &user.user_id, &req.target_device_id).await?;
    if !device.online {
        return Err(AppError::conflict(format!(
            "'{}' is offline, so it can't receive files right now",
            device.name
        )));
    }

    let now = now_secs();
    let mut tx = crate::write_tx(&st.pool).await?;
    let (node_id, node_addr) = device_address(&mut tx, &device.id, &device.name).await?;
    check_folder(&mut tx, &user.user_id, &req.folder_id).await?;
    let earlier: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM files
         WHERE user_id = ? AND folder_id IS ? AND name = ? AND size = ? AND blake3 = ?
           AND host_device_id = ? AND state = 'pending'",
    )
    .bind(&user.user_id)
    .bind(&req.folder_id)
    .bind(&req.name)
    .bind(req.size as i64)
    .bind(&req.blake3)
    .bind(&device.id)
    .fetch_optional(&mut *tx)
    .await?;
    let file_id = match earlier {
        Some((file_id,)) => {
            // Its space is already reserved.
            sqlx::query("UPDATE files SET touched_at = ? WHERE id = ?")
                .bind(now)
                .bind(&file_id)
                .execute(&mut *tx)
                .await?;
            file_id
        }
        None => {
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
            ensure_name_free(&mut tx, &user.user_id, &req.folder_id, &req.name, None, None).await?;
            let file_id = Uuid::new_v4().to_string();
            let inserted = sqlx::query(
                "INSERT INTO files (id, user_id, name, size, blake3, host_device_id, state, folder_id,
                                    created_at, touched_at)
                 VALUES (?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?)",
            )
            .bind(&file_id)
            .bind(&user.user_id)
            .bind(&req.name)
            .bind(req.size as i64)
            .bind(&req.blake3)
            .bind(&device.id)
            .bind(&req.folder_id)
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await;
            match inserted {
                Err(e) if is_unique_violation(&e) => {
                    return Err(AppError::conflict(format!(
                        "there's already a file named '{}' in that folder",
                        req.name
                    )))
                }
                Err(e) => return Err(e.into()),
                Ok(_) => {}
            }
            file_id
        }
    };
    tx.commit().await?;

    let ticket = issue_ticket(
        &st.pool,
        &file_id,
        &device.id,
        &req.client_node_id,
        TicketKind::Upload,
        UPLOAD_TICKET_SECS,
    )
    .await?;
    tracing::info!(file = %req.name, device = %device.name, size = req.size, "upload reserved");
    Ok(Json(TransferTicket {
        file_id,
        ticket,
        device_name: device.name,
        node_id,
        node_addr,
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
    let Some((expected, _)) = row else {
        return Err(AppError::not_found("no such upload for this device"));
    };
    if expected != req.blake3 {
        return Err(AppError::bad_request("content hash does not match the upload"));
    }
    // Conditional update: if the upload was deleted or expired meanwhile, nothing changes.
    let updated = sqlx::query("UPDATE files SET state = 'available' WHERE id = ? AND state = 'pending'")
        .bind(&file_id)
        .execute(&st.pool)
        .await?;
    if updated.rows_affected() == 0 {
        return Err(AppError::conflict("this upload is no longer pending"));
    }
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
    Json(req): Json<CreateDownloadRequest>,
) -> AppResult<Json<TransferTicket>> {
    check_node_id(&req.client_node_id)?;
    let file = file_for_user(&st, &user.user_id, &file_id).await?;
    match file.state {
        FileState::Available => {}
        FileState::Pending => return Err(AppError::conflict(format!("'{}' is still uploading", file.name))),
        FileState::Lost => {
            return Err(AppError::conflict(format!(
            "'{}' was stored on '{}', which was removed from your cloud as lost, so it can't be downloaded",
            file.name, file.host_device_name
        )))
        }
        FileState::Missing => {
            return Err(AppError::conflict(format!(
                "'{}' is missing from '{}': the device no longer has it. If its storage was \
                 disconnected or restored from a backup, put the file back and it will be found again",
                file.name, file.host_device_name
            )))
        }
        FileState::Deleting => return Err(AppError::not_found("file not found")),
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
    let (node_id, node_addr) = {
        let mut conn = st.pool.acquire().await?;
        device_address(&mut conn, &device.id, &device.name).await?
    };
    let ticket = issue_ticket(
        &st.pool,
        &file.id,
        &device.id,
        &req.client_node_id,
        TicketKind::Download,
        DOWNLOAD_TICKET_SECS,
    )
    .await?;
    Ok(Json(TransferTicket {
        file_id: file.id,
        ticket,
        device_name: device.name,
        node_id,
        node_addr,
    }))
}

/// Change a file's name or folder. Only the index changes; the bytes stay put.
pub(crate) async fn update_file(
    State(st): State<AppState>,
    user: UserCtx,
    Path(file_id): Path<String>,
    Json(req): Json<UpdateFileRequest>,
) -> AppResult<Json<FileInfo>> {
    let file = file_for_user(&st, &user.user_id, &file_id).await?;
    let name = req.name.unwrap_or_else(|| file.name.clone());
    let folder_id = req.folder_id.unwrap_or_else(|| file.folder_id.clone());
    validate_name(&name).map_err(AppError::bad_request)?;

    let mut tx = crate::write_tx(&st.pool).await?;
    check_folder(&mut tx, &user.user_id, &folder_id).await?;
    ensure_name_free(&mut tx, &user.user_id, &folder_id, &name, Some(&file.id), None).await?;
    let updated =
        sqlx::query("UPDATE files SET name = ?, folder_id = ? WHERE id = ? AND state != 'deleting'")
            .bind(&name)
            .bind(&folder_id)
            .bind(&file.id)
            .execute(&mut *tx)
            .await;
    match updated {
        Err(e) if is_unique_violation(&e) => {
            return Err(AppError::conflict(format!(
                "there's already a file named '{name}' in that folder"
            )))
        }
        Err(e) => return Err(e.into()),
        Ok(r) if r.rows_affected() == 0 => return Err(AppError::not_found("file not found")),
        Ok(_) => {}
    }
    tx.commit().await?;
    Ok(Json(file_for_user(&st, &user.user_id, &file.id).await?))
}

/// Take a file out of the library. The device holding it is told to delete the
/// bytes; if it is offline, it does so when it reconnects. A lost file has no
/// device left to tell, so it is simply forgotten.
pub(crate) async fn remove_file(conn: &mut SqliteConnection, file_id: &str) -> AppResult<()> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT state, host_device_id FROM files WHERE id = ?")
            .bind(file_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((state, host)) = row else { return Ok(()) };
    super::relocations::cancel_for_file(conn, file_id, "the file was deleted").await?;
    sqlx::query("DELETE FROM tickets WHERE file_id = ?")
        .bind(file_id)
        .execute(&mut *conn)
        .await?;
    match state.as_str() {
        "deleting" => {}
        "lost" => {
            sqlx::query("DELETE FROM files WHERE id = ?")
                .bind(file_id)
                .execute(&mut *conn)
                .await?;
        }
        _ => {
            sqlx::query("UPDATE files SET state = 'deleting' WHERE id = ?")
                .bind(file_id)
                .execute(&mut *conn)
                .await?;
            sqlx::query(
                "INSERT INTO pending_ops (device_id, kind, file_id, created_at) VALUES (?, 'delete', ?, ?)",
            )
            .bind(&host)
            .bind(file_id)
            .bind(now_secs())
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(())
}

pub(crate) async fn delete_file(
    State(st): State<AppState>,
    user: UserCtx,
    Path(file_id): Path<String>,
) -> AppResult<Json<OkResponse>> {
    let file = file_for_user(&st, &user.user_id, &file_id).await?;
    let mut tx = crate::write_tx(&st.pool).await?;
    remove_file(&mut tx, &file.id).await?;
    tx.commit().await?;
    Ok(ok())
}

/// A storage device checks that a ticket presented to it is genuine and meant for it.
pub(crate) async fn redeem_ticket(
    State(st): State<AppState>,
    device: DeviceCtx,
    Json(req): Json<RedeemTicketRequest>,
) -> AppResult<Json<RedeemTicketResponse>> {
    let row: Option<(String, String, i64, String, String, String)> = sqlx::query_as(
        "SELECT t.file_id, t.kind, f.size, f.blake3, f.state, f.host_device_id
         FROM tickets t JOIN files f ON f.id = t.file_id
         WHERE t.token_hash = ? AND t.device_id = ? AND t.peer_node_id = ? AND t.expires_at > ?",
    )
    .bind(auth::hash_token(&req.ticket))
    .bind(&device.device_id)
    .bind(&req.peer_node_id)
    .bind(now_secs())
    .fetch_optional(&st.pool)
    .await?;
    let Some((file_id, kind, size, blake3, state, host)) = row else {
        return Err(AppError::forbidden("ticket is invalid or expired"));
    };
    if kind == "upload" {
        touch_transfers(&st.pool, &device.device_id, std::slice::from_ref(&file_id)).await?;
    }
    // The file must still be in the state the ticket was issued for, on this device.
    let kind = match (kind.as_str(), state.as_str()) {
        ("upload", "pending") if host == device.device_id => TicketKind::Upload,
        ("download", "available") if host == device.device_id => TicketKind::Download,
        _ => return Err(AppError::forbidden("ticket no longer applies to this file")),
    };
    Ok(Json(RedeemTicketResponse {
        file_id,
        kind,
        size: size.max(0) as u64,
        blake3,
    }))
}

/// Record activity on the unfinished uploads and moves of these files that are
/// arriving on `device_id`, so they don't time out while bytes still flow.
pub(crate) async fn touch_transfers(
    pool: &SqlitePool,
    device_id: &str,
    file_ids: &[String],
) -> AppResult<()> {
    let ids = serde_json::to_string(file_ids).map_err(anyhow::Error::from)?;
    let now = now_secs();
    sqlx::query(
        "UPDATE files SET touched_at = ?
         WHERE host_device_id = ? AND state = 'pending' AND id IN (SELECT value FROM json_each(?))",
    )
    .bind(now)
    .bind(device_id)
    .bind(&ids)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE relocations SET touched_at = ?
         WHERE target_device_id = ? AND state = 'pending' AND file_id IN (SELECT value FROM json_each(?))",
    )
    .bind(now)
    .bind(device_id)
    .bind(&ids)
    .execute(pool)
    .await?;
    Ok(())
}

/// An unfinished upload with no activity for this long is abandoned.
pub const ABANDON_UPLOAD_AFTER_SECS: i64 = 24 * 3600;

/// Periodic housekeeping: drop expired tickets and abandoned uploads.
pub async fn janitor(st: AppState) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        let now = now_secs();
        if let Err(e) = housekeeping(&st.pool, now).await {
            tracing::warn!("housekeeping failed: {e}");
        }
        let expired = sqlx::query("DELETE FROM sessions WHERE last_used_at < ?")
            .bind(now - st.settings.session_idle_secs)
            .execute(&st.pool)
            .await;
        if let Err(e) = expired {
            tracing::warn!("could not remove expired sessions: {e}");
        }
    }
}

/// One round of housekeeping as of `now`: time out stalled moves, drop expired
/// tickets, abandon stalled uploads. Public so tests can run it at chosen times.
pub async fn housekeeping(pool: &SqlitePool, now: i64) -> AppResult<()> {
    super::relocations::expire(pool, now).await?;
    sqlx::query("DELETE FROM tickets WHERE expires_at <= ?")
        .bind(now)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM pairings WHERE expires_at <= ?")
        .bind(now)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM preview_tickets WHERE expires_at <= ?")
        .bind(now)
        .execute(pool)
        .await?;
    let stale: Vec<(String,)> =
        sqlx::query_as("SELECT id FROM files WHERE state = 'pending' AND MAX(created_at, touched_at) < ?")
            .bind(now - ABANDON_UPLOAD_AFTER_SECS)
            .fetch_all(pool)
            .await?;
    for (file_id,) in stale {
        let mut tx = crate::write_tx(pool).await?;
        // Re-check inside the transaction: the upload may have just completed.
        let still_pending: Option<(String,)> =
            sqlx::query_as("SELECT id FROM files WHERE id = ? AND state = 'pending'")
                .bind(&file_id)
                .fetch_optional(&mut *tx)
                .await?;
        if still_pending.is_some() {
            // The device removes any partial bytes when it processes the delete.
            remove_file(&mut tx, &file_id).await?;
            tracing::info!(file_id, "abandoned upload cleaned up");
        }
        tx.commit().await?;
    }
    Ok(())
}
