//! Folders: a virtual tree that organises the library. Changing it never moves bytes.

use super::files::{all_files, remove_file};
use super::{is_unique_violation, ok};
use crate::auth::UserCtx;
use crate::error::{AppError, AppResult};
use crate::AppState;
use axum::extract::{Path, Query, State};
use axum::Json;
use pocketcloud_proto::*;
use serde::Deserialize;
use sqlx::SqliteConnection;
use uuid::Uuid;

/// Folders nest at most this deep. Keeps paths sane and every walk up the tree bounded.
const MAX_DEPTH: usize = 64;

#[derive(sqlx::FromRow)]
struct FolderRow {
    id: String,
    parent_id: String,
    name: String,
    created_at: i64,
}

impl From<FolderRow> for FolderInfo {
    fn from(r: FolderRow) -> Self {
        FolderInfo {
            id: r.id,
            parent_id: r.parent_id,
            name: r.name,
            created_at: r.created_at,
        }
    }
}

async fn folder_for_user(conn: &mut SqliteConnection, user_id: &str, id: &str) -> AppResult<FolderInfo> {
    let row: Option<FolderRow> =
        sqlx::query_as("SELECT id, parent_id, name, created_at FROM folders WHERE user_id = ? AND id = ?")
            .bind(user_id)
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    row.map(Into::into)
        .ok_or_else(|| AppError::not_found("folder not found"))
}

/// Make sure `folder_id` is the top level or one of the user's folders.
pub(crate) async fn check_folder(
    conn: &mut SqliteConnection,
    user_id: &str,
    folder_id: &str,
) -> AppResult<()> {
    if folder_id != ROOT_FOLDER {
        folder_for_user(conn, user_id, folder_id).await?;
    }
    Ok(())
}

/// Folder ids from `folder_id` up to the top level (excluding the top level itself).
async fn ancestors(conn: &mut SqliteConnection, user_id: &str, folder_id: &str) -> AppResult<Vec<String>> {
    let mut chain = Vec::new();
    let mut current = folder_id.to_string();
    while current != ROOT_FOLDER {
        if chain.len() > MAX_DEPTH {
            return Err(AppError::conflict("folders are nested too deeply"));
        }
        let parent: Option<(String,)> =
            sqlx::query_as("SELECT parent_id FROM folders WHERE user_id = ? AND id = ?")
                .bind(user_id)
                .bind(&current)
                .fetch_optional(&mut *conn)
                .await?;
        let Some((parent,)) = parent else { break };
        chain.push(std::mem::replace(&mut current, parent));
    }
    Ok(chain)
}

/// How a folder is described in messages: its name, or "the top level".
async fn describe(conn: &mut SqliteConnection, user_id: &str, folder_id: &str) -> AppResult<String> {
    if folder_id == ROOT_FOLDER {
        return Ok("the top level".into());
    }
    Ok(format!(
        "'{}'",
        folder_for_user(conn, user_id, folder_id).await?.name
    ))
}

/// A file and a folder can't share a name in the same folder, and neither can two of either.
/// `except_file` / `except_folder` is the item being renamed or moved, which may keep its own name.
pub(crate) async fn ensure_name_free(
    conn: &mut SqliteConnection,
    user_id: &str,
    folder_id: &str,
    name: &str,
    except_file: Option<&str>,
    except_folder: Option<&str>,
) -> AppResult<()> {
    let file: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM files WHERE user_id = ? AND folder_id = ? AND name = ? AND state != 'deleting' AND id != ?",
    )
    .bind(user_id)
    .bind(folder_id)
    .bind(name)
    .bind(except_file.unwrap_or(""))
    .fetch_optional(&mut *conn)
    .await?;
    let folder: Option<(String,)> =
        sqlx::query_as("SELECT id FROM folders WHERE user_id = ? AND parent_id = ? AND name = ? AND id != ?")
            .bind(user_id)
            .bind(folder_id)
            .bind(name)
            .bind(except_folder.unwrap_or(""))
            .fetch_optional(&mut *conn)
            .await?;
    let kind = match (file, folder) {
        (Some(_), _) => "file",
        (_, Some(_)) => "folder",
        _ => return Ok(()),
    };
    let place = describe(conn, user_id, folder_id).await?;
    Err(AppError::conflict(format!(
        "there's already a {kind} named '{name}' in {place}"
    )))
}

async fn all_folders(conn: &mut SqliteConnection, user_id: &str) -> AppResult<Vec<FolderInfo>> {
    let rows: Vec<FolderRow> = sqlx::query_as(
        "SELECT id, parent_id, name, created_at FROM folders WHERE user_id = ? ORDER BY name, id",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// The whole library: every folder and every file, wherever it is stored.
pub(crate) async fn get_library(State(st): State<AppState>, user: UserCtx) -> AppResult<Json<Library>> {
    let mut conn = st.pool.acquire().await?;
    let folders = all_folders(&mut conn, &user.user_id).await?;
    drop(conn);
    let files = all_files(&st, &user.user_id).await?;
    Ok(Json(Library { folders, files }))
}

pub(crate) async fn create_folder(
    State(st): State<AppState>,
    user: UserCtx,
    Json(req): Json<CreateFolderRequest>,
) -> AppResult<Json<FolderInfo>> {
    validate_name(&req.name).map_err(AppError::bad_request)?;
    let mut tx = crate::write_tx(&st.pool).await?;
    check_folder(&mut tx, &user.user_id, &req.parent_id).await?;
    if ancestors(&mut tx, &user.user_id, &req.parent_id).await?.len() >= MAX_DEPTH {
        return Err(AppError::conflict(format!(
            "folders can be nested at most {MAX_DEPTH} deep"
        )));
    }
    ensure_name_free(&mut tx, &user.user_id, &req.parent_id, &req.name, None, None).await?;
    let folder = FolderInfo {
        id: Uuid::new_v4().to_string(),
        parent_id: req.parent_id,
        name: req.name,
        created_at: now_secs(),
    };
    let inserted =
        sqlx::query("INSERT INTO folders (id, user_id, parent_id, name, created_at) VALUES (?, ?, ?, ?, ?)")
            .bind(&folder.id)
            .bind(&user.user_id)
            .bind(&folder.parent_id)
            .bind(&folder.name)
            .bind(folder.created_at)
            .execute(&mut *tx)
            .await;
    match inserted {
        Err(e) if is_unique_violation(&e) => {
            return Err(AppError::conflict(format!(
                "there's already a folder named '{}' there",
                folder.name
            )))
        }
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    tx.commit().await?;
    Ok(Json(folder))
}

/// Rename a folder and/or move it under another folder.
pub(crate) async fn update_folder(
    State(st): State<AppState>,
    user: UserCtx,
    Path(id): Path<String>,
    Json(req): Json<UpdateFolderRequest>,
) -> AppResult<Json<FolderInfo>> {
    let mut tx = crate::write_tx(&st.pool).await?;
    let folder = folder_for_user(&mut tx, &user.user_id, &id).await?;
    let name = req.name.unwrap_or_else(|| folder.name.clone());
    let parent_id = req.parent_id.unwrap_or_else(|| folder.parent_id.clone());
    validate_name(&name).map_err(AppError::bad_request)?;
    check_folder(&mut tx, &user.user_id, &parent_id).await?;

    if parent_id != folder.parent_id {
        // Moving a folder inside itself (or inside one of its subfolders) would cut it off from the tree.
        let parent_chain = ancestors(&mut tx, &user.user_id, &parent_id).await?;
        if parent_chain.contains(&folder.id) {
            return Err(AppError::bad_request(format!(
                "can't move '{}' inside itself",
                folder.name
            )));
        }
        if parent_chain.len() + subtree_depth(&mut tx, &user.user_id, &folder.id).await? > MAX_DEPTH {
            return Err(AppError::conflict(format!(
                "folders can be nested at most {MAX_DEPTH} deep"
            )));
        }
    }
    ensure_name_free(&mut tx, &user.user_id, &parent_id, &name, None, Some(&folder.id)).await?;
    let updated = sqlx::query("UPDATE folders SET name = ?, parent_id = ? WHERE id = ?")
        .bind(&name)
        .bind(&parent_id)
        .bind(&folder.id)
        .execute(&mut *tx)
        .await;
    match updated {
        Err(e) if is_unique_violation(&e) => {
            return Err(AppError::conflict(format!(
                "there's already a folder named '{name}' there"
            )))
        }
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    tx.commit().await?;
    Ok(Json(FolderInfo {
        name,
        parent_id,
        ..folder
    }))
}

/// Ids of a folder and everything below it.
async fn subtree(conn: &mut SqliteConnection, user_id: &str, id: &str) -> AppResult<Vec<String>> {
    let ids: Vec<(String,)> = sqlx::query_as(
        "WITH RECURSIVE sub(id, depth) AS (
             SELECT id, 0 FROM folders WHERE user_id = ? AND id = ?
             UNION ALL
             SELECT f.id, sub.depth + 1 FROM folders f JOIN sub ON f.parent_id = sub.id
             WHERE f.user_id = ? AND sub.depth < ?
         )
         SELECT id FROM sub",
    )
    .bind(user_id)
    .bind(id)
    .bind(user_id)
    .bind(MAX_DEPTH as i64 * 2)
    .fetch_all(&mut *conn)
    .await?;
    Ok(ids.into_iter().map(|(id,)| id).collect())
}

/// Levels in a folder's subtree, counting the folder itself as 1.
async fn subtree_depth(conn: &mut SqliteConnection, user_id: &str, id: &str) -> AppResult<usize> {
    let depth: i64 = sqlx::query_scalar(
        "WITH RECURSIVE sub(id, depth) AS (
             SELECT id, 1 FROM folders WHERE user_id = ? AND id = ?
             UNION ALL
             SELECT f.id, sub.depth + 1 FROM folders f JOIN sub ON f.parent_id = sub.id
             WHERE f.user_id = ? AND sub.depth <= ?
         )
         SELECT COALESCE(MAX(depth), 0) FROM sub",
    )
    .bind(user_id)
    .bind(id)
    .bind(user_id)
    .bind(MAX_DEPTH as i64 * 2)
    .fetch_one(&mut *conn)
    .await?;
    Ok(depth.max(0) as usize)
}

#[derive(Deserialize)]
pub(crate) struct DeleteFolderQuery {
    #[serde(default)]
    recursive: bool,
}

/// Delete a folder. A folder with anything in it needs `?recursive=true`,
/// which deletes all its files and subfolders too.
pub(crate) async fn delete_folder(
    State(st): State<AppState>,
    user: UserCtx,
    Path(id): Path<String>,
    Query(q): Query<DeleteFolderQuery>,
) -> AppResult<Json<OkResponse>> {
    let mut tx = crate::write_tx(&st.pool).await?;
    let folder = folder_for_user(&mut tx, &user.user_id, &id).await?;
    let ids = subtree(&mut tx, &user.user_id, &folder.id).await?;

    let mut files: Vec<(String, String)> = Vec::new();
    for folder_id in &ids {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, host_device_id FROM files WHERE user_id = ? AND folder_id = ? AND state != 'deleting'",
        )
        .bind(&user.user_id)
        .bind(folder_id)
        .fetch_all(&mut *tx)
        .await?;
        files.extend(rows);
    }
    let subfolders = ids.len() - 1;
    if !q.recursive && (subfolders > 0 || !files.is_empty()) {
        return Err(AppError::conflict(format!(
            "'{}' isn't empty: it holds {} and {}",
            folder.name,
            plural(files.len(), "file"),
            plural(subfolders, "folder")
        )));
    }
    for (file_id, host) in &files {
        remove_file(&mut tx, file_id, host).await?;
    }
    for folder_id in &ids {
        sqlx::query("DELETE FROM folders WHERE user_id = ? AND id = ?")
            .bind(&user.user_id)
            .bind(folder_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(ok())
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}
