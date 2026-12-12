//! Moving files between devices: copy, verify, switch, delete the old copy,
//! so a file always has exactly one home and is never lost along the way.

use pocketcloud::api::Coordinator;
use pocketcloud::commands;
use pocketcloud_proto::*;
use pocketcloud_tests::*;

fn device<'a>(list: &'a [DeviceInfo], name: &str) -> &'a DeviceInfo {
    list.iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("no device {name}"))
}

/// Act as a device by hand (no storage node running): send one heartbeat
/// and return the work the coordinator handed out.
async fn beat(dev: &Device) -> Vec<PendingOp> {
    let resp: HeartbeatResponse = dev
        .client()
        .post(
            "/api/devices/heartbeat",
            &HeartbeatRequest {
                endpoint: format!("http://127.0.0.1:{}", dev.port),
                disk_free_bytes: 1 << 40,
            },
        )
        .await
        .expect("heartbeat");
    resp.ops
}

/// The fetch job a hand-driven device was given for `file_id`.
async fn fetch_op(dev: &Device, file_id: &str) -> PendingOp {
    beat(dev)
        .await
        .into_iter()
        .find(|op| op.kind == OpKind::Fetch && op.file_id == file_id)
        .expect("fetch op")
}

/// Download the source copy the way a target device does.
async fn pull(source: &RelocationSource) -> Vec<u8> {
    let resp = pocketcloud::api::http_client()
        .get(format!("{}/blobs/{}", source.endpoint, source.file_id))
        .header(TICKET_HEADER, &source.ticket)
        .send()
        .await
        .expect("fetch from source");
    assert!(resp.status().is_success(), "{}", resp.status());
    resp.bytes().await.unwrap().to_vec()
}

async fn relocation(api: &Coordinator, id: &str) -> RelocationInfo {
    api.get(&format!("/api/relocations/{id}"))
        .await
        .expect("relocation")
}

async fn start_move(api: &Coordinator, file_id: &str, target: &DeviceInfo) -> anyhow::Result<RelocationInfo> {
    api.post(
        &format!("/api/files/{file_id}/relocate"),
        &RelocateRequest {
            target_device_id: target.id.clone(),
        },
    )
    .await
}

#[tokio::test]
async fn move_keeps_one_identical_copy() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let ipad = cloud.device("ipad", "1GB").await;
    let file = upload(&laptop, "android", None, "a.jpg", 50_000).await;
    let original = std::fs::read(android.blob_path(&file.id)).unwrap();

    commands::relocate(&laptop.home, "a.jpg".into(), "this".into(), true)
        .await
        .unwrap();

    let api = laptop.client();
    let moved = file_named(&api, "a.jpg").await;
    assert_eq!(moved.id, file.id, "the library entry is the same file");
    assert_eq!(moved.host_device_name, "laptop");
    assert_eq!(moved.moving_to, None);
    assert!(moved.available);
    assert_eq!(std::fs::read(laptop.blob_path(&file.id)).unwrap(), original);
    // The old copy is deleted once the new one is confirmed.
    wait_for("android to delete its old copy", || async {
        android.stored_ids().is_empty().then_some(())
    })
    .await;
    let d = devices(&api).await;
    assert_eq!(device(&d, "laptop").used_bytes, 50_000);
    assert_eq!(device(&d, "android").used_bytes, 0);
    assert_eq!(device(&d, "laptop").reserved_bytes, 0);

    // Any device still gets the original bytes from the new home.
    let out = ipad.dir.path().join("a.jpg");
    commands::get(&ipad.home, "a.jpg".into(), Some(out.clone()))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), original);

    // And it can move back (once the old copy's cleanup has finished).
    wait_for("the move back to start", || async {
        commands::relocate(&ipad.home, "a.jpg".into(), "android".into(), true)
            .await
            .ok()
    })
    .await;
    assert_eq!(file_named(&api, "a.jpg").await.host_device_name, "android");
    assert_eq!(std::fs::read(android.blob_path(&file.id)).unwrap(), original);
    wait_for("laptop to delete its copy", || async {
        laptop.stored_ids().is_empty().then_some(())
    })
    .await;
    assert_eq!(ipad.stored_ids(), Vec::<String>::new());
}

#[tokio::test]
async fn refused_moves_leave_the_file_alone() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    let mut ipad = cloud.device("ipad", "1GB").await;
    let _tiny = cloud.device("tiny", "1KB").await;
    let file = upload(&laptop, "android", None, "a.jpg", 5000).await;
    let home = &laptop.home;

    let msg = err_text(commands::relocate(home, "a.jpg".into(), "android".into(), true).await);
    assert!(msg.contains("'a.jpg' is already on 'android'"), "{msg}");
    let msg = err_text(commands::relocate(home, "a.jpg".into(), "nowhere".into(), true).await);
    assert!(msg.contains("no device named 'nowhere'"), "{msg}");
    let msg = err_text(commands::relocate(home, "nothing.jpg".into(), "ipad".into(), true).await);
    assert!(msg.contains("nothing called 'nothing.jpg'"), "{msg}");
    let msg = err_text(commands::relocate(home, "a.jpg".into(), "tiny".into(), true).await);
    assert!(msg.contains("not enough space on 'tiny'"), "{msg}");

    ipad.stop().await.unwrap();
    let msg = err_text(commands::relocate(home, "a.jpg".into(), "ipad".into(), true).await);
    assert!(msg.contains("'ipad' is offline"), "{msg}");
    ipad.start().await;

    android.stop().await.unwrap();
    let msg = err_text(commands::relocate(home, "a.jpg".into(), "ipad".into(), true).await);
    assert!(msg.contains("on 'android', which is offline"), "{msg}");
    android.start().await;

    // Nothing changed.
    let f = file_named(&laptop.client(), "a.jpg").await;
    assert_eq!(f.host_device_name, "android");
    assert_eq!(f.moving_to, None);
    assert_eq!(android.stored_ids(), vec![file.id.clone()]);
    assert!(ipad.stored_ids().is_empty());

    // A file on a device that was written off can't be moved.
    android.stop().await.unwrap();
    commands::device_remove(home, "android".into(), true, None)
        .await
        .unwrap();
    let msg = err_text(commands::relocate(home, "a.jpg".into(), "ipad".into(), true).await);
    assert!(msg.contains("removed as lost"), "{msg}");
}

#[tokio::test]
async fn a_move_in_progress_is_visible_and_exclusive() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let _android = cloud.device("android", "1GB").await;
    // "slow" is driven by hand, so its move stays in progress as long as we like.
    let slow = cloud.registered_device("slow", "1GB").await;
    beat(&slow).await;
    let file = upload(&laptop, "android", None, "a.jpg", 4000).await;

    commands::relocate(&laptop.home, "a.jpg".into(), "slow".into(), false)
        .await
        .unwrap();
    let api = laptop.client();
    let f = file_named(&api, "a.jpg").await;
    assert_eq!(f.moving_to.as_deref(), Some("slow"));
    assert_eq!(commands::status_text(&f), "available, moving to slow");
    // Still on android, and still downloadable, until the move completes.
    assert_eq!(f.host_device_name, "android");
    let out = laptop.dir.path().join("copy.jpg");
    commands::get(&laptop.home, "a.jpg".into(), Some(out))
        .await
        .unwrap();
    // The space is held for it on the target.
    let d = devices(&api).await;
    assert_eq!(device(&d, "slow").reserved_bytes, 4000);
    assert_eq!(device(&d, "slow").free_bytes, (1 << 30) - 4000);

    let msg = err_text(commands::relocate(&laptop.home, "a.jpg".into(), "laptop".into(), true).await);
    assert!(msg.contains("'a.jpg' is already being moved"), "{msg}");

    // The target gives up: everything is back to how it was.
    let op = fetch_op(&slow, &file.id).await;
    let rid = op.relocation_id.clone().unwrap();
    let _: OkResponse = slow
        .client()
        .post(
            &format!("/api/relocations/{rid}/fail"),
            &RelocationFailure {
                error: "disk unplugged".into(),
            },
        )
        .await
        .unwrap();
    let r = relocation(&api, &rid).await;
    assert_eq!(r.state, RelocationState::Failed);
    assert_eq!(r.error.as_deref(), Some("disk unplugged"));
    let f = file_named(&api, "a.jpg").await;
    assert_eq!((f.host_device_name.as_str(), f.moving_to), ("android", None));
    assert_eq!(device(&devices(&api).await, "slow").reserved_bytes, 0);
    assert!(beat(&slow).await.is_empty(), "the fetch job is withdrawn");

    // Now another move can start.
    commands::relocate(&laptop.home, "a.jpg".into(), "laptop".into(), true)
        .await
        .unwrap();
    assert_eq!(file_named(&api, "a.jpg").await.host_device_name, "laptop");
}

#[tokio::test]
async fn completing_twice_is_harmless_and_late_steps_are_refused() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let slow = cloud.registered_device("slow", "1GB").await;
    beat(&slow).await;
    let file = upload(&laptop, "android", None, "a.jpg", 3000).await;
    let api = laptop.client();
    let r = start_move(&api, &file.id, device(&devices(&api).await, "slow"))
        .await
        .unwrap();
    assert_eq!(r.state, RelocationState::Pending);
    assert_eq!(
        (r.source_device_name.as_str(), r.target_device_name.as_str()),
        ("android", "slow")
    );

    // Only the target device may drive the move.
    let msg = err_text(
        android
            .client()
            .post_empty::<RelocationSource>(&format!("/api/relocations/{}/source", r.id))
            .await,
    );
    assert!(msg.contains("no longer active"), "{msg}");

    let op = fetch_op(&slow, &file.id).await;
    assert_eq!(op.relocation_id.as_deref(), Some(r.id.as_str()));
    let source: RelocationSource = slow
        .client()
        .post_empty(&format!("/api/relocations/{}/source", r.id))
        .await
        .unwrap();
    assert_eq!(
        (source.size, source.blake3.as_str()),
        (3000, file.blake3.as_str())
    );
    let bytes = pull(&source).await;
    assert_eq!(blake3::hash(&bytes).to_hex().as_str(), file.blake3);

    // A wrong hash is refused, and the move is called off.
    let complete = |hash: String| {
        let api = slow.client();
        let id = r.id.clone();
        async move {
            api.post::<_, OkResponse>(
                &format!("/api/relocations/{id}/complete"),
                &CommitRequest { blake3: hash },
            )
            .await
        }
    };
    let msg = err_text(complete("0".repeat(64)).await);
    assert!(msg.contains("changed while it was being moved"), "{msg}");
    assert_eq!(relocation(&api, &r.id).await.state, RelocationState::Failed);
    assert_eq!(file_named(&api, "a.jpg").await.host_device_name, "android");

    // A fresh move, completed properly; repeating the completion (as a device
    // does when the first reply was lost) succeeds without side effects.
    let slow_info = device(&devices(&api).await, "slow").clone();
    let r = start_move(&api, &file.id, &slow_info).await.unwrap();
    let source: RelocationSource = slow
        .client()
        .post_empty(&format!("/api/relocations/{}/source", r.id))
        .await
        .unwrap();
    pull(&source).await;
    let r_id = r.id.clone();
    let complete = |hash: String| {
        let api = slow.client();
        let id = r_id.clone();
        async move {
            api.post::<_, OkResponse>(
                &format!("/api/relocations/{id}/complete"),
                &CommitRequest { blake3: hash },
            )
            .await
        }
    };
    complete(file.blake3.clone()).await.unwrap();
    complete(file.blake3.clone()).await.unwrap();
    assert_eq!(relocation(&api, &r.id).await.state, RelocationState::Done);
    let f = file_named(&api, "a.jpg").await;
    assert_eq!((f.host_device_name.as_str(), f.moving_to), ("slow", None));
    wait_for("android to delete its old copy", || async {
        android.stored_ids().is_empty().then_some(())
    })
    .await;
    // The source ticket died with the move.
    let resp = pocketcloud::api::http_client()
        .get(format!("{}/blobs/{}", source.endpoint, source.file_id))
        .header(TICKET_HEADER, &source.ticket)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_client_error(), "{}", resp.status());
    // A finished move can't be failed or restarted.
    let _: OkResponse = slow
        .client()
        .post(
            &format!("/api/relocations/{}/fail", r.id),
            &RelocationFailure { error: "late".into() },
        )
        .await
        .unwrap();
    assert_eq!(relocation(&api, &r.id).await.state, RelocationState::Done);
    let msg = err_text(
        slow.client()
            .post_empty::<RelocationSource>(&format!("/api/relocations/{}/source", r.id))
            .await,
    );
    assert!(msg.contains("no longer active"), "{msg}");
}

#[tokio::test]
async fn deleting_a_file_mid_move_cancels_the_move() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let slow = cloud.registered_device("slow", "1GB").await;
    beat(&slow).await;
    let api = laptop.client();
    let slow_info = device(&devices(&api).await, "slow").clone();

    // Deleted before the target asks for the source.
    let a = upload(&laptop, "android", None, "a.jpg", 1000).await;
    let r = start_move(&api, &a.id, &slow_info).await.unwrap();
    commands::remove(&laptop.home, "a.jpg".into(), false)
        .await
        .unwrap();
    let r = relocation(&api, &r.id).await;
    assert_eq!(r.state, RelocationState::Failed);
    let msg = err_text(
        slow.client()
            .post_empty::<RelocationSource>(&format!("/api/relocations/{}/source", r.id))
            .await,
    );
    assert!(msg.contains("no longer active"), "{msg}");

    // Deleted after the target pulled the bytes but before it completed.
    let b = upload(&laptop, "android", None, "b.jpg", 1000).await;
    let r = start_move(&api, &b.id, &slow_info).await.unwrap();
    let source: RelocationSource = slow
        .client()
        .post_empty(&format!("/api/relocations/{}/source", r.id))
        .await
        .unwrap();
    pull(&source).await;
    commands::remove(&laptop.home, "b.jpg".into(), false)
        .await
        .unwrap();
    let msg = err_text(
        slow.client()
            .post::<_, OkResponse>(
                &format!("/api/relocations/{}/complete", r.id),
                &CommitRequest {
                    blake3: b.blake3.clone(),
                },
            )
            .await,
    );
    assert!(msg.contains("no longer active"), "{msg}");
    assert!(files(&api).await.is_empty());
    wait_for("android to delete both files", || async {
        android.stored_ids().is_empty().then_some(())
    })
    .await;
    assert!(beat(&slow).await.is_empty());
}

#[tokio::test]
async fn source_gone_before_the_fetch_fails_the_move() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    let slow = cloud.registered_device("slow", "1GB").await;
    beat(&slow).await;
    let api = laptop.client();
    let file = upload(&laptop, "android", None, "a.jpg", 1000).await;
    let r = start_move(&api, &file.id, device(&devices(&api).await, "slow"))
        .await
        .unwrap();
    android.stop().await.unwrap();
    let msg = err_text(
        slow.client()
            .post_empty::<RelocationSource>(&format!("/api/relocations/{}/source", r.id))
            .await,
    );
    assert!(msg.contains("source device went offline"), "{msg}");
    let r = relocation(&api, &r.id).await;
    assert_eq!(r.state, RelocationState::Failed);
    assert_eq!(r.error.as_deref(), Some("the source device went offline"));
    let f = file_named(&api, "a.jpg").await;
    assert_eq!((f.host_device_name.as_str(), f.moving_to), ("android", None));
    android.start().await;
    assert_eq!(android.stored_ids(), vec![file.id]);
}

#[tokio::test]
async fn no_move_back_until_the_old_copy_is_cleaned_up() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    let slow = cloud.registered_device("slow", "1GB").await;
    beat(&slow).await;
    let api = laptop.client();
    let file = upload(&laptop, "android", None, "a.jpg", 1000).await;
    let r = start_move(&api, &file.id, device(&devices(&api).await, "slow"))
        .await
        .unwrap();
    let source: RelocationSource = slow
        .client()
        .post_empty(&format!("/api/relocations/{}/source", r.id))
        .await
        .unwrap();
    pull(&source).await;
    // Android vanishes before it hears that its copy is no longer needed.
    android.kill().await;
    let _: OkResponse = slow
        .client()
        .post(
            &format!("/api/relocations/{}/complete", r.id),
            &CommitRequest {
                blake3: file.blake3.clone(),
            },
        )
        .await
        .unwrap();
    beat(&slow).await;
    // Android still counts as online for a moment, but holds a stale copy.
    let d = devices(&api).await;
    assert!(device(&d, "android").online);
    let msg = err_text(start_move(&api, &file.id, device(&d, "android")).await);
    assert!(msg.contains("still cleaning up an earlier copy"), "{msg}");
    // When it comes back it deletes the stale copy.
    android.start().await;
    wait_for("android to delete its old copy", || async {
        android.stored_ids().is_empty().then_some(())
    })
    .await;
}

#[tokio::test]
async fn a_corrupt_or_missing_source_never_replaces_the_file() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let a = upload(&laptop, "android", None, "a.jpg", 2000).await;
    let b = upload(&laptop, "android", None, "b.jpg", 2000).await;

    // Same size, different bytes: the receiving device detects it.
    let mut bytes = std::fs::read(android.blob_path(&a.id)).unwrap();
    bytes[1000] ^= 0xff;
    std::fs::write(android.blob_path(&a.id), &bytes).unwrap();
    let msg = err_text(commands::relocate(&laptop.home, "a.jpg".into(), "laptop".into(), true).await);
    assert!(
        msg.contains("couldn't move a.jpg: content does not match its hash"),
        "{msg}"
    );

    std::fs::remove_file(android.blob_path(&b.id)).unwrap();
    let msg = err_text(commands::relocate(&laptop.home, "b.jpg".into(), "laptop".into(), true).await);
    assert!(
        msg.contains("couldn't move b.jpg: the device holding the file refused"),
        "{msg}"
    );

    let api = laptop.client();
    for name in ["a.jpg", "b.jpg"] {
        let f = file_named(&api, name).await;
        assert_eq!((f.host_device_name.as_str(), f.moving_to), ("android", None));
    }
    assert!(laptop.stored_ids().is_empty());
    assert!(std::fs::read_dir(laptop.home.incoming())
        .unwrap()
        .next()
        .is_none());
    assert_eq!(device(&devices(&api).await, "laptop").reserved_bytes, 0);
}

#[tokio::test]
async fn move_a_folder() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let _android = cloud.device("android", "1GB").await;
    let mut ipad = cloud.device("ipad", "1GB").await;
    commands::mkdir(&laptop.home, "Photos/2024".into()).await.unwrap();
    upload(&laptop, "android", Some("Photos"), "a.jpg", 1000).await;
    upload(&laptop, "ipad", Some("Photos/2024"), "b.jpg", 1000).await;
    upload(&laptop, "laptop", Some("Photos"), "c.jpg", 1000).await;
    upload(&laptop, "android", None, "outside.jpg", 1000).await;

    commands::relocate(&laptop.home, "Photos".into(), "laptop".into(), true)
        .await
        .unwrap();
    let api = laptop.client();
    let lib = library(&api).await;
    let photos = commands::find_folder(&lib, "Photos").unwrap();
    for f in lib.files_under(&photos) {
        assert_eq!(f.host_device_name, "laptop", "{}", f.name);
    }
    assert_eq!(file_named(&api, "outside.jpg").await.host_device_name, "android");
    assert_eq!(laptop.stored_ids().len(), 3);

    // Files that can't move are reported; the rest still move.
    upload(&laptop, "ipad", Some("Photos"), "d.jpg", 1000).await;
    ipad.stop().await.unwrap();
    let msg = err_text(commands::relocate(&laptop.home, "Photos".into(), "android".into(), true).await);
    assert!(msg.contains("1 file could not be moved"), "{msg}");
    let lib = library(&api).await;
    for f in lib.files_under(&photos) {
        let expect = if f.name == "d.jpg" { "ipad" } else { "android" };
        assert_eq!(f.host_device_name, expect, "{}", f.name);
    }

    // A folder bigger than the target's free space is refused up front.
    commands::device_quota(&laptop.home, "laptop".into(), "2KB".into())
        .await
        .unwrap();
    let msg = err_text(commands::relocate(&laptop.home, "Photos".into(), "laptop".into(), true).await);
    assert!(msg.contains("not enough space on 'laptop'"), "{msg}");
    assert!(file_named(&api, "a.jpg").await.moving_to.is_none());
}

#[tokio::test]
async fn remove_a_device_after_moving_its_files_off() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    let _tiny = cloud.device("tiny", "1KB").await;
    commands::mkdir(&laptop.home, "Photos".into()).await.unwrap();
    let a = upload(&laptop, "android", Some("Photos"), "a.jpg", 3000).await;
    let b = upload(&laptop, "android", None, "b.jpg", 3000).await;
    let a_bytes = std::fs::read(android.blob_path(&a.id)).unwrap();

    let msg =
        err_text(commands::device_remove(&laptop.home, "android".into(), false, Some("tiny".into())).await);
    assert!(msg.contains("not enough space on 'tiny'"), "{msg}");
    let msg = err_text(
        commands::device_remove(&laptop.home, "android".into(), false, Some("android".into())).await,
    );
    assert!(msg.contains("pick a different device"), "{msg}");
    let msg =
        err_text(commands::device_remove(&laptop.home, "android".into(), true, Some("laptop".into())).await);
    assert!(msg.contains("not both"), "{msg}");
    assert_eq!(devices(&laptop.client()).await.len(), 3, "nothing was removed");

    commands::device_remove(&laptop.home, "android".into(), false, Some("laptop".into()))
        .await
        .unwrap();
    let msg = err_text(android.wait_exit().await);
    assert!(msg.contains("this device was removed from your cloud"), "{msg}");
    let api = laptop.client();
    assert!(devices(&api).await.iter().all(|d| d.name != "android"));
    let mut ids = vec![a.id.clone(), b.id.clone()];
    ids.sort();
    assert_eq!(laptop.stored_ids(), ids);
    assert_eq!(std::fs::read(laptop.blob_path(&a.id)).unwrap(), a_bytes);
    for f in files(&api).await {
        assert_eq!(f.host_device_name, "laptop");
        assert!(f.available);
    }
    assert_eq!(
        commands::find_file(&library(&api).await, "Photos/a.jpg")
            .unwrap()
            .id,
        a.id
    );
}
