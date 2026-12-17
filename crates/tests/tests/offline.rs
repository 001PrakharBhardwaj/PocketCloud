//! Devices keep a copy of their account's library and devices, and read files
//! from each other with read passes while the coordinator is off.

use pocketcloud::commands;
use pocketcloud::config::Home;
use pocketcloud::copies;
use pocketcloud::gateway;
use pocketcloud::transport::{self, Grant, ReadPass, RequestKind, TransferRequest};
use pocketcloud_proto::*;
use pocketcloud_tests::*;
use std::time::Duration;

fn library_copy(dev: &Device) -> Option<LibraryCopy> {
    copies::read_library(&dev.home).map(|kept| kept.copy)
}

fn peers_copy(dev: &Device) -> Option<PeersCopy> {
    copies::read_peers(&dev.home).map(|kept| kept.copy)
}

/// Wait until `dev`'s copy of the library satisfies `check`.
async fn copy_where(dev: &Device, what: &str, check: impl Fn(&Library) -> bool) -> LibraryCopy {
    wait_for(&format!("{}'s copy of the library to {what}", dev.name), || {
        let copy = library_copy(dev).filter(|c| check(&c.library));
        async move { copy }
    })
    .await
}

fn has_file(lib: &Library, name: &str) -> bool {
    lib.files.iter().any(|f| f.name == name)
}

fn config_of(dev: &Device) -> pocketcloud::config::Config {
    dev.home.load().expect("config")
}

/// A pass from `dev` for the endpoint `holder`, issued as if at `now`.
fn pass_from(dev: &Device, holder: &iroh::Endpoint, now: i64) -> ReadPass {
    let config = config_of(dev);
    let key = transport::device_key(config.device.as_ref().unwrap()).unwrap();
    ReadPass::issue(&key, holder.id(), now)
}

/// How `server` can be reached, from `dev`'s copy of the devices.
fn address_of(dev: &Device, server: &Device) -> (String, String) {
    let id = config_of(server).device.unwrap().id;
    let peer = peers_copy(dev)
        .and_then(|c| c.devices.into_iter().find(|d| d.id == id))
        .expect("the device is in the copy");
    (peer.node_id.expect("identity"), peer.node_addr)
}

/// Present `grant` to `server` for `file_id` and return its answer's status.
async fn ask(
    from: &iroh::Endpoint,
    server: (&str, &str),
    kind: RequestKind,
    file_id: &str,
    grant: Grant,
) -> u16 {
    let request = TransferRequest::new(kind, file_id, &grant, 0);
    transport::probe(from, server.0, server.1, &request)
        .await
        .expect("an answer")
        .status
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devices_keep_a_copy_of_the_library_and_of_each_other() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let phone = cloud.device("phone", "1GB").await;
    let photo = upload(&laptop, "phone", None, "holiday.jpg", 4000).await;

    for dev in [&laptop, &phone] {
        let copy = copy_where(dev, "hold the upload", |lib| {
            lib.files
                .iter()
                .any(|f| f.id == photo.id && f.state == FileState::Available)
        })
        .await;
        let file = copy.library.files.iter().find(|f| f.id == photo.id).unwrap();
        assert_eq!(file.host_device_name, "phone");
        assert_eq!(file.blake3, photo.blake3);
        let peers = wait_for("both devices in the copy", || {
            let peers = peers_copy(dev).filter(|p| p.devices.len() == 2);
            async move { peers }
        })
        .await;
        for (peer, name) in peers.devices.iter().zip(["laptop", "phone"]) {
            assert_eq!(peer.name, name);
            let config = if name == "laptop" {
                config_of(&laptop)
            } else {
                config_of(&phone)
            };
            let key = transport::device_key(config.device.as_ref().unwrap()).unwrap();
            assert_eq!(
                peer.node_id.as_deref(),
                Some(transport::node_id_of(&key).as_str())
            );
            assert!(!peer.node_addr.is_empty(), "it knows where to find {name}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [copies::library_path(&dev.home), copies::peers_path(&dev.home)] {
                let mode = std::fs::metadata(&path).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600, "{} names your files", path.display());
            }
        }
    }

    // Every kind of change reaches the copies.
    commands::mkdir(&laptop.home, "Trips".into()).await.unwrap();
    commands::mv(&laptop.home, "holiday.jpg".into(), "Trips/beach.jpg".into())
        .await
        .unwrap();
    let copy = copy_where(&phone, "show the rename", |lib| has_file(lib, "beach.jpg")).await;
    let file = copy.library.files.iter().find(|f| f.id == photo.id).unwrap();
    assert_eq!(copy.library.file_path(file), "Trips/beach.jpg");

    commands::device_rename(&laptop.home, "phone".into(), "pixel".into())
        .await
        .unwrap();
    copy_where(&laptop, "show the new device name", |lib| {
        lib.files.iter().any(|f| f.host_device_name == "pixel")
    })
    .await;
    wait_for("the new name in the list of devices", || {
        let renamed = peers_copy(&laptop).filter(|p| p.devices.iter().any(|d| d.name == "pixel"));
        async move { renamed }
    })
    .await;

    commands::remove(&laptop.home, "Trips/beach.jpg".into(), false)
        .await
        .unwrap();
    copy_where(&phone, "drop the deleted file", |lib| !has_file(lib, "beach.jpg")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copies_are_fetched_again_only_after_a_change() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let phone = cloud.device("phone", "1GB").await;
    upload(&phone, "this", None, "a.txt", 10).await;
    copy_where(&phone, "hold a.txt", |lib| {
        lib.files
            .iter()
            .any(|f| f.name == "a.txt" && f.state == FileState::Available)
    })
    .await;
    // Let any fetch already under way finish.
    tokio::time::sleep(HEARTBEAT * 4).await;
    let library_before = std::fs::read(copies::library_path(&phone.home)).unwrap();
    let peers_before = std::fs::read(copies::peers_path(&phone.home)).unwrap();

    // Heartbeats, storage checks and presence change nothing in either copy.
    tokio::time::sleep(HEARTBEAT * 15).await;
    assert_eq!(
        std::fs::read(copies::library_path(&phone.home)).unwrap(),
        library_before
    );
    assert_eq!(
        std::fs::read(copies::peers_path(&phone.home)).unwrap(),
        peers_before
    );

    upload(&phone, "this", None, "b.txt", 10).await;
    copy_where(&phone, "hold b.txt", |lib| has_file(lib, "b.txt")).await;
    // Only the library changed.
    assert_eq!(
        std::fs::read(copies::peers_path(&phone.home)).unwrap(),
        peers_before
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_can_be_read_while_the_coordinator_is_off() {
    let mut cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut phone = cloud.device("phone", "1GB").await;
    let on_phone = upload(&laptop, "phone", None, "song.mp3", 300_000).await;
    let on_laptop = upload(&laptop, "this", None, "notes.txt", 2000).await;
    // The phone restarts and comes back at another address: the copies follow.
    phone.stop().await.unwrap();
    let old_addr = address_of(&laptop, &phone).1;
    phone.start().await;
    wait_for("the phone's new address in the laptop's copy", || {
        let moved = peers_copy(&laptop).filter(|p| {
            p.devices
                .iter()
                .any(|d| d.name == "phone" && !d.node_addr.is_empty() && d.node_addr != old_addr)
        });
        async move { moved }
    })
    .await;
    copy_where(&laptop, "hold both files", |lib| {
        ["song.mp3", "notes.txt"].iter().all(|name| {
            lib.files
                .iter()
                .any(|f| f.name == *name && f.state == FileState::Available)
        })
    })
    .await;

    cloud.stop().await;
    // The laptop's node notices, and notes it for the laptop's other programs.
    // Its heartbeat gives up after the usual wait to connect.
    wait_up_to(
        Duration::from_secs(40),
        "the laptop to note the coordinator is unreachable",
        || {
            let noted = copies::read_contact(&laptop.home).filter(|c| !c.reachable);
            async move { noted }
        },
    )
    .await;
    let started = std::time::Instant::now();

    // Listing works, from the copy.
    commands::list(&laptop.home, None, false)
        .await
        .expect("list from the copy");
    commands::list(&laptop.home, Some("song.mp3".into()), true)
        .await
        .expect("a file, from the copy");
    // A file on another device: read straight from it, with a pass.
    let out = tempfile::tempdir().unwrap();
    let saved = out.path().join("song.mp3");
    commands::get(&laptop.home, "song.mp3".into(), Some(saved.clone()))
        .await
        .expect("read from the phone");
    assert_eq!(
        std::fs::read(&saved).unwrap(),
        std::fs::read(phone.blob_path(&on_phone.id)).unwrap()
    );
    // A file on this device: from its own storage.
    let saved = out.path().join("notes.txt");
    commands::get(&laptop.home, "notes.txt".into(), Some(saved.clone()))
        .await
        .expect("read from this device");
    assert_eq!(
        std::fs::read(&saved).unwrap(),
        std::fs::read(laptop.blob_path(&on_laptop.id)).unwrap()
    );
    // A damaged stored copy isn't handed out.
    std::fs::write(laptop.blob_path(&on_laptop.id), b"changed on disk").unwrap();
    let msg = err_text(
        commands::get(
            &laptop.home,
            "notes.txt".into(),
            Some(out.path().join("again.txt")),
        )
        .await,
    );
    assert!(msg.contains("damaged"), "{msg}");
    assert!(!out.path().join("again.txt").exists());

    // Five commands, without waiting long for a coordinator that is known to be off.
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "took {:?}",
        started.elapsed()
    );

    // The phone goes off too: said plainly, and quickly.
    phone.stop().await.unwrap();
    let started = std::time::Instant::now();
    let msg = err_text(commands::get(&laptop.home, "song.mp3".into(), Some(out.path().join("x"))).await);
    assert!(msg.contains("'phone', which can't be reached right now"), "{msg}");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "gave up after one try, but took {:?}",
        started.elapsed()
    );

    // A computer that isn't one of the devices has no copy to fall back on.
    let visitor = Home::new(Some(cloud.dir.path().join("signup-home"))).unwrap();
    let msg = err_text(commands::list(&visitor, None, false).await);
    assert!(msg.contains("isn't one of your cloud's devices"), "{msg}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_passes_are_checked() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let mut laptop = cloud.device("laptop", "1GB").await;
    let phone = cloud.device("phone", "1GB").await;
    let picture = {
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("cat.png");
        image::RgbImage::from_pixel(64, 48, image::Rgb([200, 120, 40]))
            .save(&path)
            .unwrap();
        commands::put(&laptop.home, path, "phone".into(), None, None)
            .await
            .unwrap();
        file_named(&laptop.client(), "cat.png").await
    };
    let on_laptop = upload(&laptop, "this", None, "notes.txt", 100).await;
    copy_where(&phone, "hold both files", |lib| {
        lib.files
            .iter()
            .filter(|f| f.state == FileState::Available)
            .count()
            == 2
    })
    .await;
    wait_for("the laptop's copy of the devices", || {
        let peers = peers_copy(&laptop).filter(|p| p.devices.len() == 2);
        async move { peers }
    })
    .await;
    let phone_at = address_of(&laptop, &phone);
    let phone_at = (phone_at.0.as_str(), phone_at.1.as_str());
    let me = transport::client_endpoint(&local_network()).await.unwrap();
    let now = now_secs();
    let pass = pass_from(&laptop, &me, now);

    // A genuine pass reads files and previews stored on the device.
    assert_eq!(
        ask(
            &me,
            phone_at,
            RequestKind::Download,
            &picture.id,
            pass.clone().into()
        )
        .await,
        200
    );
    let conn = transport::connect(&me, phone_at.0, phone_at.1).await.unwrap();
    let preview = transport::fetch_preview(&conn, &picture.id, pass.clone())
        .await
        .unwrap();
    assert!(preview.starts_with(&[0xFF, 0xD8]), "a JPEG preview");
    conn.close(0u32.into(), b"done");

    // ...but stores nothing.
    assert_eq!(
        ask(
            &me,
            phone_at,
            RequestKind::Upload,
            &picture.id,
            pass.clone().into()
        )
        .await,
        403
    );
    // Only files stored on that device, and only real ids.
    assert_eq!(
        ask(
            &me,
            phone_at,
            RequestKind::Download,
            &on_laptop.id,
            pass.clone().into()
        )
        .await,
        404
    );
    assert_eq!(
        ask(
            &me,
            phone_at,
            RequestKind::Preview,
            &on_laptop.id,
            pass.clone().into()
        )
        .await,
        404
    );
    assert_eq!(
        ask(
            &me,
            phone_at,
            RequestKind::Download,
            "../config.json",
            pass.clone().into()
        )
        .await,
        400
    );

    // Only for the endpoint it was given to.
    let thief = transport::client_endpoint(&local_network()).await.unwrap();
    assert_eq!(
        ask(
            &thief,
            phone_at,
            RequestKind::Download,
            &picture.id,
            pass.clone().into()
        )
        .await,
        403
    );
    // Not altered...
    let mut longer = pass.clone();
    longer.expires_at += 3600;
    assert_eq!(
        ask(&me, phone_at, RequestKind::Download, &picture.id, longer.into()).await,
        403
    );
    let mut other_holder = pass.clone();
    other_holder.holder = thief.id().to_string();
    assert_eq!(
        ask(
            &thief,
            phone_at,
            RequestKind::Download,
            &picture.id,
            other_holder.into()
        )
        .await,
        403
    );
    let mut unsigned = pass.clone();
    unsigned.signature = "00".repeat(64);
    assert_eq!(
        ask(&me, phone_at, RequestKind::Download, &picture.id, unsigned.into()).await,
        403
    );
    let mut garbled = pass.clone();
    garbled.signature = "not hex".into();
    assert_eq!(
        ask(&me, phone_at, RequestKind::Download, &picture.id, garbled.into()).await,
        403
    );
    // ...not expired, not claiming to last for weeks...
    let old = pass_from(&laptop, &me, now - 2 * 24 * 3600);
    assert_eq!(
        ask(&me, phone_at, RequestKind::Download, &picture.id, old.into()).await,
        403
    );
    let lavish = pass_from(&laptop, &me, now + 30 * 24 * 3600);
    assert_eq!(
        ask(&me, phone_at, RequestKind::Download, &picture.id, lavish.into()).await,
        403
    );
    // ...and from one of the account's devices.
    let stranger = ReadPass::issue(&iroh::SecretKey::generate(), me.id(), now);
    assert_eq!(
        ask(&me, phone_at, RequestKind::Download, &picture.id, stranger.into()).await,
        403
    );

    // A deleted file can't be read once the device hears of it.
    commands::remove(&laptop.home, "notes.txt".into(), false)
        .await
        .unwrap();
    commands::remove(&laptop.home, "cat.png".into(), false)
        .await
        .unwrap();
    copy_where(&phone, "drop the deleted file", |lib| !has_file(lib, "cat.png")).await;
    assert_eq!(
        ask(
            &me,
            phone_at,
            RequestKind::Download,
            &picture.id,
            pass.clone().into()
        )
        .await,
        404
    );

    // A device removed from the cloud: its passes stop working, and it forgets the library.
    let kept = upload(&laptop, "phone", None, "kept.txt", 100).await;
    copy_where(&phone, "hold kept.txt", |lib| {
        lib.files
            .iter()
            .any(|f| f.id == kept.id && f.state == FileState::Available)
    })
    .await;
    assert_eq!(
        ask(
            &me,
            phone_at,
            RequestKind::Download,
            &kept.id,
            pass.clone().into()
        )
        .await,
        200
    );
    commands::device_remove(&phone.home, "laptop".into(), false, None)
        .await
        .unwrap();
    wait_for("the phone to drop the laptop from its devices", || {
        let dropped = peers_copy(&phone).filter(|p| p.devices.iter().all(|d| d.name != "laptop"));
        async move { dropped }
    })
    .await;
    assert_eq!(
        ask(&me, phone_at, RequestKind::Download, &kept.id, pass.into()).await,
        403
    );
    laptop.wait_exit().await.expect_err("the laptop was removed");
    assert!(
        !laptop.home.library_copies().exists(),
        "a removed device keeps no copy"
    );
    me.close().await;
    thief.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devices_note_whether_the_coordinator_answers() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let phone = cloud.device("phone", "1GB").await;
    let noted = wait_for("a note that the coordinator answers", || {
        let noted = copies::read_contact(&phone.home).filter(|c| c.reachable);
        async move { noted }
    })
    .await;
    assert!(noted.last_answer.is_some());

    let address = cloud.address();
    let dir = cloud.shut_down().await;
    let noted = // Its heartbeat gives up after the usual wait to connect.
    wait_up_to(Duration::from_secs(40), "a note that it doesn't", || {
        let noted = copies::read_contact(&phone.home).filter(|c| !c.reachable);
        async move { noted }
    })
    .await;
    assert!(noted.recently_unreachable(now_secs()));
    assert!(noted.last_answer.is_some(), "it remembers when it last answered");
    // A note from a node that stopped checking says nothing about now.
    assert!(!noted.recently_unreachable(now_secs() + 3600));

    // Back at the same address: noticed.
    let _cloud = Cloud::start_in(dir, test_settings(), Some(address)).await;
    wait_for("a note that it answers again", || {
        let noted = copies::read_contact(&phone.home).filter(|c| c.reachable);
        async move { noted }
    })
    .await;
}

async fn status_and_error(resp: reqwest::Response) -> (reqwest::StatusCode, String) {
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    (status, body["error"].as_str().unwrap_or_default().to_string())
}

fn sign_ins_remembered(dev: &Device) -> usize {
    std::fs::read(copies::sign_ins_path(&dev.home))
        .ok()
        .and_then(|b| serde_json::from_slice::<std::collections::HashMap<String, i64>>(&b).ok())
        .map(|m| m.len())
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_browser_keeps_browsing_while_the_coordinator_is_off() {
    use reqwest::header::{CONTENT_TYPE, RANGE};
    use reqwest::{Method, StatusCode};
    let cloud = Cloud::start().await;
    cloud.signup().await;
    // The gateway runs on the laptop (as the phone's app does on the phone).
    let laptop = cloud.device("laptop", "1GB").await;
    let mut phone = cloud.device("phone", "1GB").await;
    let picture = {
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("cat.png");
        image::RgbImage::from_pixel(64, 48, image::Rgb([40, 120, 200]))
            .save(&path)
            .unwrap();
        commands::put(&laptop.home, path, "phone".into(), None, None)
            .await
            .unwrap();
        file_named(&laptop.client(), "cat.png").await
    };
    let notes = upload(&laptop, "this", None, "notes.txt", 5000).await;

    let mut browser = Browser::open(&laptop).await;
    browser.sign_in().await;
    let live = browser.request(Method::GET, "/api/library").send().await.unwrap();
    assert!(
        live.headers().get(gateway::COPY_HEADER).is_none(),
        "live, not a copy"
    );
    // The gateway checks that this sign-in is of the laptop's account, and remembers it.
    wait_for("the sign-in to be remembered", || {
        let n = sign_ins_remembered(&laptop);
        async move { (n == 1).then_some(()) }
    })
    .await;
    // Another account's sign-in, used here too: never remembered.
    let mut stranger = Browser::open(&laptop).await;
    let resp = stranger
        .request(Method::POST, "/api/signup")
        .json(&serde_json::json!({ "email": "other@example.com", "password": "another-password" }))
        .send()
        .await
        .unwrap();
    stranger.token = Some(resp.json::<TokenResponse>().await.unwrap().token);
    let _: Library = stranger.get_json("/api/library").await;
    let _: Vec<DeviceInfo> = stranger.get_json("/api/devices").await;
    copy_where(&laptop, "hold both files", |lib| {
        lib.files
            .iter()
            .filter(|f| f.state == FileState::Available)
            .count()
            == 2
    })
    .await;
    wait_for("both devices in the laptop's copy", || {
        let peers = peers_copy(&laptop).filter(|p| p.devices.len() == 2);
        async move { peers }
    })
    .await;
    assert_eq!(sign_ins_remembered(&laptop), 1, "only the laptop's own account");

    let address = cloud.address();
    let dir = cloud.shut_down().await;

    // The library, devices and file details come from the laptop's copies
    // (after the usual wait for the coordinator, this once).
    let resp = browser.request(Method::GET, "/api/library").send().await.unwrap();
    let started = std::time::Instant::now();
    assert_eq!(resp.status(), StatusCode::OK);
    let as_of: i64 = resp.headers()[gateway::COPY_HEADER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(now_secs() - as_of < 60, "current as of a moment ago");
    let library: Library = resp.json().await.unwrap();
    let shown = |id: &str| library.files.iter().find(|f| f.id == id).unwrap().clone();
    assert!(shown(&notes.id).host_online, "this device's own files");
    assert!(!shown(&picture.id).host_online, "can't be checked");
    assert!(shown(&picture.id).available, "but can be tried");
    let devices: Vec<DeviceInfo> = browser.get_json("/api/devices").await;
    let online: Vec<&str> = devices
        .iter()
        .filter(|d| d.online)
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!((devices.len(), online), (2, vec!["laptop"]));
    let file: FileInfo = browser.get_json(&format!("/api/files/{}", picture.id)).await;
    assert_eq!(file.blake3, picture.blake3);
    // Once the coordinator didn't answer, the next requests don't wait for it.
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "took {:?}",
        started.elapsed()
    );

    // Files open from the devices that store them: whole, in ranges, and previews.
    let key = browser.media_key().await;
    let content = |id: &str, k: &str| format!("/files/{id}/content?k={k}");
    let bytes = browser
        .http
        .get(browser.url(&content(&picture.id, &key)))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(
        bytes.as_ref(),
        std::fs::read(phone.blob_path(&picture.id)).unwrap()
    );
    let part = browser
        .http
        .get(browser.url(&content(&notes.id, &key)))
        .header(RANGE, "bytes=10-19")
        .send()
        .await
        .unwrap();
    assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
    let stored = std::fs::read(laptop.blob_path(&notes.id)).unwrap();
    assert_eq!(part.bytes().await.unwrap().as_ref(), &stored[10..20]);
    let preview = browser
        .http
        .get(browser.url(&format!("/files/{}/preview?k={key}", picture.id)))
        .send()
        .await
        .unwrap();
    assert_eq!(preview.status(), StatusCode::OK);
    assert_eq!(preview.headers()[CONTENT_TYPE], "image/jpeg");

    // Nothing changes, and nobody signs in, until the coordinator is back.
    let (status, msg) = status_and_error(
        browser
            .request(Method::POST, "/api/folders")
            .json(&serde_json::json!({ "name": "Trips" }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(msg.contains("nothing can be changed right now"), "{msg}");
    let devices_now: Vec<DeviceInfo> = browser.get_json("/api/devices").await;
    let laptop_info = devices_now.iter().find(|d| d.name == "laptop").unwrap();
    let (status, msg) =
        status_and_error(browser.upload("new.txt", laptop_info, b"hello".to_vec()).await).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(msg.contains("nothing can be uploaded"), "{msg}");
    let (status, msg) = status_and_error(
        Browser::open(&laptop)
            .await
            .request(Method::POST, "/api/login")
            .json(&serde_json::json!({ "email": EMAIL, "password": PASSWORD }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(msg.contains("can't sign in"), "{msg}");
    let (status, msg) = status_and_error(
        browser
            .request(Method::GET, "/api/sessions")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(msg.contains("can't be shown right now"), "{msg}");

    // Only sign-ins confirmed to be of this device's account see the copy.
    for token in [stranger.token.clone(), None, Some("made-up".to_string())] {
        stranger.token = token;
        let (status, msg) = status_and_error(
            stranger
                .request(Method::GET, "/api/library")
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(msg.contains("hasn't been checked on this device"), "{msg}");
    }
    stranger.token = None;
    let resp = stranger
        .request(Method::POST, "/gateway/media-key")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // A gateway that restarts still knows the sign-in.
    let mut again = Browser::open(&laptop).await;
    again.token = browser.token.clone();
    let _: Library = again.get_json("/api/library").await;

    // A device that's off is said to be unreachable, without a long wait.
    phone.stop().await.unwrap();
    let started = std::time::Instant::now();
    let other_key = again.media_key().await;
    let (status, msg) = status_and_error(
        again
            .http
            .get(again.url(&content(&picture.id, &other_key)))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(msg.contains("'phone', which can't be reached right now"), "{msg}");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "took {:?}",
        started.elapsed()
    );

    // Signing out here forgets the sign-in at once.
    let _ = browser.request(Method::POST, "/api/logout").send().await.unwrap();
    assert_eq!(sign_ins_remembered(&laptop), 0);
    let (status, _) =
        status_and_error(again.request(Method::GET, "/api/library").send().await.unwrap()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // The coordinator is back: live answers again.
    let _cloud = Cloud::start_in(dir, test_settings(), Some(address)).await;
    let mut back = Browser::open(&laptop).await;
    wait_up_to(
        Duration::from_secs(40),
        "the gateway to reach the coordinator again",
        || {
            let attempt = back
                .request(Method::POST, "/api/login")
                .json(&serde_json::json!({ "email": EMAIL, "password": PASSWORD }))
                .send();
            async move { attempt.await.ok().filter(|r| r.status() == StatusCode::OK) }
        },
    )
    .await
    .json::<TokenResponse>()
    .await
    .map(|t| back.token = Some(t.token))
    .unwrap();
    let live = back.request(Method::GET, "/api/library").send().await.unwrap();
    assert_eq!(live.status(), StatusCode::OK);
    assert!(live.headers().get(gateway::COPY_HEADER).is_none());
}
