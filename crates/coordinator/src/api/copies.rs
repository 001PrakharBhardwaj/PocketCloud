//! Copies of an account's library and device list, kept by its devices.
//!
//! With them, a device can show the library and read files from the other
//! devices while the coordinator is off. Heartbeats carry the current
//! revisions ([`CopyRevisions`]); a device fetches a copy only when its
//! revision differs. The revisions change through triggers in the database
//! (migration 0009), so no code path that changes the library can forget to.

use crate::auth::DeviceCtx;
use crate::error::AppResult;
use crate::AppState;
use axum::extract::State;
use axum::Json;
use pocketcloud_proto::*;

/// The current revisions for `user_id`'s account ('' before its first change).
pub(crate) async fn revisions(
    conn: impl sqlx::SqliteExecutor<'_>,
    user_id: &str,
) -> AppResult<CopyRevisions> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT library, peers FROM library_revisions WHERE user_id = ?")
            .bind(user_id)
            .fetch_optional(conn)
            .await?;
    let (library, peers) = row.unwrap_or_default();
    Ok(CopyRevisions { library, peers })
}

/// The device's account's library: every folder and file.
pub(crate) async fn library_copy(
    State(st): State<AppState>,
    device: DeviceCtx,
) -> AppResult<Json<LibraryCopy>> {
    // One transaction, so the revision and what it stands for are read from
    // the same moment. It only reads; dropping it ends it.
    let mut tx = st.pool.begin().await?;
    let revision = revisions(&mut *tx, &device.user_id).await?.library;
    let folders = super::folders::all_folders(&mut tx, &device.user_id).await?;
    let files = super::files::all_files_in(&mut tx, &st, &device.user_id).await?;
    Ok(Json(LibraryCopy {
        revision,
        library: Library { folders, files },
    }))
}

/// The device's account's devices, with their identities and last known addresses.
pub(crate) async fn peers_copy(State(st): State<AppState>, device: DeviceCtx) -> AppResult<Json<PeersCopy>> {
    let mut tx = st.pool.begin().await?;
    let revision = revisions(&mut *tx, &device.user_id).await?.peers;
    let devices: Vec<(String, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT id, name, platform, node_id, node_addr FROM devices
             WHERE user_id = ? AND removed_at IS NULL ORDER BY name, id",
    )
    .bind(&device.user_id)
    .fetch_all(&mut *tx)
    .await?;
    let devices = devices
        .into_iter()
        .map(|(id, name, platform, node_id, node_addr)| PeerDevice {
            id,
            name,
            platform,
            node_id,
            node_addr,
        })
        .collect();
    Ok(Json(PeersCopy { revision, devices }))
}
