//! Downloading and seeding a single torrent.
//!
//! One actor task owns all torrent state. Each peer connection runs in its
//! own task and exchanges messages with the actor over channels, so no state
//! is shared behind locks.

mod actor;
mod announce;
mod peer;
mod webseed;
#[cfg(feature = "webrtc")]
mod webtorrent;
#[cfg(feature = "webrtc")]
pub(crate) use webtorrent::for_link as signal_for_link;

pub(crate) use actor::*;
use announce::*;
use peer::*;
use webseed::*;

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use rand::seq::SliceRandom;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::{Notify, OwnedSemaphorePermit, mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet, spawn_blocking};
use tokio::time::timeout;
use tracing::{debug, warn};

use crate::InfoHash;
use crate::bitfield::Bitfield;
use crate::dht::Dht;
use crate::ext::{self, Holepunch, MetadataMessage};
use crate::limiter::{RateGroup, RateLimiter};
use crate::lsd::Lsd;
use crate::magnet::Magnet;
use crate::metadata;
use crate::metainfo::Metainfo;
use crate::mse::{self, Link};
use crate::resume::{self, Stamp};
use crate::session::{Inner as SessionInner, Network};
use crate::storage::{Presence, Storage};
use crate::tracker::{self, AnnounceRequest};
use crate::wire::{self, BLOCK_SIZE, Block, HANDSHAKE_LEN, Handshake, Message, PeerError, RESERVED};

const MAX_PEERS: usize = 50;
/// Connections a torrent gives up per tick for torrents that wait for one.
const YIELD_AT_ONCE: usize = 4;
/// Outgoing connections stop here, leaving room for incoming peers.
const MAX_OUTGOING: usize = 40;
/// Connections a torrent that wants nothing more opens itself: fewer,
/// since those who want it also come by themselves.
const MAX_OUTGOING_SEEDING: usize = 20;
/// Addresses remembered as those of peers that have everything, which a
/// complete torrent does not dial again.
const MAX_KNOWN_FULL: usize = 4096;
/// Outstanding block requests per peer: at least this many, and as many
/// as the peer delivers in `PIPELINE_SECONDS`, up to `MAX_PIPELINE` or
/// what the peer says it keeps waiting. A fixed few would hold back a
/// peer that answers its whole queue at intervals and not block by block.
const PIPELINE: usize = 16;
const MAX_PIPELINE: usize = 500;
const PIPELINE_SECONDS: f64 = 2.0;
/// Requests a peer keeps waiting when it does not say (libtorrent's).
const DEFAULT_REQQ: usize = 250;
/// Blocks requested from a peer although another peer was already asked,
/// once every missing piece is in progress (endgame mode).
const ENDGAME_PIPELINE: usize = 4;
/// Tracker tiers announced to at the same time.
const MAX_TIERS: usize = 16;
/// Threads that hash while a torrent's data is checked.
const CHECK_HASHERS: usize = 4;
/// Peers unchoked for their transfer rate; one more is unchoked optimistically.
const UPLOAD_SLOTS: usize = 3;
/// Largest block a peer may request from us.
const MAX_REQUEST_LENGTH: u32 = 128 * 1024;
/// Commands queued towards one peer. Requests beyond this are ignored, which
/// bounds the work a single peer can queue up.
const COMMAND_QUEUE: usize = 600;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(150);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(90);
/// A peer that owes us blocks and sends none for this long is dropped.
const SNUB_TIMEOUT: Duration = Duration::from_secs(60);
/// Failed pieces remembered until they arrive intact.
const MAX_SUSPECT_PIECES: usize = 64;
/// Cancelled requests remembered per peer until their turn in the queue.
const MAX_CANCELLED: usize = 512;
/// How long the order of pieces to start is kept, at least.
const PLAN_AGE: Duration = Duration::from_millis(500);
/// How often a torrent is announced on the local network.
const LSD_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// An address heard on the local network is not tried again sooner.
const LOCAL_RETRY: Duration = Duration::from_secs(60);
const MAX_LOCAL_TRIED: usize = 64;
/// A tracker is asked for the size of the swarm at most this often.
const SCRAPE_INTERVAL: Duration = Duration::from_secs(15 * 60);
const SCRAPE_TIMEOUT: Duration = Duration::from_secs(20);
/// Rejections in a row, with no data in between, after which a peer is dropped.
const MAX_REJECTS: u32 = 256;
/// With fewer peers than this and none left to try, the trackers are asked
/// again ahead of schedule, at most once per `EARLY_ANNOUNCE_INTERVAL`.
const FEW_PEERS: usize = 5;
const EARLY_ANNOUNCE_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// How often the progress of a check is reported, in pieces.
const CHECK_REPORT_EVERY: u32 = 8;
const TICK: Duration = Duration::from_secs(10);
const MIN_ANNOUNCE_INTERVAL: Duration = Duration::from_secs(60);
const MAX_ANNOUNCE_INTERVAL: Duration = Duration::from_secs(1800);
const STOP_ANNOUNCE_TIMEOUT: Duration = Duration::from_secs(5);
/// Peer addresses waiting for a connection attempt. Addresses come from
/// untrusted sources, so the queue is bounded.
const MAX_CANDIDATES: usize = 1000;
const PEX_INTERVAL: Duration = Duration::from_secs(60);
/// A peer sending peer exchange messages faster than this is ignored.
const PEX_MIN_INTERVAL: Duration = Duration::from_secs(30);
/// Hole punching messages taken from one peer in a minute; more are ignored.
const HOLEPUNCH_PER_MINUTE: u32 = 12;
/// Pieces a peer may fetch while choked (BEP 6), so that one that has
/// nothing yet gets something to trade with.
const ALLOWED_FAST: usize = 10;
/// Pieces a peer says we may fetch while it chokes us that are kept.
const MAX_ALLOWED_FAST: usize = 64;
/// Requests for piece hashes (BEP 52) served to one peer in a minute;
/// each costs hashing in proportion to the file. More are turned down.
const HASH_REQUESTS_PER_MINUTE: u32 = 600;
/// What a request for the hashes of a piece's blocks counts as among
/// those: they are not kept, so the piece is read and hashed for it.
const BLOCK_HASHES_COST: u32 = 20;
/// How long a peer disconnected on request is kept away from the
/// torrent, and how many such addresses are remembered.
const TURNED_AWAY_FOR: Duration = Duration::from_secs(600);
const MAX_TURNED_AWAY: usize = 256;
/// Failed pieces kept whole at one time while a peer is asked which of
/// their blocks were wrong (BitTorrent v2), and how long it has to answer.
const MAX_HELD_PIECES: usize = 4;
const HELD_PATIENCE: Duration = Duration::from_secs(20);
/// How long the answer to a rendezvous request is waited for.
const RENDEZVOUS_PATIENCE: Duration = Duration::from_secs(30);
/// How long a peer that asked for a rendezvous with us is given to
/// connect before we try it from our side: its three requests take seven
/// seconds.
const RENDEZVOUS_RETURN: Duration = Duration::from_secs(8);
const DHT_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// After this many failed announces in a row a tracker is moved a tier later.
const DEMOTE_AFTER: u32 = 3;
/// After this many answers in a row a tracker that was moved goes back.
const PROMOTE_AFTER: u32 = 3;
const DHT_RETRY_INTERVAL: Duration = Duration::from_secs(2 * 60);

/// When a file of a torrent is downloaded, if at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Priority {
    /// Not downloaded.
    Skip,
    /// After the others.
    Low,
    /// As the others.
    #[default]
    Normal,
    /// Before the others.
    High,
}

/// The files to leave out, those to fetch first and those to fetch last.
fn by_priority(priorities: &[(usize, Priority)]) -> (Vec<usize>, Vec<usize>, Vec<usize>) {
    let last: HashMap<usize, Priority> = priorities.iter().copied().collect();
    let of = |wanted: Priority| {
        let mut files: Vec<usize> = last.iter().filter(|(_, priority)| **priority == wanted).map(|(file, _)| *file).collect();
        files.sort_unstable();
        files
    };
    (of(Priority::Skip), of(Priority::High), of(Priority::Low))
}

/// What a torrent is started with.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Options {
    /// The directory the torrent's files are stored below.
    pub download_dir: PathBuf,
    /// Peers to try in addition to those returned by trackers.
    pub peers: Vec<SocketAddr>,
    /// Resume data from [`Torrent::resume_data`] of an earlier run. If the
    /// files on disk still have their expected sizes it is trusted and the
    /// full hash check is skipped.
    pub resume: Option<Vec<u8>>,
    /// The files that are not downloaded as the others are, by their
    /// indices: left out, or fetched before or after the rest. A file
    /// that is not named is [`Priority::Normal`]. See
    /// [`Torrent::set_file_priorities`].
    pub file_priorities: Vec<(usize, Priority)>,
    /// Tracker tiers to use in place of those in the metainfo.
    pub trackers: Option<Vec<Vec<String>>>,
    /// The tiers as they were before the torrent moved trackers that kept
    /// failing, if `trackers` has some of them moved: where those go
    /// back to when they work again. Without it `trackers` is taken to
    /// be where every tracker belongs.
    pub tracker_home: Option<Vec<Vec<String>>>,
    /// The trackers that `trackers` has away from where `tracker_home`
    /// has them.
    pub demoted_trackers: Vec<String>,
    /// Web seeds to use in place of those in the metainfo.
    pub web_seeds: Option<Vec<String>>,
    /// Download pieces in order instead of rarest first. See
    /// [`Torrent::set_sequential`].
    pub sequential: bool,
    /// Download the first and the last piece of every file before the
    /// rest. See [`Torrent::set_edges_first`].
    pub edges_first: bool,
    /// Limits in bytes per second for this torrent, within those of the
    /// session; zero means unlimited. See [`Torrent::set_rate_limits`].
    pub limit_down: u64,
    /// The upload limit; see `limit_down`.
    pub limit_up: u64,
    /// Limits shared with the other torrents that are given the same
    /// group. See [`Torrent::set_rate_group`].
    pub group: Option<RateGroup>,
    /// For a magnet link: fetch the metadata and nothing more. The torrent
    /// then stays in [`State::Metadata`] with [`Torrent::torrent_file`]
    /// set and its sizes known, creates no file and asks for no data,
    /// until it is stopped. Without effect for a torrent file.
    pub metadata_only: bool,
}

impl Options {
    /// The options of a torrent whose files are stored below
    /// `download_dir`; everything else is as a torrent is by default.
    pub fn new(download_dir: impl Into<PathBuf>) -> Self {
        Options {
            download_dir: download_dir.into(),
            peers: Vec::new(),
            resume: None,
            file_priorities: Vec::new(),
            trackers: None,
            tracker_home: None,
            demoted_trackers: Vec::new(),
            web_seeds: None,
            sequential: false,
            edges_first: false,
            limit_down: 0,
            limit_up: 0,
            group: None,
            metadata_only: false,
        }
    }
}

/// What can be changed about a torrent at any time, including while it is
/// being checked.
struct Tuning {
    down: RateLimiter,
    up: RateLimiter,
    group: Mutex<Option<RateGroup>>,
    sequential: AtomicBool,
    edges_first: AtomicBool,
    /// The trackers the torrent moved between tiers, until asked for.
    moves: Mutex<Vec<TrackerMove>>,
}

impl Tuning {
    /// The group the torrent shares limits with at the moment.
    fn group(&self) -> Option<RateGroup> {
        self.group.lock().expect("rate group lock").clone()
    }
}

/// A tracker that a torrent moved between tiers, as
/// [`Torrent::take_tracker_moves`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TrackerMove {
    /// A tier later, having kept failing.
    Demoted(String),
    /// Back to the tier it came from, working again.
    Promoted(String),
}

/// How a tracker's last announce went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TrackerState {
    /// Not contacted: either not yet, or an earlier tracker of the tier answers.
    Idle,
    /// An announce is under way.
    Announcing,
    /// The last announce succeeded.
    Working,
    /// The last announce failed; see [`TrackerInfo::error`].
    Failed,
}

/// A tracker and how its last announce went, as reported by
/// [`Torrent::trackers`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackerInfo {
    /// The tracker's announce URL.
    pub url: String,
    /// The index of the tracker's tier, from zero.
    pub tier: usize,
    /// How its last announce went.
    pub state: TrackerState,
    /// Why the last announce failed.
    pub error: Option<String>,
    /// Peers returned by the last successful announce.
    pub peers: Option<u32>,
    /// Peers with the whole torrent, as the tracker counts them, if it says.
    pub seeders: Option<u32>,
    /// Peers without the whole torrent, as the tracker counts them, if it says.
    pub leechers: Option<u32>,
    /// How many downloads the tracker saw complete, from its last scrape.
    pub completed: Option<u32>,
    /// When the tracker was last announced to.
    pub last_announce: Option<SystemTime>,
    /// When it is announced to next.
    pub next_announce: Option<SystemTime>,
}

impl TrackerInfo {
    fn new(url: &str, tier: usize) -> Self {
        TrackerInfo {
            url: url.to_owned(),
            tier,
            state: TrackerState::Idle,
            error: None,
            peers: None,
            seeders: None,
            leechers: None,
            completed: None,
            last_announce: None,
            next_announce: None,
        }
    }
}

/// A connected peer, as reported by [`Torrent::peers`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PeerInfo {
    /// The peer's address.
    pub addr: SocketAddr,
    /// The client software, as far as the peer reveals it.
    pub client: String,
    /// Whether we connected to the peer rather than the peer to us.
    pub outgoing: bool,
    /// Whether the connection is obfuscated with RC4.
    pub encrypted: bool,
    /// Whether the connection runs over uTP rather than TCP.
    pub utp: bool,
    /// Whether the connection is a WebRTC data channel: the address is
    /// then the one its datagrams go to, and nothing listens there.
    pub webrtc: bool,
    /// Pieces the peer has.
    pub pieces: u32,
    /// Payload bytes received from and sent to the peer on this connection.
    pub downloaded: u64,
    /// Payload bytes sent to the peer on this connection.
    pub uploaded: u64,
    /// Whether the peer chokes us, that is, serves none of our requests.
    pub choking_us: bool,
    /// Whether we are interested in pieces the peer has.
    pub interested: bool,
    /// Whether we choke the peer.
    pub choking_them: bool,
    /// Whether the peer is interested in pieces we have.
    pub peer_interested: bool,
    /// For a torrent with both kinds of hashes: whether the peer knows it
    /// by the info-hash that is not the torrent's identity here, and so
    /// belongs to its other swarm.
    pub other_swarm: bool,
}

/// The pieces needed for every file except the `unwanted` ones. A piece
/// shared with a wanted file is needed even if its other file is not.
pub fn wanted_pieces(meta: &Metainfo, unwanted: &[usize]) -> Bitfield {
    file_pieces(meta, |index| !unwanted.contains(&index))
}

/// The pieces that hold data of the files `chosen` accepts.
/// The order in which pieces are started, by what they belong to.
const RANK_EDGE: u8 = 0;
const RANK_HIGH: u8 = 1;
const RANK_NORMAL: u8 = 2;
const RANK_LOW: u8 = 3;

fn file_pieces(meta: &Metainfo, chosen: impl Fn(usize) -> bool) -> Bitfield {
    let mut wanted = Bitfield::new(meta.pieces.len() as u32);
    let piece_length = u64::from(meta.piece_length);
    for (index, file) in meta.files.iter().enumerate() {
        if file.length > 0 && !file.padding && chosen(index) {
            let last = (file.offset + file.length - 1) / piece_length;
            (file.offset / piece_length..=last).for_each(|piece| wanted.set(piece as u32));
        }
    }
    wanted
}

/// What a torrent is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum State {
    /// Fetching the metadata of a torrent added by magnet link.
    Metadata,
    /// Checking the data on disk against the piece hashes.
    Checking,
    /// Pieces of the files selected for download are still missing.
    Downloading,
    /// Everything selected for download is there and verified; the torrent only uploads.
    Seeding,
    /// The torrent failed and is no longer active; see [`Progress::error`].
    Error,
}

/// A snapshot of a torrent's state and counters, as published through [`Torrent::progress`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Progress {
    /// What the torrent is doing.
    pub state: State,
    /// Set when `state` is `Error`.
    pub error: Option<String>,
    /// Pieces that are downloaded and verified.
    pub pieces_done: u32,
    /// Pieces in the torrent; zero until the metadata of a magnet link is known.
    pub pieces_total: u32,
    /// Pieces examined so far while the state is `Checking`.
    pub checked: u32,
    /// Bytes in verified pieces.
    pub bytes_done: u64,
    /// Bytes in the whole torrent.
    pub bytes_total: u64,
    /// Bytes in the pieces of the files selected for download, and how
    /// many of those are still missing.
    pub bytes_wanted: u64,
    /// Bytes of `bytes_wanted` that are still missing.
    pub bytes_left: u64,
    /// Payload bytes received from peers since the torrent was started.
    pub downloaded: u64,
    /// Bytes uploaded to peers since the torrent was started.
    pub uploaded: u64,
    /// Peers connected at the moment.
    pub peers: usize,
}

impl Progress {
    /// Of a torrent in `state` of which nothing else is known yet.
    pub fn new(state: State) -> Self {
        Progress {
            state,
            error: None,
            pieces_done: 0,
            pieces_total: 0,
            checked: 0,
            bytes_done: 0,
            bytes_total: 0,
            bytes_wanted: 0,
            bytes_left: 0,
            downloaded: 0,
            uploaded: 0,
            peers: 0,
        }
    }
}

/// Why a torrent could not be added or did not complete.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The session already has a torrent with this info-hash.
    #[error("this torrent is already in the session")]
    Duplicate,
    /// The torrent failed, for the reason given; see [`State::Error`].
    #[error("torrent failed: {0}")]
    Failed(String),
    /// The torrent was stopped or dropped before it completed.
    #[error("torrent was stopped or dropped before it completed")]
    Stopped,
}

/// A running torrent. Dropping it stops all activity immediately; use
/// [`Torrent::stop`] to also tell the tracker.
pub struct Torrent {
    info_hash: [u8; 20],
    session: Arc<SessionInner>,
    progress: watch::Receiver<Progress>,
    resume: Arc<Mutex<Option<Vec<u8>>>>,
    file: Arc<Mutex<Option<Vec<u8>>>>,
    tuning: Arc<Tuning>,
    events: mpsc::Sender<Event>,
    /// What the caller tells the torrent to do, passed on in order by a
    /// task of its own, so that nothing is lost while the torrent is busy.
    commands: mpsc::UnboundedSender<Event>,
    meta: Arc<Mutex<Option<Arc<Metainfo>>>>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

pub(crate) enum Source {
    Metainfo(Box<Metainfo>),
    Magnet(Box<Magnet>),
}

impl Torrent {
    pub(crate) fn spawn(
        info_hash: [u8; 20],
        source: Source,
        mut options: Options,
        session: Arc<SessionInner>,
        events: mpsc::Sender<Event>,
        inbox: mpsc::Receiver<Event>,
    ) -> Self {
        let (pieces_total, bytes_total) = match &source {
            Source::Metainfo(meta) => (meta.pieces.len() as u32, meta.total_length),
            Source::Magnet(_) => (0, 0),
        };
        let (progress_tx, progress) = watch::channel(Progress {
            state: if pieces_total == 0 { State::Metadata } else { State::Checking },
            error: None,
            pieces_done: 0,
            pieces_total,
            checked: 0,
            bytes_done: 0,
            bytes_total,
            bytes_wanted: bytes_total,
            bytes_left: bytes_total,
            downloaded: 0,
            uploaded: 0,
            peers: 0,
        });
        let (stop, mut stopped) = oneshot::channel();
        let resume = Arc::new(Mutex::new(None));
        let file = Arc::new(Mutex::new(None));
        let known = Arc::new(Mutex::new(None));
        let (commands, mut told) = mpsc::unbounded_channel();
        {
            let events = events.clone();
            tokio::spawn(async move {
                while let Some(event) = told.recv().await {
                    if events.send(event).await.is_err() {
                        break;
                    }
                }
            });
        }
        let handle_events = events.clone();
        let tuning = Arc::new(Tuning {
            down: RateLimiter::new(options.limit_down),
            up: RateLimiter::new(options.limit_up),
            group: Mutex::new(options.group.clone()),
            sequential: AtomicBool::new(options.sequential),
            edges_first: AtomicBool::new(options.edges_first),
            moves: Mutex::default(),
        });
        let task = {
            let (session, resume, file, tuning, known) = (session.clone(), resume.clone(), file.clone(), tuning.clone(), known.clone());
            tokio::spawn(async move {
                let mut inbox = inbox;
                let mut adopted = None;
                let meta = match source {
                    Source::Metainfo(meta) => Ok(*meta),
                    Source::Magnet(magnet) => {
                        let fetched = tokio::select! {
                            fetched = metadata::fetch(&magnet, &options.peers, &session, &events, &mut inbox, &progress_tx) => fetched,
                            _ = &mut stopped => return,
                        };
                        let (mut fetched, peers) = fetched;
                        adopted = fetched.kept.take();
                        let bytes = Metainfo::torrent_file(&fetched.info, &magnet.trackers, &magnet.web_seeds, fetched.piece_layers.as_deref());
                        let parsed = Metainfo::from_bytes_known_as(&bytes, &magnet.info_hash).map_err(std::io::Error::other);
                        if let Ok(meta) = &parsed {
                            *file.lock().expect("file lock") = Some(bytes);
                            options.peers.extend(peers);
                            // The link may ask for some of the files only.
                            if !options.file_priorities.iter().any(|(_, priority)| *priority == Priority::Skip) {
                                let unwanted = magnet.unwanted(meta.files.len());
                                options.file_priorities.retain(|(file, _)| !unwanted.contains(file));
                                options.file_priorities.extend(unwanted.into_iter().map(|file| (file, Priority::Skip)));
                            }
                            if options.metadata_only {
                                // The peers that gave it are let go with it.
                                progress_tx.send_modify(|p| {
                                    p.pieces_total = meta.pieces.len() as u32;
                                    p.bytes_total = meta.total_length;
                                    (p.bytes_wanted, p.bytes_left, p.peers) = (meta.total_length, meta.total_length, 0);
                                });
                                drop(adopted.take());
                                let _ = (&mut stopped).await;
                                return;
                            }
                        }
                        parsed
                    }
                };
                let result = match meta {
                    Ok(mut meta) => {
                        if let Some(seeds) = options.web_seeds.take() {
                            meta.web_seeds = seeds;
                        }
                        progress_tx.send_modify(|p| {
                            p.state = State::Checking;
                            p.pieces_total = meta.pieces.len() as u32;
                            p.bytes_total = meta.total_length;
                            (p.bytes_wanted, p.bytes_left) = (meta.total_length, meta.total_length);
                        });
                        let meta = Arc::new(meta);
                        *known.lock().expect("metainfo lock") = Some(meta.clone());
                        run(meta, options, session, events, inbox, stopped, progress_tx.clone(), resume, tuning, adopted).await
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    warn!(%error, "torrent failed");
                    progress_tx.send_modify(|p| {
                        p.state = State::Error;
                        p.error = Some(error.to_string());
                    });
                }
            })
        };
        Torrent { info_hash, session, progress, resume, file, tuning, events: handle_events, commands, meta: known, stop: Some(stop), task }
    }

    /// Tells the torrent to do something; taken in the order given.
    fn command(&self, event: Event) {
        let _ = self.commands.send(event);
    }

    /// The info-hash the torrent was added by: its primary one.
    pub fn info_hash(&self) -> InfoHash {
        self.info_hash
    }

    /// What the torrent consists of: at once for one added from a torrent
    /// file, once the metadata has been fetched and verified for a magnet
    /// link. Its [`Metainfo::hashes`] name every swarm the torrent is in.
    pub fn metainfo(&self) -> Option<Arc<Metainfo>> {
        self.meta.lock().expect("metainfo lock").clone()
    }

    /// The pieces being downloaded at the moment, lowest first. The
    /// future does not borrow the torrent.
    pub fn fetching(&self) -> impl Future<Output = Vec<u32>> + Send + 'static {
        let events = self.events.clone();
        async move {
            let (reply, answer) = oneshot::channel();
            match events.send(Event::ListFetching(reply)).await {
                Ok(()) => answer.await.unwrap_or_default(),
                Err(_) => Vec::new(),
            }
        }
    }

    /// The pieces still to be downloaded that none of the connected peers
    /// has. `None` while no peer is connected, when it would say nothing,
    /// and for a torrent with web seeds, which have every piece.
    pub fn absent(&self) -> impl Future<Output = Option<Bitfield>> + Send + 'static {
        let events = self.events.clone();
        async move {
            let (reply, answer) = oneshot::channel();
            match events.send(Event::ListAbsent(reply)).await {
                Ok(()) => answer.await.ok().flatten(),
                Err(_) => None,
            }
        }
    }

    /// The connected peers. Empty while the metadata of a magnet link is
    /// being fetched. The future does not borrow the torrent.
    pub fn peers(&self) -> impl Future<Output = Vec<PeerInfo>> + Send + 'static {
        let events = self.events.clone();
        async move {
            let (reply, answer) = oneshot::channel();
            match events.send(Event::ListPeers(reply)).await {
                Ok(()) => answer.await.unwrap_or_default(),
                Err(_) => Vec::new(),
            }
        }
    }

    /// Chooses which files to download and in what order: the files
    /// named, by their indices, are left out or fetched before or after
    /// the rest, and every file that is not named is
    /// [`Priority::Normal`]. Takes effect at once; data already
    /// downloaded is kept. Of a file named twice the last counts.
    pub fn set_file_priorities(&self, priorities: &[(usize, Priority)]) {
        let (unwanted, high, low) = by_priority(priorities);
        self.command(Event::SetFiles { unwanted, high, low });
    }

    /// The web seeds and how each is doing. Empty while the torrent is
    /// being checked or its metadata fetched.
    pub fn web_seeds(&self) -> impl Future<Output = Vec<WebSeedInfo>> + Send + 'static {
        let events = self.events.clone();
        async move {
            let (reply, answer) = oneshot::channel();
            match events.send(Event::ListWebSeeds(reply)).await {
                Ok(()) => answer.await.unwrap_or_default(),
                Err(_) => Vec::new(),
            }
        }
    }

    /// The trackers in use and how their last announces went. Empty while
    /// the torrent is being checked or its metadata fetched.
    pub fn trackers(&self) -> impl Future<Output = Vec<TrackerInfo>> + Send + 'static {
        let events = self.events.clone();
        async move {
            let (reply, answer) = oneshot::channel();
            match events.send(Event::ListTrackers(reply)).await {
                Ok(()) => answer.await.unwrap_or_default(),
                Err(_) => Vec::new(),
            }
        }
    }

    /// The trackers the torrent has moved between tiers since this was
    /// last asked, in the order it did so: one that failed three times
    /// in a row a tier later, as [`tracker::demote`] does, and
    /// one of those that works again back to its tier, as
    /// [`tracker::promote`] does (see
    /// [`Settings::failing_trackers`](crate::session::Settings::failing_trackers)).
    /// Whoever keeps the tiers for a later start applies the same to
    /// what it keeps, and gives it back in [`Options::trackers`],
    /// [`Options::tracker_home`] and [`Options::demoted_trackers`].
    pub fn take_tracker_moves(&self) -> Vec<TrackerMove> {
        std::mem::take(&mut *self.tuning.moves.lock().expect("moves lock"))
    }

    /// Moves a tracker one tier later, as the torrent does by itself to
    /// one that keeps failing; the move is then among those that
    /// [`take_tracker_moves`](Torrent::take_tracker_moves) returns.
    pub fn demote_tracker(&self, url: &str) {
        self.command(Event::Demote(url.to_owned()));
    }

    /// Moves a tracker that was moved later back to its tier, as the
    /// torrent does by itself to one that works again.
    pub fn promote_tracker(&self, url: &str) {
        self.command(Event::Promote(url.to_owned()));
    }

    /// Replaces the tracker tiers. A tracker belongs where these have
    /// it; one that the torrent had moved for failing may still go back
    /// if these leave it alone, as [`tracker::rearrange`]
    /// says. Tiers that stay the same keep running;
    /// removed trackers are not told that the torrent stopped.
    pub fn set_trackers(&self, tiers: Vec<Vec<String>>) {
        self.command(Event::SetTrackers(tiers));
    }

    /// Changes the limits on payload data for this torrent, in bytes per
    /// second; zero means unlimited. The limits of the session apply as well.
    pub fn set_rate_limits(&self, down: u64, up: u64) {
        self.tuning.down.set(down);
        self.tuning.up.set(up);
    }

    /// Puts the torrent in a group of torrents that share rate limits, or
    /// with `None` takes it out of the one it is in. The group's limits
    /// hold besides the torrent's own and the session's.
    pub fn set_rate_group(&self, group: Option<RateGroup>) {
        *self.tuning.group.lock().expect("rate group lock") = group;
    }

    /// Whether to download pieces in order, for use while the download is
    /// still running. Pieces of high-priority files still come first. Takes
    /// effect with the next piece that is started.
    pub fn set_sequential(&self, sequential: bool) {
        self.tuning.sequential.store(sequential, Ordering::Relaxed);
    }

    /// Whether to download the first and the last piece of every selected
    /// file before the rest, so that a player can tell what a file is and
    /// show a part of it early. Those pieces come before everything else,
    /// high-priority files and a download in order included; only the
    /// pieces that a choking peer allows are still taken as they come,
    /// unless the download is in order. Takes effect with the next piece
    /// that is started.
    pub fn set_edges_first(&self, edges_first: bool) {
        self.tuning.edges_first.store(edges_first, Ordering::Relaxed);
    }

    /// Closes the connection to a peer. The peer is not banned: it may
    /// connect again, or be found again through a tracker or the DHT.
    pub fn disconnect(&self, addr: SocketAddr) {
        self.command(Event::Disconnect(addr));
    }

    /// Calls on peers at the addresses given, before those found
    /// otherwise, also for a private torrent and also one that was
    /// disconnected on request a moment ago. The session's policy on
    /// addresses and its bans hold for them as for any peer. While the
    /// torrent is still being checked they wait for the end of that.
    pub fn add_peers(&self, peers: Vec<SocketAddr>) {
        self.command(Event::Named(peers));
    }

    /// Announces to the trackers now, unless that happened within the last minute.
    pub fn reannounce(&self) {
        self.command(Event::Reannounce);
    }

    /// For a torrent added by magnet link: the contents of its `.torrent`
    /// file, once the metadata has been fetched and verified.
    pub fn torrent_file(&self) -> Option<Vec<u8>> {
        self.file.lock().expect("file lock").clone()
    }

    /// A receiver that always holds the latest [`Progress`] and tells when it changes.
    pub fn progress(&self) -> watch::Receiver<Progress> {
        self.progress.clone()
    }

    /// The verified pieces in a form that can be passed as
    /// [`Options::resume`] later. `None` while existing data is being checked.
    pub fn resume_data(&self) -> Option<Vec<u8>> {
        self.resume.lock().expect("resume lock").clone()
    }

    /// Waits until every piece of the files selected is downloaded and
    /// verified. The torrent keeps seeding afterwards. An error is returned
    /// when the torrent stops first, by a call, a failure or its end.
    pub async fn wait_complete(&self) -> Result<(), Error> {
        let done = |p: &Progress| matches!(p.state, State::Seeding | State::Error);
        match self.progress.clone().wait_for(done).await {
            Ok(progress) => match &progress.error {
                Some(error) => Err(Error::Failed(error.clone())),
                None => Ok(()),
            },
            Err(_) => Err(Error::Stopped),
        }
    }

    /// Stops the torrent gracefully, announcing the stop to the tracker.
    /// Returns the final resume data, which records what the files look
    /// like now; `None` if the torrent never got past checking its data.
    pub async fn stop(mut self) -> Option<Vec<u8>> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = (&mut self.task).await;
        self.resume.lock().expect("resume lock").clone()
    }
}

impl Drop for Torrent {
    fn drop(&mut self) {
        self.session.unregister(&self.info_hash);
        self.task.abort();
    }
}

impl Shared {
    /// Whether rendezvous are arranged and asked for (BEP 55). They need
    /// uTP, and they tell peers about each other, which a private
    /// torrent leaves to its tracker.
    fn holepunch(&self) -> bool {
        !self.private && self.session.utp.is_some()
    }

    /// The info-hash a peer knows the torrent by: the other one for a
    /// peer of the swarm of a torrent's BitTorrent v2 reading.
    fn hash(&self, other: bool) -> [u8; 20] {
        self.other.filter(|_| other).unwrap_or(self.info_hash)
    }
}

/// Data shared with peer and tracker tasks.
struct Shared {
    info_hash: [u8; 20],
    /// The info-hash of the torrent's BitTorrent v2 reading, if it has
    /// both kinds of hashes and is read the older way: a second swarm,
    /// which is announced to and accepted from as well.
    other: Option<[u8; 20]>,
    /// The raw `info` dictionary, served to peers that ask for it.
    info: Arc<[u8]>,
    private: bool,
    piece_length: u32,
    max_message: usize,
    storage: Storage,
    session: Arc<SessionInner>,
    tuning: Arc<Tuning>,
    /// Bytes still to download, as reported to trackers.
    left: AtomicU64,
    downloaded: AtomicU64,
    uploaded: AtomicU64,
    /// Wakes the announce tasks for an early announce.
    reannounce: Arc<Notify>,
}

pub(crate) enum Event {
    Peers(Vec<SocketAddr>),
    /// Peers that announced themselves on the local network, where the
    /// restriction to public addresses does not apply.
    LocalPeers(Vec<SocketAddr>),
    /// Peers found under the torrent's other info-hash, and whether on
    /// the local network.
    OtherPeers(Vec<SocketAddr>, bool),
    Incoming {
        addr: SocketAddr,
        link: Box<Link>,
        /// The info-hash the peer named, of those the torrent is known by.
        info_hash: [u8; 20],
        peer_id: [u8; 20],
        /// Whether the peer speaks the extension protocol, and the fast extension.
        extended: bool,
        fast: bool,
        slot: OwnedSemaphorePermit,
    },
    /// A connection that a WebSocket tracker arranged and that is open:
    /// neither side has greeted the other yet.
    #[cfg(feature = "webrtc")]
    Linked {
        addr: SocketAddr,
        link: Box<Link>,
        /// Whether the offer was ours.
        outgoing: bool,
        slot: OwnedSemaphorePermit,
    },
    /// The connection a magnet link's metadata came over, to go on with.
    Adopted(Box<metadata::Kept>),
    Connected {
        addr: SocketAddr,
        peer_id: [u8; 20],
        outgoing: bool,
        /// Whether it knows the torrent by its other info-hash.
        other: bool,
        encrypted: bool,
        utp: bool,
        webrtc: bool,
        fast: bool,
        /// Whether it was told already what we have: an adopted connection.
        greeted: bool,
        tx: mpsc::Sender<Command>,
        uploaded: Arc<AtomicU64>,
        cancelled: Cancelled,
    },
    Message {
        addr: SocketAddr,
        message: Message,
    },
    Disconnected {
        addr: SocketAddr,
    },
    /// The outcome of a hash check, with the digest of every block if the
    /// piece failed or had failed before.
    /// A BitTorrent v2 piece that failed comes back with it.
    Verified {
        index: u32,
        result: std::io::Result<Checked>,
    },
    ListPeers(oneshot::Sender<Vec<PeerInfo>>),
    ListFetching(oneshot::Sender<Vec<u32>>),
    ListAbsent(oneshot::Sender<Option<Bitfield>>),
    ListWebSeeds(oneshot::Sender<Vec<WebSeedInfo>>),
    ListTrackers(oneshot::Sender<Vec<TrackerInfo>>),
    SetFiles {
        unwanted: Vec<usize>,
        high: Vec<usize>,
        low: Vec<usize>,
    },
    SetTrackers(Vec<Vec<String>>),
    /// A tracker failed several times in a row.
    Demote(String),
    /// A tracker that was moved later answered several times in a row.
    Promote(String),
    Reannounce,
    /// Close the connection to a peer and forget its address.
    Disconnect(SocketAddr),
    /// Peers the user names, to be called on before any other.
    Named(Vec<SocketAddr>),
    /// A web seed asks which piece to fetch next.
    WebWant {
        seed: usize,
        reply: oneshot::Sender<Option<u32>>,
    },
    /// A web seed delivers a piece, or reports that it could not.
    /// With a piece, `verdict` is told whether it passed its hash check.
    WebPiece {
        seed: usize,
        index: u32,
        data: Option<Vec<u8>>,
        verdict: oneshot::Sender<bool>,
    },
    /// The address was banned for the whole session.
    Banned(Network),
    /// What the files looked like a moment ago, for the resume data.
    Stamped(Vec<Stamp>),
}

/// A web seed of a torrent and how it is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WebSeedInfo {
    /// The web seed's address.
    pub url: String,
    /// What it is doing.
    pub state: WebSeedState,
    /// Pieces it delivered that passed their check, since the torrent started.
    pub pieces: u32,
    /// Bytes received from it since the torrent started, whether or not
    /// their piece was whole and passed its check.
    pub bytes: u64,
    /// Why its last request failed, until one succeeds.
    pub error: Option<String>,
}

/// What a web seed is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WebSeedState {
    /// Listed beyond the number of web seeds a torrent uses.
    Unused,
    /// In use, with nothing asked of it at the moment.
    Idle,
    /// A request to it is under way.
    Fetching,
    /// Its last request failed; it is asked again shortly.
    Failing,
    /// It failed several times in a row and is left alone for a while.
    Resting,
    /// It delivered a piece that failed its check and is not asked again.
    Dropped,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_a_web_seed_for_a_file_by_the_name_the_torrent_gives_it() {
        let pieces = "x".repeat(20);
        let many = format!("d4:infod5:filesld6:lengthi5e4:pathl3:sub6:a fileeee4:name3:top12:piece lengthi16384e6:pieces20:{pieces}ee");
        let many = Metainfo::from_bytes(many.as_bytes()).unwrap();
        assert_eq!(web_seed_url("http://mirror.example.invalid/files", &many, 0), "http://mirror.example.invalid/files/top/sub/a%20file");
        let kept = many.placed(&[(0, "elsewhere/renamed".into())]).unwrap();
        assert_eq!(web_seed_url("http://mirror.example.invalid/files", &kept, 0), "http://mirror.example.invalid/files/top/sub/a%20file");

        let one = format!("d4:infod6:lengthi5e4:name5:hello12:piece lengthi16384e6:pieces20:{pieces}ee");
        let one = Metainfo::from_bytes(one.as_bytes()).unwrap().placed(&[(0, "greeting.txt".into())]).unwrap();
        assert_eq!(web_seed_url("http://mirror.example.invalid/hello", &one, 0), "http://mirror.example.invalid/hello");
        assert_eq!(web_seed_url("http://mirror.example.invalid/dir/", &one, 0), "http://mirror.example.invalid/dir/hello");
    }

    #[test]
    fn uses_the_trackers_of_tiers_beyond_the_limit() {
        let tier = |n: usize| vec![format!("http://tracker-{n}.test/announce")];
        // Few tiers stay as they are, without the empty ones.
        assert_eq!(fold_tiers(vec![tier(1), Vec::new(), tier(2)]), vec![tier(1), tier(2)]);
        let many: Vec<Vec<String>> = (0..MAX_TIERS + 3).map(tier).chain([tier(0)]).collect();
        let folded = fold_tiers(many);
        assert_eq!(folded.len(), MAX_TIERS);
        assert_eq!(folded[..MAX_TIERS - 1], (0..MAX_TIERS - 1).map(tier).collect::<Vec<_>>()[..]);
        // The last holds its own and those of the further tiers, each once.
        let last: Vec<String> = (MAX_TIERS - 1..MAX_TIERS + 3).flat_map(tier).chain(tier(0)).collect();
        assert_eq!(folded[MAX_TIERS - 1], last);
    }

    #[test]
    fn the_allowed_fast_set_is_the_one_every_client_works_out() {
        // The example of BEP 6, whose set of seven grows into one of nine.
        let allowed = allowed_fast("80.4.4.200".parse().unwrap(), &[0xaa; 20], 1313);
        assert_eq!(allowed[..9], [1059, 431, 808, 1217, 287, 376, 1188, 353, 508]);
        assert_eq!(allowed.len(), ALLOWED_FAST);
        // The whole /24 network gets the same; a small torrent is allowed whole.
        assert_eq!(allowed_fast("80.4.4.7".parse().unwrap(), &[0xaa; 20], 1313), allowed);
        assert_ne!(allowed_fast("80.4.5.200".parse().unwrap(), &[0xaa; 20], 1313), allowed);
        let mut small = allowed_fast("80.4.4.200".parse().unwrap(), &[0xaa; 20], 4);
        small.sort_unstable();
        assert_eq!(small, [0, 1, 2, 3]);
    }

    #[test]
    fn named_addresses_move_to_the_front_of_the_queue() {
        let addr = |host: u8| SocketAddr::from(([192, 0, 2, host], 6881));
        let queue: VecDeque<SocketAddr> = (1..=5).map(addr).collect();
        // One that is not queued (it was refused, or is connected) is not added.
        let moved = moved_to_front(queue.clone(), &[addr(4), addr(9), addr(2)]);
        assert_eq!(moved, [addr(2), addr(4), addr(1), addr(3), addr(5)]);
        assert_eq!(moved_to_front(queue.clone(), &[]), queue);
    }

    #[test]
    fn a_peer_that_prefers_obfuscation_is_offered_it() {
        use mse::Encryption::{Allow, Prefer, Require};
        assert_eq!(outgoing_mode(Allow, true), Prefer);
        assert_eq!(outgoing_mode(Allow, false), Allow);
        // Stricter settings stay as they are, whatever is said of the peer.
        for mode in [Prefer, Require] {
            assert_eq!((outgoing_mode(mode, true), outgoing_mode(mode, false)), (mode, mode));
        }
    }
}
