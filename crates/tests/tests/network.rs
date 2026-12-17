//! Device identities: every device has a permanent key, connections prove it,
//! and the coordinator only accepts the identity a device joined with.

use pocketcloud::commands;
use pocketcloud::config::{Home, NetworkSettings};
use pocketcloud::transport;
use pocketcloud_proto::*;
use pocketcloud_tests::*;

fn node_id(dev: &Device) -> String {
    let config = dev.home.load().unwrap();
    transport::node_id_of(&transport::device_key(config.device.as_ref().unwrap()).unwrap())
}

async fn heartbeat(dev: &Device, node_id: &str, node_addr: &str) -> anyhow::Result<HeartbeatResponse> {
    dev.client()
        .post(
            "/api/devices/heartbeat",
            &HeartbeatRequest {
                node_id: node_id.into(),
                node_addr: node_addr.into(),
                disk_free_bytes: 1 << 30,
                receiving: Vec::new(),
            },
        )
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devices_have_permanent_identities() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let mut laptop = cloud.device("laptop", "1GB").await;
    let android = cloud.registered_device("android", "1GB").await;
    let id = node_id(&laptop);
    assert_eq!(id.len(), 64);
    let listed = devices(&laptop.client()).await;
    let me = listed.iter().find(|d| d.name == "laptop").unwrap();
    assert_eq!(me.node_id.as_deref(), Some(id.as_str()));
    assert_ne!(node_id(&android), id, "every device has its own identity");

    // The identity survives restarts.
    laptop.stop().await.unwrap();
    laptop.start().await;
    assert_eq!(node_id(&laptop), id);
    let listed = devices(&laptop.client()).await;
    assert_eq!(
        listed
            .iter()
            .find(|d| d.name == "laptop")
            .unwrap()
            .node_id
            .as_deref(),
        Some(id.as_str())
    );

    // A device can't swap its identity for another.
    let msg = err_text(heartbeat(&android, &"ab".repeat(32), "").await);
    assert!(msg.contains("network identity doesn't match"), "{msg}");
    let msg = err_text(heartbeat(&android, "not-a-key", "").await);
    assert!(msg.contains("invalid device network identity"), "{msg}");
    let msg = err_text(heartbeat(&android, &node_id(&android), &"x".repeat(MAX_NODE_ADDR_BYTES + 1)).await);
    assert!(msg.contains("too long"), "{msg}");
    heartbeat(&android, &node_id(&android), "").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_identity_belongs_to_one_device() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let session = cloud.owner().await;
    let msg = err_text(
        session
            .post::<_, RegisterDeviceResponse>(
                "/api/devices",
                &RegisterDeviceRequest {
                    name: "copycat".into(),
                    platform: "test".into(),
                    quota_bytes: 1 << 30,
                    node_id: node_id(&laptop),
                },
            )
            .await,
    );
    assert!(msg.contains("already part of a cloud"), "{msg}");
    let session = cloud.owner().await;
    let msg = err_text(
        session
            .post::<_, RegisterDeviceResponse>(
                "/api/devices",
                &RegisterDeviceRequest {
                    name: "broken".into(),
                    platform: "test".into(),
                    quota_bytes: 1 << 30,
                    node_id: "nope".into(),
                },
            )
            .await,
    );
    assert!(msg.contains("invalid device network identity"), "{msg}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_from_before_identities_gets_one_when_it_starts() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut old = cloud.registered_device("old-phone", "1GB").await;
    // Make it look like a device registered by an earlier version.
    let mut config = old.home.load().unwrap();
    config.device.as_mut().unwrap().node_key = None;
    old.home.save(&config).unwrap();
    sqlx::query("UPDATE devices SET node_id = NULL WHERE name = 'old-phone'")
        .execute(&cloud.db().await)
        .await
        .unwrap();

    old.start().await;
    let id = node_id(&old);
    let listed = devices(&laptop.client()).await;
    let info = listed.iter().find(|d| d.name == "old-phone").unwrap();
    assert_eq!(info.node_id.as_deref(), Some(id.as_str()));
    // And it works like any other device.
    let file = upload(&laptop, "old-phone", None, "a.jpg", 2000).await;
    assert_eq!(old.stored_ids(), vec![file.id]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transfers_use_the_devices_current_address() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let mut android = cloud.device("android", "1GB").await;
    let file = upload(&laptop, "android", None, "a.jpg", 3000).await;
    // Restarting picks a new port; the next heartbeat tells the coordinator.
    android.stop().await.unwrap();
    android.start().await;
    let out = laptop.dir.path().join("a.jpg");
    commands::get(&laptop.home, "a.jpg".into(), Some(out.clone()))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(&out).unwrap(),
        std::fs::read(android.blob_path(&file.id)).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn network_settings_are_checked_before_they_are_saved() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home {
        root: dir.path().join("dev"),
    };

    // Works before signing in, and starts a setup.
    commands::network(&home, Some("none".into()), Some("127.0.0.1:7070".into())).unwrap();
    let saved = home.load().unwrap().network;
    assert_eq!(saved.relay.as_deref(), Some("none"));
    assert_eq!(saved.bind.as_deref(), Some("127.0.0.1:7070"));

    // Bad values are refused and change nothing.
    let err = commands::network(&home, None, Some("not-an-address".into())).unwrap_err();
    assert!(format!("{err:#}").contains("invalid network address"), "{err:#}");
    let err = commands::network(&home, Some("::nonsense::".into()), None).unwrap_err();
    assert!(format!("{err:#}").contains("invalid relay URL"), "{err:#}");
    assert_eq!(home.load().unwrap().network, saved);

    // Changing one setting keeps the other; "default" and "any" reset them.
    commands::network(&home, Some("https://relay.example.com".into()), None).unwrap();
    let net = home.load().unwrap().network;
    assert_eq!(net.relay.as_deref(), Some("https://relay.example.com"));
    assert_eq!(net.bind.as_deref(), Some("127.0.0.1:7070"));
    commands::network(&home, Some("default".into()), Some("any".into())).unwrap();
    assert_eq!(home.load().unwrap().network, NetworkSettings::default());

    // A setup that can't be read is never overwritten.
    std::fs::write(home.config_path(), b"{ broken").unwrap();
    assert!(commands::network(&home, Some("none".into()), None).is_err());
    assert_eq!(std::fs::read(home.config_path()).unwrap(), b"{ broken");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devices_only_talk_to_their_own_coordinator() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let real = pocketcloud_net::parse_cloud_address(&cloud.url).unwrap();

    // The right network address, but someone else's identity: refused.
    let impostor = iroh::SecretKey::generate().public();
    let forged = pocketcloud_net::format_cloud_address(&iroh::EndpointAddr::from_parts(
        impostor,
        real.addrs.iter().cloned(),
    ));
    let sign_in = |server: String| async move {
        pocketcloud::api::Coordinator::new(&server, None)
            .post::<_, TokenResponse>(
                "/api/login",
                &AuthRequest {
                    email: "nobody@example.com".into(),
                    password: "not the password".into(),
                },
            )
            .await
            .unwrap_err()
    };
    let err = sign_in(forged).await;
    assert_eq!(pocketcloud::api::failure_status(&err), None, "never answered");
    assert!(
        format!("{err:#}").contains("cannot reach the PocketCloud server"),
        "{err:#}"
    );

    // The real one answers (here: with a refusal).
    let err = sign_in(cloud.url.clone()).await;
    assert_eq!(pocketcloud::api::failure_status(&err), Some(401), "{err:#}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_coordinator_keeps_its_identity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pocketcloud.key");
    let first = pocketcloud_coordinator::load_or_create_key(&path).unwrap();
    let again = pocketcloud_coordinator::load_or_create_key(&path).unwrap();
    assert_eq!(first.public(), again.public());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "only its owner can read the key");
    }
    std::fs::write(&path, "garbage").unwrap();
    let msg = format!(
        "{:#}",
        pocketcloud_coordinator::load_or_create_key(&path).unwrap_err()
    );
    assert!(msg.contains("coordinator's key"), "{msg}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_server_address_is_explained() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home {
        root: dir.path().join("dev"),
    };
    for (server, expect) in [
        ("192.168.1.10:8080", "is not a PocketCloud address"),
        (
            "pocketcloud://not-an-identity",
            "is not a valid PocketCloud address",
        ),
    ] {
        let msg = err_text(
            commands::auth(
                &home,
                server.into(),
                "me@example.com".into(),
                Some("long enough password".into()),
                false,
            )
            .await,
        );
        assert!(msg.contains(expect), "{server}: {msg}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_stops_promptly_when_the_coordinator_has_vanished() {
    let mut cloud = Cloud::start().await;
    let cable = cloud.behind_cable().await;
    cloud.signup().await;
    let mut laptop = cloud.device("laptop", "1GB").await;
    // The coordinator's machine loses power: it never answers again, and says nothing.
    cable.cut();
    // Stopping (the user quits, or Windows shuts down) still finishes quickly; the
    // goodbye to the coordinator is only a courtesy.
    let started = std::time::Instant::now();
    laptop.stop().await.expect("stops cleanly");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(8),
        "stopping took {:?}",
        started.elapsed()
    );
}
