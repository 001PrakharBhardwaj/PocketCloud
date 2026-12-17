//! PocketCloud device app.
//!
//! Every device is a peer: it can browse the unified library, upload to any
//! device, download from any device, and run a storage node that stores files
//! for the cloud and serves them to the user's other devices.

pub mod api;
pub mod commands;
pub mod config;
pub mod copies;
pub mod gateway;
pub mod node;
pub mod preview;
pub mod qr;
pub mod transport;
