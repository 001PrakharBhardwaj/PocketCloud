//! Databases must upgrade in place without losing anything.

use sqlx::Row;

/// The exact schema Phase 0 created on startup, before migrations existed.
const PHASE0_SCHEMA: &str = include_str!("phase0_schema.sql");

#[tokio::test]
async fn phase0_database_upgrades_with_data_intact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    let path = path.to_str().unwrap();

    // Build a database the way Phase 0 did, with an account, a device and a file.
    {
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true);
        let pool = sqlx::SqlitePool::connect_with(opts).await.unwrap();
        sqlx::raw_sql(PHASE0_SCHEMA).execute(&pool).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO users VALUES ('u1', 'me@example.com', 'hash', 1);
             INSERT INTO devices (id, user_id, name, platform, token_hash, endpoint, quota_bytes, created_at)
               VALUES ('d1', 'u1', 'android', 'android', 'th', 'http://x', 100, 1);
             INSERT INTO files VALUES ('f1', 'u1', 'a.jpg', 10, 'h', 'd1', 'available', 1);
             INSERT INTO files VALUES ('f2', 'u1', 'a.jpg', 20, 'h', 'd1', 'available', 2);",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    }

    let pool = pocketcloud_coordinator::open_db(path).await.expect("upgrade");
    let files: Vec<(String, String, i64, String)> =
        sqlx::query_as("SELECT id, name, size, folder_id FROM files ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    // Names must be unique within a folder now: the newer duplicate is renamed.
    assert_eq!(
        files,
        vec![
            ("f1".to_string(), "a.jpg".to_string(), 10, String::new()),
            ("f2".to_string(), "a.jpg (f2)".to_string(), 20, String::new()),
        ]
    );
    let device = sqlx::query("SELECT name, quota_bytes FROM devices WHERE id = 'd1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(device.get::<String, _>("name"), "android");
    assert_eq!(device.get::<i64, _>("quota_bytes"), 100);
    pool.close().await;

    // Opening again is a no-op.
    pocketcloud_coordinator::open_db(path).await.expect("reopen");
}

#[tokio::test]
async fn fresh_database_gets_full_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.db");
    let pool = pocketcloud_coordinator::open_db(path.to_str().unwrap())
        .await
        .unwrap();
    let applied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE success = 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(applied as usize, pocketcloud_coordinator::MIGRATOR.iter().count());
}
