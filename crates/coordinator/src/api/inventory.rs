//! Self-checking storage. Each device regularly reports the files it holds;
//! the coordinator compares that with the library.
//!
//! - A file the library places on the device but the device doesn't have (or
//!   has at the wrong size) is marked missing. If it turns up again it becomes
//!   available again. Nothing is ever deleted because of a missing file.
//! - A file the device has but the library doesn't expect there is an orphan
//!   (left over from a crash or an interrupted transfer). The device sets it
//!   aside rather than deleting it.
//!
//! The device holds its storage lock from scanning its disk until it has acted
//! on the answer, so its files can't change in between.

use super::relocations::cancel_for_file;
use crate::auth::DeviceCtx;
use crate::error::AppResult;
use crate::AppState;
use axum::extract::State;
use axum::Json;
use pocketcloud_proto::*;
use std::collections::{HashMap, HashSet};

pub(crate) async fn inventory(
    State(st): State<AppState>,
    device: DeviceCtx,
    Json(req): Json<InventoryRequest>,
) -> AppResult<Json<InventoryResponse>> {
    let on_disk: HashMap<&str, u64> = req.files.iter().map(|f| (f.id.as_str(), f.size)).collect();
    let mut tx = crate::write_tx(&st.pool).await?;

    let hosted: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT id, size, state FROM files WHERE host_device_id = ? AND state IN ('available', 'missing')",
    )
    .bind(&device.device_id)
    .fetch_all(&mut *tx)
    .await?;
    let (mut missing, mut restored) = (0, 0);
    for (id, size, state) in hosted {
        let present = on_disk.get(id.as_str()) == Some(&(size.max(0) as u64));
        if state == "available" && !present {
            cancel_for_file(&mut tx, &id, "the file is missing from its device").await?;
            sqlx::query("UPDATE files SET state = 'missing' WHERE id = ?")
                .bind(&id)
                .execute(&mut *tx)
                .await?;
            missing += 1;
            tracing::warn!(file_id = %id, "file missing from its device");
        } else if state == "missing" && present {
            sqlx::query("UPDATE files SET state = 'available' WHERE id = ?")
                .bind(&id)
                .execute(&mut *tx)
                .await?;
            restored += 1;
            tracing::info!(file_id = %id, "missing file is back");
        }
    }

    // Everything this device may legitimately hold: files it hosts in any state,
    // files being moved to it, and files it has yet to delete.
    let expected: HashSet<String> = sqlx::query_as::<_, (String,)>(
        "SELECT id FROM files WHERE host_device_id = ?1
         UNION SELECT file_id FROM relocations WHERE target_device_id = ?1 AND state = 'pending'
         UNION SELECT file_id FROM pending_ops WHERE device_id = ?1",
    )
    .bind(&device.device_id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|(id,)| id)
    .collect();
    tx.commit().await?;

    let mut orphans: Vec<String> = on_disk
        .keys()
        .filter(|id| !expected.contains(**id))
        .map(|id| id.to_string())
        .collect();
    orphans.sort();
    Ok(Json(InventoryResponse {
        orphans,
        missing,
        restored,
    }))
}
