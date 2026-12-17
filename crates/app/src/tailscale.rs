//! Opening PocketCloud from anywhere, over HTTPS, with Tailscale.
//!
//! Tailscale (free for personal use) joins the user's own devices in a private
//! network, a "tailnet", and its Serve feature gives this computer an HTTPS
//! address in it, like `https://laptop.tail1234.ts.net/`, with a real
//! certificate. Serve forwards that address to the web interface, which stays
//! on 127.0.0.1. So the iPhone, signed in to the same Tailscale account, opens
//! PocketCloud in Safari over HTTPS, at home or away.
//!
//! PocketCloud only runs Tailscale's own command-line program:
//! - `tailscale status --json`: is it running and signed in, and this
//!   computer's name (`Self.DNSName`);
//! - `tailscale serve status --json`: what is shared already;
//! - `tailscale serve --bg http://127.0.0.1:<port>`: share the web interface
//!   at `https://<name>/` (port 443), kept by Tailscale across restarts;
//! - `tailscale serve --https=443 off`: stop sharing it, and only when what is
//!   shared there is PocketCloud's. Never `tailscale serve reset`, which would
//!   remove everything else the user shares.
//!
//! Every problem becomes a [`TailscaleProblem`] in plain words. Tests use a
//! stand-in program ([`Tailscale::at`]).

use crate::{AppDirs, AppSettings};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};

/// Where Tailscale is offered, free.
pub const DOWNLOAD_LINK: &str = "https://tailscale.com/download";
/// Names a different program instead of looking for Tailscale (checks, or an
/// unusual install).
pub const PROGRAM_VAR: &str = "POCKETCLOUD_TAILSCALE";
/// How long one Tailscale command may take.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// What went wrong, for the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemKind {
    /// No Tailscale program on this computer.
    NotInstalled,
    /// Installed, but its background service doesn't answer.
    NotRunning,
    /// Not signed in to a Tailscale account.
    SignedOut,
    /// Signed in, but disconnected (or still starting, or awaiting approval).
    Stopped,
    /// HTTPS (or Serve) isn't allowed in the tailnet yet: the user allows it
    /// once, at `link`.
    NeedsHttps,
    /// The web interface couldn't have its usual port.
    PortTaken,
    /// Tailscale already shares something else at this computer's address.
    ServeTaken,
    /// A Tailscale command failed.
    Failed,
    /// A Tailscale command didn't finish in time.
    TimedOut,
}

/// Why PocketCloud can't be opened from anywhere, in plain words, with a
/// link to open when there is one that helps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleProblem {
    pub kind: ProblemKind,
    pub message: String,
    pub link: Option<String>,
}

impl TailscaleProblem {
    fn new(kind: ProblemKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            link: None,
        }
    }

    fn with_link(mut self, link: impl Into<String>) -> Self {
        self.link = Some(link.into());
        self
    }
}

impl std::fmt::Display for TailscaleProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TailscaleProblem {}

type Result<T> = std::result::Result<T, TailscaleProblem>;

/// Tailscale's command-line program on this computer.
#[derive(Debug, Clone)]
pub struct Tailscale {
    program: PathBuf,
    env: Vec<(OsString, OsString)>,
    timeout: Duration,
}

impl Tailscale {
    /// Find Tailscale: [`PROGRAM_VAR`] if set, then `PATH`, then where its
    /// installers put it.
    pub fn find() -> Result<Self> {
        if let Some(program) = std::env::var_os(PROGRAM_VAR).filter(|p| !p.is_empty()) {
            return Ok(Self::at(program));
        }
        locate(std::env::var_os("PATH"), &usual_places())
            .map(Self::at)
            .ok_or_else(not_installed)
    }

    /// The program at `program` (a stand-in, in tests).
    pub fn at(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            env: Vec::new(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Run the program with this environment variable set too.
    pub fn with_env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// How long each command may take.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// This computer's name in the tailnet, like `laptop.tail1234.ts.net`, if
    /// Tailscale runs and is signed in.
    pub async fn machine_name(&self) -> Result<String> {
        let out = self.run(&["status", "--json"], false).await?;
        if !out.success {
            let text = out.all.to_lowercase();
            if text.contains("failed to connect")
                || text.contains("not running")
                || text.contains("doesn't appear to be running")
                || text.contains("is tailscaled running")
                || text.contains("connection refused")
            {
                return Err(not_running());
            }
            return Err(failed("checking Tailscale", &out.all));
        }
        let status: serde_json::Value = serde_json::from_str(&out.stdout)
            .map_err(|_| failed("checking Tailscale (it answered something unexpected)", &out.all))?;
        let state = status["BackendState"].as_str().unwrap_or_default();
        let auth_url = status["AuthURL"].as_str().filter(|u| u.starts_with("https://"));
        match state {
            "Running" => {}
            "NeedsLogin" => {
                let problem = TailscaleProblem::new(
                    ProblemKind::SignedOut,
                    "Tailscale isn't signed in on this computer. Open Tailscale and sign in (with the \
                     same account as on your iPhone), then try again.",
                );
                return Err(match auth_url {
                    Some(url) => problem.with_link(url),
                    None => problem,
                });
            }
            "Stopped" => {
                return Err(TailscaleProblem::new(
                    ProblemKind::Stopped,
                    "Tailscale is disconnected on this computer. Open Tailscale and connect, then try \
                     again.",
                ))
            }
            "NeedsMachineAuth" => {
                return Err(TailscaleProblem::new(
                    ProblemKind::Stopped,
                    "This computer is waiting to be approved in your tailnet. Approve it in Tailscale's \
                     admin console (Machines), then try again.",
                ))
            }
            "Starting" | "NoState" | "" => {
                return Err(TailscaleProblem::new(
                    ProblemKind::Stopped,
                    "Tailscale is still starting on this computer. Wait a moment, then try \
                     again.",
                ))
            }
            other => {
                return Err(TailscaleProblem::new(
                    ProblemKind::Stopped,
                    format!(
                        "Tailscale isn't connected on this computer (it says \"{other}\"). Open \
                         Tailscale and connect, then try again."
                    ),
                ))
            }
        }
        let name = status["Self"]["DNSName"]
            .as_str()
            .unwrap_or_default()
            .trim_end_matches('.')
            .to_string();
        if name.is_empty() || !name.contains('.') {
            return Err(TailscaleProblem::new(
                ProblemKind::NeedsHttps,
                "Tailscale gave this computer no web name. Turn on MagicDNS and HTTPS on the DNS page \
                 of Tailscale's admin console, then try again.",
            )
            .with_link("https://login.tailscale.com/admin/dns"));
        }
        Ok(name)
    }

    /// What Tailscale shares at `name`'s HTTPS address (port 443).
    async fn shared_at(&self, name: &str) -> Result<Shared> {
        let out = self.run(&["serve", "status", "--json"], false).await?;
        if !out.success {
            return Err(failed("checking what Tailscale shares", &out.all));
        }
        let text = out.stdout.trim();
        if text.is_empty() || !text.starts_with('{') {
            // Nothing is shared (some versions print a sentence then).
            return Ok(Shared::Nothing);
        }
        let config: serde_json::Value = serde_json::from_str(text).map_err(|_| {
            failed(
                "checking what Tailscale shares (it answered something unexpected)",
                text,
            )
        })?;
        Ok(Shared::read(&config, name))
    }

    /// Run a Tailscale command. `watch_for_link`: if it prints a link to
    /// Tailscale's website (to allow a feature) stop it there: newer
    /// versions wait until it's allowed.
    async fn run(&self, args: &[&str], watch_for_link: bool) -> Result<Output> {
        let mut command = tokio::process::Command::new(&self.program);
        command
            .args(args)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            // No console window flashing up from the tray app.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => not_installed(),
            _ => TailscaleProblem::new(
                ProblemKind::Failed,
                format!("PocketCloud couldn't run Tailscale ({e}). Reinstall Tailscale, then try again."),
            ),
        })?;
        let (lines, mut incoming) = tokio::sync::mpsc::unbounded_channel::<(bool, String)>();
        if let Some(stdout) = child.stdout.take() {
            let lines = lines.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let _ = lines.send((true, line));
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let lines = lines.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let _ = lines.send((false, line));
                }
            });
        }
        drop(lines);
        let finished = async {
            let mut out = Output::default();
            while let Some((is_stdout, line)) = incoming.recv().await {
                if watch_for_link {
                    if let Some(link) = website_link(&line) {
                        return Ok(Err(link));
                    }
                }
                if is_stdout {
                    out.stdout.push_str(&line);
                    out.stdout.push('\n');
                }
                out.all.push_str(&line);
                out.all.push('\n');
            }
            out.success = child.wait().await?.success();
            std::io::Result::Ok(Ok(out))
        };
        match tokio::time::timeout(self.timeout, finished).await {
            Ok(Ok(Ok(out))) => Ok(out),
            Ok(Ok(Err(link))) => Err(needs_https(link)),
            Ok(Err(e)) => Err(TailscaleProblem::new(
                ProblemKind::Failed,
                format!("PocketCloud lost touch with Tailscale ({e}). Try again."),
            )),
            Err(_) => Err(TailscaleProblem::new(
                ProblemKind::TimedOut,
                format!(
                    "Tailscale didn't answer within {} seconds. Make sure the Tailscale app runs and is \
                     connected, then try again.",
                    self.timeout.as_secs()
                ),
            )),
        }
        // The child, if it still runs, is stopped when dropped.
    }
}

#[derive(Debug, Default)]
struct Output {
    success: bool,
    stdout: String,
    /// What it printed, both streams.
    all: String,
}

/// What Tailscale shares at this computer's HTTPS address.
#[derive(Debug, PartialEq, Eq)]
enum Shared {
    Nothing,
    /// One web address, forwarded to this local address.
    Proxy(String),
    /// Anything else (several paths, files, raw TCP...).
    Other,
}

impl Shared {
    fn read(config: &serde_json::Value, name: &str) -> Self {
        let tcp = &config["TCP"]["443"];
        let web = config["Web"]
            .as_object()
            .and_then(|web| {
                web.iter()
                    .find(|(host, _)| host.eq_ignore_ascii_case(&format!("{name}:443")))
            })
            .map(|(_, v)| v);
        match (tcp.is_null(), web) {
            (true, None) => Shared::Nothing,
            (_, Some(web)) if !tcp.is_object() || tcp["HTTPS"].as_bool() == Some(true) => {
                let handlers = web["Handlers"].as_object();
                match handlers {
                    Some(h) if h.len() == 1 => {
                        match (h.get("/"), h.get("/").and_then(|h| h["Proxy"].as_str())) {
                            (Some(_), Some(proxy)) => Shared::Proxy(proxy.trim_end_matches('/').to_string()),
                            _ => Shared::Other,
                        }
                    }
                    Some(h) if h.is_empty() => Shared::Nothing,
                    _ => Shared::Other,
                }
            }
            _ => Shared::Other,
        }
    }

    /// Whether it is PocketCloud's web interface at one of these ports.
    fn is_ours(&self, ports: &[u16]) -> bool {
        match self {
            Shared::Proxy(to) => ports
                .iter()
                .filter(|p| **p != 0)
                .any(|p| *to == local_target(*p) || *to == format!("http://localhost:{p}")),
            _ => false,
        }
    }
}

/// Where Serve forwards to: the web interface, on this computer only.
fn local_target(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// The address the iPhone opens.
pub fn address(name: &str) -> String {
    format!("https://{name}/")
}

/// A link to Tailscale's website in a line of output, if there is one.
fn website_link(line: &str) -> Option<String> {
    line.split_whitespace().find_map(|word| {
        let word = word.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '<' | '>' | ','));
        let rest = word.strip_prefix("https://")?;
        let host = rest.split(['/', '?', '#']).next()?.to_ascii_lowercase();
        (host == "tailscale.com" || host.ends_with(".tailscale.com")).then(|| word.to_string())
    })
}

fn not_installed() -> TailscaleProblem {
    TailscaleProblem::new(
        ProblemKind::NotInstalled,
        "Tailscale isn't installed on this computer. Get it free at tailscale.com/download (the free \
         Personal plan is enough), sign in, install it on your iPhone too with the same account, then \
         try again.",
    )
    .with_link(DOWNLOAD_LINK)
}

fn not_running() -> TailscaleProblem {
    TailscaleProblem::new(
        ProblemKind::NotRunning,
        "Tailscale is installed but isn't running. Start the Tailscale app and sign in, then try \
         again.",
    )
}

fn needs_https(link: String) -> TailscaleProblem {
    TailscaleProblem::new(
        ProblemKind::NeedsHttps,
        "Tailscale needs your permission, once, to give this computer an HTTPS address. Open the link, \
         allow it for your tailnet, then try again. Allowing it adds this computer's Tailscale \
         name (like laptop.tail1234.ts.net) to a public list of web certificates; no files, passwords \
         or other data are published.",
    )
    .with_link(link)
}

fn failed(doing: &str, output: &str) -> TailscaleProblem {
    let said: Vec<&str> = output.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let said = said[said.len().saturating_sub(3)..].join(" ");
    let said = match said.chars().count() {
        0 => "it said nothing".to_string(),
        n if n > 300 => format!("it said: {}…", said.chars().take(300).collect::<String>()),
        _ => format!("it said: {said}"),
    };
    TailscaleProblem::new(
        ProblemKind::Failed,
        format!(
            "Tailscale failed while {doing} ({said}). Make sure Tailscale is up to date and \
             connected, then try again."
        ),
    )
}

/// The first `tailscale` program found in `path` (the `PATH` variable), else
/// in `places`.
pub fn locate(path: Option<OsString>, places: &[PathBuf]) -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "tailscale.exe"
    } else {
        "tailscale"
    };
    let in_path = path
        .iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(name));
    in_path.chain(places.iter().cloned()).find(|p| is_program(p))
}

fn is_program(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| m.is_file())
}

/// Where Tailscale's installers put its command-line program.
fn usual_places() -> Vec<PathBuf> {
    let mut places = Vec::new();
    if cfg!(windows) {
        for var in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
            if let Some(dir) = std::env::var_os(var) {
                places.push(PathBuf::from(dir).join("Tailscale").join("tailscale.exe"));
            }
        }
        places.push(PathBuf::from(r"C:\Program Files\Tailscale\tailscale.exe"));
    } else if cfg!(target_os = "macos") {
        places.push(PathBuf::from(
            "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        ));
        places.push(PathBuf::from("/opt/homebrew/bin/tailscale"));
        places.push(PathBuf::from("/usr/local/bin/tailscale"));
    } else {
        places.push(PathBuf::from("/usr/bin/tailscale"));
        places.push(PathBuf::from("/usr/local/bin/tailscale"));
        places.push(PathBuf::from("/usr/sbin/tailscale"));
        places.push(PathBuf::from("/snap/bin/tailscale"));
    }
    places
}

/// Open PocketCloud from anywhere: check Tailscale runs and is signed in, have
/// it share the web interface (running at `web_port` on 127.0.0.1) at this
/// computer's HTTPS address, and remember that it's on. Returns the address.
///
/// Changes nothing that isn't PocketCloud's: if Tailscale already shares
/// something else at that address, this says so instead.
pub async fn turn_on(dirs: AppDirs, web_port: u16, tailscale: Tailscale) -> Result<String> {
    let mut settings = AppSettings::load(&dirs).map_err(settings_problem)?;
    if settings.web_port != 0 && settings.web_port != web_port {
        return Err(port_taken(settings.web_port));
    }
    let name = tailscale.machine_name().await?;
    let shared = tailscale.shared_at(&name).await?;
    let ours = [web_port];
    let ours_before = [settings.tailscale_port, settings.web_port];
    if !shared.is_ours(&ours) {
        match &shared {
            Shared::Nothing => {}
            // PocketCloud's, from when its web interface had another port.
            other if other.is_ours(&ours_before) => {
                stop_serving(&tailscale).await?;
            }
            _ => {
                return Err(TailscaleProblem::new(
                    ProblemKind::ServeTaken,
                    format!(
                        "Tailscale on this computer already shares something else at {}. PocketCloud \
                         leaves it alone: remove it first (\"tailscale serve status\" shows it), then \
                         try again.",
                        address(&name)
                    ),
                ));
            }
        }
        let target = local_target(web_port);
        let out = tailscale.run(&["serve", "--bg", &target], true).await?;
        if !out.success {
            return Err(failed("sharing PocketCloud", &out.all));
        }
        if !tailscale.shared_at(&name).await?.is_ours(&ours) {
            return Err(failed("sharing PocketCloud (it didn't take)", &out.all));
        }
    }
    settings.tailscale = true;
    settings.tailscale_port = web_port;
    settings.save(&dirs).map_err(settings_problem)?;
    Ok(address(&name))
}

/// Stop opening PocketCloud from anywhere: remove PocketCloud's own entry
/// from Tailscale (nothing else) and remember that it's off. If Tailscale is
/// gone from this computer there is nothing to remove.
pub async fn turn_off(dirs: AppDirs, tailscale: Option<Tailscale>) -> Result<()> {
    let mut settings = AppSettings::load(&dirs).map_err(settings_problem)?;
    if let Some(tailscale) = tailscale {
        match tailscale.machine_name().await {
            Ok(name) => {
                let ours = [settings.tailscale_port, settings.web_port];
                if tailscale.shared_at(&name).await?.is_ours(&ours) {
                    stop_serving(&tailscale).await?;
                }
            }
            Err(p) if p.kind == ProblemKind::NotInstalled => {}
            // Signed out or disconnected, the old entry stays inside
            // Tailscale and would work again once it reconnects.
            Err(p) => {
                return Err(TailscaleProblem {
                    message: format!(
                        "PocketCloud couldn't remove its address from Tailscale, so it is still on. {}",
                        p.message
                    ),
                    ..p
                })
            }
        }
    }
    settings.tailscale = false;
    settings.tailscale_port = 0;
    settings.save(&dirs).map_err(settings_problem)
}

async fn stop_serving(tailscale: &Tailscale) -> Result<()> {
    let out = tailscale.run(&["serve", "--https=443", "off"], false).await?;
    match out.success {
        true => Ok(()),
        false => Err(failed("removing PocketCloud's address", &out.all)),
    }
}

fn port_taken(port: u16) -> TailscaleProblem {
    TailscaleProblem::new(
        ProblemKind::PortTaken,
        format!(
            "Another program on this computer uses port {port}, which PocketCloud needs to be opened \
             with Tailscale. Close that program and restart PocketCloud, then try again."
        ),
    )
}

fn settings_problem(e: anyhow::Error) -> TailscaleProblem {
    TailscaleProblem::new(
        ProblemKind::Failed,
        format!("PocketCloud couldn't read or save its settings ({e:#})."),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_to_tailscale_are_found_and_others_ignored() {
        assert_eq!(
            website_link("         https://login.tailscale.com/f/serve?node=n123"),
            Some("https://login.tailscale.com/f/serve?node=n123".into())
        );
        assert_eq!(website_link("https://laptop.tail1.ts.net/"), None);
        assert_eq!(website_link("see https://tailscale.com.evil.example/x"), None);
        assert_eq!(website_link("nothing here"), None);
    }

    #[test]
    fn what_is_shared_is_read() {
        let name = "laptop.tail1.ts.net";
        let ours = serde_json::json!({
            "TCP": {"443": {"HTTPS": true}},
            "Web": {"laptop.tail1.ts.net:443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:8800"}}}}
        });
        assert!(Shared::read(&ours, name).is_ours(&[8800]));
        assert!(!Shared::read(&ours, name).is_ours(&[8801, 0]));
        assert_eq!(Shared::read(&serde_json::json!({}), name), Shared::Nothing);
        let two = serde_json::json!({
            "TCP": {"443": {"HTTPS": true}},
            "Web": {"laptop.tail1.ts.net:443": {"Handlers": {
                "/": {"Proxy": "http://127.0.0.1:8800"}, "/x": {"Path": "/tmp"}}}}
        });
        assert_eq!(Shared::read(&two, name), Shared::Other);
        let tcp = serde_json::json!({"TCP": {"443": {"TCPForward": "127.0.0.1:22"}}});
        assert_eq!(Shared::read(&tcp, name), Shared::Other);
    }

    #[test]
    fn tailscale_is_looked_for_in_path_then_usual_places() {
        let dir = tempfile_dir();
        let name = if cfg!(windows) {
            "tailscale.exe"
        } else {
            "tailscale"
        };
        let empty = dir.join("empty");
        let with = dir.join("with");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&with).unwrap();
        std::fs::write(with.join(name), b"").unwrap();
        let path = std::env::join_paths([&empty, &with]).unwrap();
        assert_eq!(locate(Some(path.clone()), &[]), Some(with.join(name)));
        let elsewhere = dir.join("elsewhere");
        std::fs::write(&elsewhere, b"").unwrap();
        assert_eq!(
            locate(
                Some(std::env::join_paths([&empty]).unwrap()),
                &[dir.join("nope"), elsewhere.clone()]
            ),
            Some(elsewhere)
        );
        assert_eq!(locate(None, &[dir.join("nope")]), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn tempfile_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pocketcloud-locate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
