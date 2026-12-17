//! PocketCloud for desktops (the app itself is in the library: see `lib.rs`).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    pocketcloud_tauri::run()
}
