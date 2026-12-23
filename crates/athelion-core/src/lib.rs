//! Athelion core: a BitTorrent protocol engine in Rust, without a line of
//! `unsafe` code of its own.
//!
//! The crate is the whole client side of the protocol: torrent files and
//! magnet links, trackers over HTTP and UDP, the DHT, peer connections over
//! TCP and uTP with protocol encryption, peer exchange, web seeds, piece
//! selection, verification and storage, for BitTorrent v1 and v2. It has no
//! user interface and keeps no state of its own on disk beside the data:
//! the program that uses it decides where resume data and settings live.
//! The `athelion` command and the `athelion-daemon` service are two such
//! programs.
//!
//! Everything read from the network or from a `.torrent` file is treated as
//! untrusted input and validated before use.
//!
//! # Where to start
//!
//! - [`session::Session`] owns the listening port, the DHT and the limits
//!   shared by all torrents. [`session::Settings`] says what it may do.
//! - [`session::Session::add`] and [`session::Session::add_magnet`] start a
//!   torrent and return a [`torrent::Torrent`], the handle to watch and
//!   steer it: progress, peers, trackers, files, limits, stop.
//! - [`metainfo::Metainfo`] reads a `.torrent` file, [`magnet::Magnet`] a
//!   magnet link, and [`create::create`] makes a torrent file of data.
//! - [`bencode`], [`wire`], [`tracker`] and [`dht`] are the protocol's
//!   parts, usable on their own.
//!
//! The crate needs a Tokio runtime with its timers and network driver.
//! It is written for Unix systems: files are placed and opened relative
//! to directory handles, without following symbolic links.
//!
//! ```no_run
//! use athelion_core::metainfo::Metainfo;
//! use athelion_core::session::{Session, Settings};
//! use athelion_core::torrent::Options;
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let meta = Metainfo::from_bytes(&std::fs::read("mock.torrent")?)?;
//! let session = Session::bind("0.0.0.0:6881".parse()?, Settings::default()).await?;
//! let mut torrent = session.add(meta, Options::new("downloads"))?;
//! torrent.wait_complete().await?;
//! torrent.stop().await;
//! # Ok(())
//! # }
//! ```
//!
//! # What a session contacts
//!
//! With the default [`session::Settings`] a session contacts only the
//! trackers, web seeds and peers of its torrents, and tells them which
//! torrents it has. The DHT, local discovery, port mapping and peers over
//! WebRTC are off until the settings turn them on. The DHT joins through the hosts its
//! [`dht::Config`] names; those of [`dht::Config::public_bootstrap`] are
//! run by third parties and learn this host's address. Trackers on private and loopback
//! addresses are refused unless [`tracker::Policy`] allows them, so that a
//! torrent file cannot make the host call services on its own network.
//!
//! # Features
//!
//! `webrtc` (on by default): peers over WebRTC data channels, which
//! WebSocket trackers introduce, as browsers and other WebTorrent clients
//! speak; see [`session::Settings::webrtc`]. It brings in a WebRTC
//! implementation with many crates of its own. Without it the setting
//! does nothing and such trackers are left alone.

#![warn(missing_docs)]

pub mod bencode;
pub mod bitfield;
pub mod create;
pub mod dht;
mod ext;
mod limiter;
pub use info_hash::{InfoHash, InfoHashes};
mod info_hash;
mod lsd;
pub mod magnet;
mod metadata;
pub mod metainfo;
mod mse;
mod natpmp;
pub mod resume;
pub mod session;
pub mod storage;
pub mod torrent;
pub mod tracker;
mod upnp;
mod utp;
#[cfg(feature = "webrtc")]
mod webrtc;
pub mod wire;
