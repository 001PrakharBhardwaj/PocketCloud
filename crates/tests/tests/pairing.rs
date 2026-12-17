//! Adding a device with an invitation (a QR code or link) instead of the
//! cloud address and a password.

use pocketcloud::api::Coordinator;
use pocketcloud::commands;
use pocketcloud_proto::*;
use pocketcloud_tests::*;

async fn invitation(from: &Coordinator, cloud: &Cloud) -> String {
    commands::make_invitation(from, &cloud.url)
        .await
        .expect("invitation")
        .link
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_joins_with_an_invitation() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let link = invitation(&laptop.client(), &cloud).await;
    assert!(link.starts_with(&cloud.url) && link.contains("pair="), "{link}");

    let mut phone = cloud.try_pair("phone", &link).await.expect("joined");
    let config = phone.home.load().unwrap();
    assert_eq!(config.server, cloud.url, "the cloud address, without the code");
    assert!(
        config.user_token.is_none(),
        "no password, no sign-in: its own key only"
    );
    phone.start().await;
    // A full member: it stores files, and browses the library.
    upload(&laptop, "phone", None, "song.mp3", 3000).await;
    assert_eq!(phone.stored_ids().len(), 1);
    let names: Vec<String> = library(&phone.client())
        .await
        .files
        .into_iter()
        .map(|f| f.name)
        .collect();
    assert_eq!(names, ["song.mp3"]);

    // The invitation worked once.
    let msg = err_text(cloud.try_pair("tablet", &link).await);
    assert!(msg.contains("already used, or it expired"), "{msg}");
    // A device that has joined can't join again.
    let msg = err_text(commands::pair(&phone.home, link.clone(), "x".into(), "t".into(), "1GB".into()).await);
    assert!(msg.contains("already joined a cloud, as 'phone'"), "{msg}");
    // A running device can invite too.
    let from_phone = invitation(&phone.client(), &cloud).await;
    cloud
        .try_pair("tablet", &from_phone)
        .await
        .expect("joined from the phone's invitation");
    let names: Vec<String> = devices(&laptop.client())
        .await
        .into_iter()
        .map(|d| d.name)
        .collect();
    assert_eq!(names, ["laptop", "phone", "tablet"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invitations_are_checked() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let api = laptop.client();

    // A name that's taken: refused, and the invitation still works.
    let link = invitation(&api, &cloud).await;
    let msg = err_text(cloud.try_pair("laptop", &link).await);
    assert!(msg.contains("laptop"), "{msg}");
    let msg = err_text(cloud.try_pair("this", &link).await);
    assert!(msg.contains("reserved"), "{msg}");
    cloud.try_pair("phone", &link).await.expect("still usable");

    // Made-up codes, and a cloud address that isn't an invitation.
    let address = pocketcloud_net::parse_cloud_address(&cloud.url).unwrap();
    let made_up = pocketcloud_net::format_pairing_link(&address, &"0".repeat(64));
    let msg = err_text(cloud.try_pair("tablet", &made_up).await);
    assert!(msg.contains("doesn't work"), "{msg}");
    let msg = err_text(cloud.try_pair("tablet", &cloud.url).await);
    assert!(msg.contains("not an invitation"), "{msg}");

    // Expired.
    let link = invitation(&api, &cloud).await;
    let db = cloud.db().await;
    sqlx::query("UPDATE pairings SET expires_at = 1")
        .execute(&db)
        .await
        .unwrap();
    let msg = err_text(cloud.try_pair("tablet", &link).await);
    assert!(msg.contains("expired"), "{msg}");
    // ...and cleared away by housekeeping.
    pocketcloud_coordinator::api::housekeeping(&db, now_secs())
        .await
        .unwrap();
    let (left,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM pairings")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(left, 0);

    // Only hashes are stored.
    let link = invitation(&api, &cloud).await;
    let code = pocketcloud_net::parse_pairing_link(&link).unwrap().1;
    let (stored,): (String,) = sqlx::query_as("SELECT code_hash FROM pairings")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_ne!(stored, code);
    // Never in a backup.
    let out = cloud.dir.path().join("check.pcbackup");
    pocketcloud_coordinator::backup::snapshot(&db, "key", &out)
        .await
        .unwrap();
    let mut backup = {
        use sqlx::ConnectOptions;
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&out)
            .read_only(true)
            .connect()
            .await
            .unwrap()
    };
    let (kept,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM pairings")
        .fetch_one(&mut backup)
        .await
        .unwrap();
    assert_eq!(kept, 0, "a backup holds no invitations");

    // A limited number open at once.
    for _ in 0..9 {
        invitation(&api, &cloud).await;
    }
    let msg = err_text(commands::make_invitation(&api, &cloud.url).await);
    assert!(msg.contains("unused invitations"), "{msg}");

    // Only signed-in users and devices make them.
    let anyone = Coordinator::new(&cloud.url, None);
    assert!(commands::make_invitation(&anyone, &cloud.url).await.is_err());
    // A device that reaches the coordinator over plain HTTP has no cloud address to share.
    let msg = err_text(commands::make_invitation(&api, &cloud.http_url).await);
    assert!(msg.contains("cloud address"), "{msg}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invitation_joins_the_account_it_came_from() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let _laptop = cloud.device("laptop", "1GB").await;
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
    let link = invitation(&other, &cloud).await;
    let joined = cloud.try_pair("their-phone", &link).await.unwrap();
    let theirs: Vec<String> = devices(&joined.client())
        .await
        .into_iter()
        .map(|d| d.name)
        .collect();
    assert_eq!(theirs, ["their-phone"], "it sees only its own account");
    let mine: Vec<String> = devices(&cloud.owner().await)
        .await
        .into_iter()
        .map(|d| d.name)
        .collect();
    assert_eq!(mine, ["laptop"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn guessing_codes_is_limited() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    // Over plain HTTP the source is the network address, the same for every try.
    let api = Coordinator::new(&cloud.http_url, None);
    let guess = |n: usize| PairRequest {
        code: format!("{n:064x}"),
        name: format!("guess{n}"),
        platform: "test".into(),
        quota_bytes: 0,
        node_id: transport_id(),
    };
    for n in 0..30 {
        let r: anyhow::Result<RegisterDeviceResponse> = api.post("/api/pairings/redeem", &guess(n)).await;
        assert_eq!(pocketcloud::api::failure_status(&r.unwrap_err()), Some(403));
    }
    let r: anyhow::Result<RegisterDeviceResponse> = api.post("/api/pairings/redeem", &guess(30)).await;
    let e = r.unwrap_err();
    assert_eq!(pocketcloud::api::failure_status(&e), Some(429), "{e:#}");
}

fn transport_id() -> String {
    iroh::SecretKey::generate().public().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_web_interface_shows_an_invitation() {
    use reqwest::{Method, StatusCode};
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut browser = Browser::open(&laptop).await;
    let resp = browser
        .request(Method::POST, "/gateway/invite")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    browser.sign_in().await;
    let resp = browser
        .request(Method::POST, "/gateway/invite")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let invitation: serde_json::Value = resp.json().await.unwrap();
    let link = invitation["link"].as_str().unwrap();
    assert!(invitation["svg"].as_str().unwrap().starts_with("<?xml"));
    assert_eq!(invitation["expires_in"], PAIRING_SECS);
    cloud
        .try_pair("phone", link)
        .await
        .expect("joined with the link from the page");
}
