//! Moving a file from one device to another while keeping exactly one copy.
//!
//! 1. The user asks for the move. The target device must be online with room;
//!    the space is reserved and a fetch job is queued for the target.
//! 2. The target asks for a ticket to the source and pulls the file directly.
//! 3. Only after verifying size and hash does the target ask to complete the
//!    move. Completing switches the file's location and queues a delete on the
//!    source in one transaction, so there is never a moment with zero copies.
//!
//! Anything that goes wrong before step 3 leaves the file where it was.

use super::devices::{device_address, device_for_user};
use super::files::{file_for_user, issue_ticket};
use super::ok;
use crate::auth::{DeviceCtx, UserCtx};
use crate::error::{AppError, AppResult};
use crate::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use pocketcloud_proto::*;
use sqlx::SqliteConnection;
use uuid::Uuid;

/// How long a fetch ticket for the source device stays valid.
const SOURCE_TICKET_SECS: i64 = 600;
/// A move with no activity (no fetch attempts, no bytes arriving) for this long is given up.
pub const RELOCATION_TIMEOUT_SECS: i64 = 24 * 3600;

#[derive(sqlx::FromRow)]
struct RelocationRow {
    id: String,
    file_id: String,
    file_name: Option<String>,
    size: i64,
    source_name: String,
    target_name: String,
    state: String,
    error: Option<String>,
    created_at: i64,
}

impl From<RelocationRow> for RelocationInfo {
    fn from(r: RelocationRow) -> Self {
        let state = match r.state.as_str() {
            "done" => RelocationState::Done,
            "failed" => RelocationState::Failed,
            _ => RelocationState::Pending,
        };
        RelocationInfo {
            id: r.id,
            file_id: r.file_id,
            file_name: r.file_name.unwrap_or_default(),
            size: r.size.max(0) as u64,
            source_device_name: r.source_name,
            target_device_name: r.target_name,
            state,
            error: r.error,
            created_at: r.created_at,
        }
    }
}

async fn relocation_for_user(st: &AppState, user_id: &str, id: &str) -> AppResult<RelocationInfo> {
    let row: Option<RelocationRow> = sqlx::query_as(
        "SELECT r.id, r.file_id, f.name AS file_name, r.size, s.name AS source_name, t.name AS target_name,
                r.state, r.error, r.created_at
         FROM relocations r
         JOIN devices s ON s.id = r.source_device_id
         JOIN devices t ON t.id = r.target_device_id
         LEFT JOIN files f ON f.id = r.file_id
         WHERE r.user_id = ? AND r.id = ?",
    )
    .bind(user_id)
    .bind(id)
    .fetch_optional(&st.pool)
    .await?;
    row.map(Into::into)
        .ok_or_else(|| AppError::not_found("move not found"))
}

/// Start moving a file to another device.
pub(crate) async fn relocate_file(
    State(st): State<AppState>,
    user: UserCtx,
    Path(file_id): Path<String>,
    Json(req): Json<RelocateRequest>,
) -> AppResult<Json<RelocationInfo>> {
    let file = file_for_user(&st, &user.user_id, &file_id).await?;
    match file.state {
        FileState::Available => {}
        FileState::Pending => return Err(AppError::conflict(format!("'{}' is still uploading", file.name))),
        FileState::Lost => {
            return Err(AppError::conflict(format!(
                "'{}' was on a device that was removed as lost, so it can't be moved",
                file.name
            )))
        }
        FileState::Missing => {
            return Err(AppError::conflict(format!(
                "'{}' is missing from '{}', so it can't be moved",
                file.name, file.host_device_name
            )))
        }
        FileState::Deleting => return Err(AppError::not_found("file not found")),
    }
    let target = device_for_user(&st, &user.user_id, &req.target_device_id).await?;
    if target.id == file.host_device_id {
        return Err(AppError::conflict(format!(
            "'{}' is already on '{}'",
            file.name, target.name
        )));
    }
    if !file.host_online {
        return Err(AppError::conflict(format!(
            "'{}' is on '{}', which is offline, so it can't be moved right now",
            file.name, file.host_device_name
        )));
    }
    if !target.online {
        return Err(AppError::conflict(format!(
            "'{}' is offline, so it can't receive files right now",
            target.name
        )));
    }
    if file.size > target.free_bytes {
        return Err(AppError::new(
            StatusCode::INSUFFICIENT_STORAGE,
            format!(
                "not enough space on '{}': '{}' needs {}, but only {} is free for PocketCloud",
                target.name,
                file.name,
                human_bytes(file.size),
                human_bytes(target.free_bytes)
            ),
        ));
    }

    let id = Uuid::new_v4().to_string();
    let mut tx = crate::write_tx(&st.pool).await?;
    // Re-check inside the transaction: the file must not have changed meanwhile.
    let current: Option<(String, String)> =
        sqlx::query_as("SELECT state, host_device_id FROM files WHERE id = ?")
            .bind(&file.id)
            .fetch_optional(&mut *tx)
            .await?;
    if current != Some(("available".to_string(), file.host_device_id.clone())) {
        return Err(AppError::conflict(format!(
            "'{}' changed just now; try again",
            file.name
        )));
    }
    let active: Option<(String,)> =
        sqlx::query_as("SELECT id FROM relocations WHERE file_id = ? AND state = 'pending'")
            .bind(&file.id)
            .fetch_optional(&mut *tx)
            .await?;
    if active.is_some() {
        return Err(AppError::conflict(format!(
            "'{}' is already being moved",
            file.name
        )));
    }
    // If the target still has to delete an earlier copy of this file (from a
    // previous move away from it), that delete must run first.
    let cleanup: Option<(i64,)> =
        sqlx::query_as("SELECT id FROM pending_ops WHERE device_id = ? AND file_id = ?")
            .bind(&target.id)
            .bind(&file.id)
            .fetch_optional(&mut *tx)
            .await?;
    if cleanup.is_some() {
        return Err(AppError::conflict(format!(
            "'{}' is still cleaning up an earlier copy of '{}'; try again in a few seconds",
            target.name, file.name
        )));
    }
    let now = now_secs();
    sqlx::query(
        "INSERT INTO relocations (id, user_id, file_id, source_device_id, target_device_id, size, state, created_at)
         VALUES (?, ?, ?, ?, ?, ?, 'pending', ?)",
    )
    .bind(&id)
    .bind(&user.user_id)
    .bind(&file.id)
    .bind(&file.host_device_id)
    .bind(&target.id)
    .bind(file.size as i64)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO pending_ops (device_id, kind, file_id, relocation_id, created_at) VALUES (?, 'fetch', ?, ?, ?)",
    )
    .bind(&target.id)
    .bind(&file.id)
    .bind(&id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    tracing::info!(file = %file.name, from = %file.host_device_name, to = %target.name, "move started");
    Ok(Json(relocation_for_user(&st, &user.user_id, &id).await?))
}

pub(crate) async fn get_relocation(
    State(st): State<AppState>,
    user: UserCtx,
    Path(id): Path<String>,
) -> AppResult<Json<RelocationInfo>> {
    Ok(Json(relocation_for_user(&st, &user.user_id, &id).await?))
}

/// A pending move, as seen by its target device.
struct ActiveMove {
    user_id: String,
    file_id: String,
    source_device_id: String,
}

async fn active_move(conn: &mut SqliteConnection, id: &str, target: &str) -> AppResult<ActiveMove> {
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT user_id, file_id, source_device_id FROM relocations
         WHERE id = ? AND target_device_id = ? AND state = 'pending'",
    )
    .bind(id)
    .bind(target)
    .fetch_optional(&mut *conn)
    .await?;
    let (user_id, file_id, source_device_id) =
        row.ok_or_else(|| AppError::conflict("this move is no longer active"))?;
    Ok(ActiveMove {
        user_id,
        file_id,
        source_device_id,
    })
}

async fn mark_failed(conn: &mut SqliteConnection, id: &str, error: &str) -> AppResult<()> {
    sqlx::query(
        "UPDATE relocations SET state = 'failed', error = ?, finished_at = ? WHERE id = ? AND state = 'pending'",
    )
    .bind(error)
    .bind(now_secs())
    .bind(id)
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM pending_ops WHERE relocation_id = ?")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The target device asks where to fetch the file from.
pub(crate) async fn relocation_source(
    State(st): State<AppState>,
    device: DeviceCtx,
    Path(id): Path<String>,
) -> AppResult<Json<RelocationSource>> {
    let mut conn = st.pool.acquire().await?;
    let mv = active_move(&mut conn, &id, &device.device_id).await?;
    let file: Option<(i64, String, String, String)> =
        sqlx::query_as("SELECT size, blake3, state, host_device_id FROM files WHERE id = ?")
            .bind(&mv.file_id)
            .fetch_optional(&mut *conn)
            .await?;
    drop(conn);
    let pool = st.pool.clone();
    let fail = |why: &'static str| async move {
        let mut tx = crate::write_tx(&pool).await?;
        mark_failed(&mut tx, &id, why).await?;
        tx.commit().await?;
        Err::<Json<RelocationSource>, AppError>(AppError::conflict(why))
    };
    let Some((size, blake3, state, host)) = file else {
        return fail("the file was deleted").await;
    };
    if state != "available" || host != mv.source_device_id {
        return fail("the file changed while it was being moved").await;
    }
    let source = match device_for_user(&st, &mv.user_id, &mv.source_device_id).await {
        Ok(d) => d,
        Err(_) => return fail("the source device was removed").await,
    };
    if !source.online {
        return fail("the source device went offline").await;
    }
    let mut conn = st.pool.acquire().await?;
    let (node_id, node_addr) = match device_address(&mut conn, &source.id, &source.name).await {
        Ok(a) => a,
        Err(_) => return fail("the source device can't be reached").await,
    };
    // The ticket works only for the target device's own network identity.
    let target_node: Option<(Option<String>,)> = sqlx::query_as("SELECT node_id FROM devices WHERE id = ?")
        .bind(&device.device_id)
        .fetch_optional(&mut *conn)
        .await?;
    drop(conn);
    let Some((Some(target_node),)) = target_node else {
        return Err(AppError::conflict("this device has no network identity yet"));
    };
    let ticket = issue_ticket(
        &st.pool,
        &mv.file_id,
        &source.id,
        &target_node,
        TicketKind::Download,
        SOURCE_TICKET_SECS,
    )
    .await?;
    sqlx::query("UPDATE relocations SET touched_at = ? WHERE file_id = ? AND target_device_id = ? AND state = 'pending'")
        .bind(now_secs())
        .bind(&mv.file_id)
        .bind(&device.device_id)
        .execute(&st.pool)
        .await?;
    Ok(Json(RelocationSource {
        file_id: mv.file_id,
        node_id,
        node_addr,
        ticket,
        size: size.max(0) as u64,
        blake3,
    }))
}

/// The target device holds a verified copy: switch the file over and retire the old copy.
pub(crate) async fn complete_relocation(
    State(st): State<AppState>,
    device: DeviceCtx,
    Path(id): Path<String>,
    Json(req): Json<CommitRequest>,
) -> AppResult<Json<OkResponse>> {
    let mut tx = crate::write_tx(&st.pool).await?;
    // A repeat of a completion that already went through (its reply was lost)
    // must succeed, or the device would discard what is now the only copy.
    let finished: Option<(String,)> = sqlx::query_as(
        "SELECT r.id FROM relocations r JOIN files f ON f.id = r.file_id
         WHERE r.id = ? AND r.target_device_id = ? AND r.state = 'done' AND f.host_device_id = ?",
    )
    .bind(&id)
    .bind(&device.device_id)
    .bind(&device.device_id)
    .fetch_optional(&mut *tx)
    .await?;
    if finished.is_some() {
        return Ok(ok());
    }
    let mv = active_move(&mut tx, &id, &device.device_id).await?;
    let file: Option<(String, String, String)> =
        sqlx::query_as("SELECT blake3, state, host_device_id FROM files WHERE id = ?")
            .bind(&mv.file_id)
            .fetch_optional(&mut *tx)
            .await?;
    let unchanged = matches!(&file, Some((hash, state, host))
        if *hash == req.blake3 && state == "available" && *host == mv.source_device_id);
    if !unchanged {
        mark_failed(&mut tx, &id, "the file changed while it was being moved").await?;
        tx.commit().await?;
        return Err(AppError::conflict("the file changed while it was being moved"));
    }
    let now = now_secs();
    sqlx::query("UPDATE files SET host_device_id = ? WHERE id = ?")
        .bind(&device.device_id)
        .bind(&mv.file_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE relocations SET state = 'done', finished_at = ? WHERE id = ?")
        .bind(now)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    // Tickets for the old copy are void; the source deletes it on its next heartbeat.
    sqlx::query("DELETE FROM tickets WHERE file_id = ?")
        .bind(&mv.file_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO pending_ops (device_id, kind, file_id, created_at) VALUES (?, 'delete', ?, ?)")
        .bind(&mv.source_device_id)
        .bind(&mv.file_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    tracing::info!(file_id = %mv.file_id, "move completed");
    Ok(ok())
}

/// The target device couldn't complete the move.
pub(crate) async fn fail_relocation(
    State(st): State<AppState>,
    device: DeviceCtx,
    Path(id): Path<String>,
    Json(req): Json<RelocationFailure>,
) -> AppResult<Json<OkResponse>> {
    let mut tx = crate::write_tx(&st.pool).await?;
    if active_move(&mut tx, &id, &device.device_id).await.is_ok() {
        let error: String = req.error.chars().take(500).collect();
        mark_failed(&mut tx, &id, &error).await?;
    }
    tx.commit().await?;
    Ok(ok())
}

/// Stop any move of this file (it is being deleted).
pub(crate) async fn cancel_for_file(conn: &mut SqliteConnection, file_id: &str, why: &str) -> AppResult<()> {
    let ids: Vec<(String,)> =
        sqlx::query_as("SELECT id FROM relocations WHERE file_id = ? AND state = 'pending'")
            .bind(file_id)
            .fetch_all(&mut *conn)
            .await?;
    for (id,) in ids {
        mark_failed(conn, &id, why).await?;
    }
    Ok(())
}

/// Stop every move from or to this device (it is leaving the cloud).
pub(crate) async fn cancel_for_device(
    conn: &mut SqliteConnection,
    device_id: &str,
    why: &str,
) -> AppResult<()> {
    let ids: Vec<(String,)> = sqlx::query_as(
        "SELECT id FROM relocations WHERE state = 'pending' AND (source_device_id = ? OR target_device_id = ?)",
    )
    .bind(device_id)
    .bind(device_id)
    .fetch_all(&mut *conn)
    .await?;
    for (id,) in ids {
        mark_failed(conn, &id, why).await?;
    }
    Ok(())
}

/// Housekeeping: give up on moves that never finished, and forget old history.
pub(crate) async fn expire(pool: &sqlx::SqlitePool, now: i64) -> AppResult<()> {
    let stale: Vec<(String,)> = sqlx::query_as(
        "SELECT id FROM relocations WHERE state = 'pending' AND MAX(created_at, touched_at) < ?",
    )
    .bind(now - RELOCATION_TIMEOUT_SECS)
    .fetch_all(pool)
    .await?;
    for (id,) in stale {
        let mut tx = crate::write_tx(pool).await?;
        mark_failed(&mut tx, &id, "the move timed out").await?;
        tx.commit().await?;
    }
    sqlx::query("DELETE FROM relocations WHERE state != 'pending' AND finished_at < ?")
        .bind(now - 30 * 24 * 3600)
        .execute(pool)
        .await?;
    Ok(())
}
