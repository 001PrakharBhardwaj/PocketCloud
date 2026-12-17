//! A stand-in for Tailscale's `tailscale` program, for tests: answers like the
//! real one, from a folder named by `FAKE_TAILSCALE_DIR` that holds
//! - `mode`: how Tailscale is (see below), `running` if missing;
//! - `serve.json`: what it shares (`tailscale serve status --json`);
//! - `calls`: every command it was given, one per line (it appends).
//!
//! Modes: `running`, `logged-out`, `stopped`, `no-daemon` (its service isn't
//! running), `https-off` (Serve not allowed yet: prints the link and fails),
//! `https-off-waits` (prints the link and waits, as newer versions do),
//! `serve-denied` (serving fails), `crash`, `hang`.

use std::io::Write;
use std::path::PathBuf;

const NAME: &str = "laptop.tail1234.ts.net";
const ENABLE: &str = "https://login.tailscale.com/f/serve?node=nFAKE123";

fn main() {
    let dir = PathBuf::from(std::env::var_os("FAKE_TAILSCALE_DIR").expect("FAKE_TAILSCALE_DIR"));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut calls = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("calls"))
        .unwrap();
    writeln!(calls, "{}", args.join(" ")).unwrap();
    drop(calls);
    let mode = std::fs::read_to_string(dir.join("mode")).unwrap_or_else(|_| "running".into());
    let mode = mode.trim();
    let serve_path = dir.join("serve.json");

    match mode {
        "crash" => {
            eprintln!("panic: runtime error: invalid memory address or nil pointer dereference");
            std::process::exit(2);
        }
        "hang" => loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        },
        "no-daemon" => {
            eprintln!(
                "failed to connect to local tailscaled; it doesn't appear to be running (sudo \
                 systemctl start tailscaled ?)"
            );
            std::process::exit(1);
        }
        _ => {}
    }

    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["status", "--json"] => {
            let (state, auth) = match mode {
                "logged-out" => ("NeedsLogin", "https://login.tailscale.com/a/fake"),
                "stopped" => ("Stopped", ""),
                _ => ("Running", ""),
            };
            let dns = if state == "Running" {
                format!("{NAME}.")
            } else {
                String::new()
            };
            println!(
                "{}",
                serde_json::json!({
                    "Version": "1.90.0",
                    "BackendState": state,
                    "AuthURL": auth,
                    "Self": {"HostName": "laptop", "DNSName": dns, "Online": state == "Running"},
                    "MagicDNSSuffix": "tail1234.ts.net",
                })
            );
        }
        ["serve", "status", "--json"] => match std::fs::read_to_string(&serve_path) {
            Ok(text) => println!("{text}"),
            Err(_) => println!("{{}}"),
        },
        ["serve", "--bg", target] => {
            if mode == "https-off" || mode == "https-off-waits" {
                println!("Serve is not enabled on your tailnet.");
                println!("To enable, visit:");
                println!();
                println!("         {ENABLE}");
                println!();
                std::io::stdout().flush().unwrap();
                if mode == "https-off-waits" {
                    loop {
                        std::thread::sleep(std::time::Duration::from_secs(60));
                    }
                }
                std::process::exit(1);
            }
            if mode == "serve-denied" {
                eprintln!("Access denied: serve config denied");
                std::process::exit(1);
            }
            let mut config: serde_json::Value = std::fs::read_to_string(&serve_path)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            let host = format!("{NAME}:443");
            if config["Web"][&host].is_object() {
                eprintln!("error: port 443 is already serving another target; turn it off first");
                std::process::exit(1);
            }
            config["TCP"]["443"] = serde_json::json!({"HTTPS": true});
            config["Web"][&host] = serde_json::json!({"Handlers": {"/": {"Proxy": target}}});
            std::fs::write(&serve_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
            println!("Available within your tailnet:");
            println!();
            println!("https://{NAME}/");
            println!("|-- proxy {target}");
            println!();
            println!("Serve started and running in the background.");
            println!("To disable the proxy, run: tailscale serve --https=443 off");
        }
        ["serve", "--https=443", "off"] => {
            if let Some(mut config) = std::fs::read_to_string(&serve_path)
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            {
                if let Some(tcp) = config["TCP"].as_object_mut() {
                    tcp.remove("443");
                }
                if let Some(web) = config["Web"].as_object_mut() {
                    web.remove(&format!("{NAME}:443"));
                }
                std::fs::write(&serve_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
            }
        }
        ["serve", "reset"] => {
            let _ = std::fs::remove_file(&serve_path);
        }
        other => {
            eprintln!("fake tailscale: unknown command {other:?}");
            std::process::exit(64);
        }
    }
}
