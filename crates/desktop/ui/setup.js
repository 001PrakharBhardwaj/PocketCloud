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

// Why setup is shown again, if it is (for example, this device was removed).
invoke("setup_notice").then((notice) => problem(notice || ""));
