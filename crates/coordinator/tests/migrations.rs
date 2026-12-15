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
             INSERT INTO sessions VALUES ('th1', 'u1', 7);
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
    // Activity starts from when each file was created.
    let touched: Vec<(i64, i64)> = sqlx::query_as("SELECT created_at, touched_at FROM files ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(touched, vec![(1, 1), (2, 2)]);
    let device = sqlx::query("SELECT name, quota_bytes, node_id, node_addr FROM devices WHERE id = 'd1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(device.get::<String, _>("name"), "android");
    assert_eq!(device.get::<i64, _>("quota_bytes"), 100);
    // No network identity yet: the device adopts one on its first heartbeat.
    assert_eq!(device.get::<Option<String>, _>("node_id"), None);
    assert_eq!(device.get::<String, _>("node_addr"), "");

    // Existing sign-ins survive, with an id and a last-used time.
    let (id, last_used, client): (Option<String>, i64, String) =
        sqlx::query_as("SELECT id, last_used_at, client FROM sessions WHERE token_hash = 'th1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(id.map(|i| i.len()), Some(16));
    assert_eq!((last_used, client.as_str()), (7, ""));

    // Devices' copies of the library: an upgraded account has had no change
    // yet, and only real changes give it new revisions.
    let revisions = || async {
        sqlx::query_as::<_, (String, String)>(
            "SELECT library, peers FROM library_revisions WHERE user_id = 'u1'",
        )
        .fetch_optional(&pool)
        .await
        .unwrap()
    };
    assert_eq!(revisions().await, None);
    let run = |sql: &'static str| async {
        sqlx::query(sql).execute(&pool).await.unwrap();
    };
    run("UPDATE devices SET last_seen = 99, disk_free_bytes = 5, signed_off = 1 WHERE id = 'd1'").await;
    run("UPDATE files SET touched_at = 50").await;
    assert_eq!(revisions().await, None, "presence and activity aren't changes");
    run("UPDATE devices SET node_addr = 'somewhere' WHERE id = 'd1'").await;
    let (library, peers) = revisions().await.expect("a revision");
    assert_eq!(library, "", "an address is only the devices' business");
    assert_eq!(peers.len(), 16);
    run("UPDATE devices SET node_addr = 'somewhere' WHERE id = 'd1'").await;
    assert_eq!(
        revisions().await,
        Some((library.clone(), peers.clone())),
        "the same address again"
    );
    run("UPDATE files SET name = 'b.jpg' WHERE id = 'f1'").await;
    let (renamed, same_peers) = revisions().await.unwrap();
    assert_eq!(renamed.len(), 16);
    assert_eq!(same_peers, peers);
    run("UPDATE files SET name = 'c.jpg' WHERE id = 'f1'").await;
    assert_ne!(
        revisions().await.unwrap().0,
        renamed,
        "every change gets a new revision"
    );

    // Device names are unique among active devices only.
    let add = |id: &'static str| {
        sqlx::query(
            "INSERT INTO devices (id, user_id, name, platform, token_hash, endpoint, quota_bytes, created_at)
             VALUES (?, 'u1', 'android', 'android', ?, 'http://x', 1, 1)",
        )
        .bind(id)
        .bind(format!("hash-{id}"))
    };
    assert!(
        add("d2").execute(&pool).await.is_err(),
        "two active devices can't share a name"
    );
    sqlx::query("UPDATE devices SET removed_at = 5 WHERE id = 'd1'")
        .execute(&pool)
        .await
        .unwrap();
    add("d2")
        .execute(&pool)
        .await
        .expect("a removed device's name can be reused");

    // Foreign keys are enforced again after the upgrade.
    let orphan = sqlx::query(
        "INSERT INTO files VALUES ('f9', 'u1', 'x', 1, 'h', 'no-such-device', 'available', 1, '')",
    )
    .execute(&pool)
    .await;
    assert!(orphan.is_err(), "foreign keys must be enforced");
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
