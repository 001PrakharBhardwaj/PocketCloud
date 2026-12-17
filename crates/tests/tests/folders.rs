//! Folders organise the library independently of where files are stored.

use pocketcloud::commands;
use pocketcloud_proto::*;
use pocketcloud_tests::*;

async fn setup() -> (Cloud, Device, Device) {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    (cloud, laptop, android)
}

fn path_of(lib: &Library, id: &str) -> String {
    lib.file_path(lib.files.iter().find(|f| f.id == id).expect("file"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn folders_hold_files_from_any_device() {
    let (_cloud, laptop, android) = setup().await;
    commands::mkdir(&laptop.home, "Photos/2026/Goa".into())
        .await
        .unwrap();
    commands::mkdir(&laptop.home, "Photos/2026".into()).await.unwrap(); // already there: fine

    let beach = upload(&laptop, "android", Some("Photos/2026/Goa"), "beach.jpg", 2000).await;
    let fort = upload(&android, "laptop", Some("Photos/2026/Goa"), "fort.jpg", 3000).await;
    let lib = library(&laptop.client()).await;
    assert_eq!(lib.folders.len(), 3);
    assert_eq!(path_of(&lib, &beach.id), "Photos/2026/Goa/beach.jpg");
    assert_eq!(path_of(&lib, &fort.id), "Photos/2026/Goa/fort.jpg");
    assert_eq!(
        android.stored_ids(),
        vec![beach.id.clone()],
        "folders don't change where bytes live"
    );
    assert_eq!(laptop.stored_ids(), vec![fort.id.clone()]);

    let work = tempfile::tempdir().unwrap();
    let out = work.path().join("b.jpg");
    commands::get(
        &laptop.home,
        "Photos/2026/Goa/beach.jpg".into(),
        Some(out.clone()),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(&out).unwrap().len(), 2000);
    commands::get(&laptop.home, "fort.jpg".into(), Some(work.path().join("f.jpg")))
        .await
        .unwrap();

    for (path, recursive) in [
        (None, false),
        (Some("Photos/2026/Goa"), false),
        (Some("Photos"), true),
    ] {
        commands::list(&laptop.home, path.map(Into::into), recursive)
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn names_are_unique_within_a_folder_only() {
    let (_cloud, laptop, _android) = setup().await;
    commands::mkdir(&laptop.home, "A".into()).await.unwrap();
    commands::mkdir(&laptop.home, "B".into()).await.unwrap();
    upload(&laptop, "android", Some("A"), "x.jpg", 10).await;
    upload(&laptop, "android", Some("B"), "x.jpg", 10).await; // same name, other folder: fine
    upload(&laptop, "android", None, "x.jpg", 10).await;

    let work = tempfile::tempdir().unwrap();
    let file = make_file(work.path(), "x.jpg", 10, 1);
    let msg = err_text(
        commands::put(
            &laptop.home,
            file.clone(),
            "android".into(),
            Some("A".into()),
            None,
        )
        .await,
    );
    assert!(msg.contains("already a file named 'x.jpg' in 'A'"), "{msg}");

    // A file and a folder can't share a name either, in either direction.
    let msg = err_text(
        commands::put(
            &laptop.home,
            file.clone(),
            "android".into(),
            None,
            Some("A".into()),
        )
        .await,
    );
    assert!(msg.contains("already a folder named 'A'"), "{msg}");
    let msg = err_text(commands::mkdir(&laptop.home, "x.jpg".into()).await);
    assert!(msg.contains("is a file"), "{msg}");
    let msg = err_text(commands::mkdir(&laptop.home, "x.jpg/sub".into()).await);
    assert!(msg.contains("is a file"), "{msg}");

    // Nothing extra was reserved by the refused uploads.
    assert_eq!(library(&laptop.client()).await.files.len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bad_names_are_refused() {
    let (cloud, laptop, _android) = setup().await;
    let work = tempfile::tempdir().unwrap();
    let file = make_file(work.path(), "ok.jpg", 10, 1);
    for bad in ["a/b.jpg", "..", " lead.jpg", ""] {
        let r = commands::put(
            &laptop.home,
            file.clone(),
            "android".into(),
            None,
            Some(bad.into()),
        )
        .await;
        assert!(r.is_err(), "{bad:?} accepted");
    }
    assert!(commands::mkdir(&laptop.home, "a//b".into()).await.is_err());
    assert!(commands::mkdir(&laptop.home, "/".into()).await.is_err());

    // The server enforces the same rules if a client skips them.
    let api = cloud.owner().await;
    let r: anyhow::Result<FolderInfo> = api
        .post(
            "/api/folders",
            &CreateFolderRequest {
                parent_id: String::new(),
                name: "a/b".into(),
            },
        )
        .await;
    assert!(err_text(r).contains("slash"));
    assert!(library(&api).await.files.is_empty() && library(&api).await.folders.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn moving_and_renaming_changes_only_the_index() {
    let (_cloud, laptop, android) = setup().await;
    commands::mkdir(&laptop.home, "Inbox".into()).await.unwrap();
    commands::mkdir(&laptop.home, "Photos/Goa".into()).await.unwrap();
    let photo = upload(&laptop, "android", Some("Inbox"), "IMG_1.jpg", 5000).await;
    let blob_before = std::fs::read(android.blob_path(&photo.id)).unwrap();

    commands::mv(&laptop.home, "Inbox/IMG_1.jpg".into(), "Photos/Goa".into())
        .await
        .unwrap();
    commands::mv(
        &laptop.home,
        "Photos/Goa/IMG_1.jpg".into(),
        "Photos/Goa/beach.jpg".into(),
    )
    .await
    .unwrap();
    commands::mv(&laptop.home, "Photos/Goa".into(), "Inbox".into())
        .await
        .unwrap(); // folder into folder
    commands::mv(&laptop.home, "Inbox/Goa".into(), "Inbox/Goa 2026".into())
        .await
        .unwrap(); // rename folder

    let lib = library(&laptop.client()).await;
    assert_eq!(path_of(&lib, &photo.id), "Inbox/Goa 2026/beach.jpg");
    assert_eq!(
        std::fs::read(android.blob_path(&photo.id)).unwrap(),
        blob_before,
        "bytes untouched"
    );
    assert_eq!(android.stored_ids(), vec![photo.id.clone()]);

    // Moving to the top level.
    commands::mv(&laptop.home, "Inbox/Goa 2026/beach.jpg".into(), "/".into())
        .await
        .unwrap();
    assert_eq!(path_of(&library(&laptop.client()).await, &photo.id), "beach.jpg");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn impossible_moves_are_refused() {
    let (_cloud, laptop, _android) = setup().await;
    commands::mkdir(&laptop.home, "A/B/C".into()).await.unwrap();
    upload(&laptop, "android", Some("A"), "x.jpg", 10).await;
    upload(&laptop, "android", None, "x.jpg", 10).await;

    let msg = err_text(commands::mv(&laptop.home, "A".into(), "A/B/C".into()).await);
    assert!(msg.contains("inside itself"), "{msg}");
    let msg = err_text(commands::mv(&laptop.home, "A".into(), "A".into()).await);
    assert!(msg.contains("inside itself"), "{msg}");
    let msg = err_text(commands::mv(&laptop.home, "x.jpg".into(), "A".into()).await);
    assert!(msg.contains("already a file named 'x.jpg' in 'A'"), "{msg}");
    // A trailing slash means "into this folder", which must exist ("B" is only inside "A").
    let msg = err_text(commands::mv(&laptop.home, "A/x.jpg".into(), "B/".into()).await);
    assert!(msg.contains("no folder 'B'"), "{msg}");
    let msg = err_text(commands::mv(&laptop.home, "A/x.jpg".into(), "x.jpg".into()).await);
    assert!(msg.contains("already a file"), "{msg}");
    let msg = err_text(commands::mv(&laptop.home, "A/x.jpg".into(), "Nope/y.jpg".into()).await);
    assert!(msg.contains("no folder 'Nope'"), "{msg}");

    // Without the slash, "B" is a new name at the top level, like Unix `mv`.
    commands::mv(&laptop.home, "A/x.jpg".into(), "y.jpg".into())
        .await
        .unwrap();

    let lib = library(&laptop.client()).await;
    assert!(lib.resolve("y.jpg").unwrap().is_some());
    let a = lib.folders.iter().find(|f| f.name == "A").unwrap();
    assert_eq!(a.parent_id, ROOT_FOLDER, "A did not move");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_folders() {
    let (_cloud, laptop, mut android) = setup().await;
    commands::mkdir(&laptop.home, "Trip/Day 1".into()).await.unwrap();
    commands::mkdir(&laptop.home, "Empty".into()).await.unwrap();
    let a = upload(&laptop, "android", Some("Trip"), "a.jpg", 100).await;
    let b = upload(&laptop, "laptop", Some("Trip/Day 1"), "b.jpg", 100).await;
    let keep = upload(&laptop, "android", None, "keep.jpg", 100).await;

    let msg = err_text(commands::remove(&laptop.home, "Trip".into(), false).await);
    assert!(msg.contains("is a folder") && msg.contains("rm -r"), "{msg}");
    commands::remove(&laptop.home, "Empty".into(), true)
        .await
        .unwrap();

    // Delete with android offline: its file disappears from the library now, bytes later.
    android.stop().await.unwrap();
    commands::remove(&laptop.home, "Trip".into(), true).await.unwrap();
    let lib = library(&laptop.client()).await;
    assert!(lib.folders.is_empty(), "Trip, Day 1 and Empty are gone");
    assert_eq!(
        lib.files.iter().map(|f| f.id.clone()).collect::<Vec<_>>(),
        vec![keep.id.clone()]
    );
    let b_path = laptop.blob_path(&b.id);
    wait_for("laptop to delete b.jpg", || {
        let gone = !b_path.exists();
        async move { gone.then_some(()) }
    })
    .await;
    assert!(android.blob_path(&a.id).exists());

    android.start().await;
    let a_path = android.blob_path(&a.id);
    wait_for("android to delete a.jpg", || {
        let gone = !a_path.exists();
        async move { gone.then_some(()) }
    })
    .await;
    assert_eq!(android.stored_ids(), vec![keep.id]);

    // The names are free again.
    commands::mkdir(&laptop.home, "Trip".into()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn folder_deleted_during_upload_leaves_nothing_behind() {
    let (_cloud, laptop, android) = setup().await;
    commands::mkdir(&laptop.home, "Inbox".into()).await.unwrap();
    let api = laptop.client();
    let lib = library(&api).await;
    let inbox = commands::find_folder(&lib, "Inbox").unwrap();
    let device = devices(&api)
        .await
        .into_iter()
        .find(|d| d.name == "android")
        .unwrap();
    let data = b"hello".to_vec();
    let ep = pocketcloud::transport::client_endpoint(&local_network())
        .await
        .unwrap();
    let ticket: TransferTicket = api
        .post(
            "/api/uploads",
            &CreateUploadRequest {
                name: "late.txt".into(),
                size: data.len() as u64,
                blake3: blake3::hash(&data).to_hex().to_string(),
                target_device_id: device.id,
                folder_id: inbox,
                client_node_id: ep.id().to_string(),
            },
        )
        .await
        .unwrap();

    // The folder (and the half-finished upload in it) is deleted before the bytes arrive.
    commands::remove(&laptop.home, "Inbox".into(), true)
        .await
        .unwrap();
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("late.txt");
    std::fs::write(&path, &data).unwrap();
    let sent = pocketcloud::transport::upload(&ep, &ticket, &path, data.len() as u64).await;
    assert!(
        matches!(sent, Err(pocketcloud::transport::TransferError::Refused { .. })),
        "the device must refuse: {sent:?}"
    );
    tokio::time::sleep(HEARTBEAT * 4).await;
    assert!(android.stored_ids().is_empty(), "no orphaned bytes");
    assert!(library(&api).await.files.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn folders_are_private_to_their_account() {
    let (cloud, laptop, _android) = setup().await;
    commands::mkdir(&laptop.home, "Private".into()).await.unwrap();
    let folder_id = commands::find_folder(&library(&laptop.client()).await, "Private").unwrap();

    let anon = pocketcloud::api::Coordinator::new(&cloud.url, None);
    let other: TokenResponse = anon
        .post(
            "/api/signup",
            &AuthRequest {
                email: "b@example.com".into(),
                password: "password-two".into(),
            },
        )
        .await
        .unwrap();
    let other = pocketcloud::api::Coordinator::new(&cloud.url, Some(other.token));
    assert!(library(&other).await.folders.is_empty());
    let r: anyhow::Result<FolderInfo> = other
        .post(
            "/api/folders",
            &CreateFolderRequest {
                parent_id: folder_id.clone(),
                name: "x".into(),
            },
        )
        .await;
    assert!(err_text(r).contains("not found"));
    let r: anyhow::Result<OkResponse> = other
        .delete(&format!("/api/folders/{folder_id}?recursive=true"))
        .await;
    assert!(err_text(r).contains("not found"));
    assert_eq!(library(&laptop.client()).await.folders.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nesting_depth_is_limited() {
    let (cloud, _laptop, _android) = setup().await;
    let api = cloud.owner().await;
    let mut parent = String::new();
    for i in 0..64 {
        let f: FolderInfo = api
            .post(
                "/api/folders",
                &CreateFolderRequest {
                    parent_id: parent,
                    name: format!("d{i}"),
                },
            )
            .await
            .unwrap();
        parent = f.id;
    }
    let r: anyhow::Result<FolderInfo> = api
        .post(
            "/api/folders",
            &CreateFolderRequest {
                parent_id: parent,
                name: "too-deep".into(),
            },
        )
        .await;
    assert!(err_text(r).contains("nested"));
}
