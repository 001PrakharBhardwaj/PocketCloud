# Try PocketCloud on your own devices

This guide sets up PocketCloud on a **Windows laptop** (the coordinator and a storage
device) and an **Android phone** (a second storage device), then checks that files move
between them at home and across networks. It uses the command-line version; the real apps
come in Phase 3. Everything here is free.

You need:

- the laptop and the phone,
- a GitHub account (to download the ready-made programs), and
- about 30 minutes.

## 1. Download the programs

1. Open the repository's **Actions** tab, choose the **Build** workflow, and open the newest
   run with a green tick.
2. Under **Artifacts**, download:
   - `pocketcloud-windows-x86_64` on the laptop;
   - `pocketcloud-android-arm64-termux` on the phone.
3. On the laptop, unzip it into a folder of its own, for example `C:\PocketCloud`.

## 2. Laptop: start the coordinator

Open **PowerShell** and run:

```powershell
cd C:\PocketCloud
```

```powershell
.\pocketcloud-coordinator.exe --db C:\PocketCloud\pocketcloud.db
```

- If Windows asks whether to allow it on networks, allow it (private networks are enough at home).
- It prints your **cloud address**, a long line starting with `pocketcloud://`. Copy it.
- Leave this window open: the cloud works while the coordinator runs.

Keep `pocketcloud.db` and `pocketcloud.key` safe; together they are your cloud's index and identity.

## 3. Laptop: join as a storage device

Open a **second** PowerShell window:

```powershell
cd C:\PocketCloud
```

```powershell
.\pocketcloud.exe signup --server "pocketcloud://…paste your address…" --email you@example.com
```

```powershell
.\pocketcloud.exe register --name laptop --quota 20GB
```

```powershell
.\pocketcloud.exe serve
```

Leave this window open too. Use a third window for the commands in step 5.

## 4. Phone: join as a storage device

1. Install **Termux** from [F-Droid](https://f-droid.org/packages/com.termux/). The Play Store
   version is outdated and won't work properly.
2. Open Termux and give it access to your Downloads folder (tap *Allow* when asked):

   ```bash
   termux-setup-storage
   ```

3. Unpack the program into Termux's own folder. Programs can't run from the Downloads folder.

   ```bash
   pkg install unzip
   ```

   ```bash
   unzip ~/storage/downloads/pocketcloud-android-arm64-termux.zip -d ~/pc && chmod +x ~/pc/pocketcloud
   ```

4. Join your cloud with an invitation from the laptop. On the laptop, run
   `.\pocketcloud.exe invite` (it shows a QR code and a link that work once, for 10 minutes).
   Scan the QR code with the phone's camera and copy the link it shows (or send the link to
   yourself), then on the phone:

   ```bash
   ~/pc/pocketcloud pair 'pocketcloud://…paste the link…' --name vivo --quota 10GB
   ```

   (Signing in works too: `~/pc/pocketcloud login --server '<cloud address>' --email
   you@example.com`, then `~/pc/pocketcloud register --name vivo --quota 10GB`.)

   Then start storing:

   ```bash
   termux-wake-lock
   ```

   ```bash
   ~/pc/pocketcloud serve
   ```

   `termux-wake-lock` keeps Android from pausing Termux while the screen is off.

5. **vivo battery settings.** vivo phones stop background apps aggressively. In
   *Settings → Battery → Background power consumption management* (the wording varies by
   phone and Android version), set **Termux** to *Allow high background power consumption*.
   Also allow Termux to *auto-start* if your phone has that option.

## 5. Try it

In the laptop's third window, check that both devices are online:

```powershell
.\pocketcloud.exe devices
```

**At home (same Wi-Fi):**

```powershell
.\pocketcloud.exe put C:\Users\you\Pictures\photo.jpg --to vivo
```

```powershell
.\pocketcloud.exe get photo.jpg -o C:\PocketCloud\photo-back.jpg
```

The copy you get back is checked against the original's hash.

**Across networks:** turn off Wi-Fi on the phone, so it uses mobile data, and wait about
15 seconds. Then:

```powershell
.\pocketcloud.exe devices
```

```powershell
.\pocketcloud.exe get photo.jpg -o C:\PocketCloud\photo-mobile.jpg
```

The phone is still online and the transfer still works. It goes directly between the
devices when the networks allow it, or else through a free relay, encrypted end to end.

**Interrupted transfer:** start downloading a big file (a video) from the phone, and switch
the phone to airplane mode halfway. PocketCloud retries a few times; if the phone stays
offline, it stops and tells you. Switch airplane mode off and run the same `get` again: it
continues from where it stopped.

**Moving a file:** `.\pocketcloud.exe relocate photo.jpg --to laptop` copies the file to the
laptop, checks it, and only then deletes the phone's copy.

**Health check:** `.\pocketcloud.exe status`.

## What to expect, honestly

- Changes need the laptop's coordinator running. While the laptop is off or asleep, the
  phone still lists your library (`./pocketcloud ls` shows the copy it keeps while `serve`
  runs, and says how recent it is) and opens the files it stores itself
  (`./pocketcloud get`). Files on the laptop come back when the laptop does. The first
  command after the laptop goes away can wait about 15 seconds before it uses the copy.
  The same goes for the web interface served on the phone itself (`./pocketcloud web` in a
  second Termux session, then `http://127.0.0.1:8800` in the phone's browser), once you've
  signed in there while the laptop was on. The iPhone uses the laptop's gateway, so it
  needs the laptop.
- If the laptop sleeps, the coordinator pauses with it. For testing, set the laptop to
  stay awake while plugged in.
- While `serve` runs, the phone keeps backups of the laptop's coordinator (the newest
  three, a few minutes after each change). `./pocketcloud backups` lists them; the README
  explains how to restore one if the laptop is ever lost.
- Termux shows a notification while PocketCloud runs; that's what keeps it alive.
- If something fails, the message says what happened. `pocketcloud status` and the
  windows running `serve` show more. To see the networking details, run a command with
  `$env:RUST_LOG="info"` (PowerShell) or `RUST_LOG=info` (Termux) set first.
