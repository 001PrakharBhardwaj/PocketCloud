//! Opening PocketCloud from anywhere with Tailscale (desktop app). CI can't
//! sign in to Tailscale, so a stand-in `tailscale` program answers like the
//! real one would (`src/bin/fake-tailscale.rs`), in every state Tailscale can
//! be in, and records what PocketCloud asked of it.

use pocketcloud_app::tailscale::{self, ProblemKind, Tailscale, TailscaleProblem};
use pocketcloud_app::{create_cloud, AppDirs, AppSettings, NewCloud, Running, Tuning};
use pocketcloud_tests::*;
use std::path::{Path, PathBuf};
use std::time::Duration;

const NAME: &str = "laptop.tail1234.ts.net";
const ADDRESS: &str = "https://laptop.tail1234.ts.net/";
const ENABLE: &str = "https://login.tailscale.com/f/serve?node=nFAKE123";

/// A stand-in Tailscale in `mode`, with its own folder.
struct Fake {
    dir: tempfile::TempDir,
}

impl Fake {
    fn new(mode: &str) -> Self {
        let fake = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        fake.set_mode(mode);
        fake
    }

    fn set_mode(&self, mode: &str) {
        std::fs::write(self.dir.path().join("mode"), mode).unwrap();
    }

    fn program(&self) -> Tailscale {
        Tailscale::at(env!("CARGO_BIN_EXE_fake-tailscale"))
            .with_env("FAKE_TAILSCALE_DIR", self.dir.path())
            .with_timeout(Duration::from_secs(10))
    }

    /// The commands it was given, in order.
    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn serve_config(&self) -> serde_json::Value {
        std::fs::read_to_string(self.dir.path().join("serve.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_else(|| serde_json::json!({}))
    }

    fn set_serve_config(&self, config: serde_json::Value) {
        std::fs::write(self.dir.path().join("serve.json"), config.to_string()).unwrap();
    }

    /// Where Tailscale forwards this computer's HTTPS address, if anywhere.
    fn forwards_to(&self) -> Option<String> {
        self.serve_config()["Web"][format!("{NAME}:443")]["Handlers"]["/"]["Proxy"]
            .as_str()
            .map(str::to_string)
    }

    /// Changes PocketCloud asked for (not checks).
    fn changes(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|c| c != "status --json" && c != "serve status --json")
            .collect()
    }
}

fn app_dirs(web_port: u16) -> (tempfile::TempDir, AppDirs) {
    let dir = tempfile::tempdir().unwrap();
    let dirs = AppDirs::new(dir.path().join("PocketCloud"));
    AppSettings {
        coordinator_relay: "none".into(),
        coordinator_bind: "127.0.0.1:0".into(),
        web_port,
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
        inventory_interval: Duration::from_secs(3600),
        device_network: Some(local_network()),
    }
}

fn new_cloud() -> NewCloud {
    NewCloud {
        email: EMAIL.into(),
        password: PASSWORD.into(),
        device_name: "laptop".into(),
        platform: "windows".into(),
        quota: "1GB".into(),
    }
}

async fn reachable(port: u16) -> bool {
    match reqwest::get(format!("http://127.0.0.1:{port}/")).await {
        Ok(response) => response.status().is_success(),
        Err(_) => false,
    }
}

fn settings(dirs: &AppDirs) -> AppSettings {
    AppSettings::load(dirs).unwrap()
}

/// A port nothing listens on, right now.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turned_on_the_web_interface_opens_at_the_https_address_and_turned_off_only_its_entry_goes() {
    let fake = Fake::new("running");
    // The usual case: a fixed port.
    let (_dir, dirs) = app_dirs(free_port());
    let running = create_cloud(dirs.clone(), new_cloud(), tuning()).await.unwrap();
    let port = running.web_port;
    assert_eq!(port, settings(&dirs).web_port);
    assert!(!settings(&dirs).tailscale);

    let address = tailscale::turn_on(dirs.clone(), port, fake.program())
        .await
        .unwrap();
    assert_eq!(address, ADDRESS);
    assert_eq!(
        fake.forwards_to().as_deref(),
        Some(format!("http://127.0.0.1:{port}").as_str())
    );
    assert_eq!(
        fake.changes(),
        vec![format!("serve --bg http://127.0.0.1:{port}")]
    );
    // What Tailscale forwards to answers: the web interface, on 127.0.0.1 only.
    assert!(reachable(port).await);
    let saved = settings(&dirs);
    assert!(saved.tailscale);
    assert_eq!(saved.tailscale_port, port);

    // The next start finds it shared already: nothing to change.
    running.stop().await.unwrap();
    let running = Running::start(dirs.clone(), tuning()).await.unwrap();
    assert_eq!(running.web_port, port, "Tailscale's port is kept");
    assert!(reachable(port).await);
    let address = tailscale::turn_on(dirs.clone(), running.web_port, fake.program())
        .await
        .unwrap();
    assert_eq!(address, ADDRESS);
    assert_eq!(fake.changes().len(), 1, "{:?}", fake.calls());

    // Something else the user shares on another port of this computer stays.
    let mut config = fake.serve_config();
    config["TCP"]["8443"] = serde_json::json!({"HTTPS": true});
    config["Web"][format!("{NAME}:8443")] =
        serde_json::json!({"Handlers": {"/": {"Proxy": "http://127.0.0.1:3000"}}});
    fake.set_serve_config(config);

    tailscale::turn_off(dirs.clone(), Some(fake.program()))
        .await
        .unwrap();
    assert_eq!(fake.forwards_to(), None);
    assert_eq!(
        fake.changes(),
        vec![
            format!("serve --bg http://127.0.0.1:{port}"),
            "serve --https=443 off".to_string()
        ]
    );
    assert!(!fake.calls().iter().any(|c| c.contains("reset")));
    assert!(fake.serve_config()["Web"][format!("{NAME}:8443")].is_object());
    let saved = settings(&dirs);
    assert!(!saved.tailscale);
    assert_eq!(saved.tailscale_port, 0);
    // Off, the web interface is still there for this computer.
    assert!(reachable(port).await);
    // Off twice: nothing of PocketCloud's is left to remove.
    tailscale::turn_off(dirs.clone(), Some(fake.program()))
        .await
        .unwrap();
    assert_eq!(fake.changes().len(), 2, "{:?}", fake.calls());
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_port_replaces_pocketclouds_own_entry() {
    let fake = Fake::new("running");
    // Any free port (as in some setups): it can change between starts.
    let (_dir, dirs) = app_dirs(0);
    tailscale::turn_on(dirs.clone(), 40001, fake.program())
        .await
        .unwrap();
    tailscale::turn_on(dirs.clone(), 40002, fake.program())
        .await
        .unwrap();
    assert_eq!(fake.forwards_to().as_deref(), Some("http://127.0.0.1:40002"));
    assert_eq!(
        fake.changes(),
        vec![
            "serve --bg http://127.0.0.1:40001",
            "serve --https=443 off",
            "serve --bg http://127.0.0.1:40002"
        ]
    );
    assert_eq!(settings(&dirs).tailscale_port, 40002);
}

async fn problem_turning_on(
    mode: &str,
    timeout: Duration,
) -> (Fake, AppDirs, TailscaleProblem, tempfile::TempDir) {
    let fake = Fake::new(mode);
    let (dir, dirs) = app_dirs(0);
    let started = std::time::Instant::now();
    let problem = tailscale::turn_on(dirs.clone(), 40000, fake.program().with_timeout(timeout))
        .await
        .expect_err(mode);
    assert!(
        started.elapsed() < timeout + Duration::from_secs(5),
        "{mode}: too slow"
    );
    // Nothing is remembered as on, and nothing is shared.
    assert!(!settings(&dirs).tailscale, "{mode}");
    assert_eq!(fake.forwards_to(), None, "{mode}");
    (fake, dirs, problem, dir)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_problem_is_said_plainly_and_nothing_is_left_half_on() {
    let long = Duration::from_secs(10);
    let (_, _, p, _d) = problem_turning_on("logged-out", long).await;
    assert_eq!(p.kind, ProblemKind::SignedOut);
    assert!(p.message.contains("isn't signed in"), "{}", p.message);
    assert_eq!(p.link.as_deref(), Some("https://login.tailscale.com/a/fake"));

    let (_, _, p, _d) = problem_turning_on("stopped", long).await;
    assert_eq!(p.kind, ProblemKind::Stopped);
    assert!(p.message.contains("disconnected"), "{}", p.message);

    let (_, _, p, _d) = problem_turning_on("no-daemon", long).await;
    assert_eq!(p.kind, ProblemKind::NotRunning);
    assert!(p.message.contains("isn't running"), "{}", p.message);

    for mode in ["https-off", "https-off-waits"] {
        let (fake, _, p, _d) = problem_turning_on(mode, long).await;
        assert_eq!(p.kind, ProblemKind::NeedsHttps, "{mode}");
        assert_eq!(p.link.as_deref(), Some(ENABLE), "{mode}");
        assert!(p.message.contains("public list"), "{}", p.message);
        assert!(p.message.contains("no files, passwords"), "{}", p.message);
        assert!(fake.changes().iter().all(|c| c.starts_with("serve --bg")));
    }

    let (_, _, p, _d) = problem_turning_on("serve-denied", long).await;
    assert_eq!(p.kind, ProblemKind::Failed);
    assert!(p.message.contains("Access denied"), "{}", p.message);

    let (_, _, p, _d) = problem_turning_on("crash", long).await;
    assert_eq!(p.kind, ProblemKind::Failed);
    assert!(p.message.contains("Tailscale failed"), "{}", p.message);

    let (_, _, p, _d) = problem_turning_on("hang", Duration::from_secs(1)).await;
    assert_eq!(p.kind, ProblemKind::TimedOut);
    assert!(p.message.contains("didn't answer"), "{}", p.message);

    // Not installed.
    let (_dir, dirs) = app_dirs(0);
    let missing: PathBuf = tempfile::tempdir().unwrap().path().join("tailscale");
    let p = tailscale::turn_on(dirs.clone(), 40000, Tailscale::at(&missing))
        .await
        .unwrap_err();
    assert_eq!(p.kind, ProblemKind::NotInstalled);
    assert_eq!(p.link.as_deref(), Some(tailscale::DOWNLOAD_LINK));
    assert!(p.message.contains("free"), "{}", p.message);
    assert!(!settings(&dirs).tailscale);
    assert!(tailscale::locate(Some(missing.parent().unwrap().as_os_str().into()), &[]).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_user_shares_already_is_left_alone() {
    let fake = Fake::new("running");
    let theirs = serde_json::json!({
        "TCP": {"443": {"HTTPS": true}},
        "Web": {format!("{NAME}:443"): {"Handlers": {"/": {"Proxy": "http://127.0.0.1:3000"}}}}
    });
    fake.set_serve_config(theirs.clone());
    let (_dir, dirs) = app_dirs(0);
    let p = tailscale::turn_on(dirs.clone(), 40000, fake.program())
        .await
        .unwrap_err();
    assert_eq!(p.kind, ProblemKind::ServeTaken);
    assert!(p.message.contains(ADDRESS), "{}", p.message);
    assert_eq!(fake.serve_config(), theirs);
    assert!(fake.changes().is_empty(), "{:?}", fake.calls());
    // Turning off (say, PocketCloud thought it was on) doesn't touch it either.
    let mut on = settings(&dirs);
    on.tailscale = true;
    on.tailscale_port = 40000;
    on.save(&dirs).unwrap();
    tailscale::turn_off(dirs.clone(), Some(fake.program()))
        .await
        .unwrap();
    assert_eq!(fake.serve_config(), theirs);
    assert!(fake.changes().is_empty(), "{:?}", fake.calls());
    assert!(!settings(&dirs).tailscale);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turning_off_while_tailscale_is_away_says_so_and_stays_on() {
    let fake = Fake::new("running");
    let (_dir, dirs) = app_dirs(0);
    tailscale::turn_on(dirs.clone(), 40000, fake.program())
        .await
        .unwrap();
    fake.set_mode("no-daemon");
    let p = tailscale::turn_off(dirs.clone(), Some(fake.program()))
        .await
        .unwrap_err();
    assert_eq!(p.kind, ProblemKind::NotRunning);
    assert!(p.message.contains("still on"), "{}", p.message);
    assert!(
        settings(&dirs).tailscale,
        "still on: Tailscale still forwards to it"
    );
    fake.set_mode("running");
    tailscale::turn_off(dirs.clone(), Some(fake.program()))
        .await
        .unwrap();
    assert_eq!(fake.forwards_to(), None);
    assert!(!settings(&dirs).tailscale);
    // Tailscale uninstalled since: nothing to remove, simply off.
    let mut on = settings(&dirs);
    on.tailscale = true;
    on.save(&dirs).unwrap();
    let gone = Tailscale::at(Path::new("/nowhere/at/all/tailscale"));
    tailscale::turn_off(dirs.clone(), Some(gone)).await.unwrap();
    assert!(!settings(&dirs).tailscale);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_tailscale_on_the_web_interface_keeps_its_port_or_says_why_not() {
    let fake = Fake::new("running");
    let (_dir, dirs) = app_dirs(free_port());
    let running = create_cloud(dirs.clone(), new_cloud(), tuning()).await.unwrap();
    let port = running.web_port;
    tailscale::turn_on(dirs.clone(), port, fake.program())
        .await
        .unwrap();
    running.stop().await.unwrap();

    // Another program took the port meanwhile: no other port would do.
    let busy = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let msg = format!("{:#}", Running::start(dirs.clone(), tuning()).await.unwrap_err());
    assert!(msg.contains("another program uses it"), "{msg}");
    assert!(msg.contains("Tailscale"), "{msg}");
    drop(busy);

    // Off again, any port does.
    tailscale::turn_off(dirs.clone(), Some(fake.program()))
        .await
        .unwrap();
    let busy = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let running = Running::start(dirs.clone(), tuning()).await.unwrap();
    assert_ne!(running.web_port, port);
    // ...and Tailscale can't be turned on for a port that isn't the usual one.
    let p = tailscale::turn_on(dirs.clone(), running.web_port, fake.program())
        .await
        .unwrap_err();
    assert_eq!(p.kind, ProblemKind::PortTaken);
    assert!(p.message.contains(&port.to_string()), "{}", p.message);
    assert!(!settings(&dirs).tailscale);
    running.stop().await.unwrap();
    drop(busy);
}
