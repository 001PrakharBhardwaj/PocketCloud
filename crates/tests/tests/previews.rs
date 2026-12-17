//! Previews: small pictures of stored photos. The device that stores a photo
//! makes its preview and serves it, with a preview ticket from the coordinator,
//! to the requester the ticket names; the gateway keeps what it fetched.

use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use pocketcloud::api::Coordinator;
use pocketcloud::commands;
use pocketcloud::transport::{self, Grant, RequestKind, TransferError, TransferRequest};
use pocketcloud_proto::*;
use pocketcloud_tests::*;
use reqwest::header::CONTENT_TYPE;
use reqwest::StatusCode;
use std::path::PathBuf;

/// A real photo-like picture, as PNG bytes.
fn picture(width: u32, height: u32) -> Vec<u8> {
    let pixels = RgbImage::from_fn(width, height, |x, y| Rgb([(x % 256) as u8, (y % 256) as u8, 128]));
    let mut out = std::io::Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(pixels)
        .write_to(&mut out, ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

fn device<'a>(list: &'a [DeviceInfo], name: &str) -> &'a DeviceInfo {
    list.iter().find(|d| d.name == name).unwrap()
}

/// Where `dev` keeps the preview of `file_id` (and the marker for "has none").
fn preview_files(dev: &Device, file_id: &str) -> (PathBuf, PathBuf) {
    let dir = dev.home.previews();
    (
        dir.join(format!("{file_id}.jpg")),
        dir.join(format!("{file_id}.none")),
    )
}

async fn wait_until_exists(what: &str, path: PathBuf) {
    wait_for(what, || {
        let path = path.clone();
        async move { path.exists().then_some(()) }
    })
    .await
}

async fn upload_picture(browser: &Browser, name: &str, to: &DeviceInfo, bytes: Vec<u8>) -> FileInfo {
    let resp = browser.upload(name, to, bytes).await;
    assert_eq!(resp.status(), StatusCode::OK, "uploading {name}");
    resp.json().await.unwrap()
}

async fn get_preview(browser: &Browser, key: &str, file: &FileInfo) -> reqwest::Response {
    browser
        .http
        .get(browser.url(&format!("/files/{}/preview?k={key}", file.id)))
        .send()
        .await
        .unwrap()
}

fn decoded(bytes: &[u8]) -> DynamicImage {
    image::load_from_memory_with_format(bytes, ImageFormat::Jpeg).expect("a JPEG preview")
}

/// Fetch a preview straight from a storage device, as a device would.
async fn fetch(
    endpoint: &iroh::Endpoint,
    ticket: &PreviewTicket,
    file_id: &str,
) -> Result<Vec<u8>, TransferError> {
    let conn = transport::connect(endpoint, &ticket.node_id, &ticket.node_addr).await?;
    let result = transport::fetch_preview(&conn, file_id, &ticket.ticket).await;
    conn.close(0u32.into(), b"done");
    result
}

async fn preview_ticket(
    api: &Coordinator,
    device_id: &str,
    for_endpoint: &iroh::Endpoint,
) -> anyhow::Result<PreviewTicket> {
    api.post(
        &format!("/api/devices/{device_id}/preview-ticket"),
        &CreatePreviewTicketRequest {
            client_node_id: for_endpoint.id().to_string(),
        },
    )
    .await
}

fn status(r: Result<Vec<u8>, TransferError>) -> u16 {
    match r {
        Ok(_) => 200,
        Err(TransferError::Refused { status, .. }) => status,
        Err(e) => panic!("expected a refusal, got {e}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn photos_get_previews_and_other_files_do_not() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let mut browser = Browser::open(&laptop).await;
    browser.sign_in().await;
    let devices: Vec<DeviceInfo> = browser.get_json("/api/devices").await;
    let phone = device(&devices, "android");

    let photo = upload_picture(&browser, "beach.png", phone, picture(1200, 800)).await;
    let notes = upload_picture(&browser, "notes.png", phone, b"not really a picture".to_vec()).await;
    // The storing device makes previews as soon as files arrive.
    let (jpg, _) = preview_files(&android, &photo.id);
    wait_until_exists("the photo's preview", jpg.clone()).await;
    let (_, none) = preview_files(&android, &notes.id);
    wait_until_exists("the note marked as having no preview", none).await;
    assert!(
        std::fs::metadata(&jpg).unwrap().len() < 64 * 1024,
        "previews are small"
    );

    let key = browser.media_key().await;
    let resp = get_preview(&browser, &key, &photo).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[CONTENT_TYPE], "image/jpeg");
    assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
    let preview = decoded(&resp.bytes().await.unwrap());
    assert_eq!((preview.width(), preview.height()), (320, 213));

    let resp = get_preview(&browser, &key, &notes).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["error"].as_str().unwrap().contains("no preview"), "{body}");

    // The original is untouched, byte for byte.
    let original = browser
        .http
        .get(browser.url(&format!("/files/{}/content?k={key}", photo.id)))
        .send()
        .await
        .unwrap();
    assert_eq!(original.bytes().await.unwrap().to_vec(), picture(1200, 800));

    // Without a valid sign-in there is nothing.
    let resp = get_preview(&browser, "made-up", &photo).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn previews_stay_visible_while_their_device_is_offline() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    let mut browser = Browser::open(&laptop).await;
    browser.sign_in().await;
    let devices: Vec<DeviceInfo> = browser.get_json("/api/devices").await;
    let phone = device(&devices, "android");
    let seen = upload_picture(&browser, "seen.png", phone, picture(400, 300)).await;
    let unseen = upload_picture(&browser, "unseen.png", phone, picture(300, 400)).await;
    let key = browser.media_key().await;
    let first = get_preview(&browser, &key, &seen).await.bytes().await.unwrap();

    android.stop().await.unwrap();
    // Seen before: still shown (from the gateway), with the file listed as unavailable.
    let again = get_preview(&browser, &key, &seen).await;
    assert_eq!(again.status(), StatusCode::OK);
    assert_eq!(again.bytes().await.unwrap(), first);
    // Never fetched: explained, without waiting for the offline device.
    let started = std::time::Instant::now();
    let resp = get_preview(&browser, &key, &unseen).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["error"].as_str().unwrap().contains("offline"), "{body}");
    assert!(started.elapsed() < std::time::Duration::from_secs(3));

    // Back online, it loads.
    android.start().await;
    let resp = get_preview(&browser, &key, &unseen).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(decoded(&resp.bytes().await.unwrap()).width(), 240);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signed_in_browser_only_sees_its_own_previews() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut browser = Browser::open(&laptop).await;
    browser.sign_in().await;
    let devices: Vec<DeviceInfo> = browser.get_json("/api/devices").await;
    let photo = upload_picture(
        &browser,
        "private.png",
        device(&devices, "laptop"),
        picture(500, 500),
    )
    .await;
    let key = browser.media_key().await;
    assert_eq!(get_preview(&browser, &key, &photo).await.status(), StatusCode::OK);

    // Someone else with an account on the same cloud, using the same gateway
    // (whose cache now holds the preview).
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
    let mut intruder = Browser::open(&laptop).await;
    intruder.token = Some(other.token);
    let their_key = intruder.media_key().await;
    let resp = get_preview(&intruder, &their_key, &photo).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn previews_need_a_ticket_for_that_device_and_that_requester() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    let owner = cloud.owner().await;
    let mut browser = Browser::open(&laptop).await;
    browser.sign_in().await;
    let devices: Vec<DeviceInfo> = browser.get_json("/api/devices").await;
    let on_phone = upload_picture(
        &browser,
        "phone.png",
        device(&devices, "android"),
        picture(200, 200),
    )
    .await;
    let on_laptop = upload_picture(
        &browser,
        "laptop.png",
        device(&devices, "laptop"),
        picture(200, 200),
    )
    .await;
    let phone_id = device(&devices, "android").id.clone();
    let laptop_id = device(&devices, "laptop").id.clone();

    let me = transport::client_endpoint(&local_network()).await.unwrap();
    let thief = transport::client_endpoint(&local_network()).await.unwrap();
    let ticket = preview_ticket(&owner, &phone_id, &me).await.unwrap();
    assert!(ticket.expires_in > 0);
    assert_eq!(status(fetch(&me, &ticket, &on_phone.id).await), 200);

    // A made-up ticket.
    let forged = PreviewTicket {
        ticket: "forged".into(),
        ..ticket.clone()
    };
    assert_eq!(status(fetch(&me, &forged, &on_phone.id).await), 403);
    // The real ticket, presented by someone else.
    assert_eq!(status(fetch(&thief, &ticket, &on_phone.id).await), 403);
    // The phone's ticket, presented to the laptop.
    let laptop_ticket = preview_ticket(&owner, &laptop_id, &me).await.unwrap();
    let misdirected = PreviewTicket {
        ticket: ticket.ticket.clone(),
        ..laptop_ticket.clone()
    };
    assert_eq!(status(fetch(&me, &misdirected, &on_laptop.id).await), 403);
    // A file stored elsewhere, and a path instead of a file id.
    assert_eq!(status(fetch(&me, &ticket, &on_laptop.id).await), 404);
    assert_eq!(status(fetch(&me, &ticket, "../config.json").await), 400);
    // A ticket asked for on behalf of an invalid identity.
    let bad = owner
        .post::<_, PreviewTicket>(
            &format!("/api/devices/{phone_id}/preview-ticket"),
            &CreatePreviewTicketRequest {
                client_node_id: "me".into(),
            },
        )
        .await;
    assert!(err_text(bad).contains("identity"));

    // Another account can't get a ticket for my devices.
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
    assert!(preview_ticket(&other, &phone_id, &me).await.is_err());

    // A preview ticket isn't a download ticket.
    let request = TransferRequest::new(
        RequestKind::Download,
        &on_phone.id,
        &Grant::Ticket(ticket.ticket.clone()),
        0,
    );
    let reply = transport::probe(&me, &ticket.node_id, &ticket.node_addr, &request)
        .await
        .unwrap();
    assert_eq!(reply.status, 403);

    // An offline device: refused at once, with the reason.
    android.stop().await.unwrap();
    let msg = err_text(preview_ticket(&owner, &phone_id, &me).await);
    assert!(msg.contains("offline"), "{msg}");

    // Expired tickets stop working (and are cleaned up).
    android.start().await;
    let ticket = preview_ticket(&owner, &phone_id, &me).await.unwrap();
    let later = now_secs() + pocketcloud_coordinator::api::PREVIEW_TICKET_SECS + 1;
    let db = cloud.db().await;
    pocketcloud_coordinator::api::housekeeping(&db, later)
        .await
        .unwrap();
    db.close().await;
    assert_eq!(status(fetch(&me, &ticket, &on_phone.id).await), 403);
    me.close().await;
    thief.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn previews_keep_loading_while_the_coordinator_is_unreachable() {
    let mut cloud = Cloud::start().await;
    let cable = cloud.behind_cable().await;
    cloud.signup().await;
    let _laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let owner = cloud.owner().await;
    let phone_id = device(&devices(&owner).await, "android").id.clone();
    let photo = upload(&android, "this", None, "x.bin", 10).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pic.png");
    std::fs::write(&path, picture(640, 480)).unwrap();
    commands::put(&android.home, path, "this".into(), None, None)
        .await
        .unwrap();
    let pic = file_named(&owner, "pic.png").await;

    let me = transport::client_endpoint(&local_network()).await.unwrap();
    let ticket = preview_ticket(&owner, &phone_id, &me).await.unwrap();
    assert_eq!(status(fetch(&me, &ticket, &pic.id).await), 200);
    cable.cut();
    // The device remembers the ticket it checked, so previews still load.
    let bytes = fetch(&me, &ticket, &pic.id).await.unwrap();
    assert_eq!(decoded(&bytes).width(), 320);
    // Not a picture: a definite answer, also without the coordinator.
    assert_eq!(
        status(fetch(&me, &ticket, &photo.id).await),
        pocketcloud::node::PREVIEW_NONE_STATUS
    );
    me.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn previews_follow_their_file_and_go_when_it_does() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let owner = cloud.owner().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.png");
    std::fs::write(&path, picture(800, 600)).unwrap();
    commands::put(&laptop.home, path, "android".into(), None, None)
        .await
        .unwrap();
    let file = file_named(&owner, "a.png").await;
    let (on_phone, _) = preview_files(&android, &file.id);
    wait_until_exists("the preview on the phone", on_phone.clone()).await;

    // Moved to the laptop: made there, gone from the phone with the old copy.
    commands::relocate(&laptop.home, "a.png".into(), "laptop".into(), true)
        .await
        .unwrap();
    let (on_laptop, _) = preview_files(&laptop, &file.id);
    wait_until_exists("the preview on the laptop", on_laptop.clone()).await;
    cloud.wait_until_caught_up(&android).await;
    assert!(!android.blob_path(&file.id).exists());
    assert!(!on_phone.exists(), "the old preview went with the old copy");

    // Deleted: the preview goes too.
    commands::remove(&laptop.home, "a.png".into(), false)
        .await
        .unwrap();
    cloud.wait_until_caught_up(&laptop).await;
    assert!(!laptop.blob_path(&file.id).exists());
    assert!(!on_laptop.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leftover_previews_are_cleared_when_a_device_starts() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let mut laptop = cloud.device("laptop", "1GB").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keep.png");
    std::fs::write(&path, picture(100, 100)).unwrap();
    commands::put(&laptop.home, path, "this".into(), None, None)
        .await
        .unwrap();
    let kept = file_named(&cloud.owner().await, "keep.png").await;
    let (kept_jpg, _) = preview_files(&laptop, &kept.id);
    wait_until_exists("the preview", kept_jpg.clone()).await;

    laptop.stop().await.unwrap();
    let previews = laptop.home.previews();
    let stray = previews.join(format!("{}.jpg", uuid_like(1)));
    let half_written = previews.join(format!("{}.tmp", uuid_like(2)));
    let foreign = previews.join("notes.txt");
    for p in [&stray, &half_written, &foreign] {
        std::fs::write(p, b"x").unwrap();
    }
    laptop.start().await;
    assert!(kept_jpg.exists(), "a preview of a stored file stays");
    assert!(!stray.exists(), "a preview of a file that isn't here goes");
    assert!(!half_written.exists());
    assert!(!foreign.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_stored_before_previews_existed_get_them_when_the_device_starts() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let mut laptop = cloud.device("laptop", "1GB").await;
    let dir = tempfile::tempdir().unwrap();
    let mut ids = Vec::new();
    for n in 0..3 {
        let path = dir.path().join(format!("old-{n}.png"));
        std::fs::write(&path, picture(300 + n * 10, 200)).unwrap();
        commands::put(&laptop.home, path, "this".into(), None, None)
            .await
            .unwrap();
        ids.push(file_named(&cloud.owner().await, &format!("old-{n}.png")).await.id);
    }
    // As if they were stored by an older version: no previews at all.
    for id in &ids {
        wait_until_exists("the preview", preview_files(&laptop, id).0).await;
    }
    laptop.stop().await.unwrap();
    std::fs::remove_dir_all(laptop.home.previews()).unwrap();

    laptop.start().await;
    for id in &ids {
        wait_until_exists("a preview made in the background", preview_files(&laptop, id).0).await;
    }
}

fn uuid_like(n: u8) -> String {
    format!("00000000-0000-4000-8000-0000000000{n:02}")
}
