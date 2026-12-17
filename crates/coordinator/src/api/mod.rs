//! HTTP API of the coordinator.
//!
//! The coordinator is the control plane: it knows *where* every file lives and
//! which devices are online, and it hands out tickets that let one device talk
//! to another. File bytes travel directly between devices and never pass here.

mod accounts;
mod copies;
mod devices;
mod files;
mod folders;
mod inventory;
mod pairings;
mod previews;
mod relocations;

pub use files::{housekeeping, janitor, ABANDON_UPLOAD_AFTER_SECS};
pub use previews::PREVIEW_TICKET_SECS;
pub use relocations::RELOCATION_TIMEOUT_SECS;

use crate::AppState;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use axum::{Json, Router};
use pocketcloud_proto::OkResponse;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/api/signup", post(accounts::signup))
        .route("/api/login", post(accounts::login))
        .route("/api/logout", post(accounts::logout))
        .route("/api/sessions", get(accounts::list_sessions))
        .route(
            "/api/sessions/{id}",
            axum::routing::delete(accounts::revoke_session),
        )
        .route("/api/account/password", post(accounts::change_password))
        .route(
            "/api/devices",
            get(devices::list_devices).post(devices::register_device),
        )
        .route(
            "/api/devices/{id}",
            axum::routing::patch(devices::update_device).delete(devices::remove_device),
        )
        .route(
            "/api/devices/{id}/preview-ticket",
            post(previews::create_preview_ticket),
        )
        .route("/api/devices/heartbeat", post(devices::heartbeat))
        .route("/api/pairings", post(pairings::create_pairing))
        .route("/api/pairings/redeem", post(pairings::redeem_pairing))
        // A device with many files sends a long list.
        .route(
            "/api/devices/inventory",
            post(inventory::inventory).layer(DefaultBodyLimit::max(64 << 20)),
        )
        .route("/api/devices/offline", post(devices::go_offline))
        .route("/api/backup", get(devices::get_backup))
        .route("/api/devices/library-copy", get(copies::library_copy))
        .route("/api/devices/peers", get(copies::peers_copy))
        .route("/api/ops/ack", post(devices::ack_ops))
        .route("/api/files", get(files::list_files))
        .route("/api/library", get(folders::get_library))
        .route("/api/folders", post(folders::create_folder))
        .route(
            "/api/folders/{id}",
            axum::routing::patch(folders::update_folder).delete(folders::delete_folder),
        )
        .route(
            "/api/files/{id}",
            get(files::get_file)
                .patch(files::update_file)
                .delete(files::delete_file),
        )
        .route("/api/files/{id}/download", post(files::create_download))
        .route("/api/files/{id}/commit", post(files::commit_file))
        .route("/api/files/{id}/relocate", post(relocations::relocate_file))
        .route("/api/relocations/{id}", get(relocations::get_relocation))
        .route(
            "/api/relocations/{id}/source",
            post(relocations::relocation_source),
        )
        .route(
            "/api/relocations/{id}/complete",
            post(relocations::complete_relocation),
        )
        .route("/api/relocations/{id}/fail", post(relocations::fail_relocation))
        .route("/api/uploads", post(files::create_upload))
        .route("/api/tickets/redeem", post(files::redeem_ticket))
        .route(
            "/api/preview-tickets/redeem",
            post(previews::redeem_preview_ticket),
        )
        .with_state(state)
}

pub(crate) fn ok() -> Json<OkResponse> {
    Json(OkResponse { ok: true })
}

pub(crate) fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(e) if e.is_unique_violation())
}
