// The first-run page: start a cloud on this computer, or join one. Talks to
// the app (not to any server); once set up, the app shows the web interface.
"use strict";

const { invoke } = window.__TAURI__.core;
const $ = (id) => document.getElementById(id);

function busy(on) {
  $("working").hidden = !on;
  for (const b of document.querySelectorAll("button")) b.disabled = on;
}

function problem(message) {
  $("problem").textContent = message;
  $("problem").hidden = !message;
}

async function run(command, args) {
  problem("");
  busy(true);
  try {
    // On success the app replaces this page with your cloud.
    await invoke(command, args);
  } catch (e) {
    problem(String(e));
    busy(false);
  }
}

$("create").addEventListener("submit", (event) => {
  event.preventDefault();
  const f = event.target;
  if (f.password.value !== f.password2.value) {
    problem("The two passwords are different.");
    return;
  }
  run("create_cloud", {
    email: f.email.value.trim(),
    password: f.password.value,
    name: f.name.value.trim(),
    quota: f.quota.value.trim(),
  });
});

$("join").addEventListener("submit", (event) => {
  event.preventDefault();
  const f = event.target;
  run("join_cloud", { link: f.link.value.trim(), name: f.name.value.trim(), quota: f.quota.value.trim() });
});

// Scan the invitation's QR code with the camera (on a phone).
$("scan").addEventListener("click", async () => {
  problem("");
  try {
    const allowed = await invoke("plugin:barcode-scanner|request_permissions");
    if (allowed && allowed.camera && allowed.camera !== "granted") {
      problem("PocketCloud needs the camera to scan the code. Allow it in the phone's settings, or paste the link instead.");
      return;
    }
    const scanned = await invoke("plugin:barcode-scanner|scan", { formats: ["QR_CODE"], windowed: false });
    const link = ((scanned && scanned.content) || "").trim();
    if (!link.startsWith("pocketcloud://") || !link.includes("pair=")) {
      problem("That QR code isn't a PocketCloud invitation. Scan the one under Devices → Add a device.");
      return;
    }
    $("join").link.value = link;
    $("join").name.focus();
  } catch (e) {
    problem(`Couldn't scan: ${e}. You can paste the link instead.`);
  }
});

// On a phone: joining first, the camera to scan with, and words that fit.
invoke("platform").then((os) => {
  if (os !== "android") return;
  document.body.classList.add("phone");
  // No keyboard popping up for the email of a cloud the phone won't start.
  if (document.activeElement) document.activeElement.blur();
  for (const w of document.querySelectorAll(".device-word")) w.textContent = "phone";
  for (const form of [$("create"), $("join")]) {
    form.name.value = "phone";
    form.quota.value = "10GB";
  }
  $("scan").hidden = false;
  $("phone-storage").hidden = false;
});

// Why setup is shown again, if it is (for example, this device was removed).
invoke("setup_notice").then((notice) => problem(notice || ""));
