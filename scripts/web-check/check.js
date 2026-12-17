// Drives the PocketCloud web interface in Chromium. Started by scripts/web-check.sh,
// which sets up a cloud (laptop + android, gateway on the laptop) first.
//
//   node check.js <gateway url> <working folder>
"use strict";

const { chromium } = require("playwright");
const { execFileSync } = require("node:child_process");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const [base, work] = process.argv.slice(2);
const EMAIL = "me@example.com";
const PASSWORD = process.env.PC_PASSWORD;

function step(text) {
  console.log(`\x1b[1;36m== ${text}\x1b[0m`);
}

async function main() {
  const browser = await chromium.launch();
  // An iPhone-sized window: the iPhone is the main browser client.
  const context = await browser.newContext({ viewport: { width: 390, height: 844 }, deviceScaleFactor: 2, hasTouch: true });
  const page = await context.newPage();
  const problems = [];
  page.on("console", (m) => { if (m.type() === "error") problems.push(`console: ${m.text()}`); });
  page.on("pageerror", (e) => problems.push(`page error: ${e.message}`));
  // Answers for prompt() and confirm(), in the order they'll be asked.
  const answers = [];
  page.on("dialog", async (d) => {
    const answer = answers.shift();
    assert.ok(answer !== undefined, `unexpected ${d.type()}: ${d.message()}`);
    if (answer === false) await d.dismiss();
    else await d.accept(answer === true ? undefined : answer);
  });
  const shot = (name) => page.screenshot({ path: path.join(work, `${name}.png`), fullPage: true });
  const row = (name) => page.locator("#listing .row", { has: page.locator(".name", { hasText: name }) });

  step("Sign in");
  await page.goto(base);
  await page.locator("#sign-in").waitFor();
  await page.fill("input[name=password]", "wrong-password");
  await page.fill("input[name=email]", EMAIL);
  await page.click("#sign-in-form button[type=submit]");
  await page.locator("#toast.error").waitFor();
  assert.match(await page.textContent("#toast"), /password/i);
  // The browser logs the refusal; that one is expected.
  assert.deepEqual(problems, ["console: Failed to load resource: the server responded with a status of 401 (Unauthorized)"]);
  problems.length = 0;
  await page.fill("input[name=password]", PASSWORD);
  await page.click("#sign-in-form button[type=submit]");
  await page.locator("#files").waitFor();
  await page.locator("#empty").waitFor();
  await shot("1-signed-in");

  step("Make a folder and open it");
  answers.push("Holidays");
  await page.click("#new-folder");
  await row("Holidays").click();
  assert.match(await page.textContent("#crumbs"), /Holidays/);

  step("Upload a photo, choosing the Android phone");
  await page.click("#upload");
  await page.setInputFiles("#upload-files", path.join(work, "sunset.png"));
  const android = page.locator("#upload-targets .target", { hasText: "android" });
  assert.match(await android.textContent(), /free/);
  await android.locator("input").check();
  await shot("2-upload");
  await page.click("#upload-form button[type=submit]");
  await page.locator("#uploader").waitFor({ state: "hidden" });
  await row("sunset.png").waitFor();
  assert.match(await row("sunset.png").textContent(), /on android/);
  const stored = fs.readdirSync(path.join(work, "android", "blobs"));
  assert.equal(stored.length, 1, "the photo is on the Android phone");
  assert.deepEqual(fs.readFileSync(path.join(work, "android", "blobs", stored[0])), fs.readFileSync(path.join(work, "sunset.png")));

  step("Its preview shows in the list and in the grid");
  const thumb = row("sunset.png").locator(".icon img");
  await page.waitForFunction(() => {
    const i = document.querySelector("#listing .icon img");
    return i && i.complete && i.naturalWidth > 0;
  });
  assert.equal(await thumb.evaluate((i) => i.naturalWidth), 320);
  await page.click("#layout");
  assert.equal(await page.textContent("#layout"), "List");
  await page.locator("#listing.grid").waitFor();
  await shot("3-grid");
  await page.reload();
  await page.locator("#listing.grid").waitFor(); // remembered
  await row("Holidays").click();
  await row("sunset.png").waitFor();
  await page.click("#layout");
  await page.locator("#listing:not(.grid)").waitFor();

  step("View it");
  await row("sunset.png").click();
  const img = page.locator("#viewer-media img");
  await img.waitFor();
  await page.waitForFunction(() => {
    const i = document.querySelector("#viewer-media img");
    return i && i.complete && i.naturalWidth > 0;
  });
  assert.equal(await img.evaluate((i) => i.naturalWidth), 800);
  const href = await page.getAttribute("#viewer-download", "href");
  const download = await page.request.get(new URL(href, base).toString());
  assert.equal(download.status(), 200);
  assert.deepEqual(await download.body(), fs.readFileSync(path.join(work, "sunset.png")));
  await shot("4-viewer");

  step("Rename it");
  answers.push("beach.png");
  await page.click("#viewer-rename");
  await row("beach.png").waitFor();

  step("Move it to the top level");
  await row("beach.png").click();
  await page.click("#viewer-move");
  await page.locator("#chooser-options .target", { hasText: "All files" }).locator("input").check();
  await page.click("#chooser-ok");
  await page.locator("#empty").waitFor();
  await page.click("#crumbs button >> text=All files");
  await row("beach.png").waitFor();

  step("Store it on the laptop instead");
  await row("beach.png").click();
  await page.click("#viewer-relocate");
  await page.locator("#chooser-options .target", { hasText: "laptop" }).locator("input").check();
  await page.click("#chooser-ok");
  // The move happens in the background; wait for the bytes to arrive.
  for (let i = 0; i < 60; i++) {
    if (fs.readdirSync(path.join(work, "laptop", "blobs")).length === 1) break;
    await page.waitForTimeout(250);
  }
  assert.equal(fs.readdirSync(path.join(work, "laptop", "blobs")).length, 1, "the photo moved to the laptop");
  // The page refreshes every 15 s, and whenever it comes back into view.
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await page.waitForFunction(() => /on laptop/.test(document.querySelector("#listing").textContent));

  step("Devices");
  await page.click(".tab[data-view=devices]");
  assert.equal(await page.locator("#device-list .device").count(), 2);
  assert.match(await page.textContent("#device-list"), /online/);
  await shot("5-devices");

  step("Add a device with an invitation");
  await page.click("#add-device");
  await page.locator("#invite[open]").waitFor();
  await page.waitForFunction(() => {
    const i = document.querySelector("#invite-qr");
    return i && i.complete && i.naturalWidth > 0;
  });
  const link = await page.inputValue("#invite-link");
  assert.match(link, /^pocketcloud:\/\/[0-9a-f]{64}\?.*pair=[0-9a-f]{64}$/);
  assert.match(await page.textContent("#invite-note"), /works once, for the next 10 minutes/);
  await shot("8-invite");
  // The new device joins with the link from the page.
  const joined = execFileSync(process.env.PC_BIN, ["--home", path.join(work, "tablet"), "pair", link, "--name", "tablet"], { encoding: "utf8" });
  assert.match(joined, /'tablet' joined your cloud/);
  await page.click("#invite .close");
  // The invitation isn't left on the page.
  await page.waitForFunction(() => document.querySelector("#invite-link").value === "" && !document.querySelector("#invite-qr").src);
  await page.waitForFunction(() => document.querySelectorAll("#device-list .device").length === 3);
  assert.match(await page.textContent("#device-list"), /tablet/);
  await page.click(".tab[data-view=files]");

  step("Delete the folder, then the photo (cancelling once)");
  await row("Holidays").click();
  answers.push(true);
  await page.click("#crumbs button[title='Delete this folder']");
  await row("beach.png").waitFor();
  assert.equal(await row("Holidays").count(), 0);
  await row("beach.png").click();
  answers.push(false);
  await page.click("#viewer-delete");
  assert.equal(await row("beach.png").count(), 1);
  answers.push(true);
  await page.click("#viewer-delete");
  await page.locator("#empty").waitFor();

  step("Names are shown as text, never run as page code");
  answers.push('<img src=x onerror="window.hacked=1">');
  await page.click("#new-folder");
  await row("<img").waitFor();
  assert.equal(await page.evaluate(() => window.hacked), undefined);
  assert.equal(await page.locator("#listing img").count(), 0);

  step("The coordinator stops: the library is still there, read-only");
  await page.click("#upload");
  await page.setInputFiles("#upload-files", path.join(work, "sunset.png"));
  await page.locator("#upload-targets .target", { hasText: "android" }).locator("input").check();
  await page.click("#upload-form button[type=submit]");
  await page.locator("#uploader").waitFor({ state: "hidden" });
  await row("sunset.png").waitFor();
  // The laptop's storage node keeps a copy of the library: wait until it holds the photo.
  const copy = path.join(work, "laptop", "library", "library.json");
  const inCopy = () => {
    try {
      return JSON.parse(fs.readFileSync(copy, "utf8")).copy.library.files
        .some((f) => f.name === "sunset.png" && f.state === "available");
    } catch { return false; }
  };
  for (let i = 0; i < 100 && !inCopy(); i++) await page.waitForTimeout(100);
  assert.ok(inCopy(), "the laptop's copy of the library holds the photo");
  process.kill(Number(process.env.PC_COORDINATOR_PID), "SIGTERM");
  // The page checks again whenever it comes back into view (the first try waits for the coordinator).
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await page.locator("#copy-banner").waitFor({ state: "visible", timeout: 60000 });
  assert.match(await page.textContent("#copy-banner"), /Can't reach the coordinator.*Changes are paused/);
  assert.ok(await page.isDisabled("#upload"), "uploads wait for the coordinator");
  assert.ok(await page.isDisabled("#new-folder"));
  assert.match(await row("sunset.png").textContent(), /not checked/);
  await row("sunset.png").click();
  await page.waitForFunction(() => {
    const i = document.querySelector("#viewer-media img");
    return i && i.complete && i.naturalWidth > 0;
  }, null, { timeout: 30000 });
  assert.ok(await page.isDisabled("#viewer-delete"), "nothing can be deleted");
  assert.ok(await page.isDisabled("#viewer-rename"));
  await shot("7-coordinator-off-viewer");
  await page.click("#viewer .close");
  await shot("6-coordinator-off");
  await page.click(".tab[data-view=devices]");
  assert.match(await page.textContent("#device-list"), /this device/);
  assert.match(await page.textContent("#device-list"), /not checked/);
  await page.click(".tab[data-view=files]");

  step("Sign out");
  await page.click("#sign-out");
  await page.locator("#sign-in").waitFor();
  // Signed out on this device; the coordinator can't be told, and the browser logs that.
  assert.deepEqual(problems, ["console: Failed to load resource: the server responded with a status of 503 (Service Unavailable)"]);
  problems.length = 0;
  assert.equal(await page.evaluate(() => localStorage.getItem("pc.token")), null);
  await page.reload();
  await page.locator("#sign-in").waitFor();

  assert.deepEqual(problems, [], "no errors in the browser");
  assert.deepEqual(answers, [], "every expected question was asked");
  await browser.close();
  console.log("\x1b[1;32mThe web interface works.\x1b[0m");
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
