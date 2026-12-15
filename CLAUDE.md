# PocketCloud: notes for Claude

PocketCloud turns the devices a person already owns (phones, laptops, an old
Android in a drawer) into one private cloud. Each device lends some storage;
together they appear as one library. The owner picks which device stores each
file and can open any file from any device.

## Product rules (do not break these)

- **Every device is an equal peer.** Any device can store files, serve them, and browse the whole library. No device is "the server".
- **The user chooses the storage device** for every upload, seeing each device's free space.
- **Exactly one physical copy per file.** No replication or redundancy (yet). A move between devices is copy → verify → switch → delete the old copy.
- **Original quality, byte for byte.** Never compress or transcode. Every transfer is verified with BLAKE3.
- **Offline-aware.** Files on an offline device stay listed, marked unavailable. Work for an offline device (e.g. deletes) is queued and applied when it reconnects.
- **The coordinator never stores or relays file contents.** It holds metadata only: accounts, devices, the file index, presence, tickets, queued work.
- **The user's own platform limits are stated honestly.** For example: the iPhone is a browser client only, and the cloud pauses while the coordinator's device is off.

## Architecture

- `crates/proto`: wire types shared by every component, plus small helpers (sizes, hashes, time). Change it carefully: it is the contract.
- `crates/net`: networking shared by coordinator and devices: `NetworkSettings` (relay, bind), endpoint setup (`bind` with `Lookup::{Off, Resolve, Publish}`), keys, and the **cloud address** (`pocketcloud://<coordinator id>?relay=…&addr=…`) that devices use as `--server`.
- `crates/coordinator`: control plane. axum + SQLite (sqlx). A library (`lib.rs`: `open_db`, `serve(Listeners { http, iroh }, …)`, `AppState`, `Settings`) plus a thin `main.rs`. `remote.rs` serves the same axum router over iroh (ALPN `pocketcloud/api/1`, HTTP/1.1 per QUIC stream via hyper), adds the peer's identity to each request (`Peer`), and loads or creates the coordinator's key (`<db>.key`). The HTTP listener defaults to 127.0.0.1:8080. Rate limits key on `auth::Source`: the peer identity over iroh, the IP over HTTP. API handlers are in `src/api/` (accounts, devices, files, folders, relocations, inventory, previews); `limits.rs` rate-limits sign-in attempts in memory.
- `crates/node`: the `pocketcloud` app every device runs. A library (`commands`, `node`, `transport`, `api`, `config`) plus a thin CLI `main.rs`. `node.rs` is the storage node: it accepts and serves files after checking tickets with the coordinator, sends heartbeats, and runs queued work. `transport.rs` is device-to-device networking: iroh endpoints (encrypted QUIC, NAT traversal, relays) and the `pocketcloud/blobs/1` protocol (length-prefixed JSON request and reply, then raw bytes; resumable from an offset; BLAKE3-verified at the end). Request kinds (`transport::RequestKind`): `upload`, `download`, `preview`.
- **Previews** (`crates/node/src/preview.rs`): the storing device makes a JPEG of at most 320 px from pure-Rust decoders (JPEG, PNG, GIF, WebP, BMP, TIFF; EXIF orientation applied; size and memory limits), right after a file arrives (upload or move) or when first asked. Kept in `<home>/previews/` as `<id>.jpg`, or `<id>.none` for files that have none (answered with status 415, `node::PREVIEW_NONE_STATUS`); removed with the file, and swept at start. Served over the blobs protocol with a **preview ticket** (`POST /api/devices/{id}/preview-ticket`, table `preview_tickets`, 30 min, one per device and requester, not per file); the device redeems it once (`/api/preview-tickets/redeem`) and remembers it, so previews keep loading while the coordinator is unreachable. Tests: `crates/tests/tests/previews.rs`.
- **Device identities:** each device's secret key is `node_key` in its config; its public key is the node id. The coordinator stores `node_id` (fixed after the first registration or heartbeat: a different one is refused) and `node_addr` (iroh `EndpointAddr` JSON, refreshed by each heartbeat). Tickets are bound to the node id of the device that may present them, and the serving device redeems a ticket together with the peer's verified node id. Devices reach the coordinator by cloud address (`api.rs`: one cached iroh connection, a stream per request; an `http://` server still works). Its client endpoint uses the coordinator's relays (none if the address has none) and looks up its current relay. CLI `main` calls `api::finish()` so endpoints close cleanly. Tests use `local_network()` (no relays, 127.0.0.1); `Cloud.url` is the cloud address and `Cloud.http_url` the HTTP one.
- **Backups of the coordinator** (`crates/coordinator/src/backup.rs`): every `Settings::backup_check` (5 min; `--backup-check-secs`) the coordinator fingerprints its tables, ignoring restless columns (presence, activity times) and short-lived tickets, and when that changed writes a snapshot (`VACUUM INTO`, plus a `pocketcloud_backup` table holding the key) to `<db>-backups/latest.pcbackup`. Heartbeats offer it (`HeartbeatResponse.backup`) to the **owner's** devices only (first account, `devices::is_owner`); they fetch `GET /api/backup`, verify size and BLAKE3, and keep the newest `node::KEEP_BACKUPS` (3) in `<home>/coordinator-backups/` (0600). `backup::restore` rebuilds database and key (refuses to overwrite without `force`, then moves the old files aside), marks devices offline and runs migrations; CLI `pocketcloud-coordinator restore|backup`, `pocketcloud backups`. Tests: `crates/tests/tests/backups.rs` (`Cloud::shut_down`, `Cloud::start_in(dir, settings, bind)` restart a coordinator from a folder at the same address).
- **Gateway** (`crates/node/src/gateway.rs`, `pocketcloud web`): PocketCloud for browsers. Serves the web UI (`src/web/`: `index.html`, `app.js`, `app.css`, embedded; plain JS, no build step; user text only ever set with `textContent`; the page's CSP allows only its own files) and forwards `/api/*` to the coordinator with the browser's own bearer token (`Coordinator::with_token`/`with_agent`, sharing one connection). `GET /files/{id}/content` streams from the storing device via `transport::open_download` with single byte ranges; a whole-file response withholds its last piece until BLAKE3 matches, else the stream errors. `<img>`/`<video>` use `?k=` media keys (`POST /gateway/media-key`, 1 h, bound to the sign-in). Only plain media is served inline; everything else is an attachment, always with `CSP: sandbox` and `nosniff`. Browser uploads (`POST /files?name=&to=&folder=`) are held in `<home>/web-uploads/` to hash, sent on, then deleted. `GET /files/{id}/preview?k=` checks the sign-in owns the file (`GET /api/files/{id}`) every time, then serves from `<home>/preview-cache/` (30 days) or fetches from the storing device, reusing preview tickets per (sign-in, device) and connections per device. Tests: `crates/tests/tests/web.rs`, and `scripts/web-check.sh`, which drives the UI in Chromium with Playwright (CI runs it on Linux; screenshots in `.web-check/`).
- `crates/tests`: end-to-end tests. `src/lib.rs` is a harness that runs a real coordinator and several real devices in one process (temp folders, fast timers). `Cloud::behind_cable()` puts a stand-in between later devices and the coordinator; `Cable::cut()` makes the coordinator go silent without closing anything (a frozen or powered-off machine).
- `scripts/demo.sh`: human-readable end-to-end demo with three simulated devices.

Transfer flow: client asks the coordinator for a **ticket** (`/api/uploads`, `/api/files/{id}/download`, sending its node id), then connects directly to the storage device at the address the coordinator returns, which redeems the ticket with the coordinator before moving any bytes. Uploads are reserve → stream and verify → commit. Moves (`relocations.rs`) queue a fetch job for the target device, which pulls the file from the source with a ticket, verifies it, then completes the move; completing switches the file's home and queues a delete for the old copy in one transaction. A device deletes local bytes only when the coordinator definitely refused (4xx), never on a network error: the request may have gone through.

Transfers resume. Partly received files stay in `incoming/<id>` (purged after 7 days); the receiver replies with the offset it already has. `create_upload` with the same name, folder, size, hash and device continues the existing pending upload (fresh ticket, no second reservation). `put`/`get` retry a few times with backoff, then tell the user to run the command again; `get` keeps `.{name}.{id8}.pocketcloud-part` next to the output. A move's fetch is retried on each heartbeat after an interruption and fails only after `fetch_patience` (10 min) without progress. Unfinished uploads and moves time out after 24 h without activity (`touched_at`): devices list the files they're receiving in every heartbeat (`receiving`), and ticket redemption and source requests count too. `housekeeping(pool, now)` runs one janitor round; tests call it directly. Every minute each device reports its stored files (`inventory.rs`): files it should have but doesn't become `missing` (and `available` again if they reappear); files it has that the library doesn't expect are set aside in `orphaned/` for 7 days, never deleted outright. The node holds its storage lock from the scan until it has acted on the answer.

## Decisions (agreed with the user)

- **Device arrangement:**
  - **Windows laptop:** desktop app, storage node, **the coordinator**, and the gateway that serves the iPhone's web client.
  - **Android phone (vivo):** Android app and storage node, running as a foreground service; guide the user through vivo's background and battery settings.
  - **iPhone:** a web client in Safari only. **No native iOS app**, and the iPhone stores no files.
- **The laptop is the only coordinator** (single source of truth). Multiple or consensus coordinators are rejected: with two storing devices a majority needs both, and independent writers would break the one-copy guarantees. Instead, other devices keep working while the coordinator is off:
  1. apps keep a local copy of the library (Phase 3);
  2. devices read files from each other without the coordinator, using Phase 2 device identities (Phase 3);
  3. changes made while it is off are queued and applied when it returns (Phase 4).
- **The coordinator database must be backed up** to the other storage nodes before real data is trusted to it (Phase 3). Keep an export/import path so the coordinator can be moved to another device later.
- **Zero cost, private use:**
  - free and open-source technology only;
  - no app stores, paid developer accounts, paid hosting, paid cloud storage or Mac rental;
  - apps are shared as installer and APK files;
  - remote access uses iroh (free public relays and lookup); the iPhone's browser reaches the laptop's gateway at home, and away from home over Tailscale's free plan (Phase 3).
- **App framework: Tauri 2** (chosen by the user). One web interface serves everything: the device app's **gateway** (`gateway.rs`) serves the UI and a browser API; the Tauri windows on Windows and Android show it, and the iPhone opens it in Safari from the laptop's gateway. The Rust core stays the single tested implementation.

## Working rules

- Build and check before every commit:
  ```bash
  cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && ./scripts/demo.sh
  ```
  After changing the web UI, also run `./scripts/web-check.sh`.
- **Every feature needs end-to-end tests** in `crates/tests/tests/`, including failure paths (offline devices, races, bad input).
- **Database changes go in a new numbered file** in `crates/coordinator/migrations/`. Never edit a migration that has been committed: databases in the wild have already applied it. `crates/coordinator/tests/migrations.rs` checks that a Phase 0 database upgrades with its data intact.
- The user's laptop runs **Windows**, and CI runs on Linux, Windows and macOS. Guard platform-specific code with `cfg`. Check Windows locally with `cargo clippy --workspace --all-targets --target x86_64-pc-windows-gnu -- -D warnings` (needs `gcc-mingw-w64-x86-64`).
- Error messages are for end users: say what happened and what to do, in plain words.
- File ids are UUIDs and are validated before touching disk. Never build a path from unvalidated input.

## Roadmap

| Phase | Scope | Status |
|---|---|---|
| 0 | Storage model, coordinator, CLI node, demo | done |
| 1 | Folders; device management (rename, quota, remove, lost); moving files between devices; self-checking storage (inventory); account security (sessions, logout, password change, login rate limits); migrations, test harness, CI | done |
| 2 | Encrypted P2P transport with NAT traversal (QUIC via iroh) so devices connect across any network; device identities; resumable chunked transfers; encrypted coordinator connections | done in code (CI green on all platforms); awaiting the user's real-device test (`docs/try-it-on-your-devices.md`) |
| 3 | Windows desktop app (node, coordinator and gateway in the background, starts with Windows); Android app (foreground-service node); iPhone web client in Safari via the laptop's gateway; thumbnails; QR pairing; coordinator database backups; local library copy and reads without the coordinator | in progress. Steps: 1 (done) gateway (browser API, streaming downloads with ranges, uploads); 2 (done) web UI; 3 (done) previews (thumbnails); 4 local library copy and reads without the coordinator; 5 (done, before 4) coordinator backups; 6 QR pairing; 7 Tauri Windows app; 8 Tauri Android app; 9 HTTPS for the gateway |
| 4 | Encryption at rest; queued uploads to offline devices; changes made while the coordinator is off, applied when it returns | |
