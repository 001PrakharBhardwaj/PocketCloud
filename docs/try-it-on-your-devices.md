# Try PocketCloud on your own devices

This guide sets up PocketCloud on a **Windows laptop** (your cloud, and a storage device)
and an **Android phone** (a second storage device), then checks that files move between them
at home and across networks. The laptop uses the PocketCloud app; the phone uses the
command-line version until the Android app is ready. Everything here is free.

You need:

- the laptop and the phone,
- a GitHub account (to download the ready-made programs), and
- about 30 minutes.

## 1. Download the programs

1. Open the repository's **Actions** tab, choose the **Build** workflow, and open the newest
   run with a green tick.
2. Under **Artifacts**, download:
   - `pocketcloud-windows-installer` on the laptop (the app);
   - `pocketcloud-windows-x86_64` on the laptop too (the command line, for the checks in step 5);
   - `pocketcloud-android-arm64-termux` on the phone.
3. On the laptop, unzip the command line into a folder of its own, for example `C:\PocketCloud`.

## 2. Laptop: install PocketCloud and start your cloud

1. Unzip `pocketcloud-windows-installer` and run `PocketCloud_0.1.0_x64-setup.exe`. It installs
   for your Windows user only (no administrator needed). Windows may say *Windows protected
   your PC*, because the app isn't signed (signing costs money every year): choose
   **More info**, then **Run anyway**.
2. PocketCloud opens. Choose **Start my cloud on this computer**: your email, a password (at
   least 8 characters), a name for the laptop (`laptop`) and how much storage it lends.
3. If Windows asks whether PocketCloud may use networks, allow private networks (that's
   your home Wi-Fi).
4. The window now shows your cloud: sign in with the same email and password. It's empty
   for now.

From now on PocketCloud starts with Windows and runs in the background: its cloud icon is in
the notification area, by the clock (click it to open the window; closing the window keeps
PocketCloud running). The icon's menu has **Quit PocketCloud**, and **Start with Windows** to
turn that off.

Everything is in `%LOCALAPPDATA%\app.pocketcloud.desktop`: `device` holds the files the
laptop stores, and `coordinator` your cloud's index and its key. The phone keeps backups of
the index (step 4), but don't delete that folder.

**For the iPhone:** in the icon's menu, turn on **Let phones on this Wi-Fi open PocketCloud**.
The menu then shows an address like `http://192.168.1.20:8800`: open it in Safari on the
iPhone and sign in. (*Share → Add to Home Screen* gives it an icon.) It's plain HTTP, so only
do this on your own Wi-Fi.

## 3. Laptop: the command line, for checking

Open **PowerShell** and point the command line at the app's device folder:

```powershell
cd C:\PocketCloud
```

```powershell
$env:PC_HOME = "$env:LOCALAPPDATA\app.pocketcloud.desktop\device"
```

```powershell
.\pocketcloud.exe devices
```

It lists `laptop (this device)`, online. Use this window for the commands in step 5.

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

4. Join your cloud with an invitation from the laptop. In the PocketCloud window, open
   **Devices → Add a device** (or run `.\pocketcloud.exe invite` in PowerShell): it shows a
   QR code and a link that work once, for 10 minutes. Scan the QR code with the phone's
   camera and copy the link it shows (or send the link to yourself), then on the phone:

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

In the laptop's PowerShell window (step 3), check that both devices are online:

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
- If the laptop sleeps, your cloud pauses with it. For testing, set the laptop to stay
  awake while plugged in.
- PocketCloud writes what it does to
  `%LOCALAPPDATA%\app.pocketcloud.desktop\logs\pocketcloud.log`: useful if something goes
  wrong.
- While `serve` runs, the phone keeps backups of the laptop's coordinator (the newest
  three, a few minutes after each change). `./pocketcloud backups` lists them; the README
  explains how to restore one if the laptop is ever lost.
- Termux shows a notification while PocketCloud runs; that's what keeps it alive.
- If something fails, the message says what happened. `pocketcloud status` and the
  windows running `serve` show more. To see the networking details, run a command with
  `$env:RUST_LOG="info"` (PowerShell) or `RUST_LOG=info` (Termux) set first.
