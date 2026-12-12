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

> Status: **Phase 1 complete**: a working command-line version with folders, device
> management, moving files between devices, self-checking storage and account security.
> NAT-traversing P2P and mobile and desktop apps come next (see the [roadmap](#roadmap)).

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

**Interrupted transfers continue where they stopped.** If a connection drops (say, a phone
switching from Wi-Fi to mobile data), PocketCloud tries again a few times, sending only what
is still missing. If it still can't get through, run the same command again later: it carries
on from the same place. An unfinished upload is only given up after a day without activity,
and moves between devices keep retrying the same way.

**Deleting** works even if the storage device is off. The file leaves the library immediately, and a delete is queued for the device. It removes the bytes on its next heartbeat after reconnecting.

**Moving a file to another device** (`relocate photo.jpg --to laptop`) keeps exactly one copy at every step: the new device pulls the file directly from the old one, verifies it, and only then does the library switch over and the old copy get deleted. If anything fails along the way, the file simply stays where it was.

**Folders are virtual.** Renaming or moving a file in the library (`mv`) never moves bytes between devices.

**Self-checking storage.** Every minute each device compares its disk with the library. A file that has gone missing (an SD card swapped, a folder restored from backup) is flagged as *missing* and comes back by itself if the bytes reappear. A file the library doesn't know about is set aside for a week, never deleted on the spot.

## Project layout

```
crates/
  proto/         shared API types (the contract between all parts)
  coordinator/   control plane: axum + SQLite
    migrations/  numbered database migrations (applied automatically on start)
  node/          `pocketcloud`, the app every device runs (client + storage node)
  tests/         end-to-end tests: a real coordinator and several devices in one process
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
- folders, and renaming or moving files without moving bytes
- downloads that are byte-identical to the original
- an interrupted download continuing where it stopped
- quota enforcement
- offline devices shown as unavailable
- deletes queued while a device is offline and applied when it reconnects
- renaming devices and changing how much storage they lend
- moving a file between devices, and retiring a device after moving its files off
- the health check (`status`)
- changing the password: old sign-ins end, devices stay connected
- every device having its own network identity

The full test suite (`cargo test --workspace`) also covers the failure cases:
devices going offline mid-move, lost connections, corrupt or missing files, forged or stolen
tickets, races, and password guessing.

## Use it on your real devices

Devices send files to each other directly, encrypted, over [iroh](https://iroh.computer)
(QUIC with NAT traversal). When two devices can't reach each other directly, for example
a phone on mobile data and a laptop at home, iroh's free public relays carry the
still-encrypted traffic. Each device has its own permanent identity, and devices only
accept connections that prove it. On Android, run the node inside
[Termux](https://termux.dev). The iPhone will use PocketCloud in Safari (Phase 3).

For now the connection to the coordinator is plain HTTP, so keep the coordinator on your
home network or reach it over a private network such as [Tailscale](https://tailscale.com)
(free for personal use). It moves onto encrypted connections later in Phase 2.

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
pocketcloud register --name android --quota 100GB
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

Folders and moving files:

```bash
pocketcloud mkdir Photos/2026
pocketcloud put beach.jpg --to android --into Photos/2026
pocketcloud ls Photos -r                  # everything under a folder
pocketcloud mv Photos/2026/beach.jpg Photos/goa.jpg   # rename or move in the library
pocketcloud relocate Photos --to laptop   # move where the bytes are stored
```

Managing devices and checking health:

```bash
pocketcloud device rename android old-phone
pocketcloud device quota laptop 200GB
pocketcloud device remove old-phone --move-files-to laptop   # retire a device safely
pocketcloud device remove stolen-phone --lost                # it's gone: mark its files lost
pocketcloud status                        # devices, files, anything that needs attention
```

Your account:

```bash
pocketcloud sessions                      # where you're signed in
pocketcloud sessions revoke 6784          # end a sign-in (id prefix is enough)
pocketcloud passwd                        # signs out your other sign-ins; devices stay connected
pocketcloud logout
```

Networking needs no setup. To change it, use `pocketcloud network`:
`--relay none` keeps traffic on your own network, `--relay <url>` uses your own
[relay](https://github.com/n0-computer/iroh/tree/main/iroh-relay), and `--bind 0.0.0.0:7070`
fixes the port (for firewall rules).

Each device keeps its settings and stored files in `~/.pocketcloud` (override with `--home`).

## Security model

- Passwords are hashed with Argon2. Session, device and ticket tokens are random 256-bit values, and only their hashes are stored.
- Sign-ins expire after 30 days without use and can be listed and ended from any device. Changing the password ends every other sign-in. Devices have their own keys, which stop working the moment a device is removed.
- Failed sign-ins are limited per account (5 per 15 minutes) and per network address (30), and new accounts per address (5). Unknown emails take as long to reject as wrong passwords.
- Device-to-device transfers are end-to-end encrypted (QUIC/TLS 1.3 via iroh). Relays only pass encrypted traffic along.
- Every device has a permanent network identity (a key pair whose secret stays on the device). The coordinator accepts only the identity a device joined with, and tells devices whom they are talking to.
- A device serves or accepts a file only with a ticket the coordinator issued **for that device, that file and the device presenting it**: a stolen ticket is useless from anywhere else. Tickets expire (10 minutes for downloads, 1 hour for uploads).
- Uploads and downloads are both checked against the file's BLAKE3 hash.
- **Not yet:** encryption between devices and the coordinator (coming in Phase 2: keep the coordinator on a trusted network or Tailscale until then), and encryption at rest (Phase 4). If the coordinator sits behind a reverse proxy, the per-address limits see the proxy's address.

## Roadmap

| Phase | Goal | State |
|---|---|---|
| 0 | Storage model, coordinator, CLI node, end-to-end demo | ✅ done |
| 1 | Folders; device management (rename, quota, remove, lost); moving files between devices; self-checking storage; account security (sessions, logout, password change, rate limits); migrations, tests, CI on Linux, Windows and macOS | ✅ done |
| 2 | Encrypted P2P transport with NAT traversal (QUIC, iroh) so devices connect across any networks without Tailscale; resumable chunked transfers | in progress: encrypted device-to-device transfers, device identities and resumable transfers done |
| 3 | Apps: a Windows desktop app (storage node, coordinator and iPhone gateway in the background); an Android app (storage node as a foreground service); the iPhone uses a web client in Safari. Thumbnails, QR-code pairing, backups of the coordinator's index, browsing and reading files while the coordinator is off | |
| 4 | Encryption at rest, queued uploads to offline devices, changes made while the coordinator is off applied when it returns | |
| later | Optional replication, sharing links | |

**Planned setup:** the Windows laptop runs the coordinator, so PocketCloud is fully available
while the laptop is on; other devices keep browsing and reading what they can reach while it is off.
The iPhone is a browser client and stores no files. Everything is free and self-hosted: no app
stores, no paid services. The apps are shared as installer files.

## License

MIT
