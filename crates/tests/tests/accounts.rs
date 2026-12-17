//! Account security: sign-out, sessions, expiry, password changes and limits
//! on password guessing.

use pocketcloud::api::Coordinator;
use pocketcloud::commands;
use pocketcloud::config::Home;
use pocketcloud_coordinator::Settings;
use pocketcloud_proto::*;
use pocketcloud_tests::*;
use std::time::Duration;
use tempfile::TempDir;

/// A computer that signs in but doesn't join the cloud as a device.
struct Computer {
    _dir: TempDir,
    home: Home,
}

impl Computer {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(Some(dir.path().to_path_buf())).unwrap();
        Computer { _dir: dir, home }
    }

    async fn login(&self, cloud: &Cloud) {
        self.login_with(cloud, EMAIL, PASSWORD).await.expect("login");
    }

    async fn login_with(&self, cloud: &Cloud, email: &str, password: &str) -> anyhow::Result<()> {
        commands::auth(
            &self.home,
            cloud.url.clone(),
            email.into(),
            Some(password.into()),
            false,
        )
        .await
    }

    fn token(&self) -> String {
        self.home.load().unwrap().user_token.expect("signed in")
    }

    fn client(&self) -> Coordinator {
        commands::user_client(&self.home.load().unwrap()).unwrap()
    }
}

async fn works(cloud: &Cloud, token: &str) -> anyhow::Result<()> {
    let _: Vec<FileInfo> = Coordinator::new(&cloud.url, Some(token.into()))
        .get("/api/files")
        .await?;
    Ok(())
}

async fn sessions(api: &Coordinator) -> Vec<SessionInfo> {
    api.get("/api/sessions").await.expect("sessions")
}

async fn raw_login(cloud: &Cloud, email: &str, password: &str) -> anyhow::Result<TokenResponse> {
    login_with(&Coordinator::new(&cloud.url, None), email, password).await
}

/// Sign in over plain HTTP, as a new client each time (all from this machine's address).
async fn http_login(cloud: &Cloud, email: &str, password: &str) -> anyhow::Result<TokenResponse> {
    login_with(&Coordinator::new(&cloud.http_url, None), email, password).await
}

async fn login_with(api: &Coordinator, email: &str, password: &str) -> anyhow::Result<TokenResponse> {
    api.post(
        "/api/login",
        &AuthRequest {
            email: email.into(),
            password: password.into(),
        },
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn logout_ends_the_session() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let pc = Computer::new();
    pc.login(&cloud).await;
    let token = pc.token();
    works(&cloud, &token).await.unwrap();

    commands::logout(&pc.home).await.unwrap();
    assert!(pc.home.load().unwrap().user_token.is_none());
    let msg = err_text(works(&cloud, &token).await);
    assert!(msg.contains("not signed in"), "{msg}");
    let msg = err_text(commands::logout(&pc.home).await);
    assert!(msg.contains("you're not signed in here"), "{msg}");

    // Signing in again on the same computer ends the earlier sign-in.
    pc.login(&cloud).await;
    let first = pc.token();
    pc.login(&cloud).await;
    assert!(works(&cloud, &first).await.is_err());
    works(&cloud, &pc.token()).await.unwrap();

    // A device's own key isn't a sign-in: logout explains instead.
    let laptop = cloud.device("laptop", "1GB").await;
    let msg = err_text(commands::logout(&laptop.home).await);
    assert!(
        msg.contains("this device ('laptop') is a member of your cloud"),
        "{msg}"
    );
    let msg = err_text(laptop.client().post_empty::<OkResponse>("/api/logout").await);
    assert!(msg.contains("can't be signed out"), "{msg}");
    assert!(laptop.client().get::<Vec<FileInfo>>("/api/files").await.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn list_and_revoke_sessions() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let (a, b) = (Computer::new(), Computer::new());
    a.login(&cloud).await;
    b.login(&cloud).await;

    let list = sessions(&a.client()).await;
    assert_eq!(list.len(), 3, "sign-up, a and b");
    assert_eq!(list.iter().filter(|s| s.current).count(), 1);
    assert!(
        list.iter().all(|s| s.client.starts_with("pocketcloud/")),
        "{list:?}"
    );
    commands::sessions(&a.home).await.unwrap();

    // End b's sign-in from a, by an id prefix.
    let b_id = sessions(&b.client())
        .await
        .into_iter()
        .find(|s| s.current)
        .unwrap()
        .id;
    commands::revoke_session(&a.home, b_id[..6].into()).await.unwrap();
    let msg = err_text(works(&cloud, &b.token()).await);
    assert!(msg.contains("not signed in"), "{msg}");
    assert_eq!(sessions(&a.client()).await.len(), 2);
    let msg = err_text(commands::revoke_session(&a.home, "zzzz".into()).await);
    assert!(msg.contains("no sign-in session 'zzzz'"), "{msg}");

    // Someone else's account can't touch these sessions.
    let other = Computer::new();
    commands::auth(
        &other.home,
        cloud.url.clone(),
        "other@example.com".into(),
        Some(PASSWORD.into()),
        true,
    )
    .await
    .unwrap();
    assert_eq!(sessions(&other.client()).await.len(), 1);
    let a_id = sessions(&a.client())
        .await
        .into_iter()
        .find(|s| s.current)
        .unwrap()
        .id;
    let msg = err_text(
        other
            .client()
            .delete::<OkResponse>(&format!("/api/sessions/{a_id}"))
            .await,
    );
    assert!(msg.contains("no such sign-in session"), "{msg}");
    works(&cloud, &a.token()).await.unwrap();

    // A device sees the sessions too, none of them its own.
    let laptop = cloud.device("laptop", "1GB").await;
    assert!(sessions(&laptop.client()).await.iter().all(|s| !s.current));

    // Ending your own sign-in signs you out here.
    commands::revoke_session(&a.home, a_id).await.unwrap();
    assert!(a.home.load().unwrap().user_token.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unused_sessions_expire() {
    let cloud = Cloud::start_with(Settings {
        session_idle_secs: 4,
        ..test_settings()
    })
    .await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let (busy, idle) = (Computer::new(), Computer::new());
    idle.login(&cloud).await;
    let idle_since = std::time::Instant::now();
    busy.login(&cloud).await;

    // Being used keeps a session alive past the idle limit (used often
    // enough that even a slow machine never leaves it idle that long).
    while idle_since.elapsed() < Duration::from_secs(6) {
        works(&cloud, &busy.token()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    works(&cloud, &busy.token()).await.unwrap();
    let msg = err_text(works(&cloud, &idle.token()).await);
    assert!(
        msg.contains("your sign-in expired after 4 seconds without use"),
        "{msg}"
    );
    assert_eq!(
        sessions(&busy.client()).await.len(),
        1,
        "expired sessions aren't listed"
    );
    // Devices use their own keys, which don't expire.
    assert!(laptop.client().get::<Vec<FileInfo>>("/api/files").await.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn change_password() {
    let cloud = Cloud::start().await;
    cloud.signup().await;
    let laptop = cloud.device("laptop", "1GB").await;
    let (a, b) = (Computer::new(), Computer::new());
    a.login(&cloud).await;
    b.login(&cloud).await;
    const NEW: &str = "a much better password";

    let msg =
        err_text(commands::change_password(&a.home, Some("wrong password".into()), Some(NEW.into())).await);
    assert!(msg.contains("your current password is wrong"), "{msg}");
    let msg = err_text(commands::change_password(&a.home, Some(PASSWORD.into()), Some("short".into())).await);
    assert!(msg.contains("at least 8 characters"), "{msg}");
    let msg =
        err_text(commands::change_password(&a.home, Some(PASSWORD.into()), Some(PASSWORD.into())).await);
    assert!(msg.contains("the same as the current one"), "{msg}");
    // The server checks too.
    let msg = err_text(
        a.client()
            .post::<_, ChangePasswordResponse>(
                "/api/account/password",
                &ChangePasswordRequest {
                    current_password: PASSWORD.into(),
                    new_password: "short".into(),
                },
            )
            .await,
    );
    assert!(msg.contains("at least 8 characters"), "{msg}");
    works(&cloud, &b.token()).await.unwrap();

    let resp: ChangePasswordResponse = a
        .client()
        .post(
            "/api/account/password",
            &ChangePasswordRequest {
                current_password: PASSWORD.into(),
                new_password: NEW.into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(resp.signed_out_sessions, 2, "the sign-up session and b");
    works(&cloud, &a.token()).await.unwrap();
    assert!(works(&cloud, &b.token()).await.is_err());
    // Devices stay connected.
    assert!(laptop.client().get::<Vec<FileInfo>>("/api/files").await.is_ok());
    upload(&laptop, "laptop", None, "after.jpg", 100).await;

    let msg = err_text(b.login_with(&cloud, EMAIL, PASSWORD).await);
    assert!(msg.contains("wrong email or password"), "{msg}");
    b.login_with(&cloud, EMAIL, NEW).await.unwrap();

    // Changing it from a device signs out every sign-in session.
    commands::change_password(&laptop.home, Some(NEW.into()), Some(PASSWORD.into()))
        .await
        .unwrap();
    assert!(works(&cloud, &a.token()).await.is_err());
    assert!(works(&cloud, &b.token()).await.is_err());
    raw_login(&cloud, EMAIL, PASSWORD).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn password_guessing_is_limited() {
    let cloud = Cloud::start_with(Settings {
        auth_window_secs: 5,
        max_failures_per_account: 3,
        max_failures_per_ip: 5,
        ..test_settings()
    })
    .await;
    cloud.signup().await;

    // Unknown emails and wrong passwords look the same.
    let unknown = err_text(http_login(&cloud, "nobody@example.com", PASSWORD).await);
    assert!(unknown.contains("wrong email or password"), "{unknown}");
    for _ in 0..3 {
        let msg = err_text(http_login(&cloud, EMAIL, "guess-guess").await);
        assert!(msg.contains("wrong email or password"), "{msg}");
    }
    // The account is locked for a while, even for the right password...
    let err = http_login(&cloud, EMAIL, PASSWORD).await.unwrap_err();
    assert_eq!(pocketcloud::api::failure_status(&err), Some(429));
    let msg = format!("{err:#}");
    assert!(
        msg.contains("too many failed sign-in attempts. Try again in"),
        "{msg}"
    );
    // ...and this address has one failure left before it is locked out entirely.
    let msg = err_text(http_login(&cloud, "someone@example.com", "guess-guess").await);
    assert!(msg.contains("wrong email or password"), "{msg}");
    let msg = err_text(http_login(&cloud, "someone-else@example.com", "guess-guess").await);
    assert!(msg.contains("too many failed sign-in attempts"), "{msg}");

    // Locks lift when the window has passed.
    tokio::time::sleep(Duration::from_millis(5100)).await;
    http_login(&cloud, EMAIL, PASSWORD).await.unwrap();

    // Signing in successfully clears the account's earlier failures.
    for _ in 0..2 {
        http_login(&cloud, EMAIL, "guess-guess").await.unwrap_err();
    }
    http_login(&cloud, EMAIL, PASSWORD).await.unwrap();
    for _ in 0..2 {
        http_login(&cloud, EMAIL, "guess-guess").await.unwrap_err();
    }
    http_login(&cloud, EMAIL, PASSWORD).await.unwrap();

    // Checking the current password when changing it is limited the same way.
    tokio::time::sleep(Duration::from_millis(5100)).await;
    let pc = Computer::new();
    pc.login(&cloud).await;
    for _ in 0..3 {
        let msg = err_text(
            commands::change_password(&pc.home, Some("guess-guess".into()), Some("new password".into()))
                .await,
        );
        assert!(msg.contains("current password is wrong"), "{msg}");
    }
    let msg = err_text(
        commands::change_password(&pc.home, Some(PASSWORD.into()), Some("new password".into())).await,
    );
    assert!(msg.contains("too many wrong passwords"), "{msg}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_accounts_are_limited_per_network() {
    let cloud = Cloud::start_with(Settings {
        max_signups_per_ip: 2,
        ..test_settings()
    })
    .await;
    let signup = |api: Coordinator, email: &'static str| async move {
        api.post::<_, TokenResponse>(
            "/api/signup",
            &AuthRequest {
                email: email.into(),
                password: PASSWORD.into(),
            },
        )
        .await
    };
    // Plain HTTP: counted per address, whichever client asks.
    signup(Coordinator::new(&cloud.http_url, None), "one@example.com")
        .await
        .unwrap();
    signup(Coordinator::new(&cloud.http_url, None), "two@example.com")
        .await
        .unwrap();
    let msg = err_text(signup(Coordinator::new(&cloud.http_url, None), "three@example.com").await);
    assert!(msg.contains("too many new accounts from this network"), "{msg}");

    // Encrypted connections reveal no address when relayed: counted per
    // connecting identity instead.
    let client = Coordinator::new(&cloud.url, None);
    signup(client.clone(), "four@example.com").await.unwrap();
    signup(client.clone(), "five@example.com").await.unwrap();
    let msg = err_text(signup(client.clone(), "six@example.com").await);
    assert!(msg.contains("too many new accounts"), "{msg}");

    // Signing in to existing accounts is unaffected.
    let pc = Computer::new();
    commands::auth(
        &pc.home,
        cloud.url.clone(),
        "one@example.com".into(),
        Some(PASSWORD.into()),
        false,
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn over_encrypted_connections_guesses_are_limited_per_identity() {
    let cloud = Cloud::start_with(Settings {
        auth_window_secs: 60,
        max_failures_per_account: 100,
        max_failures_per_ip: 3,
        ..test_settings()
    })
    .await;
    cloud.signup().await;
    let guesser = Coordinator::new(&cloud.url, None);
    for i in 0..3 {
        let msg = err_text(login_with(&guesser, &format!("user{i}@example.com"), "guess-guess").await);
        assert!(msg.contains("wrong email or password"), "{msg}");
    }
    let msg = err_text(login_with(&guesser, "user9@example.com", "guess-guess").await);
    assert!(msg.contains("too many failed sign-in attempts"), "{msg}");
    // Someone else is not locked out by it.
    raw_login(&cloud, EMAIL, PASSWORD).await.unwrap();
}
