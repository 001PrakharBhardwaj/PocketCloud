//! Self-checking storage: devices compare what is on their disk with the
//! library, so missing files are flagged and stray files are set aside.

use pocketcloud::commands;
use pocketcloud_proto::*;
use pocketcloud_tests::*;
use std::time::{Duration, SystemTime};

const CHECK_EVERY: Duration = Duration::from_millis(200);

/// A device whose node checks its storage several times a second.
async fn checking_device(cloud: &Cloud, name: &str) -> Device {
    let mut d = cloud.registered_device(name, "1GB").await;
    d.inventory_interval = CHECK_EVERY;
    d.start().await;
    d
}

async fn wait_for_state(api: &pocketcloud::api::Coordinator, name: &str, state: FileState) -> FileInfo {
    wait_for(&format!("{name} to be {}", state.as_str()), || async {
        let f = file_named(api, name).await;
        (f.state == state).then_some(f)
    })
    .await
}

async fn report(dev: &Device, files: Vec<InventoryEntry>) -> InventoryResponse {
    dev.client()
        .post("/api/devices/inventory", &InventoryRequest { files })
        .await
        .expect("inventory")
}

fn entry(id: &str, size: u64) -> InventoryEntry {
    InventoryEntry { id: id.into(), size }
}

#[tokio::test]
async fn a_missing_file_is_flagged_and_comes_back() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = checking_device(&cloud, "android").await;
    let file = upload(&laptop, "android", None, "a.jpg", 4000).await;
    let blob = android.blob_path(&file.id);
    let original = std::fs::read(&blob).unwrap();
    let api = laptop.client();

    // The bytes vanish from the phone (say, its SD card was swapped).
    let aside = android.dir.path().join("elsewhere");
    std::fs::rename(&blob, &aside).unwrap();
    let f = wait_for_state(&api, "a.jpg", FileState::Missing).await;
    assert!(!f.available);
    assert_eq!(commands::status_text(&f), "missing from device");
    let msg = err_text(commands::get(&laptop.home, "a.jpg".into(), Some(laptop.dir.path().join("x"))).await);
    assert!(msg.contains("'a.jpg' is missing from 'android'"), "{msg}");
    let msg = err_text(commands::relocate(&laptop.home, "a.jpg".into(), "laptop".into(), true).await);
    assert!(
        msg.contains("missing from 'android', so it can't be moved"),
        "{msg}"
    );
    // Its space stays assigned: it may come back.
    let d = devices(&api).await;
    assert_eq!(d.iter().find(|d| d.name == "android").unwrap().used_bytes, 4000);
    let report = commands::status_report(&d, &library(&api).await, now_secs());
    assert!(report.contains("1  missing from their device"), "{report}");
    assert!(report.contains("a.jpg: missing from 'android'"), "{report}");

    // It's put back: available again, same bytes.
    std::fs::rename(&aside, &blob).unwrap();
    wait_for_state(&api, "a.jpg", FileState::Available).await;
    let out = laptop.dir.path().join("a.jpg");
    commands::get(&laptop.home, "a.jpg".into(), Some(out.clone()))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), original);
    let report = commands::status_report(&devices(&api).await, &library(&api).await, now_secs());
    assert!(report.contains("No problems found"), "{report}");

    // A file of the wrong size counts as missing too, and is never deleted.
    std::fs::write(&blob, &original[..100]).unwrap();
    wait_for_state(&api, "a.jpg", FileState::Missing).await;
    assert_eq!(std::fs::read(&blob).unwrap().len(), 100);
    std::fs::write(&blob, &original).unwrap();
    wait_for_state(&api, "a.jpg", FileState::Available).await;
}

#[tokio::test]
async fn unexpected_files_are_set_aside_not_deleted() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let file = upload(&laptop, "laptop", None, "keep.jpg", 1000).await;
    let mut android = cloud.registered_device("android", "1GB").await;
    android.inventory_interval = CHECK_EVERY;
    std::fs::create_dir_all(android.home.blobs()).unwrap();

    // Left-overs on the phone: a file the library has never heard of, a file
    // that belongs to the laptop, and something that isn't ours at all.
    let stray = "6f1c1e7a-1111-4a2b-9c3d-0123456789ab";
    std::fs::write(android.blob_path(stray), b"stray").unwrap();
    std::fs::write(android.blob_path(&file.id), b"not the real one").unwrap();
    std::fs::write(android.blob_path("notes.txt"), b"mine").unwrap();
    android.start().await;

    wait_for("strays to be set aside", || async {
        (android.stored_ids() == vec!["notes.txt".to_string()]).then_some(())
    })
    .await;
    let orphaned = android.home.orphaned();
    assert_eq!(std::fs::read(orphaned.join(stray)).unwrap(), b"stray");
    assert_eq!(
        std::fs::read(orphaned.join(&file.id)).unwrap(),
        b"not the real one"
    );
    // The real file is untouched.
    let api = laptop.client();
    assert!(file_named(&api, "keep.jpg").await.available);
    assert_eq!(laptop.stored_ids(), vec![file.id.clone()]);

    // Set-aside files are deleted after a week; newer ones are kept.
    let old = orphaned.join(stray);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(8 * 24 * 3600))
        .unwrap();
    wait_for("the old stray to be deleted", || async {
        (!old.exists()).then_some(())
    })
    .await;
    assert!(orphaned.join(&file.id).exists());
}

#[tokio::test]
async fn files_in_transit_are_never_orphans() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    let slow = cloud.registered_device("slow", "1GB").await;
    let _: HeartbeatResponse = slow
        .client()
        .post(
            "/api/devices/heartbeat",
            &HeartbeatRequest {
                endpoint: format!("http://127.0.0.1:{}", slow.port),
                disk_free_bytes: 1 << 40,
            },
        )
        .await
        .unwrap();
    let api = laptop.client();
    let a = upload(&laptop, "android", None, "a.jpg", 1000).await;
    let b = upload(&laptop, "android", None, "b.jpg", 1000).await;
    let slow_id = devices(&api)
        .await
        .into_iter()
        .find(|d| d.name == "slow")
        .unwrap()
        .id;
    let r: RelocationInfo = api
        .post(
            &format!("/api/files/{}/relocate", a.id),
            &RelocateRequest {
                target_device_id: slow_id,
            },
        )
        .await
        .unwrap();

    // Mid-move, the target may already hold the file: not an orphan. Another
    // device's file is.
    let resp = report(&slow, vec![entry(&a.id, 1000), entry(&b.id, 1000)]).await;
    assert_eq!(resp.orphans, vec![b.id.clone()]);
    assert_eq!((resp.missing, resp.restored), (0, 0));

    // The source vanishes before it hears its copy is no longer needed.
    android.kill().await;
    let source: RelocationSource = slow
        .client()
        .post_empty(&format!("/api/relocations/{}/source", r.id))
        .await
        .unwrap();
    let _: OkResponse = slow
        .client()
        .post(
            &format!("/api/relocations/{}/complete", r.id),
            &CommitRequest {
                blake3: source.blake3.clone(),
            },
        )
        .await
        .unwrap();
    // Now it lives on "slow"; if slow doesn't have it, it's missing...
    let resp = report(&slow, vec![]).await;
    assert_eq!((resp.missing, resp.restored), (1, 0));
    assert_eq!(file_named(&api, "a.jpg").await.state, FileState::Missing);
    let resp = report(&slow, vec![entry(&a.id, 1000)]).await;
    assert_eq!((resp.missing, resp.restored, resp.orphans.len()), (0, 1, 0));
    assert_eq!(file_named(&api, "a.jpg").await.state, FileState::Available);

    // ...and the old copy on the source isn't an orphan either: the delete
    // queued for it takes care of it, through the normal path.
    let resp = report(&android, vec![entry(&a.id, 1000), entry(&b.id, 1000)]).await;
    assert!(resp.orphans.is_empty(), "{:?}", resp.orphans);
    assert_eq!((resp.missing, resp.restored), (0, 0));
}

#[tokio::test]
async fn dealing_with_missing_files() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = checking_device(&cloud, "android").await;
    let a = upload(&laptop, "android", None, "a.jpg", 1000).await;
    let b = upload(&laptop, "android", None, "b.jpg", 1000).await;
    upload(&laptop, "android", None, "c.jpg", 1000).await;
    std::fs::remove_file(android.blob_path(&a.id)).unwrap();
    std::fs::remove_file(android.blob_path(&b.id)).unwrap();
    let api = laptop.client();
    wait_for_state(&api, "a.jpg", FileState::Missing).await;
    wait_for_state(&api, "b.jpg", FileState::Missing).await;

    // A device with missing files can't be emptied by moving them...
    let msg =
        err_text(commands::device_remove(&laptop.home, "android".into(), false, Some("laptop".into())).await);
    assert!(msg.contains("2 files on 'android' are missing"), "{msg}");
    let msg = err_text(commands::device_remove(&laptop.home, "android".into(), false, None).await);
    assert!(msg.contains("still stores 3 file(s)"), "{msg}");

    // ...but a missing file can be deleted like any other.
    commands::remove(&laptop.home, "a.jpg".into(), false)
        .await
        .unwrap();
    wait_for("a.jpg to be gone", || async {
        files(&api).await.iter().all(|f| f.name != "a.jpg").then_some(())
    })
    .await;

    // Written off as lost, missing files become lost too.
    android.stop().await.unwrap();
    commands::device_remove(&laptop.home, "android".into(), true, None)
        .await
        .unwrap();
    for name in ["b.jpg", "c.jpg"] {
        assert_eq!(file_named(&api, name).await.state, FileState::Lost);
    }
    let report = commands::status_report(&devices(&api).await, &library(&api).await, now_secs());
    assert!(report.contains("2  lost (device removed)"), "{report}");
    assert!(report.contains("b.jpg: lost with 'android'"), "{report}");
}
