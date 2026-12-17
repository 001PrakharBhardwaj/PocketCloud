//! Interrupted transfers continue where they stopped, and unfinished uploads
//! and moves only time out after a long time without activity.

use pocketcloud::api::Coordinator;
use pocketcloud::commands;
use pocketcloud::transport;
use pocketcloud_proto::*;
use pocketcloud_tests::*;
use std::path::Path;
use std::time::Duration;

fn device<'a>(list: &'a [DeviceInfo], name: &str) -> &'a DeviceInfo {
    list.iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("no device {name}"))
}

/// What `pocketcloud put` asks the coordinator for, for a file in the top folder.
async fn upload_request(path: &Path, target: &DeviceInfo, client_node_id: &str) -> CreateUploadRequest {
    let (size, blake3) = commands::hash_file(path).await.unwrap();
    CreateUploadRequest {
        name: path.file_name().unwrap().to_str().unwrap().into(),
        size,
        blake3,
        target_device_id: target.id.clone(),
        folder_id: ROOT_FOLDER.into(),
        client_node_id: client_node_id.into(),
    }
}

/// Leave the first `len` bytes of `src` where `dev` keeps partly received files,
/// as an interrupted transfer would.
fn leave_partial(dev: &Device, file_id: &str, src: &Path, len: usize) {
    std::fs::create_dir_all(dev.home.incoming()).unwrap();
    let bytes = std::fs::read(src).unwrap();
    std::fs::write(dev.home.incoming().join(file_id), &bytes[..len]).unwrap();
}

/// Send a heartbeat for `dev` (running or not) reporting the files it is
/// receiving, keeping the address the coordinator already has for it.
async fn report_receiving(cloud: &Cloud, dev: &Device, file_ids: &[&str]) {
    let id = dev.home.load().unwrap().device.unwrap().id;
    let db = cloud.db().await;
    let (node_id, node_addr): (String, String) =
        sqlx::query_as("SELECT node_id, node_addr FROM devices WHERE id = ?")
            .bind(&id)
            .fetch_one(&db)
            .await
            .unwrap();
    db.close().await;
    let _: HeartbeatResponse = dev
        .client()
        .post(
            "/api/devices/heartbeat",
            &HeartbeatRequest {
                node_id,
                node_addr,
                disk_free_bytes: 1 << 40,
                receiving: file_ids.iter().map(|s| s.to_string()).collect(),
            },
        )
        .await
        .unwrap();
}

/// Pretend the upload or move of `file_id` last saw activity `secs` ago.
async fn age(cloud: &Cloud, table: &str, column: &str, file_id: &str, secs: i64) {
    let db = cloud.db().await;
    let then = now_secs() - secs;
    sqlx::query(&format!(
        "UPDATE {table} SET created_at = ?, touched_at = ? WHERE {column} = ?"
    ))
    .bind(then)
    .bind(then)
    .bind(file_id)
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
}

async fn housekeeping(cloud: &Cloud) {
    let db = cloud.db().await;
    pocketcloud_coordinator::api::housekeeping(&db, now_secs())
        .await
        .expect("housekeeping");
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_upload_continues_where_it_stopped() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let work = tempfile::tempdir().unwrap();
    let src = make_file(work.path(), "video.mp4", 700_000, 1);
    let api = laptop.client();
    let target = device(&devices(&api).await, "android").clone();

    // A first attempt got 300 000 bytes across before the connection dropped.
    let ep = transport::client_endpoint(&local_network()).await.unwrap();
    let request = upload_request(&src, &target, &ep.id().to_string()).await;
    let first: TransferTicket = api.post("/api/uploads", &request).await.unwrap();
    leave_partial(&android, &first.file_id, &src, 300_000);

    // Asking again continues the same upload, without reserving its space twice.
    let again: TransferTicket = api.post("/api/uploads", &request).await.unwrap();
    assert_eq!(again.file_id, first.file_id);
    assert_ne!(again.ticket, first.ticket, "a fresh ticket");
    let d = devices(&api).await;
    assert_eq!(device(&d, "android").reserved_bytes, 700_000);
    assert_eq!(files(&api).await.len(), 1);

    // Only the rest is sent.
    let resumed = transport::upload(&ep, &again, &src, request.size).await.unwrap();
    ep.close().await;
    assert_eq!(resumed, 300_000);
    assert_eq!(
        std::fs::read(android.blob_path(&first.file_id)).unwrap(),
        std::fs::read(&src).unwrap()
    );
    assert!(!android.home.incoming().join(&first.file_id).exists());
    let f = file_named(&api, "video.mp4").await;
    assert_eq!(f.id, first.file_id);
    assert!(f.available);
    assert_eq!(device(&devices(&api).await, "android").reserved_bytes, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn running_put_again_continues_an_unfinished_upload() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let work = tempfile::tempdir().unwrap();
    let src = make_file(work.path(), "a.raw", 500_000, 2);
    let api = laptop.client();
    let target = device(&devices(&api).await, "android").clone();
    let first: TransferTicket = api
        .post(
            "/api/uploads",
            &upload_request(&src, &target, &"0".repeat(64)).await,
        )
        .await
        .unwrap();
    leave_partial(&android, &first.file_id, &src, 123_456);

    commands::put(&laptop.home, src.clone(), "android".into(), None, None)
        .await
        .unwrap();
    let f = file_named(&api, "a.raw").await;
    assert_eq!(f.id, first.file_id, "the same upload, finished");
    assert!(f.available);
    assert_eq!(
        std::fs::read(android.blob_path(&f.id)).unwrap(),
        std::fs::read(&src).unwrap()
    );
    assert_eq!(files(&api).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_same_file_continues_an_upload() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let _android = cloud.device("android", "1GB").await;
    let work = tempfile::tempdir().unwrap();
    let src = make_file(work.path(), "a.raw", 5_000, 3);
    let api = laptop.client();
    let d = devices(&api).await;
    let request = upload_request(&src, device(&d, "android"), &"0".repeat(64)).await;
    let _: TransferTicket = api.post("/api/uploads", &request).await.unwrap();

    // Different content under the same name: refused, the name is taken.
    let other = CreateUploadRequest {
        blake3: "1".repeat(64),
        ..request.clone()
    };
    let msg = err_text(api.post::<_, TransferTicket>("/api/uploads", &other).await);
    assert!(msg.contains("already a file named 'a.raw'"), "{msg}");
    // The same file to a different device: refused too.
    let elsewhere = CreateUploadRequest {
        target_device_id: device(&d, "laptop").id.clone(),
        ..request.clone()
    };
    let msg = err_text(api.post::<_, TransferTicket>("/api/uploads", &elsewhere).await);
    assert!(msg.contains("already a file named 'a.raw'"), "{msg}");
    // Another account can't continue it.
    let anon = Coordinator::new(&cloud.url, None);
    let other: TokenResponse = anon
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
    assert!(other
        .post::<_, TransferTicket>("/api/uploads", &request)
        .await
        .is_err());
    assert_eq!(files(&api).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bad_partial_is_thrown_away_and_the_upload_starts_over() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let work = tempfile::tempdir().unwrap();
    let src = make_file(work.path(), "a.raw", 400_000, 4);
    let api = laptop.client();
    let target = device(&devices(&api).await, "android").clone();
    let first: TransferTicket = api
        .post(
            "/api/uploads",
            &upload_request(&src, &target, &"0".repeat(64)).await,
        )
        .await
        .unwrap();
    // The kept bytes don't match the file (say, the disk corrupted them).
    std::fs::create_dir_all(android.home.incoming()).unwrap();
    std::fs::write(android.home.incoming().join(&first.file_id), vec![7u8; 100_000]).unwrap();

    let msg = err_text(commands::put(&laptop.home, src.clone(), "android".into(), None, None).await);
    assert!(msg.contains("content does not match its hash"), "{msg}");
    assert!(
        !android.home.incoming().join(&first.file_id).exists(),
        "bad bytes removed"
    );
    assert!(!android.blob_path(&first.file_id).exists());

    commands::put(&laptop.home, src.clone(), "android".into(), None, None)
        .await
        .unwrap();
    let f = file_named(&api, "a.raw").await;
    assert!(f.available);
    assert_eq!(
        std::fs::read(android.blob_path(&f.id)).unwrap(),
        std::fs::read(&src).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stored_but_unconfirmed_upload_is_checked_again_not_resent() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let work = tempfile::tempdir().unwrap();
    let src = make_file(work.path(), "a.raw", 300_000, 5);
    let api = laptop.client();
    let target = device(&devices(&api).await, "android").clone();
    let ep = transport::client_endpoint(&local_network()).await.unwrap();
    let request = upload_request(&src, &target, &ep.id().to_string()).await;
    let first: TransferTicket = api.post("/api/uploads", &request).await.unwrap();
    // The device stored every byte, but couldn't reach the coordinator to confirm.
    std::fs::copy(&src, android.blob_path(&first.file_id)).unwrap();

    let again: TransferTicket = api.post("/api/uploads", &request).await.unwrap();
    let resumed = transport::upload(&ep, &again, &src, request.size).await.unwrap();
    ep.close().await;
    assert_eq!(resumed, 300_000, "nothing sent again");
    assert!(file_named(&api, "a.raw").await.available);
    assert_eq!(
        std::fs::read(android.blob_path(&first.file_id)).unwrap(),
        std::fs::read(&src).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_download_continues_where_it_stopped() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let _android = cloud.device("android", "1GB").await;
    let f = upload(&laptop, "android", None, "film.mkv", 900_000).await;
    let api = laptop.client();
    let original = {
        let work = tempfile::tempdir().unwrap();
        let out = work.path().join("whole");
        commands::get(&laptop.home, "film.mkv".into(), Some(out.clone()))
            .await
            .unwrap();
        std::fs::read(out).unwrap()
    };

    // Transport level: only the rest is fetched.
    let work = tempfile::tempdir().unwrap();
    let part = work.path().join("part");
    std::fs::write(&part, &original[..400_000]).unwrap();
    let ep = transport::client_endpoint(&local_network()).await.unwrap();
    let ticket: TransferTicket = api
        .post(
            &format!("/api/files/{}/download", f.id),
            &CreateDownloadRequest {
                client_node_id: ep.id().to_string(),
            },
        )
        .await
        .unwrap();
    let resumed = transport::download(
        &ep,
        &ticket.node_id,
        &ticket.node_addr,
        &f.id,
        &ticket.ticket,
        &part,
        f.size,
        &f.blake3,
    )
    .await
    .unwrap();
    ep.close().await;
    assert_eq!(resumed, 400_000);
    assert_eq!(std::fs::read(&part).unwrap(), original);

    // Running `get` again picks up the part an earlier run left behind.
    let out = work.path().join("film.mkv");
    let part = commands::partial_download_path(&out, &f);
    std::fs::write(&part, &original[..250_000]).unwrap();
    commands::get(&laptop.home, "film.mkv".into(), Some(out.clone()))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), original);
    assert!(!part.exists());

    // A kept part that doesn't match is thrown away and the download starts over.
    std::fs::remove_file(&out).unwrap();
    std::fs::write(&part, vec![1u8; 250_000]).unwrap();
    commands::get(&laptop.home, "film.mkv".into(), Some(out.clone()))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), original);
    assert!(!part.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unfinished_uploads_time_out_only_without_activity() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let api = laptop.client();
    let target = device(&devices(&api).await, "android").clone();
    let work = tempfile::tempdir().unwrap();
    let mut ids = Vec::new();
    for name in ["busy.raw", "stalled.raw", "recent.raw"] {
        let src = make_file(work.path(), name, 1000, 6);
        let t: TransferTicket = api
            .post(
                "/api/uploads",
                &upload_request(&src, &target, &"0".repeat(64)).await,
            )
            .await
            .unwrap();
        ids.push(t.file_id);
    }
    let day = pocketcloud_coordinator::api::ABANDON_UPLOAD_AFTER_SECS;
    age(&cloud, "files", "id", &ids[0], day + 60).await;
    age(&cloud, "files", "id", &ids[1], day + 60).await;
    age(&cloud, "files", "id", &ids[2], day - 600).await;
    // android is still receiving the first one.
    report_receiving(&cloud, &android, &[&ids[0]]).await;

    housekeeping(&cloud).await;
    let names: Vec<String> = files(&api).await.into_iter().map(|f| f.name).collect();
    assert!(names.contains(&"busy.raw".to_string()), "{names:?}");
    assert!(names.contains(&"recent.raw".to_string()), "{names:?}");
    assert!(!names.contains(&"stalled.raw".to_string()), "{names:?}");
    // Its space is released.
    let d = devices(&api).await;
    assert_eq!(device(&d, "android").reserved_bytes, 2000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_only_keeps_its_own_transfers_alive() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let _android = cloud.device("android", "1GB").await;
    let api = laptop.client();
    let target = device(&devices(&api).await, "android").clone();
    let work = tempfile::tempdir().unwrap();
    let src = make_file(work.path(), "a.raw", 1000, 7);
    let t: TransferTicket = api
        .post(
            "/api/uploads",
            &upload_request(&src, &target, &"0".repeat(64)).await,
        )
        .await
        .unwrap();
    let day = pocketcloud_coordinator::api::ABANDON_UPLOAD_AFTER_SECS;
    age(&cloud, "files", "id", &t.file_id, day + 60).await;
    // The laptop claims to be receiving android's upload: ignored.
    report_receiving(&cloud, &laptop, &[&t.file_id]).await;
    housekeeping(&cloud).await;
    assert!(files(&api).await.is_empty());

    // Too long a list is refused.
    let many: Vec<String> = (0..=MAX_RECEIVING).map(|i| i.to_string()).collect();
    let id = laptop.home.load().unwrap().device.unwrap().id;
    let db = cloud.db().await;
    let (node_id, node_addr): (String, String) =
        sqlx::query_as("SELECT node_id, node_addr FROM devices WHERE id = ?")
            .bind(&id)
            .fetch_one(&db)
            .await
            .unwrap();
    db.close().await;
    let refused = laptop
        .client()
        .post::<_, HeartbeatResponse>(
            "/api/devices/heartbeat",
            &HeartbeatRequest {
                node_id,
                node_addr,
                disk_free_bytes: 1 << 30,
                receiving: many,
            },
        )
        .await;
    assert!(err_text(refused).contains("too many files in progress"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn moves_time_out_only_without_activity() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let _android = cloud.device("android", "1GB").await;
    // A target driven by hand, so the move stays in progress.
    let slow = cloud.registered_device("slow", "1GB").await;
    let _online = keep_alive(&slow);
    let a = upload(&laptop, "android", None, "a.jpg", 1000).await;
    let b = upload(&laptop, "android", None, "b.jpg", 1000).await;
    let api = laptop.client();
    let target = device(&devices(&api).await, "slow").clone();
    let mut moves = Vec::new();
    for f in [&a, &b] {
        let r: RelocationInfo = api
            .post(
                &format!("/api/files/{}/relocate", f.id),
                &RelocateRequest {
                    target_device_id: target.id.clone(),
                },
            )
            .await
            .unwrap();
        moves.push(r.id);
    }
    let day = pocketcloud_coordinator::api::RELOCATION_TIMEOUT_SECS;
    age(&cloud, "relocations", "file_id", &a.id, day + 60).await;
    age(&cloud, "relocations", "file_id", &b.id, day + 60).await;
    // slow is still receiving a.jpg (b.jpg's fetch has stalled).
    report_receiving(&cloud, &slow, &[&a.id]).await;

    housekeeping(&cloud).await;
    let r: RelocationInfo = api.get(&format!("/api/relocations/{}", moves[0])).await.unwrap();
    assert_eq!(r.state, RelocationState::Pending);
    let r: RelocationInfo = api.get(&format!("/api/relocations/{}", moves[1])).await.unwrap();
    assert_eq!(r.state, RelocationState::Failed);
    assert_eq!(r.error.as_deref(), Some("the move timed out"));
    // The file itself is untouched.
    assert_eq!(file_named(&api, "b.jpg").await.host_device_name, "android");
}

/// Stand in for `dev` (whose storage node is stopped) with an endpoint that has
/// its identity but drops every connection at once, like a device whose network
/// keeps changing, and keep it online with that address.
struct Unreachable {
    endpoint: iroh::Endpoint,
    node_addr: String,
    beating: tokio::task::JoinHandle<()>,
    dropping: tokio::task::JoinHandle<()>,
}

impl Unreachable {
    async fn stand_in_for(dev: &Device) -> Self {
        let config = dev.home.load().unwrap();
        let key = transport::device_key(config.device.as_ref().unwrap()).unwrap();
        let endpoint = transport::bind(
            &local_network(),
            key.clone(),
            vec![transport::BLOBS_ALPN.to_vec()],
        )
        .await
        .unwrap();
        let ep = endpoint.clone();
        let dropping = tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                if let Ok(conn) = incoming.await {
                    conn.close(1u32.into(), b"connection lost");
                }
            }
        });
        let client = dev.client();
        let (node_id, node_addr) = (transport::node_id_of(&key), transport::describe(&endpoint));
        let stand_in_addr = node_addr.clone();
        let beating = tokio::spawn(async move {
            loop {
                let _: anyhow::Result<HeartbeatResponse> = client
                    .post(
                        "/api/devices/heartbeat",
                        &HeartbeatRequest {
                            node_id: node_id.clone(),
                            node_addr: node_addr.clone(),
                            disk_free_bytes: 1 << 40,
                            receiving: Vec::new(),
                        },
                    )
                    .await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        let api = dev.client();
        let name = dev.name.clone();
        wait_for("the stand-in to be online", || {
            let (api, name) = (api.clone(), name.clone());
            async move {
                devices(&api)
                    .await
                    .iter()
                    .find(|d| d.name == name && d.online)
                    .map(|_| ())
            }
        })
        .await;
        Self {
            endpoint,
            node_addr: stand_in_addr,
            beating,
            dropping,
        }
    }

    /// Stop standing in. Returns the address it had.
    async fn go(self) -> String {
        self.beating.abort();
        let _ = self.beating.await;
        self.endpoint.close().await;
        let _ = self.dropping.await;
        self.node_addr
    }
}

/// Wait until the coordinator hands out a new address for `dev`, from its
/// running node's heartbeats.
async fn wait_for_new_address(cloud: &Cloud, dev: &Device, old: &str) {
    let id = dev.home.load().unwrap().device.unwrap().id;
    let db = cloud.db().await;
    wait_for(&format!("{}'s new address", dev.name), || {
        let (db, id) = (db.clone(), id.clone());
        async move {
            let (addr,): (String,) = sqlx::query_as("SELECT node_addr FROM devices WHERE id = ?")
                .bind(&id)
                .fetch_one(&db)
                .await
                .ok()?;
            (!addr.is_empty() && addr != old).then_some(())
        }
    })
    .await;
    db.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_waits_out_a_lost_connection_and_continues() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let mut laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    let f = upload(&laptop, "android", None, "a.jpg", 600_000).await;
    let original = std::fs::read(android.blob_path(&f.id)).unwrap();
    let api = laptop.client();

    android.stop().await.unwrap();
    let stand_in = Unreachable::stand_in_for(&android).await;
    // An earlier fetch got part of the way.
    std::fs::create_dir_all(laptop.home.incoming()).unwrap();
    std::fs::write(laptop.home.incoming().join(&f.id), &original[..200_000]).unwrap();
    let target = device(&devices(&api).await, "laptop").clone();
    let r: RelocationInfo = api
        .post(
            &format!("/api/files/{}/relocate", f.id),
            &RelocateRequest {
                target_device_id: target.id.clone(),
            },
        )
        .await
        .unwrap();

    // The laptop keeps trying (with every heartbeat) without failing the move.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let now: RelocationInfo = api.get(&format!("/api/relocations/{}", r.id)).await.unwrap();
    assert_eq!(now.state, RelocationState::Pending, "{:?}", now.error);
    assert!(
        laptop.home.incoming().join(&f.id).exists(),
        "what arrived is kept"
    );

    // android is back: the move completes.
    // android comes back on a new address. (The laptop restarts meanwhile, so
    // none of its attempts is still aimed at the old address: without relays, as
    // in tests, such an attempt would wait out the connect timeout.)
    laptop.stop().await.unwrap();
    let old = stand_in.go().await;
    android.start().await;
    wait_for_new_address(&cloud, &android, &old).await;
    laptop.start().await;
    wait_for("the move to finish", || {
        let api = api.clone();
        let id = r.id.clone();
        async move {
            let r: RelocationInfo = api.get(&format!("/api/relocations/{id}")).await.ok()?;
            (r.state == RelocationState::Done).then_some(())
        }
    })
    .await;
    assert_eq!(std::fs::read(laptop.blob_path(&f.id)).unwrap(), original);
    assert_eq!(file_named(&api, "a.jpg").await.host_device_name, "laptop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_that_stops_getting_anywhere_fails_and_cleans_up() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let mut laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    let f = upload(&laptop, "android", None, "a.jpg", 300_000).await;
    let original = std::fs::read(android.blob_path(&f.id)).unwrap();
    let api = laptop.client();
    laptop.stop().await.unwrap();
    laptop.fetch_patience = Duration::from_millis(800);
    laptop.start().await;

    android.stop().await.unwrap();
    let stand_in = Unreachable::stand_in_for(&android).await;
    std::fs::create_dir_all(laptop.home.incoming()).unwrap();
    std::fs::write(laptop.home.incoming().join(&f.id), &original[..100_000]).unwrap();
    let target = device(&devices(&api).await, "laptop").clone();
    let r: RelocationInfo = api
        .post(
            &format!("/api/files/{}/relocate", f.id),
            &RelocateRequest {
                target_device_id: target.id.clone(),
            },
        )
        .await
        .unwrap();
    let failed = wait_for("the move to fail", || {
        let api = api.clone();
        let id = r.id.clone();
        async move {
            let r: RelocationInfo = api.get(&format!("/api/relocations/{id}")).await.ok()?;
            (r.state == RelocationState::Failed).then_some(r)
        }
    })
    .await;
    let why = failed.error.unwrap_or_default();
    assert!(
        why.contains("couldn't reach the device holding the file"),
        "{why}"
    );
    wait_for("the partial copy to be removed", || {
        let gone = !laptop.home.incoming().join(&f.id).exists();
        async move { gone.then_some(()) }
    })
    .await;
    stand_in.go().await;
    // The file never left android.
    assert_eq!(file_named(&api, "a.jpg").await.host_device_name, "android");
    assert_eq!(std::fs::read(android.blob_path(&f.id)).unwrap(), original);
}
