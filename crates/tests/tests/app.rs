//! The app (desktop and Android): creating a cloud or joining one, and
//! running the coordinator, storage node and web interface together.

use pocketcloud::api::Coordinator;
use pocketcloud::commands;
use pocketcloud_app::{create_cloud, join_cloud, AppDirs, AppSettings, Joining, NewCloud, Running, Tuning};
use pocketcloud_proto::*;
use pocketcloud_tests::*;

/// An app folder whose coordinator and web interface stay on this machine.
fn app_dirs() -> (tempfile::TempDir, AppDirs) {
    let dir = tempfile::tempdir().unwrap();
    let dirs = AppDirs::new(dir.path().join("PocketCloud"));
    AppSettings {
        coordinator_relay: "none".into(),
        coordinator_bind: "127.0.0.1:0".into(),
        web_port: 0,
        ..AppSettings::default()
    }
    .save(&dirs)
    .unwrap();
    (dir, dirs)
}

fn tuning() -> Tuning {
    Tuning {
        coordinator: test_settings(),
        heartbeat_interval: HEARTBEAT,
        inventory_interval: std::time::Duration::from_secs(3600),
        device_network: Some(local_network()),
    }
}

fn new_cloud(name: &str) -> NewCloud {
    NewCloud {
        email: EMAIL.into(),
        password: PASSWORD.into(),
        device_name: name.into(),
        platform: "windows".into(),
        quota: "1GB".into(),
    }
}

/// The account owner, signed in at `address`.
async fn owner_at(address: &str) -> Coordinator {
    let api = Coordinator::new(address, None);
    let token: TokenResponse = api
        .post(
            "/api/login",
            &AuthRequest {
                email: EMAIL.into(),
                password: PASSWORD.into(),
            },
        )
        .await
        .expect("sign in");
    Coordinator::new(address, Some(token.token))
}

async fn online(api: &Coordinator, name: &str) {
    wait_for(&format!("{name} to be online"), || {
        let api = api.clone();
        let name = name.to_string();
        async move {
            let list: Vec<DeviceInfo> = api.get("/api/devices").await.ok()?;
            list.iter().find(|d| d.name == name && d.online).map(|_| ())
        }
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cloud_is_created_here_and_runs_again_after_a_restart() {
    let (_dir, dirs) = app_dirs();
    assert!(!dirs.is_set_up());
    let running = create_cloud(dirs.clone(), new_cloud("laptop"), tuning())
        .await
        .expect("created");
    assert!(dirs.is_set_up());
    assert!(running.runs_coordinator());
    assert_eq!(running.device_name, "laptop");
    assert!(AppSettings::load(&dirs).unwrap().runs_coordinator);
    let owner = owner_at(&running.cloud_address).await;
    online(&owner, "laptop").await;
    // The web interface is served.
    let page = reqwest::get(&running.web_url).await.unwrap();
    assert_eq!(page.status(), reqwest::StatusCode::OK);
    assert!(page.text().await.unwrap().contains("PocketCloud"));
    // A file stored here.
    let work = tempfile::tempdir().unwrap();
    let file = make_file(work.path(), "notes.txt", 2000, 7);
    commands::put(&dirs.home(), file, "this".into(), None, None)
        .await
        .expect("upload");
    let address = running.cloud_address.clone();
    running.stop().await.expect("stopped cleanly");

    // Started again: the same cloud (its identity is kept), this device back online.
    let running = Running::start(dirs.clone(), tuning())
        .await
        .expect("started again");
    let same = |a: &str| pocketcloud_net::parse_cloud_address(a).unwrap().id;
    assert_eq!(same(&running.cloud_address), same(&address));
    // The device's settings follow the coordinator to its new port.
    assert_eq!(dirs.home().load().unwrap().server, running.cloud_address);
    let owner = owner_at(&running.cloud_address).await;
    online(&owner, "laptop").await;
    let names: Vec<String> = files(&owner).await.into_iter().map(|f| f.name).collect();
    assert_eq!(names, ["notes.txt"]);
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_device_joins_with_an_invitation() {
    let (_a, laptop) = app_dirs();
    let host = create_cloud(laptop.clone(), new_cloud("laptop"), tuning())
        .await
        .unwrap();
    let config = laptop.home().load().unwrap();
    let invitation = commands::make_invitation(&commands::user_client(&config).unwrap(), &config.server)
        .await
        .unwrap();

    let (_b, phone) = app_dirs();
    let joining = Joining {
        invitation: invitation.link,
        device_name: "phone".into(),
        platform: "android".into(),
        quota: "1GB".into(),
    };
    let member = join_cloud(phone.clone(), joining, tuning())
        .await
        .expect("joined");
    assert!(!member.runs_coordinator());
    assert!(!AppSettings::load(&phone).unwrap().runs_coordinator);
    let owner = owner_at(&host.cloud_address).await;
    online(&owner, "phone").await;
    // The phone stores a file for the laptop, and lists it.
    let work = tempfile::tempdir().unwrap();
    let file = make_file(work.path(), "song.mp3", 5000, 3);
    commands::put(&laptop.home(), file, "phone".into(), None, None)
        .await
        .expect("upload");
    let api = commands::user_client(&phone.home().load().unwrap()).unwrap();
    let names: Vec<String> = files(&api).await.into_iter().map(|f| f.name).collect();
    assert_eq!(names, ["song.mp3"]);

    // Removed from the cloud elsewhere: the app hears of it, and is no longer set up.
    commands::device_remove(&laptop.home(), "phone".into(), true, None)
        .await
        .unwrap();
    wait_for("the phone's app to notice", || {
        let ended = member.node_ended();
        async move { ended }
    })
    .await;
    assert!(member.node_ended().unwrap().contains("removed from your cloud"));
    assert!(!phone.is_set_up());
    member.stop().await.expect("stopping after removal is fine");
    host.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mistakes_leave_nothing_behind() {
    let (_dir, dirs) = app_dirs();
    for (change, expected) in [
        (
            NewCloud {
                password: "short".into(),
                ..new_cloud("laptop")
            },
            "at least 8",
        ),
        (
            NewCloud {
                email: "not-an-email".into(),
                ..new_cloud("laptop")
            },
            "email",
        ),
        (
            NewCloud {
                device_name: "this".into(),
                ..new_cloud("laptop")
            },
            "reserved",
        ),
        (
            NewCloud {
                quota: "lots".into(),
                ..new_cloud("laptop")
            },
            "lots",
        ),
    ] {
        let msg = err_text(create_cloud(dirs.clone(), change, tuning()).await);
        assert!(msg.contains(expected), "{msg}");
        assert!(!dirs.is_set_up());
        assert!(!dirs.coordinator_db().exists(), "no coordinator was created");
    }
    let joining = Joining {
        invitation: "pocketcloud://not-a-real-link".into(),
        device_name: "phone".into(),
        platform: "android".into(),
        quota: "1GB".into(),
    };
    assert!(join_cloud(dirs.clone(), joining.clone(), tuning()).await.is_err());
    assert!(!dirs.is_set_up());

    // After the mistakes, it works; and it can't be done twice.
    let running = create_cloud(dirs.clone(), new_cloud("laptop"), tuning())
        .await
        .expect("created");
    let msg = err_text(create_cloud(dirs.clone(), new_cloud("laptop"), tuning()).await);
    assert!(msg.contains("already belongs to a cloud"), "{msg}");
    let msg = err_text(join_cloud(dirs.clone(), joining, tuning()).await);
    assert!(msg.contains("already belongs to a cloud"), "{msg}");
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_web_interface_finds_a_free_port() {
    let (_dir, dirs) = app_dirs();
    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = busy.local_addr().unwrap().port();
    let mut settings = AppSettings::load(&dirs).unwrap();
    settings.web_port = port;
    settings.save(&dirs).unwrap();
    // Only this computer uses it: another port does.
    let running = create_cloud(dirs.clone(), new_cloud("laptop"), tuning())
        .await
        .unwrap();
    assert!(
        !running.web_url.contains(&format!(":{port}/")),
        "{}",
        running.web_url
    );
    assert!(reqwest::get(&running.web_url)
        .await
        .unwrap()
        .status()
        .is_success());
    running.stop().await.unwrap();
    // Shared with the network, the port is what phones were told: said plainly.
    let mut settings = AppSettings::load(&dirs).unwrap();
    settings.share_on_network = true;
    settings.save(&dirs).unwrap();
    let busy_everywhere = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    settings.web_port = busy_everywhere.local_addr().unwrap().port();
    settings.save(&dirs).unwrap();
    let msg = err_text(Running::start(dirs.clone(), tuning()).await);
    assert!(msg.contains("another program uses it"), "{msg}");
    drop(busy);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_one_copy_of_the_app_runs() {
    let (_dir, dirs) = app_dirs();
    let held = dirs.lock().expect("the first copy");
    let msg = err_text(dirs.lock().map(|_| ()));
    assert!(msg.contains("already running"), "{msg}");
    drop(held);
    dirs.lock().expect("free again once the first copy ends");
}
