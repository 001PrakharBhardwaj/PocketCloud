# Try PocketCloud on your own devices

This guide sets up PocketCloud on a **Windows laptop** (your cloud, and a storage device)
and an **Android phone** (a second storage device), then checks that files move between them
at home and across networks. The laptop and the phone both use the PocketCloud app.
Everything here is free.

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
   - `pocketcloud-android-app` on the phone (open the run in the phone's browser, signed in
     to GitHub; the download is a zip with `PocketCloud.apk` in it).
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

Everything is in `%LOCALAPPDATA%\app.pocketcloud`: `device` holds the files the
laptop stores, and `coordinator` your cloud's index and its key. The phone keeps backups of
the index (step 4), but don't delete that folder.

## 2b. iPhone: open PocketCloud in Safari, at home and away (Tailscale)

The iPhone doesn't store files: it opens your laptop's PocketCloud in Safari. The safe way,
over HTTPS and from anywhere, is **Tailscale**: a free app (the free Personal plan is enough)
that links your own devices privately, wherever they are. Only devices signed in to your
Tailscale account can reach the address.

1. **On the laptop:** install Tailscale from <https://tailscale.com/download> and sign in (with
   Google, Microsoft, Apple or GitHub, for example).
2. **On the iPhone:** install **Tailscale** from the App Store (free) and sign in with **the same
   account**. Allow it to add a VPN configuration, and leave it connected.
3. **On the laptop,** in PocketCloud's icon menu by the clock, turn on **Open from anywhere with
   Tailscale**.
   - The first time, PocketCloud may show a page saying Tailscale needs your permission to give
     the laptop an HTTPS address. Click **Open the link**, sign in if asked, allow it (Tailscale
     calls this enabling HTTPS / Serve for your tailnet), then click **Try again**. Allowing it
     adds your laptop's Tailscale name (like `laptop.tail1234.ts.net`) to a public list of web
     certificates that anyone can look up. No files, passwords or anything else is published.
   - Any other problem (Tailscale not installed, not running, signed out, disconnected) is
     explained on the same page, with what to do.
4. The menu now shows **Anywhere: open https://laptop.tail1234.ts.net/** (yours has its own
   name). Clicking it opens it on the laptop, to check.
5. **On the iPhone,** open that address in Safari and sign in with your PocketCloud email and
   password. *Share → Add to Home Screen* gives it an icon, like an app.

It works at home and away (mobile data, another Wi-Fi), as long as Tailscale is connected on
the iPhone and the laptop is on and awake. PocketCloud remembers the switch, and Tailscale keeps
sharing the address after restarts. Turning the switch off removes PocketCloud's address from
Tailscale, and only that (anything else you share with Tailscale stays).

**Without Tailscale, at home only:** turn on **Let phones on this Wi-Fi open PocketCloud** in the
icon's menu instead. The menu then shows an address like `http://192.168.1.20:8800` to open in
Safari. It's plain HTTP (not encrypted), so only do this on your own Wi-Fi.

## 3. Laptop: the command line, for checking

Open **PowerShell** and point the command line at the app's device folder:

```powershell
cd C:\PocketCloud
```

```powershell
$env:PC_HOME = "$env:LOCALAPPDATA\app.pocketcloud\device"
```

```powershell
.\pocketcloud.exe devices
```

It lists `laptop (this device)`, online. Use this window for the commands in step 5.

## 4. Phone: install PocketCloud and join

1. Open the downloaded zip in the phone's **Files** app and tap `PocketCloud.apk`. Android
   asks whether this app (your browser or Files) may install apps: allow it, then
   **Install**. (It comes from your own repository, not an app store, so Android checks
   with you; Play Protect may ask too: choose to install anyway.)
2. Open **PocketCloud**. Allow notifications (the notification that says PocketCloud is
   running is what keeps it running), and allow it to **always run in the background**
   when asked.
3. On the laptop, in the PocketCloud window, open **Devices → Add a device**: it shows a QR
   code that works once, for 10 minutes.
4. On the phone, under **Join my cloud**, tap **Scan the QR code**, allow the camera, and
   point it at the laptop's screen. Check the name (`phone`, or `vivo`) and how much
   storage the phone lends, then tap **Join**. The phone now shows your cloud.
5. **vivo battery settings.** vivo phones stop background apps aggressively, even when they
   are allowed to run in the background. In *Settings → Battery → Background power
   consumption management* (the wording varies by phone and Android version), set
   **PocketCloud** to *Allow high background power consumption*, and allow it to
   *auto-start* if your phone has that option.

From now on the phone stays in your cloud while its screen is off, and PocketCloud starts
again when the phone does. The notification says it's running; tap it to open your cloud.

**Uninstalling PocketCloud deletes the files the phone stores**: they are kept inside the
app. Before uninstalling, move them to another device (in the laptop's window, open the
file, then **Store on another device**, or use `.\pocketcloud.exe device remove vivo
--move-files-to laptop`).

(The command-line version for [Termux](https://termux.dev) still works too:
`pocketcloud-android-arm64-termux` in the Build run, and the README explains it.)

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
  phone still shows your library (the copy it keeps, saying how recent it is) and opens the
  files it stores itself. Files on the laptop come back when the laptop does. The first
  look after the laptop goes away can wait about 15 seconds before it uses the copy.
  The PocketCloud app on the phone does the same, once you've signed in to it while the
  laptop was on. The iPhone uses the laptop's gateway, so it
  needs the laptop (and, away from home, Tailscale connected on both).
- If the laptop sleeps, your cloud pauses with it. For testing, set the laptop to stay
  awake while plugged in.
- PocketCloud writes what it does to
  `%LOCALAPPDATA%\app.pocketcloud\logs\pocketcloud.log`: useful if something goes
  wrong.
- The phone keeps backups of the laptop's coordinator (the newest three, a few minutes after
  each change); the README explains how to restore one if the laptop is ever lost.
- If something fails, the message says what happened. `pocketcloud status` shows more. To
  see the networking details, run a command with `$env:RUST_LOG="info"` set first.
