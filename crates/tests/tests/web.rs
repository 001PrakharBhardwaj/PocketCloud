//! The gateway: PocketCloud for web browsers (the iPhone, and the apps'
//! windows). These tests talk to it over plain HTTP, as a browser does.

use pocketcloud::gateway::Gateway;
use pocketcloud_proto::*;
use pocketcloud_tests::*;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_RANGE, CONTENT_SECURITY_POLICY, CONTENT_TYPE, RANGE};
use reqwest::StatusCode;
use serde_json::Value;

/// A browser talking to a gateway that runs on `host`'s home folder.
struct Browser {
    base: String,
    http: reqwest::Client,
    token: Option<String>,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl Browser {
    async fn open(host: &Device) -> Browser {
        let config = host.home.load().unwrap();
        let gateway = Gateway::new(&host.home, &config).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(pocketcloud::gateway::serve(gateway, listener, async {
            let _ = stopped.await;
        }));
        Browser {
            base,
            http: reqwest::Client::builder()
                .user_agent("Mozilla/5.0 (iPhone) Safari")
                .no_proxy()
                .build()
                .unwrap(),
            token: None,
            _stop: stop,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let r = self.http.request(method, self.url(path));
        match &self.token {
            Some(t) => r.bearer_auth(t),
            None => r,
        }
    }

    async fn sign_in(&mut self) {
        let resp = self
            .request(reqwest::Method::POST, "/api/login")
            .json(&serde_json::json!({ "email": EMAIL, "password": PASSWORD }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: TokenResponse = resp.json().await.unwrap();
        self.token = Some(body.token);
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> T {
        let resp = self.request(reqwest::Method::GET, path).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        resp.json().await.unwrap()
    }

    async fn upload(&self, name: &str, to: &DeviceInfo, bytes: Vec<u8>) -> reqwest::Response {
        self.request(
            reqwest::Method::POST,
            &format!("/files?name={}&to={}", name.replace(' ', "%20"), to.id),
        )
        .body(bytes)
        .send()
        .await
        .unwrap()
    }

    async fn media_key(&self) -> String {
        let resp = self
            .request(reqwest::Method::POST, "/gateway/media-key")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: Value = resp.json().await.unwrap();
        v["key"].as_str().unwrap().to_string()
    }
}

fn device<'a>(list: &'a [DeviceInfo], name: &str) -> &'a DeviceInfo {
    list.iter().find(|d| d.name == name).unwrap()
}

fn bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

async fn error_of(resp: reqwest::Response) -> (StatusCode, String) {
    let status = resp.status();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    (status, v["error"].as_str().unwrap_or_default().to_string())
}

#[tokio::test]
async fn a_browser_signs_in_browses_uploads_and_views() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let mut browser = Browser::open(&laptop).await;

    // The page itself.
    let page = browser.http.get(browser.url("/")).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let policy = page.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_string();
    assert!(policy.contains("script-src 'self'"), "{policy}");
    assert!(policy.contains("frame-ancestors 'none'"), "{policy}");
    let html = page.text().await.unwrap();
    assert!(html.contains("PocketCloud"));
    // The interface's own files, each with the type a browser will run it as.
    for (path, kind) in [("/app.js", "text/javascript"), ("/app.css", "text/css")] {
        assert!(html.contains(&format!("\"{path}\"")), "the page loads {path}");
        let asset = browser.http.get(browser.url(path)).send().await.unwrap();
        assert_eq!(asset.status(), StatusCode::OK, "{path}");
        let content_type = asset.headers()["content-type"].to_str().unwrap().to_string();
        assert!(content_type.starts_with(kind), "{path}: {content_type}");
        assert_eq!(asset.headers()["x-content-type-options"], "nosniff");
        assert!(!asset.bytes().await.unwrap().is_empty());
    }

    // Not signed in: the coordinator's refusal comes through.
    let (status, _) = error_of(
        browser
            .request(reqwest::Method::GET, "/api/library")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    browser.sign_in().await;
    let devices: Vec<DeviceInfo> = browser.get_json("/api/devices").await;
    assert_eq!(devices.len(), 2);
    // The sign-in shows up as the browser.
    let sessions: Vec<SessionInfo> = browser.get_json("/api/sessions").await;
    assert!(
        sessions
            .iter()
            .any(|s| s.client.contains("web browser") && s.client.contains("iPhone")),
        "{sessions:?}"
    );

    // Upload a photo to the phone.
    let photo = bytes(700_000, 3);
    let resp = browser
        .upload("beach day.jpg", device(&devices, "android"), photo.clone())
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let file: FileInfo = resp.json().await.unwrap();
    assert_eq!(file.name, "beach day.jpg");
    assert_eq!(file.host_device_name, "android");
    assert!(file.available);
    assert_eq!(std::fs::read(android.blob_path(&file.id)).unwrap(), photo);
    assert_eq!(file.blake3, blake3::hash(&photo).to_hex().to_string());
    // Nothing is left behind on the gateway's device.
    let held: Vec<_> = std::fs::read_dir(laptop.home.root.join("web-uploads"))
        .unwrap()
        .collect();
    assert!(held.is_empty());
    assert!(laptop.stored_ids().is_empty());

    // View it, with a media key (as an <img> does).
    let key = browser.media_key().await;
    let resp = browser
        .http
        .get(browser.url(&format!("/files/{}/content?k={key}", file.id)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[CONTENT_TYPE], "image/jpeg");
    assert_eq!(
        resp.headers()[CONTENT_DISPOSITION],
        "inline; filename*=UTF-8''beach%20day.jpg"
    );
    assert!(resp.headers()[CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .starts_with("sandbox"));
    assert_eq!(resp.bytes().await.unwrap().to_vec(), photo);

    // With the sign-in itself, and as a download.
    let resp = browser
        .request(
            reqwest::Method::GET,
            &format!("/files/{}/content?download=1", file.id),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers()[CONTENT_DISPOSITION]
        .to_str()
        .unwrap()
        .starts_with("attachment"));
    assert_eq!(resp.bytes().await.unwrap().to_vec(), photo);
}

#[tokio::test]
async fn videos_can_seek() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let _android = cloud.device("android", "1GB").await;
    let mut browser = Browser::open(&laptop).await;
    browser.sign_in().await;
    let devices: Vec<DeviceInfo> = browser.get_json("/api/devices").await;
    let video = bytes(1_000_000, 9);
    let file: FileInfo = browser
        .upload("clip.mp4", device(&devices, "android"), video.clone())
        .await
        .json()
        .await
        .unwrap();
    let key = browser.media_key().await;
    let path = format!("/files/{}/content?k={key}", file.id);

    for (range, first, last) in [
        ("bytes=0-1", 0usize, 1usize),
        ("bytes=500000-599999", 500_000, 599_999),
        ("bytes=999000-", 999_000, 999_999),
        ("bytes=-10", 999_990, 999_999),
    ] {
        let resp = browser
            .http
            .get(browser.url(&path))
            .header(RANGE, range)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT, "{range}");
        assert_eq!(resp.headers()[CONTENT_TYPE], "video/mp4");
        assert_eq!(
            resp.headers()[CONTENT_RANGE],
            format!("bytes {first}-{last}/1000000").as_str(),
            "{range}"
        );
        assert_eq!(
            resp.bytes().await.unwrap().to_vec(),
            video[first..=last].to_vec(),
            "{range}"
        );
    }
    let resp = browser
        .http
        .get(browser.url(&path))
        .header(RANGE, "bytes=1000000-")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(resp.headers()[CONTENT_RANGE], "bytes */1000000");
}

#[tokio::test]
async fn files_that_could_run_code_are_only_downloaded() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut browser = Browser::open(&laptop).await;
    browser.sign_in().await;
    let devices: Vec<DeviceInfo> = browser.get_json("/api/devices").await;
    let page = b"<script>alert(localStorage.token)</script>".to_vec();
    let file: FileInfo = browser
        .upload("evil.html", device(&devices, "laptop"), page)
        .await
        .json()
        .await
        .unwrap();
    let key = browser.media_key().await;
    let resp = browser
        .http
        .get(browser.url(&format!("/files/{}/content?k={key}", file.id)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[CONTENT_TYPE], "application/octet-stream");
    assert!(resp.headers()[CONTENT_DISPOSITION]
        .to_str()
        .unwrap()
        .starts_with("attachment"));
    assert!(resp.headers()[CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .starts_with("sandbox"));
    assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
}

#[tokio::test]
async fn a_damaged_file_is_never_delivered_whole() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.device("android", "1GB").await;
    let mut browser = Browser::open(&laptop).await;
    browser.sign_in().await;
    let devices: Vec<DeviceInfo> = browser.get_json("/api/devices").await;
    let original = bytes(600_000, 5);
    let file: FileInfo = browser
        .upload("doc.pdf", device(&devices, "android"), original.clone())
        .await
        .json()
        .await
        .unwrap();
    // The stored copy rots (same size, so nothing notices yet).
    let mut damaged = original.clone();
    damaged[123_456] ^= 0xff;
    std::fs::write(android.blob_path(&file.id), &damaged).unwrap();

    let key = browser.media_key().await;
    let path = format!("/files/{}/content?k={key}", file.id);
    let resp = browser.http.get(browser.url(&path)).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "the headers go out first");
    assert!(
        resp.bytes().await.is_err(),
        "but the download is cut off before it completes"
    );
}

#[tokio::test]
async fn refusals_are_explained() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1MB").await;
    let mut browser = Browser::open(&laptop).await;

    // Uploading without signing in: refused, nothing held.
    let devices = devices(&laptop.client()).await;
    let (status, _) = error_of(
        browser
            .upload("a.jpg", device(&devices, "android"), bytes(10, 1))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    browser.sign_in().await;
    // Too big for the device.
    let (status, msg) = error_of(
        browser
            .upload("big.mov", device(&devices, "android"), bytes(2_000_000, 1))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
    assert!(msg.contains("not enough space on 'android'"), "{msg}");
    // A bad name.
    let (status, msg) = error_of(
        browser
            .upload("a/b.jpg", device(&devices, "android"), bytes(10, 1))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!msg.is_empty());
    let held: Vec<_> = std::fs::read_dir(laptop.home.root.join("web-uploads"))
        .unwrap()
        .collect();
    assert!(held.is_empty(), "nothing is left in the holding folder");

    // Links: a made-up key, a bad id.
    let file: FileInfo = browser
        .upload("a.jpg", device(&devices, "android"), bytes(1000, 2))
        .await
        .json()
        .await
        .unwrap();
    let (status, msg) = error_of(
        browser
            .http
            .get(browser.url(&format!("/files/{}/content?k=made-up", file.id)))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(msg.contains("expired"), "{msg}");
    let (status, _) = error_of(
        browser
            .request(reqwest::Method::GET, "/files/..%2Fconfig.json/content")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // A media key only for a real sign-in.
    let stranger = reqwest::Client::builder().no_proxy().build().unwrap();
    let resp = stranger
        .post(browser.url("/gateway/media-key"))
        .bearer_auth("not-a-token")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // The device holding it is off.
    android.stop().await.unwrap();
    let (status, msg) = error_of(
        browser
            .request(reqwest::Method::GET, &format!("/files/{}/content", file.id))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(msg.contains("offline"), "{msg}");
}
