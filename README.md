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

> Status: **Phase 3 nearly done**: a Windows app (which runs your cloud), an Android app
> (a phone that stores files, joined with a QR code), and the iPhone in Safari, at home or,
> over HTTPS with Tailscale, from anywhere. Encrypted connections across networks, transfers
> that resume, photo previews, backups of the index, and reading files while the laptop is
> off. Being tried on real devices now (see the [roadmap](#roadmap)).

## How it works

```
                 ┌──────────────────────────────────┐
                 │  COORDINATOR (on the laptop)     │
                 │  accounts · devices · file index │
                 │  online status · free space      │
                 │  transfer tickets · queued ops   │
                 └──────▲────────────────▲──────────┘
                        │  metadata only, never file bytes
              ┌─────────┴─┐          ┌───┴───────┐
              │  laptop   │          │  android  │
              │ browse    │          │ browse    │
              │ store     │          │ store     │
              │ serve     │          │ serve     │
              │ gateway ──┼──┐       └─────┬─────┘
              └─────┬─────┘  │             │
                    └────────┼─ direct device ↔ device
                             │
                     ┌───────┴──────┐  HTTPS via Tailscale
                     │ iphone       │  (or plain HTTP at home)
                     │ Safari only  │
                     │ stores none  │
                     └──────────────┘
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
  net/           networking shared by the coordinator and devices (iroh, cloud addresses)
  coordinator/   control plane: axum + SQLite
    migrations/  numbered database migrations (applied automatically on start)
  node/          `pocketcloud`, the app every device runs (client, storage node, web gateway)
    src/web/     the web interface (plain HTML, CSS and JavaScript, built into the app)
  app/           PocketCloud as an app: set up or join a cloud, run everything together
  tauri/         the Windows and Android app (Tauri 2): window, tray icon or background
                 service, QR scanning, installer and APK (gen/android: the Android project)
  tests/         end-to-end tests: a real coordinator and several devices in one process
site/            the landing page (plain HTML, CSS and JavaScript; open it through any web server)
scripts/
  demo.sh        end-to-end demo with three simulated devices
  web-check.sh   drives the web interface in a real browser (Chromium via Playwright)
  desktop-check.sh  runs the desktop app in a virtual display and goes through first use
  android-check.sh  runs the Android app in an emulator: joins, background, start with the phone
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

Everything travels encrypted over [iroh](https://iroh.computer) (QUIC with NAT traversal):
devices talk to the coordinator, and send files to each other, directly where possible.
When two machines can't reach each other directly, for example a phone on mobile data
and a laptop at home, iroh's free public relays carry the still-encrypted traffic. No
port forwarding, VPN or account with anyone is needed. The iPhone uses PocketCloud in Safari.

**On Windows, use the app.** The **Build** workflow in this repository's Actions makes an
installer (`pocketcloud-windows-installer`). It installs for your user, with no administrator
rights, and on first start offers to **start your cloud on this computer** (it then runs the
coordinator too) or **join** one with an invitation from another device. Afterwards it starts
with Windows and runs in the background: its icon by the clock opens the window (the web
interface), lets phones on your Wi-Fi open PocketCloud in their browser, opens it from
anywhere over HTTPS with [Tailscale](https://tailscale.com) (free; see below), and quits. Closing
the window keeps it running. It isn't code-signed (that costs money every year), so Windows
asks you to confirm the first start.

**On Android, use the app too.** The Build workflow makes `PocketCloud.apk`
(`pocketcloud-android-app`), installed from the file (no app store). It joins your cloud by
scanning the QR code another device shows (**Devices → Add a device**), and keeps running in
the background with a notification, as Android requires: the phone stays in your cloud while
its screen is off, and PocketCloud starts again when the phone does. It asks to be left out of
battery optimisation; on phones with their own battery savers (vivo, Xiaomi, ...) allow it
there too. The files a phone stores are kept inside the app: **uninstalling it deletes
them**, so move them to another device first. (The command-line `pocketcloud` also runs in
[Termux](https://termux.dev), as `pocketcloud-android-arm64-termux`.)

To try it on a Windows laptop and an Android phone without building anything, follow
[Try PocketCloud on your own devices](docs/try-it-on-your-devices.md): it uses ready-made
programs from this repository's Actions. To build it yourself:

```bash
cargo build --release
```

**1. Run the coordinator** on the machine that keeps your library's index (your laptop):

```bash
./target/release/pocketcloud-coordinator --db pocketcloud.db
```

It prints your **cloud address**, which looks like `pocketcloud://3b6f…?relay=…`. It stays
the same across restarts: the coordinator's identity is a key stored next to the database
(`pocketcloud.key`). Keep that file safe, and back it up with the database.

**2. On each device**, sign in with that address and join:

```bash
pocketcloud signup --server 'pocketcloud://…' --email you@example.com   # first device
```

```bash
pocketcloud login  --server 'pocketcloud://…' --email you@example.com   # other devices
```

```bash
pocketcloud register --name android --quota 100GB
```

```bash
pocketcloud serve
```

Or, instead of signing in on each new device, invite it from one that already belongs to the
cloud: `pocketcloud invite` there (or **Devices → Add a device** in the web interface) shows a
QR code and a link. On the new device:

```bash
pocketcloud pair 'pocketcloud://…pair=…' --name android --quota 100GB
```

The new device joins without typing the address or your password. An invitation works once,
for 10 minutes, and only its hash is stored (never in backups). Anyone who has it in that time
can add a device to your cloud, so only show it to your own devices.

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

**From a web browser** (the iPhone, for example): on the laptop, run

```bash
pocketcloud web --listen 0.0.0.0:8800
```

and open `http://<laptop-address>:8800` in Safari. Sign in with your account to browse the
library and its folders, see which device holds each file and whether it's online, view
photos and play videos and music (streamed from whichever device stores them; videos can
seek), download originals, upload to the device you choose (each shows its free space),
rename, move between folders or devices, and delete. Photos show as small previews, in a
list or a grid; the device storing a photo makes its preview (JPEG, PNG, GIF, WebP, BMP and
TIFF for now), and the gateway keeps the ones it has shown, so they still appear while that
device is offline. The Devices tab shows each device's storage. In Safari, *Share → Add to Home Screen* gives it an icon. It's plain HTTP, so use it
only on a network you trust (your home Wi-Fi).

**HTTPS, from anywhere, with Tailscale.** In the Windows app, the tray menu's **Open from
anywhere with Tailscale** has [Tailscale](https://tailscale.com) (free Personal plan) share the
web interface at `https://<laptop>.<tailnet>.ts.net/`, with a real certificate, for your own
devices only: install Tailscale on the laptop and the iPhone, signed in to the same account.
The app runs `tailscale serve --bg http://127.0.0.1:8800` (the gateway itself stays on
127.0.0.1, so it needs its port: if another program has it, the app says so), and turning it off
runs `tailscale serve --https=443 off`, only if what Tailscale shares there is PocketCloud's
(never `serve reset`). If something else is already shared at that address it is left alone.
The first time, Tailscale may ask you to allow HTTPS for your tailnet: the app shows the link.
That puts the laptop's Tailscale name in the public certificate logs; nothing else is
published. Step by step: [the guide](docs/try-it-on-your-devices.md#2b-iphone-open-pocketcloud-in-safari-at-home-and-away-tailscale).
Without the app: `tailscale serve --bg http://127.0.0.1:8800` next to `pocketcloud web`.

Networking needs no setup. To change it on a device, use `pocketcloud network`:
`--relay none` keeps traffic on your own network, `--relay <url>` uses your own
[relay](https://github.com/n0-computer/iroh/tree/main/iroh-relay), and `--bind 0.0.0.0:7071`
fixes the port (for firewall rules). The coordinator takes the same `--relay` and `--bind`
options (it uses UDP port 7070 by default); `--relay none` there limits the whole cloud to
your own network. It also answers plain HTTP on `127.0.0.1:8080`, for programs on the same
machine; `--listen none` turns that off.

Each device keeps its settings and stored files in `~/.pocketcloud` (override with `--home`).

### While the coordinator is off

Every device that runs `pocketcloud serve` keeps a copy of your library and of your list of
devices in `~/.pocketcloud/library` (readable by you only). The coordinator tells devices with
each heartbeat whether anything changed, so a copy is fetched again only after a change.

When the coordinator can't be reached (say, the laptop that runs it is off), `pocketcloud ls`
shows that copy, saying how recent it is, and `pocketcloud get` still works: a file stored on
the device you're using is copied from its own storage, and a file on another device is read
straight from it. Instead of a ticket from the coordinator, your device vouches for itself
with a **read pass** signed with its own key, which the storing device checks against its own
list of your devices. Both are verified against the file's hash, as always. What can't be
checked is whether the other devices are on, so a device that's off is only found out by
trying (for up to 10 seconds). Changes (uploads, deletes, moves, renames) wait for the
coordinator. The device's storage node notes when the coordinator stops answering, so commands
don't keep waiting for it.

The web interface does the same when its gateway runs on one of your devices (`pocketcloud
web` next to `pocketcloud serve`, as the phone's app will): a banner says the coordinator
can't be reached and how recent the library is, files on other devices say *not checked*,
photos and files still open, and the buttons that change things are off until the
coordinator is back. Only sign-ins the coordinator confirmed, while it could be reached,
belong to that device's account get this view; the gateway remembers them by a hash, and
forgets one as soon as you sign out there. Nobody can sign in while the coordinator is off,
since the password can't be checked. The iPhone opens the laptop's gateway, so while the laptop
is off it has nothing to connect to.

### Backups of the coordinator

The coordinator holds the library: which files exist, where they are, and which devices
belong to you. The files themselves are on your devices, but without the library nobody knows
what they are. So the coordinator checks every 5 minutes whether anything changed, and if so
takes a snapshot of its database. The devices of the cloud's owner (the first account) fetch
it, check it, and keep the newest three in `~/.pocketcloud/coordinator-backups`
(`pocketcloud backups` lists them).

If the coordinator's machine is lost, copy the newest backup to the new machine and run

```bash
pocketcloud-coordinator restore <backup file> --db pocketcloud.db
```

then start the coordinator as usual (restoring over an existing database needs `--force`; stop
the coordinator first, and the old files are kept, renamed). A backup holds the coordinator's key, so the cloud
address stays the same: with the public relays, devices find the new machine by themselves
(with `--relay none`, run it at the same IP address and port). Files added after the backup
was taken aren't in it; their devices set them aside in `orphaned/` for 7 days, so they can be
uploaded again. To move the coordinator on purpose, write a backup with
`pocketcloud-coordinator backup --out <file>` and restore it on the other machine.

## Security model

- Passwords are hashed with Argon2. Session, device and ticket tokens are random 256-bit values, and only their hashes are stored.
- Sign-ins expire after 30 days without use and can be listed and ended from any device. Changing the password ends every other sign-in. Devices have their own keys, which stop working the moment a device is removed.
- Failed sign-ins are limited per account (5 per 15 minutes) and per source (30), and new accounts per source (5). A source is the connecting identity for encrypted connections, and the network address for plain HTTP. Unknown emails take as long to reject as wrong passwords.
- All traffic is end-to-end encrypted (QUIC/TLS 1.3 via iroh): between devices, and between devices and the coordinator. Relays only pass encrypted traffic along.
- The coordinator and every device have permanent network identities (key pairs whose secrets never leave the machine). The cloud address names the coordinator's identity, so devices only ever talk to the real coordinator. The coordinator accepts only the identity a device joined with, and tells devices whom they are talking to.
- With the public relays, the coordinator publishes which relay it uses (not its IP addresses) to iroh's free lookup service, so devices still find it if that changes. With `--relay none` or your own relay, nothing is published.
- A device serves or accepts a file only with a ticket the coordinator issued **for that device, that file and the device presenting it**: a stolen ticket is useless from anywhere else. Tickets expire (10 minutes for downloads, 1 hour for uploads).
- Previews are made and kept by the device that stores the photo, never by the coordinator. A device serves them only with a preview ticket the coordinator issued for that device and the device asking (30 minutes); the gateway shows them to a browser only after the coordinator confirms that sign-in owns the file.
- Uploads and downloads are both checked against the file's BLAKE3 hash.
- Invitations to add a device are random 256-bit codes, single use, valid for 10 minutes, at most 10 open per account, stored only as hashes and never in backups. Failed tries are limited per source like sign-ins. A failed join (say, a name already taken) leaves the invitation usable.
- While the coordinator is off, a gateway shows a device's copies only to sign-ins the coordinator confirmed earlier belong to that device's account (remembered by hash for 30 days, forgotten at sign-out or as soon as the coordinator refuses them), and only for reading.
- While the coordinator is off, a device reads from another with a read pass instead of a ticket: signed with its own key, for the one connection it makes (a pass that leaks is useless to anyone else), lasting a day, and for reading only. The storing device accepts it only from a device in its copy of your devices, and only for files its copy of the library says it stores. A device removed from the cloud drops out of the other devices' copies within seconds (while the coordinator is up), and forgets its own copies. A device that is lost while the coordinator is off can still read until the coordinator is back and you remove it.
- Backups of the coordinator go only to the owner's devices (the owner's own machine runs the coordinator, so this is the same trust). They hold password hashes, never passwords, and the coordinator's key: anyone with a backup could run a coordinator that devices accept, so they're readable by the device's user only. Keep them private, like the key itself.
- With **Open from anywhere with Tailscale**, the web interface is reachable over HTTPS by the devices in your Tailscale network only (Tailscale's encryption, then its HTTPS certificate); the gateway itself stays on 127.0.0.1. Tailscale's certificate puts the laptop's Tailscale name (not its files) in public certificate logs.
- **Not yet:** encryption at rest (Phase 4). The coordinator's optional plain HTTP listener is unencrypted: keep it on `127.0.0.1` (the default) or a network you trust.

## Roadmap

| Phase | Goal | State |
|---|---|---|
| 0 | Storage model, coordinator, CLI node, end-to-end demo | ✅ done |
| 1 | Folders; device management (rename, quota, remove, lost); moving files between devices; self-checking storage; account security (sessions, logout, password change, rate limits); migrations, tests, CI on Linux, Windows and macOS | ✅ done |
| 2 | Encrypted P2P transport with NAT traversal (QUIC, iroh) so devices connect across any networks without Tailscale; resumable chunked transfers | ✅ done in code: encrypted connections everywhere (devices and coordinator), identities, resumable transfers; a test across real networks is next |
| 3 | Apps: a Windows desktop app (storage node, coordinator and iPhone gateway in the background); an Android app (storage node as a foreground service); the iPhone uses a web client in Safari. Thumbnails, QR-code pairing, backups of the coordinator's index, browsing and reading files while the coordinator is off; HTTPS for the gateway | done in code: web gateway and interface, photo previews, coordinator backups, reading while the coordinator is off, QR-code invitations, the Windows app, the Android app, HTTPS from anywhere with Tailscale; being tried on real devices |
| 4 | Encryption at rest, queued uploads to offline devices, changes made while the coordinator is off applied when it returns | |
| later | Optional replication, sharing links | |

**Planned setup:** the Windows laptop runs the coordinator, so PocketCloud is fully available
while the laptop is on; other devices keep browsing and reading what they can reach while it is off.
The iPhone is a browser client and stores no files. Everything is free and self-hosted: no app
stores, no paid services. The apps are shared as installer files.

## License

MIT
