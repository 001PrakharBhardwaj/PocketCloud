// Shown when "Open from anywhere with Tailscale" doesn't work: says why,
// opens the helpful link (in the browser), and tries again.
"use strict";

const { invoke } = window.__TAURI__.core;
const $ = (id) => document.getElementById(id);

function show(notice) {
  $("problem").textContent = (notice && notice.message) || "Something went wrong.";
  $("link").hidden = !(notice && notice.link);
}

invoke("tailscale_notice").then(show);

$("link").addEventListener("click", () => invoke("tailscale_open_link"));

$("again").addEventListener("click", async () => {
  $("again").disabled = true;
  $("working").hidden = false;
  try {
    // On success the app shows your cloud instead of this page.
    await invoke("tailscale_try_again");
  } catch (e) {
    show(await invoke("tailscale_notice"));
  }
  $("again").disabled = false;
  $("working").hidden = true;
});

$("back").addEventListener("click", () => invoke("start_again").catch(() => {}));
