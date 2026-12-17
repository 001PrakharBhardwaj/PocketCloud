// PocketCloud web interface. Talks to the gateway that served it:
// /api/... (the coordinator's API, with this browser's sign-in), /files/...
// (file contents and uploads) and /gateway/media-key (links for <img>/<video>).
//
// Names come from users: they are only ever set as text, never as HTML.
"use strict";

const state = {
  token: localStorage.getItem("pc.token"),
  mediaKey: null,
  mediaKeyAt: 0,
  library: { folders: [], files: [] },
  devices: [],
  folder: "",
  view: "files",
  open: null,
  layout: localStorage.getItem("pc.layout") === "grid" ? "grid" : "list",
  // Set while the coordinator can't be reached and the library shown is the
  // copy kept on the device serving this page: when it was last known to be
  // current (Unix seconds).
  copyAsOf: null,
};

const $ = (id) => document.getElementById(id);

/** Make an element: el("li", {className: "row"}, child, "text", ...). */
function el(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(props)) {
    if (key === "dataset") Object.assign(node.dataset, value);
    else if (key === "style") Object.assign(node.style, value); // CSSOM: allowed by the page's CSP
    else if (key.startsWith("on")) node.addEventListener(key.slice(2), value);
    else node[key] = value;
  }
  for (const child of children) {
    if (child == null || child === false) continue;
    node.append(child instanceof Node ? child : document.createTextNode(String(child)));
  }
  return node;
}

// ---------- talking to the gateway ----------

class ApiError extends Error {
  constructor(status, message) {
    super(message);
    this.status = status;
  }
}

async function api(method, path, body) {
  const headers = {};
  if (state.token) headers.authorization = `Bearer ${state.token}`;
  if (body !== undefined) headers["content-type"] = "application/json";
  let resp;
  try {
    resp = await fetch(path, { method, headers, body: body === undefined ? undefined : JSON.stringify(body) });
  } catch {
    throw new ApiError(0, "Can't reach PocketCloud. Check that the device running it is on.");
  }
  if (method === "GET" && path === "/api/library" && resp.ok) {
    const asOf = resp.headers.get("x-pocketcloud-copy");
    state.copyAsOf = asOf ? Number(asOf) : null;
  }
  const text = await resp.text();
  let data = null;
  try { data = text ? JSON.parse(text) : null; } catch { /* not JSON */ }
  if (!resp.ok) {
    if (resp.status === 401 && state.token && !path.startsWith("/api/login")) {
      forgetSignIn();
      throw new ApiError(401, "You've been signed out. Sign in again.");
    }
    throw new ApiError(resp.status, (data && data.error) || `Something went wrong (${resp.status}).`);
  }
  return data;
}

async function mediaKey() {
  // Keys work for an hour; get a new one well before.
  if (!state.mediaKey || Date.now() - state.mediaKeyAt > 45 * 60 * 1000) {
    const data = await api("POST", "/gateway/media-key");
    state.mediaKey = data.key;
    state.mediaKeyAt = Date.now();
  }
  return state.mediaKey;
}

function previewUrl(file, key) {
  return `/files/${encodeURIComponent(file.id)}/preview?k=${encodeURIComponent(key)}`;
}

function contentUrl(file, key, download = false) {
  return `/files/${encodeURIComponent(file.id)}/content?k=${encodeURIComponent(key)}${download ? "&download=1" : ""}`;
}

// ---------- messages ----------

let toastTimer = null;
function toast(message, isError = false) {
  const t = $("toast");
  t.textContent = message;
  t.classList.toggle("error", isError);
  t.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { t.hidden = true; }, isError ? 6000 : 3000);
}

/** Run an action, reporting a failure instead of throwing. */
async function attempt(action) {
  try {
    return await action();
  } catch (e) {
    toast(e.message || String(e), true);
    return undefined;
  }
}

// ---------- formatting ----------

function size(bytes) {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let unit = 0;
  // 1023.95 would show as "1024.0": move up a unit instead.
  while (value >= 1023.95 && unit < units.length - 1) { value /= 1024; unit++; }
  return unit === 0 ? `${value} B` : `${value.toFixed(1)} ${units[unit]}`;
}

function ago(seconds) {
  if (!seconds) return "never";
  const s = Math.max(0, Math.floor(Date.now() / 1000) - seconds);
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  return `${Math.floor(s / 86400)} days ago`;
}

const byName = (a, b) => a.name.localeCompare(b.name, undefined, { numeric: true, sensitivity: "base" });

function kind(name) {
  const ext = (name.split(".").pop() || "").toLowerCase();
  if (["jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "avif"].includes(ext)) return "image";
  if (["mp4", "m4v", "mov", "webm"].includes(ext)) return "video";
  if (["mp3", "m4a", "aac", "wav", "ogg", "oga", "flac"].includes(ext)) return "audio";
  if (ext === "pdf") return "pdf";
  if (["txt", "md", "log", "csv"].includes(ext)) return "text";
  return "other";
}

/** Pictures the storage devices can make previews of. */
const PREVIEWABLE = new Set(["jpg", "jpeg", "png", "gif", "webp", "bmp", "tif", "tiff"]);

function hasPreview(file) {
  const ext = (file.name.split(".").pop() || "").toLowerCase();
  return PREVIEWABLE.has(ext) && file.state !== "pending" && file.state !== "deleting";
}

/** The file's icon, covered by its preview once that loads (if it has one). */
function fileIcon(file) {
  const box = el("div", { className: "icon" }, ICONS[kind(file.name)]);
  if (hasPreview(file) && state.mediaKey) {
    const img = el("img", { alt: "", loading: "lazy", decoding: "async" });
    // No preview (or not reachable now): the icon stays.
    img.addEventListener("error", () => img.remove(), { once: true });
    img.src = previewUrl(file, state.mediaKey);
    box.append(img);
  }
  return box;
}

const ICONS = { image: "🖼️", video: "🎬", audio: "🎵", pdf: "📄", text: "📝", other: "📦", folder: "📁" };

/** Where a file is and whether it can be opened now, in words. */
function fileStatus(file) {
  switch (file.state) {
    case "pending": return { text: "still uploading", level: "warn" };
    case "missing": return { text: `missing from ${file.host_device_name}`, level: "bad" };
    case "lost": return { text: `lost with ${file.host_device_name}`, level: "bad" };
    case "deleting": return { text: "being deleted", level: "warn" };
  }
  if (file.moving_to) return { text: `moving to ${file.moving_to}`, level: "warn" };
  // From the copy: whether the other devices are on can't be checked.
  if (state.copyAsOf && !file.host_online) return { text: "not checked", level: "warn" };
  if (!file.host_online) return { text: `${file.host_device_name} is offline`, level: "warn" };
  return null;
}

/** Show whether the library is live or the copy kept on this device, and
 * allow changes only when it's live. */
function renderMode() {
  const copy = state.copyAsOf !== null;
  const banner = $("copy-banner");
  banner.hidden = !copy;
  if (copy) {
    banner.textContent =
      `Can't reach the coordinator, so this is your library as this device last saw it ` +
      `(up to date as of ${ago(state.copyAsOf)}). Files on your other devices open if those ` +
      `devices are on. Changes are paused until the coordinator is back.`;
  }
  for (const id of ["upload", "new-folder", "add-device"]) $(id).disabled = copy;
}

// ---------- the library ----------

function folderPath(id) {
  const parts = [];
  let current = id;
  for (let i = 0; i <= state.library.folders.length && current; i++) {
    const f = state.library.folders.find((x) => x.id === current);
    if (!f) break;
    parts.unshift(f);
    current = f.parent_id;
  }
  return parts;
}

function renderFiles() {
  // The folder may have been deleted elsewhere.
  if (state.folder && !state.library.folders.some((f) => f.id === state.folder)) state.folder = "";

  const crumbs = $("crumbs");
  crumbs.replaceChildren(el("button", { type: "button", onclick: () => go("") }, "All files"));
  for (const f of folderPath(state.folder)) {
    crumbs.append(el("span", {}, "/"), el("button", { type: "button", onclick: () => go(f.id) }, f.name));
  }
  if (state.folder && state.copyAsOf === null) {
    crumbs.append(
      el("button", { type: "button", title: "Rename this folder", onclick: renameFolder }, "✎"),
      el("button", { type: "button", title: "Delete this folder", onclick: deleteFolder }, "🗑"),
    );
  }

  const list = $("listing");
  list.replaceChildren();
  list.classList.toggle("grid", state.layout === "grid");
  const layout = $("layout");
  layout.textContent = state.layout === "grid" ? "List" : "Grid";
  layout.setAttribute("aria-label", state.layout === "grid" ? "Show as list" : "Show as grid");
  const folders = state.library.folders.filter((f) => f.parent_id === state.folder).sort(byName);
  const files = state.library.files.filter((f) => f.folder_id === state.folder).sort(byName);
  for (const folder of folders) {
    const inside = state.library.files.filter((f) => f.folder_id === folder.id).length;
    list.append(el("li", { className: "row", onclick: () => go(folder.id) },
      el("div", { className: "icon" }, ICONS.folder),
      el("div", { className: "main" },
        el("div", { className: "name" }, folder.name),
        el("div", { className: "sub" }, inside === 1 ? "1 file" : `${inside} files`)),
    ));
  }
  for (const file of files) {
    const status = fileStatus(file);
    list.append(el("li", { className: `row${file.available ? "" : " unavailable"}`, onclick: () => openFile(file.id) },
      fileIcon(file),
      el("div", { className: "main" },
        el("div", { className: "name" }, file.name),
        el("div", { className: "sub" },
          el("span", { className: `dot${file.host_online ? " on" : ""}` }),
          `${size(file.size)} · on ${file.host_device_name}`)),
      status && el("span", { className: `badge ${status.level}` }, status.text),
    ));
  }
  $("empty").hidden = folders.length + files.length > 0;
}

function go(folderId) {
  state.folder = folderId;
  renderFiles();
}

// ---------- devices ----------

function renderDevices() {
  const list = $("device-list");
  list.replaceChildren();
  for (const d of [...state.devices].sort(byName)) {
    const used = d.used_bytes + d.reserved_bytes;
    const percent = d.quota_bytes ? Math.min(100, (used / d.quota_bytes) * 100) : 0;
    if (state.copyAsOf !== null) {
      // From the copy: only who they are is known, not how they are.
      list.append(el("li", { className: "device" },
        el("h3", {}, el("span", { className: `dot${d.online ? " on" : ""}` }), d.name),
        el("div", { className: "sub" }, `${d.platform} · ${d.online ? "this device" : "not checked"}`),
      ));
      continue;
    }
    list.append(el("li", { className: "device" },
      el("h3", {}, el("span", { className: `dot${d.online ? " on" : ""}` }), d.name),
      el("div", { className: "sub" }, `${d.platform} · ${d.online ? "online" : `offline, last seen ${ago(d.last_seen)}`}`),
      el("div", { className: "meter" }, el("div", { style: { width: `${percent.toFixed(1)}%` } })),
      el("div", { className: "sub" }, `${size(used)} used · ${size(d.free_bytes)} free · lends ${size(d.quota_bytes)}`),
    ));
  }
}

// ---------- refreshing ----------

async function refresh() {
  const [library, devices] = await Promise.all([api("GET", "/api/library"), api("GET", "/api/devices")]);
  state.library = library;
  state.devices = devices;
  // Previews are loaded with a media key; without one the icons stay.
  await mediaKey().catch(() => null);
  renderMode();
  renderFiles();
  renderDevices();
}

function showView(view) {
  state.view = view;
  for (const tab of document.querySelectorAll(".tab")) tab.classList.toggle("active", tab.dataset.view === view);
  $("files").hidden = view !== "files";
  $("devices").hidden = view !== "devices";
}

function showSignedIn(signedIn) {
  $("sign-in").hidden = signedIn;
  document.querySelector(".tabs").hidden = !signedIn;
  $("sign-out").hidden = !signedIn;
  if (signedIn) showView(state.view);
  else { $("files").hidden = true; $("devices").hidden = true; }
}

function forgetSignIn() {
  state.token = null;
  state.mediaKey = null;
  state.copyAsOf = null;
  $("copy-banner").hidden = true;
  localStorage.removeItem("pc.token");
  for (const d of document.querySelectorAll("dialog[open]")) d.close();
  showSignedIn(false);
}

// ---------- viewing a file ----------

async function openFile(id) {
  const file = state.library.files.find((f) => f.id === id);
  if (!file) return;
  state.open = file;
  const dialog = $("viewer");
  $("viewer-title").textContent = file.name;
  const status = fileStatus(file);
  $("viewer-facts").textContent =
    `${size(file.size)} · stored on ${file.host_device_name}${status ? ` · ${status.text}` : ""} · added ${ago(file.created_at)}`;
  const media = $("viewer-media");
  media.replaceChildren();
  const download = $("viewer-download");
  download.removeAttribute("href");
  download.classList.toggle("disabled", !file.available);
  const copy = state.copyAsOf !== null;
  for (const button of ["viewer-rename", "viewer-move", "viewer-delete"]) $(button).disabled = copy;
  $("viewer-relocate").disabled = copy || !file.available;
  dialog.showModal();

  if (!file.available) return;
  const key = await attempt(mediaKey);
  if (!key) return;
  download.href = contentUrl(file, key, true);
  download.setAttribute("download", file.name);
  const src = contentUrl(file, key);
  const k = kind(file.name);
  let player = null;
  if (k === "image") player = el("img", { src, alt: file.name });
  else if (k === "video") player = el("video", { src, controls: true, playsInline: true, preload: "metadata" });
  else if (k === "audio") player = el("audio", { src, controls: true, preload: "metadata" });
  if (player) {
    // The key may have been forgotten (the gateway restarted): get a new one, once.
    player.addEventListener("error", async () => {
      state.mediaKey = null;
      const fresh = await attempt(mediaKey);
      if (fresh && state.open === file) {
        player.src = contentUrl(file, fresh);
        download.href = contentUrl(file, fresh, true);
      }
    }, { once: true });
    media.append(player);
  } else if (k === "pdf" || k === "text") {
    media.append(el("a", { href: src, target: "_blank", rel: "noopener", className: "button", style: { margin: "16px" } }, "Open in a new tab"));
  }
}

// ---------- adding a device ----------

let inviteUrl = null;

async function openInvite() {
  const data = await attempt(() => api("POST", "/gateway/invite"));
  if (!data) return;
  // The code is drawn by the gateway; shown as an image, never as page markup.
  if (inviteUrl) URL.revokeObjectURL(inviteUrl);
  inviteUrl = URL.createObjectURL(new Blob([data.svg], { type: "image/svg+xml" }));
  $("invite-qr").src = inviteUrl;
  $("invite-link").value = data.link;
  $("invite-note").textContent =
    `It works once, for the next ${Math.round(data.expires_in / 60)} minutes. Anyone who has it ` +
    `can add a device to your cloud until then, so only show it to your own devices.`;
  $("invite").showModal();
}

async function copyInvite() {
  const field = $("invite-link");
  field.select();
  try {
    await navigator.clipboard.writeText(field.value);
    toast("Link copied");
  } catch {
    // No clipboard access (plain HTTP from another device): the link is selected to copy by hand.
    toast("Selected: copy it from the field");
  }
}

function closeViewer() {
  const media = $("viewer-media");
  for (const m of media.querySelectorAll("video, audio")) m.pause();
  media.replaceChildren();
  state.open = null;
}

async function renameFile() {
  const file = state.open;
  const name = prompt("New name", file.name);
  if (!name || name === file.name) return;
  await attempt(async () => {
    await api("PATCH", `/api/files/${encodeURIComponent(file.id)}`, { name });
    $("viewer").close();
    toast(`Renamed to ${name}`);
    await refresh();
  });
}

async function moveFile() {
  const file = state.open;
  const options = [{ value: "", label: "All files (top level)" }].concat(
    state.library.folders
      .map((f) => ({ value: f.id, label: folderPath(f.id).map((p) => p.name).join(" / ") }))
      .sort((a, b) => a.label.localeCompare(b.label, undefined, { numeric: true })),
  );
  const folderId = await choose("Move to folder", options, file.folder_id);
  if (folderId == null || folderId === file.folder_id) return;
  await attempt(async () => {
    await api("PATCH", `/api/files/${encodeURIComponent(file.id)}`, { folder_id: folderId });
    $("viewer").close();
    toast("Moved");
    await refresh();
  });
}

async function relocateFile() {
  const file = state.open;
  const options = state.devices
    .filter((d) => d.id !== file.host_device_id)
    .sort(byName)
    .map((d) => ({
      value: d.id,
      label: d.name,
      detail: d.online ? `${size(d.free_bytes)} free` : "offline",
      disabled: !d.online || d.free_bytes < file.size,
    }));
  if (!options.length) { toast("There's no other device to store it on.", true); return; }
  const target = await choose(`Store “${file.name}” on`, options);
  if (!target) return;
  await attempt(async () => {
    await api("POST", `/api/files/${encodeURIComponent(file.id)}/relocate`, { target_device_id: target });
    $("viewer").close();
    toast("Moving it. It stays available while it moves.");
    await refresh();
  });
}

async function deleteFile() {
  const file = state.open;
  if (!confirm(`Delete “${file.name}”? This removes it from every device.`)) return;
  await attempt(async () => {
    await api("DELETE", `/api/files/${encodeURIComponent(file.id)}`);
    $("viewer").close();
    toast(`Deleted ${file.name}`);
    await refresh();
  });
}

// ---------- folders ----------

async function newFolder() {
  const name = prompt("Folder name");
  if (!name) return;
  await attempt(async () => {
    await api("POST", "/api/folders", { parent_id: state.folder, name });
    await refresh();
  });
}

async function renameFolder() {
  const folder = state.library.folders.find((f) => f.id === state.folder);
  if (!folder) return;
  const name = prompt("New folder name", folder.name);
  if (!name || name === folder.name) return;
  await attempt(async () => {
    await api("PATCH", `/api/folders/${encodeURIComponent(folder.id)}`, { name });
    await refresh();
  });
}

async function deleteFolder() {
  const folder = state.library.folders.find((f) => f.id === state.folder);
  if (!folder) return;
  const inside = new Set([folder.id]);
  let grew = true;
  while (grew) {
    grew = false;
    for (const f of state.library.folders) {
      if (inside.has(f.parent_id) && !inside.has(f.id)) { inside.add(f.id); grew = true; }
    }
  }
  const files = state.library.files.filter((f) => inside.has(f.folder_id)).length;
  const question = files
    ? `Delete “${folder.name}” and the ${files === 1 ? "file" : `${files} files`} in it, from every device?`
    : `Delete the folder “${folder.name}”?`;
  if (!confirm(question)) return;
  await attempt(async () => {
    await api("DELETE", `/api/folders/${encodeURIComponent(folder.id)}?recursive=true`);
    state.folder = folder.parent_id;
    toast(`Deleted ${folder.name}`);
    await refresh();
  });
}

// ---------- choosing ----------

/** Ask the user to pick one option. Resolves to its value, or null. */
function choose(title, options, current) {
  return new Promise((resolve) => {
    const dialog = $("chooser");
    $("chooser-title").textContent = title;
    const box = $("chooser-options");
    box.replaceChildren(...options.map((o, i) =>
      el("label", { className: "target" },
        el("input", { type: "radio", name: "choice", value: o.value, required: true, disabled: !!o.disabled, checked: o.value === current, id: `choice-${i}` }),
        o.label,
        o.detail && el("span", { className: "sub" }, o.detail)),
    ));
    let chosen = null;
    $("chooser-form").onsubmit = (event) => {
      event.preventDefault();
      const picked = box.querySelector("input:checked");
      chosen = picked ? picked.value : null;
      dialog.close();
    };
    dialog.onclose = () => resolve(chosen);
    dialog.showModal();
  });
}

// ---------- uploading ----------

function openUploader() {
  $("upload-form").reset();
  $("upload-progress").replaceChildren();
  renderTargets();
  $("uploader").showModal();
}

function selectedBytes() {
  return [...$("upload-files").files].reduce((sum, f) => sum + f.size, 0);
}

/** The devices to store on, with their free space. The user always picks one. */
function renderTargets() {
  const need = selectedBytes();
  const box = $("upload-targets");
  const chosen = box.querySelector("input:checked")?.value;
  box.replaceChildren(...[...state.devices].sort(byName).map((d) => {
    const fits = d.free_bytes >= need;
    return el("label", { className: "target" },
      el("input", { type: "radio", name: "target", value: d.id, required: true, disabled: !d.online || !fits, checked: d.id === chosen && d.online && fits }),
      el("span", { className: `dot${d.online ? " on" : ""}` }),
      d.name,
      el("span", { className: "sub" }, d.online ? `${size(d.free_bytes)} free${fits ? "" : " (not enough)"}` : "offline"));
  }));
  const count = $("upload-files").files.length;
  $("upload-summary").textContent = count ? `${count === 1 ? "1 file" : `${count} files`}, ${size(need)}` : "";
}

/** Send one file through the gateway to the chosen device. */
function sendFile(file, target, row) {
  return new Promise((resolve, reject) => {
    const bar = el("progress", { max: 1, value: 0 });
    const note = el("div", { className: "sub" }, "Sending…");
    row.append(bar, note);
    const xhr = new XMLHttpRequest();
    const query = new URLSearchParams({ name: file.name, to: target, folder: state.folder });
    xhr.open("POST", `/files?${query}`);
    xhr.setRequestHeader("authorization", `Bearer ${state.token}`);
    xhr.upload.onprogress = (e) => {
      if (e.lengthComputable) bar.value = e.loaded / e.total;
    };
    xhr.upload.onload = () => { note.textContent = "Storing it on the device and verifying…"; };
    xhr.onload = () => {
      let data = null;
      try { data = JSON.parse(xhr.responseText); } catch { /* not JSON */ }
      if (xhr.status >= 200 && xhr.status < 300) {
        bar.value = 1;
        note.textContent = `Stored on ${data.host_device_name} and verified.`;
        resolve(data);
      } else {
        if (xhr.status === 401) forgetSignIn();
        note.textContent = (data && data.error) || `Failed (${xhr.status}).`;
        reject(new Error(note.textContent));
      }
    };
    xhr.onerror = () => {
      note.textContent = "The connection was lost.";
      reject(new Error(note.textContent));
    };
    xhr.send(file);
  });
}

async function startUpload(event) {
  event.preventDefault();
  const files = [...$("upload-files").files];
  const target = $("upload-targets").querySelector("input:checked")?.value;
  if (!files.length || !target) return;
  const submit = $("upload-form").querySelector("button[type=submit]");
  submit.disabled = true;
  const list = $("upload-progress");
  let failed = 0;
  for (const file of files) {
    const row = el("li", {}, el("div", { className: "name" }, file.name));
    list.append(row);
    try { await sendFile(file, target, row); } catch { failed++; }
  }
  submit.disabled = false;
  await attempt(refresh);
  if (failed) toast(`${failed === 1 ? "1 file" : `${failed} files`} couldn't be uploaded.`, true);
  else { toast(files.length === 1 ? "Uploaded" : `Uploaded ${files.length} files`); $("uploader").close(); }
}

// ---------- starting up ----------

async function signIn(event) {
  event.preventDefault();
  const form = event.target;
  await attempt(async () => {
    const data = await api("POST", "/api/login", { email: form.email.value.trim(), password: form.password.value });
    state.token = data.token;
    localStorage.setItem("pc.token", data.token);
    form.reset();
    $("toast").hidden = true;
    showSignedIn(true);
    await refresh();
  });
}

async function signOut() {
  await api("POST", "/api/logout").catch(() => {});
  forgetSignIn();
}

function wire() {
  $("sign-in-form").addEventListener("submit", signIn);
  $("sign-out").addEventListener("click", signOut);
  for (const tab of document.querySelectorAll(".tab")) tab.addEventListener("click", () => showView(tab.dataset.view));
  $("new-folder").addEventListener("click", newFolder);
  $("layout").addEventListener("click", () => {
    state.layout = state.layout === "grid" ? "list" : "grid";
    localStorage.setItem("pc.layout", state.layout);
    renderFiles();
  });
  $("upload").addEventListener("click", openUploader);
  $("upload-files").addEventListener("change", renderTargets);
  $("upload-form").addEventListener("submit", startUpload);
  $("viewer-rename").addEventListener("click", renameFile);
  $("viewer-move").addEventListener("click", moveFile);
  $("viewer-relocate").addEventListener("click", relocateFile);
  $("viewer-delete").addEventListener("click", deleteFile);
  $("viewer").addEventListener("close", closeViewer);
  $("add-device").addEventListener("click", openInvite);
  $("invite-copy").addEventListener("click", copyInvite);
  // Once closed, the invitation isn't left on screen.
  $("invite").addEventListener("close", () => {
    $("invite-qr").removeAttribute("src");
    $("invite-link").value = "";
    if (inviteUrl) URL.revokeObjectURL(inviteUrl);
    inviteUrl = null;
    // A device that just joined shows up.
    refresh().catch(() => {});
  });
  for (const button of document.querySelectorAll("[data-close]")) {
    button.addEventListener("click", () => button.closest("dialog").close());
  }
  // Keep up with changes made on other devices.
  setInterval(() => {
    if (state.token && document.visibilityState === "visible") refresh().catch(() => {});
  }, 15000);
  document.addEventListener("visibilitychange", () => {
    if (state.token && document.visibilityState === "visible") refresh().catch(() => {});
  });
}

wire();
if (state.token) {
  showSignedIn(true);
  attempt(refresh);
} else {
  showSignedIn(false);
}
