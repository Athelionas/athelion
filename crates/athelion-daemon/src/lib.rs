//! The Athelion daemon: persistent torrent management behind an
//! authenticated HTTP API.

// redb's error type is large, and it only travels on cold paths.
#![allow(clippy::result_large_err)]

pub mod admin;
pub mod api;
pub mod auth;
pub mod config;
pub mod creation;
pub mod db;
pub mod log;
pub mod manager;
pub mod tls;
pub mod watch;
#[cfg(feature = "webui")]
mod webui;
