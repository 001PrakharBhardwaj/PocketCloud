# PocketCloud

**Turn the devices you already own into one private cloud.**

Your laptop, your daily phone, the old Android phone in a drawer: each one lends
some of its storage. Together they appear as a single library. You choose which
device keeps each file, and you can open any file from any device.

- **Every device is equal.** Each one can store files, serve them, and browse the whole library.
- **You choose where each file lives.** Uploads show every device's free space.
- **One physical copy.** A file exists on exactly the device you picked, byte-for-byte original.
- **Offline-aware.** Files on a switched-off device stay in the library, marked unavailable, and come back when it reconnects.
- **Your bytes never touch the server.** The coordinator only keeps the index. Files move directly between your devices.

> Status: **Phase 0**, a working command-line prototype of the full storage model.
> Mobile and desktop apps and NAT-traversing P2P come next (see the [roadmap](#roadmap)).

## How it works

```
                 ┌─────────────────────────────────┐
                 │        COORDINATOR (server)      │
                 │  accounts · devices · file index │
                 │  online status · free space      │
                 │  transfer tickets · queued ops   │
                 └──────▲──────────▲──────────▲─────┘
                        │  metadata only, never file bytes
              ┌─────────┴─┐  ┌─────┴─────┐  ┌─┴─────────┐
              │  laptop   │  │  android  │  │  iphone   │
              │ browse    │  │ browse    │  │ browse    │
              │ store     │  │ store     │  │ store     │
              │ serve     │  │ serve     │  │ serve     │
              └─────┬─────┘  └─────┬─────┘  └─────┬─────┘
                    └───── direct device ↔ device ┘
```

**Uploading** (`put photo.jpg --to android`):
1. Your device hashes the file (BLAKE3) and asks the coordinator to store it on `android`.
2. The coordinator checks that `android` is online and has room within its quota and disk. It reserves the space and returns a short-lived **ticket**.
3. Your device streams the file straight to `android`, presenting the ticket.
4. `android` checks the ticket with the coordinator, writes the bytes, and verifies size and hash. It then **commits** the file, which becomes available everywhere.

**Downloading** works the same way in reverse. The downloading device verifies the hash too, so what you get is provably the original.

**Deleting** works even if the storage device is off. The file leaves the library immediately, and a delete is queued for the device. It removes the bytes on its next heartbeat after reconnecting.

## Project layout

```
crates/
  proto/         shared API types (the contract between all parts)
  coordinator/   control plane: axum + SQLite
    src/schema.sql   users, sessions, devices, files, tickets, pending_ops
  node/          `pocketcloud`, the app every device runs (client + storage node)
scripts/demo.sh  end-to-end demo with three simulated devices
```

## Try it in one minute

Requires Rust (stable). The demo runs a coordinator plus `laptop`, `android` and `iphone`
devices on one machine and checks every behaviour:

```bash
./scripts/demo.sh
```

It verifies:
- uploads to a chosen device, with exactly one copy
- downloads that are byte-identical to the original
- quota enforcement
- offline devices shown as unavailable
- deletes queued while a device is offline and applied when it reconnects
- forged or missing tickets refused

## Use it on your real devices

Phase 0 devices reach each other over HTTP. This works on the same Wi-Fi, or anywhere
if your devices share a private network such as [Tailscale](https://tailscale.com)
(encrypted, free for personal use). On Android, run the node inside
[Termux](https://termux.dev). iPhones join natively once the app exists (Phase 3).

```bash
cargo build --release
```

**1. Run the coordinator** on an always-reachable machine: your laptop, a Raspberry Pi or a small VPS.

```bash
./target/release/pocketcloud-coordinator --listen 0.0.0.0:8080 --db pocketcloud.db
```

**2. On each device**, sign in and join:

```bash
pocketcloud signup --server http://<coordinator-ip>:8080 --email you@example.com   # first device
```

```bash
pocketcloud login  --server http://<coordinator-ip>:8080 --email you@example.com   # other devices
```

```bash
pocketcloud register --name android --quota 100GB --advertise http://<this-device-ip>:7070
```

```bash
pocketcloud serve
```

**3. Use your cloud from any device:**

```bash
pocketcloud devices                       # who's online, how much space each has
pocketcloud put ~/Pictures/IMG_2041.HEIC --to android
pocketcloud put notes.txt --to this       # store on the device you're using
pocketcloud ls                            # the unified library
pocketcloud get IMG_2041.HEIC             # download the original, from wherever it lives
pocketcloud rm IMG_2041.HEIC
```

Each device keeps its settings and stored files in `~/.pocketcloud` (override with `--home`).

## Security model (Phase 0)

- Passwords are hashed with Argon2. Session, device and ticket tokens are random 256-bit values, and only their hashes are stored.
- A device serves or accepts a file only with a ticket the coordinator issued **for that device and that file**. Tickets expire (10 minutes for downloads, 1 hour for uploads).
- Uploads and downloads are both checked against the file's BLAKE3 hash.
- **Not yet:** encryption in transit without Tailscale, and encryption at rest. Use Phase 0 on a trusted network or over Tailscale until Phase 2.

## Roadmap

| Phase | Goal | State |
|---|---|---|
| 0 | Storage model, coordinator, CLI node, end-to-end demo | ✅ done |
| 1 | Coordinator hardening: PostgreSQL option, rate limits, device revocation, file moves between devices, folders | next |
| 2 | Encrypted P2P transport with NAT traversal (QUIC, iroh) so devices connect across any networks without Tailscale; resumable chunked transfers | |
| 3 | Apps: Flutter UI for Android, iOS, Windows, macOS and Linux with a Rust core; Android foreground-service node; thumbnails | |
| 4 | Encryption at rest, queued uploads to offline devices, background sync on iOS where possible | |
| later | Optional replication, sharing links, web client | |

**Known platform limit:** iOS doesn't let apps run background servers, so files stored on an
iPhone are reachable only while the PocketCloud app is open there. Android and computers serve
files in the background.

## License

MIT
