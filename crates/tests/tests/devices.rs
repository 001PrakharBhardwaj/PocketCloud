//! Device management: rename, quota, removal, and devices written off as lost.

use pocketcloud::commands;
use pocketcloud_proto::*;
use pocketcloud_tests::*;

fn device<'a>(list: &'a [DeviceInfo], name: &str) -> &'a DeviceInfo {
    list.iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("no device {name}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rename_device() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let file = upload(&laptop, "android", None, "a.jpg", 100).await;

    commands::device_rename(&laptop.home, "android".into(), "old-phone".into())
        .await
        .unwrap();
    let api = laptop.client();
    assert!(devices(&api).await.iter().any(|d| d.name == "old-phone"));
    assert_eq!(file_named(&api, "a.jpg").await.host_device_name, "old-phone");
    // The renamed device keeps working under its new name.
    upload(&laptop, "old-phone", None, "b.jpg", 100).await;
    assert_eq!(android.stored_ids().len(), 2);
    assert!(android.stored_ids().contains(&file.id));

    // Renaming the device you're on also updates its own settings.
    commands::device_rename(&laptop.home, "this".into(), "work-laptop".into())
        .await
        .unwrap();
    assert_eq!(laptop.home.load().unwrap().device.unwrap().name, "work-laptop");

    let msg = err_text(commands::device_rename(&laptop.home, "old-phone".into(), "work-laptop".into()).await);
    assert!(msg.contains("already have a device named 'work-laptop'"), "{msg}");
    for bad in ["this", "SELF", "a/b", ""] {
        assert!(
            commands::device_rename(&laptop.home, "old-phone".into(), bad.into())
                .await
                .is_err(),
            "{bad}"
        );
    }
    let msg = err_text(commands::device_rename(&laptop.home, "nope".into(), "x".into()).await);
    assert!(msg.contains("no device named 'nope'"), "{msg}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn change_quota() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let _android = cloud.device("android", "1GB").await;
    upload(&laptop, "android", None, "a.jpg", 3000).await;

    // Shrinking below what's stored keeps the files but stops new uploads.
    commands::device_quota(&laptop.home, "android".into(), "2KB".into())
        .await
        .unwrap();
    let d = devices(&laptop.client()).await;
    assert_eq!(device(&d, "android").quota_bytes, 2048);
    assert_eq!(device(&d, "android").free_bytes, 0);
    assert!(file_named(&laptop.client(), "a.jpg").await.available);
    let work = tempfile::tempdir().unwrap();
    let f = make_file(work.path(), "b.jpg", 10, 1);
    let msg = err_text(commands::put(&laptop.home, f.clone(), "android".into(), None, None).await);
    assert!(msg.contains("not enough space"), "{msg}");

    commands::device_quota(&laptop.home, "android".into(), "10KB".into())
        .await
        .unwrap();
    let d = devices(&laptop.client()).await;
    assert_eq!(device(&d, "android").free_bytes, 10 * 1024 - 3000);
    commands::put(&laptop.home, f, "android".into(), None, None)
        .await
        .unwrap();

    assert!(
        commands::device_quota(&laptop.home, "android".into(), "lots".into())
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remove_empty_device_and_rejoin() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut iphone = cloud.device("iphone", "1GB").await;
    let old_client = iphone.client();

    commands::device_remove(&laptop.home, "iphone".into(), false, None)
        .await
        .unwrap();
    let msg = format!("{:#}", iphone.wait_exit().await.unwrap_err());
    assert!(msg.contains("removed from your cloud"), "{msg}");
    assert!(
        iphone.home.load().unwrap().device.is_none(),
        "registration forgotten"
    );
    assert!(devices(&laptop.client()).await.iter().all(|d| d.name != "iphone"));
    let r: anyhow::Result<Vec<FileInfo>> = old_client.get("/api/files").await;
    assert_eq!(
        pocketcloud::api::failure_status(&r.unwrap_err()),
        Some(401),
        "access revoked"
    );

    // The same phone can join again, even under the same name.
    iphone.rejoin("iphone").await;
    iphone.start().await;
    upload(&laptop, "iphone", None, "a.jpg", 10).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_a_device_with_files_needs_a_decision() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    upload(&laptop, "android", None, "a.jpg", 100).await;

    let msg = err_text(commands::device_remove(&laptop.home, "android".into(), false, None).await);
    assert!(
        msg.contains("still stores 1 file") && msg.contains("--lost"),
        "{msg}"
    );
    assert!(android.is_running());
    assert!(file_named(&laptop.client(), "a.jpg").await.available);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remove_lost_device_while_online() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    commands::mkdir(&laptop.home, "Photos".into()).await.unwrap();
    let a = upload(&laptop, "android", Some("Photos"), "a.jpg", 100).await;
    let b = upload(&laptop, "android", None, "b.jpg", 200).await;
    let keep = upload(&laptop, "laptop", None, "keep.jpg", 300).await;

    commands::device_remove(&laptop.home, "android".into(), true, None)
        .await
        .unwrap();

    // The files stay listed, marked lost, and can't be downloaded.
    let api = laptop.client();
    let lost = file_named(&api, "a.jpg").await;
    assert_eq!(lost.state, FileState::Lost);
    assert!(!lost.available);
    let work = tempfile::tempdir().unwrap();
    let msg = err_text(commands::get(&laptop.home, "Photos/a.jpg".into(), Some(work.path().join("x"))).await);
    assert!(msg.contains("removed from your cloud as lost"), "{msg}");

    // The phone stops and sets its files aside instead of deleting them.
    let msg = format!("{:#}", android.wait_exit().await.unwrap_err());
    assert!(msg.contains("nothing was deleted"), "{msg}");
    assert!(android.stored_ids().is_empty());
    let aside: Vec<_> = std::fs::read_dir(android.home.root.clone())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("removed-"))
        .collect();
    assert_eq!(aside.len(), 1);
    let mut kept: Vec<String> = std::fs::read_dir(aside[0].path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    kept.sort();
    let mut expected = vec![a.id.clone(), b.id.clone()];
    expected.sort();
    assert_eq!(kept, expected);

    // Lost files can be reorganised or deleted; deleting is immediate.
    commands::mv(&laptop.home, "Photos/a.jpg".into(), "a-lost.jpg".into())
        .await
        .unwrap();
    commands::remove(&laptop.home, "b.jpg".into(), false)
        .await
        .unwrap();
    let names: Vec<String> = files(&api).await.into_iter().map(|f| f.name).collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"a-lost.jpg".to_string()) && names.contains(&"keep.jpg".to_string()));
    assert!(file_named(&api, "keep.jpg").await.available);
    assert_eq!(laptop.stored_ids(), vec![keep.id]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lost_device_that_comes_back_is_refused() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    let a = upload(&laptop, "android", None, "a.jpg", 100).await;
    android.stop().await.unwrap();

    commands::device_remove(&laptop.home, "android".into(), true, None)
        .await
        .unwrap();
    assert_eq!(file_named(&laptop.client(), "a.jpg").await.state, FileState::Lost);

    // Switched back on, it learns it was removed and keeps its data aside.
    let msg = format!("{:#}", android.run_expecting_exit().await.unwrap_err());
    assert!(msg.contains("removed from your cloud"), "{msg}");
    assert!(android.stored_ids().is_empty());
    assert!(android.home.load().unwrap().device.is_none());

    // Rejoining gives a fresh, empty device; the old file stays marked lost.
    android.rejoin("android").await;
    android.start().await;
    let api = laptop.client();
    assert_eq!(file_named(&api, "a.jpg").await.state, FileState::Lost);
    assert!(!android.stored_ids().contains(&a.id));
    upload(&laptop, "android", None, "new.jpg", 10).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_uploads_to_a_lost_device_disappear() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let _android = cloud.device("android", "1GB").await;
    let api = laptop.client();
    let target = device(&devices(&api).await, "android").id.clone();
    let _: TransferTicket = api
        .post(
            "/api/uploads",
            &CreateUploadRequest {
                name: "half.bin".into(),
                size: 5,
                blake3: blake3::hash(b"hello").to_hex().to_string(),
                target_device_id: target,
                folder_id: String::new(),
                client_node_id: "0".repeat(64),
            },
        )
        .await
        .unwrap();
    assert_eq!(files(&api).await.len(), 1);
    commands::device_remove(&laptop.home, "android".into(), true, None)
        .await
        .unwrap();
    assert!(
        files(&api).await.is_empty(),
        "an upload that never finished is not a lost file"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn registering_retires_the_sign_in_session() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let dir = tempfile::tempdir().unwrap();
    let home = pocketcloud::config::Home::new(Some(dir.path().to_path_buf())).unwrap();
    commands::auth(
        &home,
        cloud.url.clone(),
        EMAIL.into(),
        Some(PASSWORD.into()),
        false,
    )
    .await
    .unwrap();
    let session = home.load().unwrap().user_token.unwrap();
    commands::register(&home, "tablet".into(), "test".into(), "1GB".into())
        .await
        .unwrap();

    let config = home.load().unwrap();
    assert!(
        config.user_token.is_none(),
        "the device token replaces the session"
    );
    let old = pocketcloud::api::Coordinator::new(&cloud.url, Some(session));
    let r: anyhow::Result<Vec<DeviceInfo>> = old.get("/api/devices").await;
    assert_eq!(pocketcloud::api::failure_status(&r.unwrap_err()), Some(401));
    let _: Vec<DeviceInfo> = commands::user_client(&config)
        .unwrap()
        .get("/api/devices")
        .await
        .unwrap();

    // Removing this device from itself forgets the registration locally too.
    commands::device_remove(&home, "this".into(), false, None)
        .await
        .unwrap();
    assert!(home.load().unwrap().device.is_none());
}
