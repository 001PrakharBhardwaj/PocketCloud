// Shown when PocketCloud is set up but couldn't start; says why, and retries.
"use strict";

const { invoke } = window.__TAURI__.core;
const $ = (id) => document.getElementById(id);

invoke("setup_notice").then((notice) => { $("problem").textContent = notice || "Something went wrong."; });

$("again").addEventListener("click", async () => {
  $("again").disabled = true;
  $("working").hidden = false;
  try {
    // On success the app shows your cloud instead of this page.
    await invoke("start_again");
  } catch (e) {
    $("problem").textContent = String(e);
  }
  $("again").disabled = false;
  $("working").hidden = true;
});
