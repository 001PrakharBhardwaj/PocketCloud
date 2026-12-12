//! Phase 0 behaviour: storing on a chosen device, one copy, original quality,
//! capacity limits, offline devices and ticket checks.

use pocketcloud::commands;
use pocketcloud_proto::*;
use pocketcloud_tests::*;

#[tokio::test]
async fn upload_to_chosen_device_and_download_original_elsewhere() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "2GB").await;
    let iphone = cloud.device("iphone", "1GB").await;
    let work = tempfile::tempdir().unwrap();
    let photo = make_file(work.path(), "holiday.jpg", 3 * 1024 * 1024 + 17, 1);

    commands::put(&laptop.home, photo.clone(), "android".into(), None, None)
        .await
        .unwrap();

    let file = file_named(&laptop.client(), "holiday.jpg").await;
    assert_eq!(file.host_device_name, "android");
    assert_eq!(file.state, FileState::Available);
    assert!(file.available);
    assert_eq!(
        android.stored_ids(),
        vec![file.id.clone()],
        "exactly one copy, on android"
    );
    assert!(laptop.stored_ids().is_empty() && iphone.stored_ids().is_empty());

    let out = work.path().join("from-iphone.jpg");
    commands::get(&iphone.home, "holiday.jpg".into(), Some(out.clone()))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), std::fs::read(&photo).unwrap());
}

#[tokio::test]
async fn store_on_this_device_and_empty_file() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let work = tempfile::tempdir().unwrap();
    let empty = make_file(work.path(), "empty.txt", 0, 2);

    commands::put(&laptop.home, empty, "this".into(), None, None)
        .await
        .unwrap();
    let file = file_named(&laptop.client(), "empty.txt").await;
    assert_eq!(file.size, 0);
    assert_eq!(laptop.stored_ids(), vec![file.id]);

    let out = work.path().join("copy.txt");
    commands::get(&laptop.home, "empty.txt".into(), Some(out.clone()))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap().len(), 0);
}

#[tokio::test]
async fn quota_is_enforced() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let _iphone = cloud.device("iphone", "1MB").await;
    let work = tempfile::tempdir().unwrap();
    let big = make_file(work.path(), "big.bin", 2 * 1024 * 1024, 3);

    let msg = err_text(commands::put(&laptop.home, big, "iphone".into(), None, None).await);
    assert!(msg.contains("not enough space on 'iphone'"), "{msg}");
    assert!(
        files(&laptop.client()).await.is_empty(),
        "nothing reserved after a refusal"
    );
}

#[tokio::test]
async fn offline_device_files_stay_listed_but_unavailable() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    let work = tempfile::tempdir().unwrap();
    let photo = make_file(work.path(), "a.jpg", 1000, 4);
    commands::put(&laptop.home, photo, "android".into(), None, None)
        .await
        .unwrap();

    android.stop().await.unwrap();
    let file = file_named(&laptop.client(), "a.jpg").await;
    assert!(!file.host_online && !file.available);
    let msg = err_text(commands::get(&laptop.home, "a.jpg".into(), Some(work.path().join("x"))).await);
    assert!(msg.contains("unavailable") && msg.contains("android"), "{msg}");
    let msg = err_text(
        commands::put(
            &laptop.home,
            work.path().join("a.jpg"),
            "android".into(),
            None,
            Some("b.jpg".into()),
        )
        .await,
    );
    assert!(msg.contains("offline"), "{msg}");

    android.start().await;
    assert!(file_named(&laptop.client(), "a.jpg").await.available);
    commands::get(&laptop.home, "a.jpg".into(), Some(work.path().join("x")))
        .await
        .unwrap();
}

#[tokio::test]
async fn crashed_device_goes_offline_after_timeout() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;

    android.kill().await;
    let api = laptop.client();
    wait_for("android to time out", || {
        let api = api.clone();
        async move {
            let d = devices(&api).await;
            d.iter().find(|d| d.name == "android" && !d.online).map(|_| ())
        }
    })
    .await;
}

#[tokio::test]
async fn delete_while_offline_is_applied_on_reconnect() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    let work = tempfile::tempdir().unwrap();
    commands::put(
        &laptop.home,
        make_file(work.path(), "a.jpg", 5000, 5),
        "android".into(),
        None,
        None,
    )
    .await
    .unwrap();
    commands::put(
        &laptop.home,
        make_file(work.path(), "b.jpg", 5000, 6),
        "android".into(),
        None,
        None,
    )
    .await
    .unwrap();
    let a = file_named(&laptop.client(), "a.jpg").await;
    let b = file_named(&laptop.client(), "b.jpg").await;

    android.stop().await.unwrap();
    commands::remove(&laptop.home, "a.jpg".into(), false)
        .await
        .unwrap();
    assert!(
        files(&laptop.client()).await.iter().all(|f| f.name != "a.jpg"),
        "gone from the library at once"
    );
    assert!(
        android.blob_path(&a.id).exists(),
        "bytes stay until the device reconnects"
    );

    android.start().await;
    let path = android.blob_path(&a.id);
    wait_for("android to delete a.jpg", || {
        let gone = !path.exists();
        async move { gone.then_some(()) }
    })
    .await;
    assert!(android.blob_path(&b.id).exists(), "other files untouched");
    let api = laptop.client();
    let used = devices(&api)
        .await
        .into_iter()
        .find(|d| d.name == "android")
        .unwrap()
        .used_bytes;
    assert_eq!(used, 5000, "space from the deleted file is released");
}

#[tokio::test]
async fn devices_refuse_transfers_without_valid_tickets() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let work = tempfile::tempdir().unwrap();
    commands::put(
        &laptop.home,
        make_file(work.path(), "a.jpg", 100, 7),
        "this".into(),
        None,
        None,
    )
    .await
    .unwrap();
    let id = laptop.stored_ids().remove(0);
    let base = format!("http://127.0.0.1:{}", laptop.port);
    let http = pocketcloud::api::http_client();

    let r = http.get(format!("{base}/blobs/{id}")).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let r = http
        .get(format!("{base}/blobs/{id}"))
        .header(TICKET_HEADER, "forged")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = http
        .get(format!("{base}/blobs/..%2Fconfig.json"))
        .header(TICKET_HEADER, "x")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = http
        .put(format!("{base}/blobs/{id}"))
        .header(TICKET_HEADER, "forged")
        .body("evil")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(
        std::fs::read(laptop.blob_path(&id)).unwrap().len(),
        100,
        "stored file untouched"
    );
}

#[tokio::test]
async fn accounts_are_isolated() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let work = tempfile::tempdir().unwrap();
    commands::put(
        &laptop.home,
        make_file(work.path(), "secret.txt", 10, 8),
        "this".into(),
        None,
        None,
    )
    .await
    .unwrap();

    let api = pocketcloud::api::Coordinator::new(&cloud.url, None);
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
    let other = pocketcloud::api::Coordinator::new(&cloud.url, Some(other.token));
    assert!(files(&other).await.is_empty());
    assert!(devices(&other).await.is_empty());
    let secret = file_named(&laptop.client(), "secret.txt").await;
    let r: anyhow::Result<TransferTicket> = other
        .post_empty(&format!("/api/files/{}/download", secret.id))
        .await;
    assert!(err_text(r).contains("not found"));
}
