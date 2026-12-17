//! Backups of the coordinator: the owner's devices keep recent snapshots of its
//! database, and a lost coordinator can be rebuilt from one, with the same
//! identity, so the devices find it again.

use pocketcloud::api::Coordinator;
use pocketcloud::commands;
use pocketcloud::node::{held_backups, HeldBackup, KEEP_BACKUPS};
use pocketcloud_coordinator::backup;
use pocketcloud_proto::*;
use pocketcloud_tests::*;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection};
use std::path::{Path, PathBuf};

/// How many stored (not still uploading) files named `name` a backup knows of.
async fn files_named(backup: &Path, name: &str) -> i64 {
    let mut conn = SqliteConnectOptions::new()
        .filename(backup)
        .read_only(true)
        .connect()
        .await
        .unwrap();
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM files WHERE name = ? AND state = 'available'")
        .bind(name)
        .fetch_one(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
    n
}

/// Wait until `dev` keeps a backup that knows of a file called `name`.
async fn backup_with(dev: &Device, name: &str) -> HeldBackup {
    let dir = dev.home.backups();
    let name = name.to_string();
    wait_for(&format!("{} to keep a backup with {name}", dev.name), || {
        let dir = dir.clone();
        let name = name.clone();
        async move {
            let newest = held_backups(&dir).into_iter().next()?;
            (files_named(&newest.path, &name).await > 0).then_some(newest)
        }
    })
    .await
}

fn held_names(dev: &Device) -> Vec<PathBuf> {
    held_backups(&dev.home.backups())
        .into_iter()
        .map(|b| b.path)
        .collect()
}

fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owners_devices_keep_backups_of_the_coordinator() {
    let cloud = Cloud::start_with(backing_up()).await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    upload(&laptop, "android", None, "holiday.jpg", 5000).await;

    for dev in [&laptop, &android] {
        let backup = backup_with(dev, "holiday.jpg").await;
        let mut conn = SqliteConnectOptions::new()
            .filename(&backup.path)
            .read_only(true)
            .connect()
            .await
            .unwrap();
        // It holds the coordinator's key, so a restored coordinator keeps its identity...
        let (key,): (String,) = sqlx::query_as("SELECT coordinator_key FROM pocketcloud_backup")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        let real = std::fs::read_to_string(cloud.dir.path().join("coordinator.key")).unwrap();
        assert_eq!(key.trim(), real.trim());
        // ...the devices, and no short-lived permissions.
        let (devices,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM devices")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(devices, 2);
        let (tickets,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM tickets")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(tickets, 0);
        conn.close().await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&backup.path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "only this user may read a backup");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_real_changes_make_new_backups() {
    let cloud = Cloud::start_with(backing_up()).await;
    cloud.signup().await;
    let android = cloud.device("android", "1GB").await;
    upload(&android, "this", None, "a.txt", 10).await;
    backup_with(&android, "a.txt").await;
    let before = held_names(&android);

    // Many heartbeats and backup checks: devices come and go, nothing else changes.
    tokio::time::sleep(BACKUP_CHECK * 10).await;
    // (Pruning the oldest may finish in the meantime, so compare what's new.)
    let later = held_names(&android);
    assert!(
        later.iter().all(|name| before.contains(name)),
        "no new backup without a change: {later:?} after {before:?}"
    );
    assert_eq!(later[0], before[0]);

    // A real change: a new backup arrives.
    upload(&android, "this", None, "b.txt", 10).await;
    backup_with(&android, "b.txt").await;
    let after = held_names(&android);
    assert_ne!(after[0], before[0], "a new backup is the newest");
    assert!(!before.contains(&after[0]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_keeps_only_the_newest_backups() {
    let cloud = Cloud::start_with(backing_up()).await;
    cloud.signup().await;
    let android = cloud.device("android", "1GB").await;
    for n in 0..KEEP_BACKUPS + 2 {
        upload(&android, "this", None, &format!("file-{n}.txt"), 10).await;
        backup_with(&android, &format!("file-{n}.txt")).await;
    }
    let held = held_backups(&android.home.backups());
    assert_eq!(held.len(), KEEP_BACKUPS);
    assert_eq!(
        files_named(&held[0].path, &format!("file-{}.txt", KEEP_BACKUPS + 1)).await,
        1
    );
    // Nothing half-written is left behind.
    let leftovers = std::fs::read_dir(android.home.backups()).unwrap().count();
    assert_eq!(leftovers, KEEP_BACKUPS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_owners_devices_get_backups() {
    let cloud = Cloud::start_with(backing_up()).await;
    cloud.signup().await;
    let android = cloud.device("android", "1GB").await;
    upload(&android, "this", None, "mine.txt", 10).await;
    backup_with(&android, "mine.txt").await;

    // Someone else with an account on the same coordinator, and a device.
    let api = Coordinator::new(&cloud.url, None);
    let other: TokenResponse = api
        .post(
            "/api/signup",
            &AuthRequest {
                email: "other@example.com".into(),
                password: "another-password".into(),
            },
        )
        .await
        .unwrap();
    let other = Coordinator::new(&cloud.url, Some(other.token));
    let node_id = "ab".repeat(32);
    let joined: RegisterDeviceResponse = other
        .post(
            "/api/devices",
            &RegisterDeviceRequest {
                name: "their-phone".into(),
                platform: "android".into(),
                quota_bytes: 1 << 30,
                node_id: node_id.clone(),
            },
        )
        .await
        .unwrap();
    let their_device = Coordinator::new(&cloud.url, Some(joined.device_token));
    let beat: HeartbeatResponse = their_device
        .post(
            "/api/devices/heartbeat",
            &HeartbeatRequest {
                node_id,
                node_addr: String::new(),
                disk_free_bytes: 1 << 30,
                receiving: vec![],
            },
        )
        .await
        .unwrap();
    assert!(beat.backup.is_none(), "not offered to another account's devices");
    let (status, _) = their_device
        .forward(reqwest::Method::GET, "/api/backup", None)
        .await
        .unwrap();
    assert_eq!(status, 403);
    // Nor to a signed-in person: only devices hold backups.
    let (status, _) = cloud
        .owner()
        .await
        .forward(reqwest::Method::GET, "/api/backup", None)
        .await
        .unwrap();
    assert_eq!(status, 401);
    let (status, body) = android
        .client()
        .forward(reqwest::Method::GET, "/api/backup", None)
        .await
        .unwrap();
    assert_eq!(status, 200);
    assert!(!body.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_coordinator_is_rebuilt_from_a_devices_backup() {
    let cloud = Cloud::start_with(backing_up()).await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    let work = tempfile::tempdir().unwrap();
    let photo = write_file(work.path(), "photo.jpg", &[7u8; 20_000]);
    commands::mkdir(&laptop.home, "Photos".into()).await.unwrap();
    commands::put(&laptop.home, photo, "android".into(), Some("Photos".into()), None)
        .await
        .unwrap();
    let backup = backup_with(&android, "photo.jpg").await;
    // Kept somewhere safe, as the user would: later backups replace this one.
    let kept = work.path().join("rescue.pcbackup");
    std::fs::copy(&backup.path, &kept).unwrap();

    // Added after that backup: the restored coordinator won't know it.
    let late = write_file(work.path(), "late.txt", b"added after the backup");
    commands::put(&laptop.home, late, "android".into(), None, None)
        .await
        .unwrap();
    let late_id = file_named(&cloud.owner().await, "late.txt").await.id;

    // The coordinator's machine is lost: its folder is gone.
    let address = cloud.address();
    let old_url = cloud.url.clone();
    drop(cloud.shut_down().await);

    // A new machine, from the backup the phone kept.
    let new_home = tempfile::tempdir().unwrap();
    let db = new_home.path().join("coordinator.db");
    let key = new_home.path().join("coordinator.key");
    let restored = backup::restore(&kept, &db, &key, false).await.unwrap();
    assert_eq!((restored.accounts, restored.devices, restored.files), (1, 2, 1));
    assert!(restored.replaced.is_empty());
    let cloud = Cloud::start_in(new_home, backing_up(), Some(address)).await;
    assert_eq!(cloud.url, old_url, "same identity, same address");

    // Everyone signs in as before; the devices reconnect by themselves.
    let owner = cloud.owner().await;
    wait_for("both devices back online", || {
        let owner = owner.clone();
        async move {
            let list = devices(&owner).await;
            (list.len() == 2 && list.iter().all(|d| d.online)).then_some(())
        }
    })
    .await;
    let out = work.path().join("photo-again.jpg");
    commands::get(&laptop.home, "Photos/photo.jpg".into(), Some(out.clone()))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), vec![7u8; 20_000]);

    // The file added after the backup is set aside on its device, not deleted.
    assert!(files(&owner).await.iter().all(|f| f.name != "late.txt"));
    android.stop().await.unwrap();
    android.start().await;
    let aside = android.home.orphaned().join(&late_id);
    wait_for("the unknown file set aside", || {
        let aside = aside.clone();
        async move { aside.exists().then_some(()) }
    })
    .await;
    assert_eq!(std::fs::read(&aside).unwrap(), b"added after the backup");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restoring_never_overwrites_without_being_told_to() {
    let cloud = Cloud::start_with(backing_up()).await;
    cloud.signup().await;
    let android = cloud.device("android", "1GB").await;
    upload(&android, "this", None, "a.txt", 10).await;
    let backup = backup_with(&android, "a.txt").await;

    let target = tempfile::tempdir().unwrap();
    let db = target.path().join("coordinator.db");
    let key = target.path().join("coordinator.key");
    backup::restore(&backup.path, &db, &key, false).await.unwrap();
    let msg = err_text(backup::restore(&backup.path, &db, &key, false).await);
    assert!(msg.contains("--force"), "{msg}");
    // Something written to the restored database, to find again in the kept copy.
    let pool = pocketcloud_coordinator::open_db(db.to_str().unwrap())
        .await
        .unwrap();
    sqlx::query("UPDATE files SET name = 'renamed-before-replacing.txt'")
        .execute(&pool)
        .await
        .unwrap();
    // As a coordinator that crashed leaves it: the change is still only in the
    // WAL, and nothing has the files open. (Copied while the pool is open,
    // before anything merges the WAL; restore runs only once the coordinator
    // has stopped.)
    let crashed = tempfile::tempdir().unwrap();
    for name in ["coordinator.db", "coordinator.db-wal", "coordinator.key"] {
        std::fs::copy(target.path().join(name), crashed.path().join(name)).unwrap();
    }
    pool.close().await;
    let db = crashed.path().join("coordinator.db");
    let key = crashed.path().join("coordinator.key");
    assert!(
        crashed
            .path()
            .join("coordinator.db-wal")
            .metadata()
            .unwrap()
            .len()
            > 0
    );
    let restored = backup::restore(&backup.path, &db, &key, true).await.unwrap();
    assert_eq!(
        restored.replaced.len(),
        2,
        "the old database and key are kept: {restored:?}"
    );
    for aside in &restored.replaced {
        assert!(aside.exists());
    }
    // The kept database is complete, recent changes included.
    let kept = pocketcloud_coordinator::open_db(restored.replaced[0].to_str().unwrap())
        .await
        .unwrap();
    let (name,): (String,) = sqlx::query_as("SELECT name FROM files")
        .fetch_one(&kept)
        .await
        .unwrap();
    assert_eq!(name, "renamed-before-replacing.txt");
    kept.close().await;

    // Not a backup: refused, and nothing is touched.
    let elsewhere = tempfile::tempdir().unwrap();
    let junk = write_file(elsewhere.path(), "junk.pcbackup", b"definitely not a database");
    let msg = err_text(
        backup::restore(
            &junk,
            &elsewhere.path().join("c.db"),
            &elsewhere.path().join("c.key"),
            false,
        )
        .await,
    );
    assert!(msg.contains("not a PocketCloud backup"), "{msg}");
    // A database, but not a backup (no key in it).
    let plain = cloud.dir.path().join("coordinator.db");
    let msg = err_text(
        backup::restore(
            &plain,
            &elsewhere.path().join("c.db"),
            &elsewhere.path().join("c.key"),
            false,
        )
        .await,
    );
    assert!(msg.contains("not a PocketCloud backup"), "{msg}");
    assert!(!elsewhere.path().join("c.db").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backup_written_by_hand_restores_the_same_cloud() {
    let cloud = Cloud::start_with(backing_up()).await;
    cloud.signup().await;
    let android = cloud.device("android", "1GB").await;
    upload(&android, "this", None, "a.txt", 10).await;
    let key = std::fs::read_to_string(cloud.dir.path().join("coordinator.key")).unwrap();
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("export.pcbackup");
    let pool = cloud.db().await;
    let info = backup::snapshot(&pool, &key, &file).await.unwrap();
    pool.close().await;
    assert_eq!(info.size, std::fs::metadata(&file).unwrap().len());
    assert_eq!(
        info.blake3,
        blake3::hash(&std::fs::read(&file).unwrap()).to_hex().to_string()
    );
    let restored = backup::restore(&file, &out.path().join("c.db"), &out.path().join("c.key"), false)
        .await
        .unwrap();
    assert_eq!((restored.accounts, restored.devices, restored.files), (1, 1, 1));
    assert_eq!(
        std::fs::read_to_string(out.path().join("c.key")).unwrap().trim(),
        key.trim()
    );
}
