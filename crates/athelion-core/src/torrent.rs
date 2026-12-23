//! Downloading and seeding a single torrent.
//!
//! One actor task owns all torrent state. Each peer connection runs in its
//! own task and exchanges messages with the actor over channels, so no state
//! is shared behind locks.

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
/// Choking is re-evaluated every tick, the optimistic unchoke every third.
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
}

impl Tuning {
    /// The group the torrent shares limits with at the moment.
    fn group(&self) -> Option<RateGroup> {
        self.group.lock().expect("rate group lock").clone()
    }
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

    /// Replaces the tracker tiers. Tiers that stay the same keep running;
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
    /// addresses and its bans hold for them as for any peer. Nothing
    /// happens while the torrent is still being checked.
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
    reannounce: Notify,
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

/// Who supplied a block of a failed piece, and the block's digest.
type BlockRecord = (Option<IpAddr>, [u8; 20]);
/// Whether a piece passed its check, the digests of its blocks where they
/// are of use, and the piece itself where it may be mended.
type Checked = (bool, Vec<[u8; 20]>, Option<Vec<u8>>);

/// A tracker tier with its announce task.
struct Tier {
    urls: Vec<String>,
    status: Arc<Mutex<Vec<TrackerInfo>>>,
    /// Ends the tier's announce task, passing the trackers still in use.
    retire: oneshot::Sender<HashSet<String>>,
}

/// Requests that are not to be served although they are still queued.
#[derive(Default)]
pub(crate) struct Withdrawn {
    /// Blocks the peer cancelled.
    blocks: Mutex<HashSet<Block>>,
    /// Counts the times the peer was choked: requests from before are void.
    chokes: AtomicU32,
}

type Cancelled = Arc<Withdrawn>;

/// Work for a peer's connection task.
pub(crate) enum Command {
    Send(Message),
    /// Read a block from disk and send it, unless the peer has been
    /// choked since: the number is `Withdrawn::chokes` at the request.
    Serve(Block, u32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Downloading,
    Seeding,
    Stopped,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockState {
    Missing,
    Requested,
    Done,
}

/// A piece that failed its check and waits, whole, for a peer to say
/// which of its blocks were wrong.
struct Held {
    digests: Vec<[u8; 20]>,
    asked: SocketAddr,
    request: Vec<u8>,
    since: Instant,
}

/// A piece being downloaded.
struct ActivePiece {
    buf: Vec<u8>,
    /// Who supplied each block.
    sources: Vec<Option<IpAddr>>,
    /// Set for a piece that failed before: only this peer supplies it, so
    /// that another failure can be attributed.
    owner: Option<SocketAddr>,
    blocks: Vec<BlockState>,
    verifying: bool,
}

struct Peer {
    id: [u8; 20],
    tx: mpsc::Sender<Command>,
    cancelled: Cancelled,
    has: Bitfield,
    choking_us: bool,
    interested: bool,
    choking_them: bool,
    peer_interested: bool,
    inflight: Vec<Block>,
    /// How many requests are kept outstanding, see `PIPELINE`; the most
    /// the peer accepts; and since when how many blocks arrived.
    depth: usize,
    reqq: usize,
    arrived: (Instant, u32),
    last_data: Instant,
    /// Bytes received from the peer since the last choking round.
    round_down: u64,
    /// Total bytes sent to the peer, counted by its connection task.
    uploaded: Arc<AtomicU64>,
    uploaded_mark: u64,
    /// Payload bytes received from the peer.
    downloaded: u64,
    outgoing: bool,
    /// Whether it knows the torrent by its other info-hash.
    other: bool,
    encrypted: bool,
    utp: bool,
    /// Whether the fast extension (BEP 6) is in use with this peer.
    fast: bool,
    /// Requests the peer rejected since it last sent data.
    rejects: u32,
    /// The client's own description from its extension handshake.
    client: Option<String>,
    /// The address other peers can reach this peer on, if known.
    listen: Option<SocketAddr>,
    /// Extension ids the peer assigned (BEP 10).
    ext_metadata: Option<u8>,
    ext_pex: Option<u8>,
    ext_holepunch: Option<u8>,
    /// When the current minute of hole punching messages began, and how
    /// many arrived in it.
    holepunch_window: (Instant, u32),
    /// The same for requests for piece hashes (BEP 52).
    hash_window: (Instant, u32),
    /// Pieces this peer may fetch while we choke it (BEP 6), and how many
    /// bytes of them it may still have: each piece once.
    allowed_out: Vec<u32>,
    allowed_budget: u64,
    /// Pieces this peer lets us fetch while it chokes us.
    allowed_in: HashSet<u32>,
    /// Addresses this peer has been told about through peer exchange.
    pex_sent: HashSet<SocketAddr>,
    pex_next: Instant,
    pex_received: Option<Instant>,
}

impl Peer {
    fn send(&self, message: Message) -> bool {
        self.tx.try_send(Command::Send(message)).is_ok()
    }
}

struct Actor {
    meta: Arc<Metainfo>,
    shared: Arc<Shared>,
    have: Bitfield,
    /// Pieces that need no download: those we have and those no selected
    /// file needs.
    satisfied: Bitfield,
    /// Pieces of files that are fetched before the others.
    /// How urgent each piece is by the files it belongs to; less is sooner.
    rank: Vec<u8>,
    /// The first and the last piece of every selected file.
    edges: Bitfield,
    tiers: Vec<Tier>,
    announcer: JoinSet<()>,
    bytes_have: u64,
    bytes_wanted: u64,
    pieces_done: u32,
    bytes_left: u64,
    /// Number of connected peers that have each piece.
    availability: Vec<u16>,
    active: HashMap<u32, ActivePiece>,
    peers: HashMap<SocketAddr, Peer>,
    /// Addresses with a running connection task.
    live: HashSet<SocketAddr>,
    candidates: VecDeque<SocketAddr>,
    /// Of the addresses waiting to be tried, those found under the
    /// torrent's other info-hash alone.
    others: HashSet<SocketAddr>,
    /// The pieces still wanted in the order they are to be started, as of
    /// `plan_at`; see `replan`.
    plan: Vec<u32>,
    plan_at: Instant,
    /// Endgame mode, for the log: whether it is on, the blocks asked of a
    /// second peer, and those of them that another peer delivered first.
    endgame: (bool, u64, u64),
    plan_age: Duration,
    plan_sequential: bool,
    plan_edges: bool,
    plan_stale: bool,
    /// Addresses from the local network and when each was last tried.
    local_tried: HashMap<SocketAddr, Instant>,
    /// Addresses waiting to be tried whose peers are said to prefer obfuscation.
    prefer_obfuscation: HashSet<SocketAddr>,
    /// Addresses waiting to be tried that may need a rendezvous, and the
    /// peer that named each and can arrange one (BEP 55).
    introduced: HashMap<SocketAddr, SocketAddr>,
    /// Addresses a rendezvous was asked for, and when.
    awaiting: HashMap<SocketAddr, Instant>,
    /// Peers that asked for a rendezvous with us, and when we were told.
    returning: HashMap<SocketAddr, Instant>,
    /// Addresses that a peer said are its own name for us: what other
    /// peers pass on as a peer is then this host, as they see it.
    ourselves: HashSet<SocketAddr>,
    /// Seeds let go when the selected files were complete.
    seeds: Vec<SocketAddr>,
    /// Where peers that had everything can be reached: while this torrent
    /// wants nothing either, they are not dialled again.
    full: HashSet<SocketAddr>,
    /// Failed pieces that came from several peers: the source and digest
    /// of every block, to find the culprit once the piece arrives intact.
    suspects: HashMap<u32, Vec<BlockRecord>>,
    /// Addresses disconnected on request, and when: they are not taken
    /// back for a while.
    turned_away: HashMap<IpAddr, Instant>,
    /// Failed pieces of a BitTorrent v2 torrent whose block hashes were
    /// asked for. They stay among the active ones, marked as being
    /// verified, so that nobody starts them anew.
    held: HashMap<u32, Held>,
    optimistic: Option<SocketAddr>,
    ticks: u32,
    /// When the trackers were last asked early for lack of peers.
    early_announce: Instant,
    /// Whether the resume data records what the files look like, and
    /// whether that is being found out.
    stamped: bool,
    stamping: bool,
    /// Pieces a web seed is fetching: the number of the seed and, once the
    /// piece is being checked, where to report the outcome.
    web_pieces: HashMap<u32, (usize, Option<oneshot::Sender<bool>>)>,
    /// How each web seed is doing, kept up by the tasks that use them.
    web_status: Arc<Mutex<Vec<WebSeedInfo>>>,
    events: mpsc::Sender<Event>,
    tasks: JoinSet<()>,
    phase: watch::Sender<Phase>,
    progress: watch::Sender<Progress>,
    resume: Arc<Mutex<Option<Vec<u8>>>>,
}

#[allow(clippy::too_many_arguments)]
async fn run(
    meta: Arc<Metainfo>,
    options: Options,
    session: Arc<SessionInner>,
    events: mpsc::Sender<Event>,
    mut inbox: mpsc::Receiver<Event>,
    mut stopped: oneshot::Receiver<()>,
    progress: watch::Sender<Progress>,
    resume: Arc<Mutex<Option<Vec<u8>>>>,
    tuning: Arc<Tuning>,
    adopted: Option<Box<metadata::Kept>>,
) -> std::io::Result<()> {
    let piece_count = meta.pieces.len() as u32;
    let trusted = options.resume.as_deref().and_then(|bytes| resume::decode(bytes, piece_count));

    // The check runs on a blocking thread. Meanwhile changes to the files
    // and trackers are kept for later, and a stop ends the check.
    let cancel = Arc::new(AtomicBool::new(false));
    let mut deferred = Vec::new();
    let (storage, have) = {
        let meta = meta.clone();
        let dir = options.download_dir.clone();
        let (unwanted, _, _) = by_priority(&options.file_priorities);
        let (cancelled, progress) = (cancel.clone(), progress.clone());
        let turns = session.checks.clone();
        let reserve = session.reserve_space;
        let check = spawn_blocking(move || -> std::io::Result<_> {
            let (storage, presence) = Storage::open_with(&dir, &meta, &unwanted, reserve)?;
            let mut have = Bitfield::new(meta.pieces.len() as u32);
            // Resume data is believed if the files are as they were when it
            // was taken; without that record, if their sizes are right.
            let believed =
                trusted.filter(|(_, stamps)| presence == Presence::Intact && stamps.as_ref().is_none_or(|then| storage.stamps().is_ok_and(|now| now == *then)));
            if let Some((trusted, _)) = believed {
                have = trusted;
            } else if presence != Presence::Fresh {
                // A few torrents are checked at a time; the others wait
                // their turn, so that the disk is read in long runs.
                let _turn = loop {
                    if cancelled.load(Ordering::Relaxed) {
                        return Err(std::io::Error::other("the check was stopped"));
                    }
                    match turns.clone().try_acquire_owned() {
                        Ok(turn) => break turn,
                        Err(_) => std::thread::sleep(Duration::from_millis(50)),
                    }
                };
                have = check_pieces(&storage, &meta, &cancelled, &progress)?;
            }
            Ok((storage, have))
        });
        tokio::pin!(check);
        loop {
            tokio::select! {
                result = &mut check => break result.map_err(std::io::Error::other)??,
                Some(event) = inbox.recv() => {
                    if matches!(event, Event::SetFiles { .. } | Event::SetTrackers(_)) {
                        deferred.push(event);
                    }
                }
                _ = &mut stopped => {
                    cancel.store(true, Ordering::Relaxed);
                    return Ok(());
                }
            }
        }
    };

    let shared = Arc::new(Shared {
        info_hash: meta.info_hash,
        other: meta.twin.as_ref().map(|twin| twin.info_hash).filter(|other| session.also_known_as(*other, &events)),
        info: meta.info.clone(),
        private: meta.private,
        piece_length: meta.piece_length,
        // Room for a block, the bitfield and extension messages.
        max_message: (2 * BLOCK_SIZE as usize).max(piece_count.div_ceil(8) as usize + 1),
        storage,
        session,
        tuning,
        left: AtomicU64::new(0),
        downloaded: AtomicU64::new(0),
        uploaded: AtomicU64::new(0),
        reannounce: Notify::new(),
    });

    let pieces_done = have.count_ones();
    let (phase, phase_rx) = watch::channel(Phase::Downloading);
    let mut actor = Actor {
        satisfied: Bitfield::new(piece_count),
        rank: vec![RANK_NORMAL; piece_count as usize],
        edges: Bitfield::new(piece_count),
        tiers: Vec::new(),
        announcer: JoinSet::new(),
        bytes_have: have.ones().map(|i| u64::from(meta.piece_len(i))).sum(),
        bytes_wanted: 0,
        availability: vec![0; piece_count as usize],
        active: HashMap::new(),
        peers: HashMap::new(),
        live: HashSet::new(),
        candidates: options.peers.into(),
        others: HashSet::new(),
        plan: Vec::new(),
        plan_at: Instant::now(),
        endgame: (false, 0, 0),
        plan_age: PLAN_AGE,
        plan_sequential: false,
        plan_edges: false,
        plan_stale: true,
        local_tried: HashMap::new(),
        prefer_obfuscation: HashSet::new(),
        introduced: HashMap::new(),
        awaiting: HashMap::new(),
        returning: HashMap::new(),
        ourselves: HashSet::new(),
        seeds: Vec::new(),
        full: HashSet::new(),
        suspects: HashMap::new(),
        held: HashMap::new(),
        turned_away: HashMap::new(),
        optimistic: None,
        ticks: 0,
        early_announce: Instant::now(),
        stamped: false,
        stamping: false,
        web_pieces: HashMap::new(),
        web_status: Arc::new(Mutex::new(Vec::new())),
        tasks: JoinSet::new(),
        pieces_done,
        bytes_left: 0,
        meta,
        shared,
        have,
        events,
        phase,
        progress,
        resume,
    };
    // The peer a magnet link's metadata came from is still connected: the
    // download goes on with it, before anyone is dialled.
    if let Some(kept) = adopted {
        actor.handle(Event::Adopted(kept))?;
    }
    let (unwanted, high, low) = by_priority(&options.file_priorities);
    actor.select(&unwanted, &high, &low);
    actor.save_resume();
    actor.publish();

    // Every tier is announced to independently, so one dead tracker does
    // not hold up the others.
    drop(phase_rx);
    actor.set_trackers(options.trackers.unwrap_or_else(|| actor.meta.trackers.clone()));
    for event in deferred {
        actor.handle(event)?;
    }
    // Private torrents may only learn peers from their trackers.
    let mut dht_lookups = JoinSet::new();
    // A torrent known by two info-hashes looks for peers under both.
    let swarms = [(Some(actor.shared.info_hash), false), (actor.shared.other, true)];
    for (info_hash, other) in swarms.into_iter().filter_map(|(info_hash, other)| Some((info_hash?, other))).filter(|_| !actor.meta.private) {
        let found = if other { other_swarm(actor.events.clone()) } else { actor.events.clone() };
        for dht in actor.shared.session.dhts() {
            dht_lookups.spawn(dht_loop(dht, info_hash, actor.shared.clone(), found.clone()));
        }
        if let Some(lsd) = actor.shared.session.lsd.clone() {
            dht_lookups.spawn(lsd_loop(lsd, info_hash, found));
        }
    }
    *actor.web_status.lock().expect("web seed status lock") = (actor.meta.web_seeds.iter().enumerate())
        .map(|(seed, url)| WebSeedInfo {
            url: url.clone(),
            state: if seed < MAX_WEB_SEEDS_USED { WebSeedState::Idle } else { WebSeedState::Unused },
            pieces: 0,
            bytes: 0,
            error: None,
        })
        .collect();
    for (seed, url) in actor.meta.web_seeds.iter().take(MAX_WEB_SEEDS_USED).enumerate() {
        let (meta, shared, events) = (actor.meta.clone(), actor.shared.clone(), actor.events.clone());
        let status = actor.web_status.clone();
        actor.tasks.spawn(web_seed_loop(seed, url.clone(), meta, shared, events, actor.phase.subscribe(), status));
    }
    actor.connect_more();

    let mut tick = tokio::time::interval(TICK);
    loop {
        tokio::select! {
            Some(event) = inbox.recv() => actor.handle(event)?,
            _ = tick.tick() => actor.on_tick(),
            Some(_) = actor.tasks.join_next() => {}
            Some(_) = actor.announcer.join_next() => {}
            _ = &mut stopped => break,
        }
        actor.publish();
    }

    // Graceful stop: give the announcer a moment to tell the tracker, and
    // record what the files look like now that nothing more is written.
    let _ = actor.phase.send(Phase::Stopped);
    let storage = actor.shared.clone();
    if let Ok(Ok(stamps)) = spawn_blocking(move || storage.storage.stamps()).await {
        *actor.resume.lock().expect("resume lock") = Some(resume::encode(&actor.have, Some(&stamps)));
    }
    let _ = timeout(STOP_ANNOUNCE_TIMEOUT, async { while actor.announcer.join_next().await.is_some() {} }).await;
    Ok(())
}

fn piece_offset(meta: &Metainfo, index: u32) -> u64 {
    u64::from(index) * u64::from(meta.piece_length)
}

impl Actor {
    /// Whether everything selected for download is there.
    fn complete(&self) -> bool {
        self.satisfied.is_full()
    }

    /// Applies a file selection: works out which pieces are still needed
    /// and switches between downloading and seeding accordingly.
    /// Replaces the tracker tiers, keeping the announce tasks of tiers
    /// that did not change.
    fn set_trackers(&mut self, tiers: Vec<Vec<String>>) {
        let mut old = std::mem::take(&mut self.tiers);
        for (index, urls) in fold_tiers(tiers).into_iter().enumerate() {
            let tier = match old.iter().position(|tier| tier.urls == urls) {
                Some(at) => {
                    let tier = old.swap_remove(at);
                    tier.status.lock().expect("tracker status lock").iter_mut().for_each(|info| info.tier = index);
                    tier
                }
                None => {
                    let status = Arc::new(Mutex::new(urls.iter().map(|url| TrackerInfo::new(url, index)).collect()));
                    let (retire, retired) = oneshot::channel();
                    self.announcer.spawn(announce_loop(
                        urls.clone(),
                        status.clone(),
                        self.shared.clone(),
                        self.events.clone(),
                        self.phase.subscribe(),
                        retired,
                    ));
                    Tier { urls, status, retire }
                }
            };
            self.tiers.push(tier);
        }
        // Trackers that are gone from the list are told that we stopped.
        let kept: HashSet<String> = self.tiers.iter().flat_map(|tier| tier.urls.iter().cloned()).collect();
        old.into_iter().for_each(|tier| {
            let _ = tier.retire.send(kept.clone());
        });
    }

    fn select(&mut self, unwanted: &[usize], high: &[usize], low: &[usize]) {
        self.plan_stale = true;
        // A file that was kept out of sight and is wanted now goes to its
        // place; one that cannot stays where it is, and is used there.
        for index in (0..self.meta.files.len()).filter(|index| !unwanted.contains(index)) {
            if let Err(error) = self.shared.storage.bring_out(index) {
                warn!(file = %self.meta.files[index].path.display(), %error, "a file that is wanted now could not be put in its place");
            }
        }
        let wanted = wanted_pieces(&self.meta, unwanted);
        // A piece shared by two files goes by the more urgent of them.
        let first = file_pieces(&self.meta, |index| high.contains(&index) && !unwanted.contains(&index));
        let normal = file_pieces(&self.meta, |index| !high.contains(&index) && !low.contains(&index) && !unwanted.contains(&index));
        self.rank = (0..self.have.len())
            .map(|index| {
                if first.get(index) {
                    RANK_HIGH
                } else if normal.get(index) {
                    RANK_NORMAL
                } else {
                    RANK_LOW
                }
            })
            .collect();
        self.edges = Bitfield::new(self.have.len());
        let piece_length = u64::from(self.meta.piece_length);
        for (index, file) in self.meta.files.iter().enumerate() {
            if file.length > 0 && !file.padding && !unwanted.contains(&index) {
                self.edges.set((file.offset / piece_length) as u32);
                self.edges.set(((file.offset + file.length - 1) / piece_length) as u32);
            }
        }
        self.satisfied = Bitfield::new(self.have.len());
        (self.bytes_wanted, self.bytes_left) = (0, 0);
        for index in 0..self.have.len() {
            let length = u64::from(self.meta.piece_len(index));
            if wanted.get(index) {
                self.bytes_wanted += length;
            }
            if wanted.get(index) && !self.have.get(index) {
                self.bytes_left += length;
            } else {
                self.satisfied.set(index);
            }
        }
        // Pieces in progress that are no longer needed are abandoned.
        let abandoned: Vec<u32> = self.active.iter().filter(|(index, piece)| !piece.verifying && !wanted.get(**index)).map(|(i, _)| *i).collect();
        for index in abandoned {
            self.active.remove(&index);
            for peer in self.peers.values_mut() {
                let (cancelled, kept): (Vec<Block>, Vec<Block>) = peer.inflight.iter().partition(|b| b.index == index);
                cancelled.into_iter().for_each(|block| {
                    peer.send(Message::Cancel(block));
                });
                peer.inflight = kept;
            }
        }
        if !self.complete() {
            // A seed whose old connection is still closing is taken up
            // when that connection has ended.
            let (closing, free): (Vec<SocketAddr>, Vec<SocketAddr>) = self.seeds.drain(..).partition(|addr| self.live.contains(addr));
            self.seeds = closing;
            self.candidates.extend(free);
        }
        self.phase.send_if_modified(|phase| {
            let now = if self.satisfied.is_full() { Phase::Seeding } else { Phase::Downloading };
            *phase != Phase::Stopped && std::mem::replace(phase, now) != now
        });
        for addr in self.peers.keys().copied().collect::<Vec<_>>() {
            if !self.update_interest(addr) {
                self.drop_peer(addr);
            }
        }
        self.fill_all();
        self.connect_more();
    }

    /// Publishes which pieces are verified. The files may be changing, so
    /// what they look like is recorded later, in a quiet moment.
    fn save_resume(&mut self) {
        self.stamped = false;
        *self.resume.lock().expect("resume lock") = Some(resume::encode(&self.have, None));
    }

    fn publish(&self) {
        self.shared.left.store(self.bytes_left, Ordering::Relaxed);
        let now = Progress {
            state: if self.complete() { State::Seeding } else { State::Downloading },
            error: None,
            pieces_done: self.pieces_done,
            pieces_total: self.have.len(),
            checked: self.have.len(),
            bytes_done: self.bytes_have,
            bytes_total: self.meta.total_length,
            bytes_wanted: self.bytes_wanted,
            bytes_left: self.bytes_left,
            downloaded: self.shared.downloaded.load(Ordering::Relaxed),
            uploaded: self.shared.uploaded.load(Ordering::Relaxed),
            peers: self.peers.len(),
        };
        self.progress.send_if_modified(|current| {
            let changed = *current != now;
            *current = now;
            changed
        });
    }

    fn handle(&mut self, event: Event) -> std::io::Result<()> {
        match event {
            Event::Peers(addrs) => self.add_candidates(addrs, false, false),
            Event::LocalPeers(addrs) => self.add_candidates(addrs, true, false),
            Event::OtherPeers(addrs, local) => self.add_candidates(addrs, local, true),
            Event::Incoming { addr, link, info_hash, peer_id, extended, fast, slot } => {
                // Not beyond its share while another torrent waits for a connection.
                let room = self.live.len() < MAX_PEERS && !(self.live.len() >= self.shared.session.share() && self.shared.session.contended());
                if !self.is_turned_away(&addr.ip()) && !self.is_duplicate(&peer_id) && room && self.live.insert(addr) {
                    let origin = Origin::Incoming(link, peer_id, extended, fast, info_hash != self.shared.info_hash);
                    self.tasks.spawn(peer_task(addr, origin, slot, self.shared.clone(), self.events.clone()));
                }
            }
            Event::Adopted(mut kept) => {
                let (addr, slot) = (kept.addr, kept.slot.take());
                if let Some(slot) = slot
                    && !self.is_turned_away(&addr.ip())
                    && !self.is_duplicate(&kept.peer_id)
                    && self.live.len() < MAX_PEERS
                    && self.live.insert(addr)
                {
                    self.tasks.spawn(peer_task(addr, Origin::Adopted(kept), slot, self.shared.clone(), self.events.clone()));
                }
            }
            Event::Connected { addr, peer_id, outgoing, other, encrypted, utp, fast, greeted, tx, uploaded, cancelled } => {
                if self.is_duplicate(&peer_id) {
                    return Ok(()); // dropping `tx` ends the connection task
                }
                let peer = Peer {
                    id: peer_id,
                    tx,
                    cancelled,
                    has: Bitfield::new(self.have.len()),
                    choking_us: true,
                    interested: false,
                    choking_them: true,
                    peer_interested: false,
                    inflight: Vec::new(),
                    depth: PIPELINE,
                    reqq: DEFAULT_REQQ,
                    arrived: (Instant::now(), 0),
                    last_data: Instant::now(),
                    round_down: 0,
                    uploaded,
                    uploaded_mark: 0,
                    downloaded: 0,
                    outgoing,
                    other,
                    encrypted,
                    utp,
                    client: None,
                    listen: outgoing.then_some(addr),
                    ext_metadata: None,
                    ext_pex: None,
                    ext_holepunch: None,
                    holepunch_window: (Instant::now(), 0),
                    hash_window: (Instant::now(), 0),
                    allowed_out: Vec::new(),
                    allowed_budget: 0,
                    allowed_in: HashSet::new(),
                    pex_sent: HashSet::new(),
                    pex_next: Instant::now(),
                    pex_received: None,
                    fast,
                    rejects: 0,
                };
                // A fresh channel always has room for the first message.
                // With the fast extension one of the three is owed.
                if greeted {
                    // It was told that we have nothing when the metadata
                    // was asked for; what there is since is named singly.
                    for index in (0..self.have.len()).filter(|index| self.have.get(*index)) {
                        peer.send(Message::Have(index));
                    }
                } else if fast && self.pieces_done == 0 {
                    peer.send(Message::HaveNone);
                } else if fast && self.have.is_full() {
                    peer.send(Message::HaveAll);
                } else if self.pieces_done > 0 {
                    peer.send(Message::Bitfield(self.have.as_bytes().to_vec()));
                }
                // A few pieces the peer may have without waiting to be
                // unchoked. Which they are follows from its address, so
                // that coming back does not yield others.
                let mut peer = peer;
                if let (true, IpAddr::V4(ip)) = (fast, addr.ip()) {
                    let offered: Vec<u32> =
                        allowed_fast(ip, &self.shared.hash(other), self.have.len()).into_iter().filter(|index| self.have.get(*index)).collect();
                    peer.allowed_budget = offered.iter().map(|index| u64::from(self.meta.piece_len(*index))).sum();
                    for index in &offered {
                        peer.send(Message::AllowedFast(*index));
                    }
                    peer.allowed_out = offered;
                }
                self.peers.insert(addr, peer);
            }
            Event::Message { addr, message } => {
                if !self.on_message(addr, message) {
                    self.drop_peer(addr);
                }
            }
            Event::Disconnected { addr } => {
                let reached = self.peers.contains_key(&addr);
                self.live.remove(&addr);
                self.drop_peer(addr);
                if !reached {
                    self.ask_for_rendezvous(addr);
                }
                if let (false, Some(at)) = (self.complete(), self.seeds.iter().position(|seed| *seed == addr)) {
                    self.candidates.push_back(self.seeds.swap_remove(at));
                }
                self.connect_more();
            }
            Event::WebWant { seed, reply } => {
                // The first piece that is needed and that nobody works on.
                let free = |index: &u32| !self.satisfied.get(*index) && !self.active.contains_key(index);
                let index = (0..self.meta.pieces.len() as u32).find(free);
                if let Some(index) = index {
                    let blocks = self.meta.data_len(index).div_ceil(BLOCK_SIZE) as usize;
                    let piece = ActivePiece {
                        buf: Vec::new(),
                        sources: vec![None; blocks],
                        owner: Some(WEB_SEED_OWNER),
                        blocks: vec![BlockState::Requested; blocks],
                        verifying: false,
                    };
                    self.active.insert(index, piece);
                    self.web_pieces.insert(index, (seed, None));
                }
                let _ = reply.send(index);
            }
            Event::WebPiece { seed, index, data, verdict } => {
                let ours = self.web_pieces.get(&index).is_some_and(|(owner, _)| *owner == seed);
                let piece = self.active.get_mut(&index).filter(|piece| ours && !piece.verifying);
                match (piece, data) {
                    (Some(piece), Some(data)) if data.len() == self.meta.piece_len(index) as usize => {
                        self.shared.downloaded.fetch_add(data.len() as u64, Ordering::Relaxed);
                        piece.buf = data;
                        piece.blocks.fill(BlockState::Done);
                        self.web_pieces.insert(index, (seed, Some(verdict)));
                        self.verify(index);
                    }
                    // The fetch failed: the piece is free for others again.
                    (Some(_), _) => {
                        self.active.remove(&index);
                        self.web_pieces.remove(&index);
                        self.fill_all();
                    }
                    // The piece was given up meanwhile, for example deselected.
                    (None, _) if ours => drop(self.web_pieces.remove(&index)),
                    (None, _) => {}
                }
            }
            Event::Verified { index, result } => {
                let piece = self.active.remove(&index);
                let from_web = piece.as_ref().is_some_and(|piece| piece.owner == Some(WEB_SEED_OWNER));
                let sources = piece.map(|piece| piece.sources).unwrap_or_default();
                let web_seed = self.web_pieces.remove(&index).filter(|_| from_web);
                let (intact, digests, failed) = result?;
                if let Some((seed, verdict)) = web_seed {
                    if !intact {
                        warn!(index, seed, "a web seed delivered data that failed its hash check; it is not used again");
                    }
                    if let Some(verdict) = verdict {
                        let _ = verdict.send(intact);
                    }
                }
                let mut culprits: Vec<IpAddr> = Vec::new();
                if intact {
                    // Blocks that differ from the failed attempt were the bad ones.
                    if let Some(failed) = self.suspects.remove(&index) {
                        let changed = failed.iter().zip(&digests).filter(|((_, before), now)| before != *now);
                        culprits.extend(changed.filter_map(|((source, _), _)| *source));
                    }
                    self.on_piece_verified(index);
                } else {
                    warn!(index, "piece failed its hash check; downloading it again");
                    let mut distinct: Vec<IpAddr> = sources.iter().flatten().copied().collect();
                    distinct.sort_unstable();
                    distinct.dedup();
                    // The tree of a BitTorrent v2 file tells which block
                    // was wrong: a peer that has the piece is asked for
                    // the hashes of its blocks, preferably one that sent
                    // none of them. It cannot lie, as they must lead to
                    // the hash of the piece.
                    let second_opinion = failed.filter(|_| distinct.len() > 1 && self.held.len() < MAX_HELD_PIECES).and_then(|data| {
                        let request = self.meta.block_hashes_request(index)?;
                        let having = || self.peers.iter().filter(|(_, peer)| peer.has.get(index)).map(|(addr, _)| *addr);
                        let asked = having().find(|addr| !distinct.contains(&addr.ip())).or_else(|| having().next())?;
                        Some((data, request, asked))
                    });
                    if distinct.len() == 1 {
                        culprits = distinct;
                    } else if let Some((data, request, asked)) = second_opinion {
                        if let Some(peer) = self.peers.get(&asked) {
                            peer.send(Message::HashRequest(request.clone()));
                        }
                        let blocks = vec![BlockState::Done; sources.len()];
                        self.active.insert(index, ActivePiece { buf: data, sources, owner: None, blocks, verifying: true });
                        self.held.insert(index, Held { digests, asked, request, since: Instant::now() });
                    } else if self.suspects.len() < MAX_SUSPECT_PIECES || self.suspects.contains_key(&index) {
                        self.suspects.insert(index, sources.into_iter().zip(digests).collect());
                    }
                }
                self.punish(culprits);
                self.fill_all();
            }
            Event::ListPeers(reply) => {
                let peers = self.peers.iter().map(|(addr, peer)| PeerInfo {
                    addr: *addr,
                    client: peer.client.clone().unwrap_or_else(|| client_name(&peer.id)),
                    outgoing: peer.outgoing,
                    encrypted: peer.encrypted,
                    utp: peer.utp,
                    pieces: peer.has.count_ones(),
                    downloaded: peer.downloaded,
                    uploaded: peer.uploaded.load(Ordering::Relaxed),
                    choking_us: peer.choking_us,
                    interested: peer.interested,
                    choking_them: peer.choking_them,
                    peer_interested: peer.peer_interested,
                    other_swarm: peer.other,
                });
                let _ = reply.send(peers.collect());
            }
            Event::ListFetching(reply) => {
                let mut fetching: Vec<u32> = self.active.keys().copied().collect();
                fetching.sort_unstable();
                let _ = reply.send(fetching);
            }
            Event::ListWebSeeds(reply) => {
                let _ = reply.send(self.web_status.lock().expect("web seed status lock").clone());
            }
            Event::ListAbsent(reply) => {
                let mut absent = None;
                if !self.peers.is_empty() && self.meta.web_seeds.is_empty() {
                    let mut field = Bitfield::new(self.availability.len() as u32);
                    for (index, _) in self.availability.iter().enumerate().filter(|(_, peers)| **peers == 0) {
                        if !self.satisfied.get(index as u32) {
                            field.set(index as u32);
                        }
                    }
                    absent = Some(field);
                }
                let _ = reply.send(absent);
            }
            Event::ListTrackers(reply) => {
                let lists = self.tiers.iter().map(|tier| tier.status.lock().expect("tracker status lock").clone());
                let _ = reply.send(lists.flatten().collect());
            }
            Event::SetFiles { unwanted, high, low } => self.select(&unwanted, &high, &low),
            Event::SetTrackers(tiers) => self.set_trackers(tiers),
            Event::Reannounce => self.shared.reannounce.notify_waiters(),
            Event::Disconnect(addr) => {
                self.turned_away.retain(|_, since| since.elapsed() < TURNED_AWAY_FOR);
                if self.turned_away.len() < MAX_TURNED_AWAY {
                    self.turned_away.insert(addr.ip(), Instant::now());
                }
                self.drop_peer(addr);
                self.candidates.retain(|known| *known != addr);
                self.seeds.retain(|known| *known != addr);
            }
            Event::Named(addrs) => {
                for addr in &addrs {
                    self.turned_away.remove(&addr.ip());
                }
                self.add_candidates(addrs.clone(), false, false);
                self.candidates = moved_to_front(std::mem::take(&mut self.candidates), &addrs);
                self.connect_more();
            }
            Event::Banned(range) => self.shut_out(range),
            Event::Stamped(stamps) => {
                // Only if nothing was written in the meantime.
                if self.stamping && !self.stamped && self.active.is_empty() {
                    self.stamped = true;
                    *self.resume.lock().expect("resume lock") = Some(resume::encode(&self.have, Some(&stamps)));
                }
                self.stamping = false;
            }
        }
        Ok(())
    }

    /// Whether a peer at this address was disconnected on request not
    /// long ago.
    fn is_turned_away(&self, ip: &IpAddr) -> bool {
        self.turned_away.get(ip).is_some_and(|since| since.elapsed() < TURNED_AWAY_FOR)
    }

    /// Whoever keeps supplying bad data is shut out for a while.
    fn punish(&mut self, mut culprits: Vec<IpAddr>) {
        culprits.sort_unstable();
        culprits.dedup();
        for ip in culprits {
            if self.shared.session.strike(ip) {
                warn!(%ip, "peer banned for sending corrupt data");
                self.shut_out(Network::single(ip));
            }
        }
    }

    /// A peer's word on the blocks of a failed piece it was asked about:
    /// their hashes, or none if it will not say. The blocks that were
    /// right are kept and only the others are fetched again.
    fn on_block_hashes(&mut self, addr: SocketAddr, request: &[u8], answer: Option<&[u8]>) {
        let Some(index) = self.held.iter().find(|(_, held)| held.asked == addr && held.request == request).map(|(index, _)| *index) else {
            return;
        };
        let wrong = answer.and_then(|answer| self.meta.wrong_blocks(index, &self.held[&index].digests, answer)).filter(|wrong| !wrong.is_empty());
        let (Some(wrong), Some(piece)) = (wrong, self.active.get_mut(&index)) else {
            self.let_go(index);
            return;
        };
        self.held.remove(&index);
        debug!(index, ?wrong, "blocks of a failed piece are fetched again");
        let culprits = wrong.iter().filter_map(|block| piece.sources[*block]).collect();
        for block in wrong {
            piece.blocks[block] = BlockState::Missing;
            piece.sources[block] = None;
        }
        piece.verifying = false;
        self.punish(culprits);
        self.fill_all();
    }

    /// Gives up on learning which blocks of a held piece were wrong: it
    /// is fetched again whole, from one peer if it came from several.
    fn let_go(&mut self, index: u32) {
        let Some(held) = self.held.remove(&index) else { return };
        let sources = self.active.remove(&index).map(|piece| piece.sources).unwrap_or_default();
        if self.suspects.len() < MAX_SUSPECT_PIECES {
            self.suspects.insert(index, sources.into_iter().zip(held.digests).collect());
        }
        self.fill_all();
    }

    /// Drops the connections to banned addresses and forgets them.
    fn shut_out(&mut self, range: Network) {
        let same = |addr: &SocketAddr| range.contains(addr.ip());
        let connected: Vec<SocketAddr> = self.peers.keys().filter(|addr| same(addr)).copied().collect();
        connected.into_iter().for_each(|addr| self.drop_peer(addr));
        self.candidates.retain(|addr| !same(addr));
        self.seeds.retain(|addr| !same(addr));
    }

    fn is_duplicate(&self, peer_id: &[u8; 20]) -> bool {
        *peer_id == self.shared.session.peer_id || self.peers.values().any(|p| p.id == *peer_id)
    }

    fn on_piece_verified(&mut self, index: u32) {
        let length = u64::from(self.meta.piece_len(index));
        self.have.set(index);
        self.pieces_done += 1;
        self.bytes_have += length;
        // A piece deselected while it was in progress was not counted as missing.
        if !self.satisfied.get(index) {
            self.satisfied.set(index);
            self.bytes_left -= length;
        }
        self.save_resume();

        let complete = self.complete();
        let mut dropped = Vec::new();
        for (addr, peer) in &self.peers {
            // Once complete, other seeds are of no use to us nor we to them.
            if !peer.send(Message::Have(index)) || (complete && peer.has.is_full()) {
                dropped.push(*addr);
                if let (true, Some(listen)) = (peer.has.is_full(), peer.listen) {
                    if self.full.len() >= MAX_KNOWN_FULL {
                        self.full.clear();
                    }
                    self.full.insert(listen);
                }
                // Remembered in case more files are selected later.
                if let Some(listen) = peer.listen.filter(|listen| self.seeds.len() < MAX_PEERS && !self.seeds.contains(listen)) {
                    self.seeds.push(listen);
                }
            }
        }
        dropped.into_iter().for_each(|addr| self.drop_peer(addr));
        for addr in self.peers.keys().copied().collect::<Vec<_>>() {
            if !self.update_interest(addr) {
                self.drop_peer(addr);
            }
        }
        if complete {
            let _ = self.phase.send(Phase::Seeding);
        }
    }

    /// Queues peer addresses from an untrusted source for connection.
    /// Those found on the local network (`local`) need not be public.
    /// Takes in addresses to call on. Those found under the torrent's
    /// `other` info-hash are greeted with it, unless they are known
    /// under the first one too.
    fn add_candidates(&mut self, addrs: Vec<SocketAddr>, local: bool, other: bool) {
        if local {
            return self.meet_local_peers(addrs, other);
        }
        if self.others.len() >= 2 * MAX_CANDIDATES {
            self.others.retain(|addr| self.candidates.contains(addr));
        }
        // Complete, it still calls on those who may want it, but not on
        // those known to have everything themselves.
        let complete = self.complete();
        for addr in addrs {
            if complete && self.full.contains(&addr) {
                continue;
            }
            if self.candidates.len() < MAX_CANDIDATES
                && self.shared.session.may_connect(&addr)
                && !self.is_turned_away(&addr.ip())
                && !self.live.contains(&addr)
                && !self.candidates.contains(&addr)
            {
                self.candidates.push_back(addr);
                if other {
                    self.others.insert(addr);
                }
            } else if !other {
                self.others.remove(&addr);
            }
        }
        self.connect_more();
    }

    /// Handles an extension message (BEP 10). Returns `false` if the peer
    /// must be dropped.
    fn on_extended(&mut self, addr: SocketAddr, id: u8, payload: &[u8]) -> bool {
        let Some(peer) = self.peers.get_mut(&addr) else { return true };
        match id {
            0 => {
                let Some(theirs) = ext::parse_handshake(payload) else { return true };
                peer.ext_metadata = theirs.ut_metadata;
                peer.ext_pex = theirs.ut_pex.filter(|_| !self.shared.private);
                peer.ext_holepunch = theirs.ut_holepunch.filter(|_| self.shared.holepunch());
                peer.client = theirs.client;
                peer.reqq = theirs.reqq.unwrap_or(DEFAULT_REQQ);
                peer.depth = peer.depth.min(peer.reqq);
                if peer.listen.is_none() {
                    peer.listen = theirs.listen_port.map(|port| SocketAddr::new(addr.ip(), port));
                }
                self.exchange_peers(addr);
            }
            ext::UT_METADATA => {
                if let (Some(MetadataMessage::Request(piece)), Some(theirs)) = (ext::parse_metadata(payload), peer.ext_metadata) {
                    let reply = ext::metadata_reply(theirs, &self.shared.info, piece);
                    let _ = peer.tx.try_send(Command::Send(reply));
                }
            }
            ext::UT_HOLEPUNCH => {
                let Some(message) = ext::parse_holepunch(payload) else { return true };
                if peer.holepunch_window.0.elapsed() >= Duration::from_secs(60) {
                    peer.holepunch_window = (Instant::now(), 0);
                }
                peer.holepunch_window.1 += 1;
                if peer.holepunch_window.1 <= HOLEPUNCH_PER_MINUTE && self.shared.holepunch() {
                    let (theirs, listens) = (peer.ext_holepunch, peer.listen.unwrap_or(addr));
                    self.on_holepunch(addr, listens, theirs, message);
                }
            }
            ext::UT_PEX => {
                let (can_introduce, other) = (peer.ext_holepunch.is_some(), peer.other);
                let too_soon = peer.pex_received.is_some_and(|at| at.elapsed() < PEX_MIN_INTERVAL);
                if !self.shared.private && !too_soon {
                    peer.pex_received = Some(Instant::now());
                    // Peers said to be seeds or known to accept connections
                    // are tried before the others. The flags are only a
                    // peer's word, so they decide the order and no more.
                    let useful = ext::PEX_SEED | ext::PEX_REACHABLE;
                    let learned = ext::parse_pex(payload);
                    if self.prefer_obfuscation.len() < MAX_CANDIDATES {
                        self.prefer_obfuscation.extend(learned.iter().filter(|(_, flags)| flags & ext::PEX_ENCRYPTION != 0).map(|(addr, _)| *addr));
                    }
                    if can_introduce && self.introduced.len() < MAX_CANDIDATES {
                        let reachable = learned.iter().filter(|(_, flags)| flags & ext::PEX_HOLEPUNCH != 0);
                        self.introduced.extend(reachable.map(|(named, _)| (*named, addr)));
                    }
                    let (first, rest): (Vec<_>, Vec<_>) = learned.into_iter().partition(|(_, flags)| flags & useful != 0);
                    let first: Vec<SocketAddr> = first.into_iter().map(|(addr, _)| addr).collect();
                    self.add_candidates(rest.into_iter().map(|(addr, _)| addr).collect(), false, other);
                    self.add_candidates(first.clone(), false, other);
                    self.candidates = moved_to_front(std::mem::take(&mut self.candidates), &first);
                    // Only addresses that wait to be tried are kept.
                    self.prefer_obfuscation.retain(|addr| self.candidates.contains(addr));
                    self.introduced.retain(|addr, _| self.candidates.contains(addr) || self.live.contains(addr));
                }
            }
            _ => {}
        }
        true
    }

    /// Asks the peer that named `addr`, which could not be reached, to
    /// bring us together with it (BEP 55).
    fn ask_for_rendezvous(&mut self, addr: SocketAddr) {
        let Some(relay) = self.introduced.remove(&addr) else { return };
        if self.complete() || !self.shared.holepunch() {
            return;
        }
        // Not for a peer that is connected after all, having come by
        // itself, nor for this host under the address others know it by.
        if self.connected_to(&addr) || self.ourselves.contains(&addr) {
            return;
        }
        let Some(peer) = self.peers.get(&relay) else { return };
        let Some(id) = peer.ext_holepunch else { return };
        self.awaiting.retain(|_, since| since.elapsed() < RENDEZVOUS_PATIENCE);
        if self.awaiting.len() < MAX_OUTGOING && peer.send(ext::holepunch_message(id, Holepunch::Rendezvous(addr))) {
            debug!(%addr, %relay, "asking for a rendezvous");
            self.awaiting.insert(addr, Instant::now());
        }
    }

    /// Handles a hole punching message (BEP 55) from the peer at `addr`,
    /// which accepts connections at `listens` and takes such messages
    /// under the id `theirs`.
    fn on_holepunch(&mut self, addr: SocketAddr, listens: SocketAddr, theirs: Option<u8>, message: Holepunch) {
        match message {
            // The peer wants to reach another of our peers: both are told
            // to connect to each other now.
            Holepunch::Rendezvous(target) => {
                let Some(theirs) = theirs else { return };
                let known = self.peers.iter().find(|(other, peer)| **other == target || peer.listen == Some(target));
                let arranged = match known {
                    _ if target == addr || target == listens => Err(ext::HOLEPUNCH_NO_SELF),
                    None => Err(ext::HOLEPUNCH_NOT_CONNECTED),
                    Some((_, other)) => match other.ext_holepunch {
                        Some(id) if other.send(ext::holepunch_message(id, Holepunch::Connect(listens))) => Ok(()),
                        _ => Err(ext::HOLEPUNCH_NO_SUPPORT),
                    },
                };
                let answer = match arranged {
                    Ok(()) => Holepunch::Connect(target),
                    Err(code) => Holepunch::Error(target, code),
                };
                if let Some(peer) = self.peers.get(&addr) {
                    peer.send(ext::holepunch_message(theirs, answer));
                }
            }
            Holepunch::Connect(target) => {
                if !self.shared.session.may_connect(&target) || self.connected_to(&target) {
                    return;
                }
                let trying = self.live.contains(&target);
                match self.awaiting.get(&target).copied() {
                    // We asked for it, so the connection is ours to open.
                    Some(since) => {
                        if trying {
                            return;
                        }
                        self.awaiting.remove(&target);
                        if since.elapsed() >= RENDEZVOUS_PATIENCE || self.complete() || self.live.len() >= MAX_PEERS {
                            return;
                        }
                        let Some(slot) = self.shared.session.slot() else { return };
                        self.live.insert(target);
                        let origin = Origin::Outgoing { obfuscated: false, punched: true, other: self.others.remove(&target) };
                        self.tasks.spawn(peer_task(target, origin, slot, self.shared.clone(), self.events.clone()));
                    }
                    // The other peer asked and will connect: what it sends
                    // is let through the router by sending to it first.
                    // Should its connection not come, ours is tried: also
                    // where an attempt of our own, made when we heard of
                    // the peer, is still under way and will fail, as it
                    // began before the peer's router knew our address.
                    None => {
                        if let Some(utp) = &self.shared.session.utp {
                            utp.open_path(target);
                            if self.returning.len() < MAX_OUTGOING {
                                self.returning.insert(target, Instant::now());
                            }
                        }
                    }
                }
            }
            Holepunch::Error(target, code) => {
                debug!(%target, code, "a rendezvous could not be arranged");
                self.awaiting.remove(&target);
                // The address is our own, as that peer sees us.
                if code == ext::HOLEPUNCH_NO_SELF && self.ourselves.len() < MAX_OUTGOING {
                    self.ourselves.insert(target);
                }
            }
        }
    }

    /// Tells a peer which other peers joined and left since the last
    /// message to it (BEP 11).
    fn exchange_peers(&mut self, addr: SocketAddr) {
        let pieces = self.have.len();
        let flags = |p: &Peer| {
            let seed = if p.has.count_ones() == pieces { ext::PEX_SEED } else { 0 };
            let encrypted = if p.encrypted { ext::PEX_ENCRYPTION } else { 0 };
            let utp = if p.utp { ext::PEX_UTP } else { 0 } | if p.ext_holepunch.is_some() { ext::PEX_HOLEPUNCH } else { 0 };
            seed | encrypted | utp | if p.outgoing { ext::PEX_REACHABLE } else { 0 }
        };
        // Only those who know the torrent by the same info-hash: the
        // others could not be greeted by this peer.
        let swarm = self.peers.get(&addr).is_some_and(|peer| peer.other);
        let current: HashMap<SocketAddr, u8> =
            self.peers.iter().filter(|(other, peer)| **other != addr && peer.other == swarm).filter_map(|(_, p)| Some((p.listen?, flags(p)))).collect();
        let Some(peer) = self.peers.get_mut(&addr) else { return };
        let Some(theirs) = peer.ext_pex.filter(|_| peer.pex_next <= Instant::now()) else { return };
        let limit = ext::PEX_MAX_ADDRESSES;
        let new = current.iter().filter(|(listen, _)| !peer.pex_sent.contains(*listen));
        let added: Vec<(SocketAddr, u8)> = new.map(|(listen, flags)| (*listen, *flags)).take(limit).collect();
        let gone = peer.pex_sent.iter().filter(|listen| !current.contains_key(*listen));
        let dropped: Vec<SocketAddr> = gone.copied().take(limit).collect();
        if added.is_empty() && dropped.is_empty() {
            return;
        }
        if peer.send(ext::pex_message(theirs, &added, &dropped)) {
            peer.pex_sent.extend(added.iter().map(|(listen, _)| *listen));
            dropped.iter().for_each(|gone| {
                peer.pex_sent.remove(gone);
            });
            peer.pex_next = Instant::now() + PEX_INTERVAL;
        }
    }

    /// Connects to peers that announced themselves on the local network,
    /// also while seeding: such a peer may not hear of us for minutes
    /// otherwise. An address is tried once in a while only, since anyone
    /// on the network can announce anything.
    fn meet_local_peers(&mut self, addrs: Vec<SocketAddr>, other: bool) {
        let now = Instant::now();
        self.local_tried.retain(|_, tried| now.duration_since(*tried) < LOCAL_RETRY);
        for addr in addrs {
            if addr.port() == 0
                || self.shared.session.is_banned(&addr.ip())
                || self.is_turned_away(&addr.ip())
                || self.live.contains(&addr)
                || self.live.len() >= MAX_OUTGOING
                || self.local_tried.len() >= MAX_LOCAL_TRIED
                || self.local_tried.contains_key(&addr)
            {
                continue;
            }
            let Some(slot) = self.shared.session.slot() else { break };
            self.local_tried.insert(addr, now);
            self.live.insert(addr);
            self.tasks.spawn(peer_task(addr, Origin::Outgoing { obfuscated: false, punched: false, other }, slot, self.shared.clone(), self.events.clone()));
        }
    }

    /// Gives up connections beyond this torrent's share while another
    /// torrent waits for one: a few at a time, those of least use first.
    fn yield_connections(&mut self) {
        let share = self.shared.session.share();
        if self.live.len() <= share || !self.shared.session.contended() {
            return;
        }
        let mut peers: Vec<(SocketAddr, (bool, bool, bool))> = (self.peers.iter())
            .map(|(addr, peer)| (*addr, (!peer.inflight.is_empty(), peer.round_down > 0, peer.peer_interested && !peer.choking_them)))
            .collect();
        peers.sort_by_key(|(_, use_of_it)| *use_of_it);
        for (addr, _) in peers.into_iter().take((self.live.len() - share).min(YIELD_AT_ONCE)) {
            debug!(%addr, "giving up a connection for a torrent that has none to spare");
            self.drop_peer(addr);
        }
    }

    fn connect_more(&mut self) {
        let share = self.shared.session.share();
        let complete = self.complete();
        let most = if complete { MAX_OUTGOING_SEEDING } else { MAX_OUTGOING };
        while self.live.len() < most && !self.candidates.is_empty() {
            if complete && self.candidates.front().is_some_and(|addr| self.full.contains(addr)) {
                self.candidates.pop_front();
                continue;
            }
            // The session limits connections across all torrents. When
            // they run out, a torrent with less than its share says so,
            // and one with more leaves what comes free to the others.
            if self.live.len() >= share && self.shared.session.contended() {
                break;
            }
            let Some(slot) = self.shared.session.slot() else {
                if self.live.len() < share {
                    self.shared.session.note_starved();
                }
                break;
            };
            let Some(addr) = self.candidates.pop_front() else { break };
            let obfuscated = self.prefer_obfuscation.remove(&addr);
            let other = self.others.remove(&addr);
            if self.live.insert(addr) {
                self.tasks.spawn(peer_task(addr, Origin::Outgoing { obfuscated, punched: false, other }, slot, self.shared.clone(), self.events.clone()));
            }
        }
    }

    /// Whether a peer that accepts connections at `target` is connected,
    /// whichever side opened the connection.
    fn connected_to(&self, target: &SocketAddr) -> bool {
        self.peers.iter().any(|(addr, peer)| addr == target || peer.listen == Some(*target))
    }

    /// Connects to the peers that asked for a rendezvous with us and did
    /// not get through in their time. Their router lets through what
    /// comes from our address since they sent to it; where ours gave what
    /// we sent another port than the one they tried, theirs may still take
    /// our request when it did not take us for the one they had tried.
    fn return_rendezvous(&mut self) {
        let due: Vec<(SocketAddr, Instant)> =
            self.returning.iter().filter(|(_, since)| since.elapsed() >= RENDEZVOUS_RETURN).map(|(addr, since)| (*addr, *since)).collect();
        for (target, since) in due {
            // An attempt of our own that is still under way is waited for,
            // for as long as the peer waits for us.
            let connected = self.connected_to(&target);
            if !connected && self.live.contains(&target) && since.elapsed() < RENDEZVOUS_PATIENCE {
                continue;
            }
            self.returning.remove(&target);
            if connected || self.live.contains(&target) || self.live.len() >= MAX_PEERS || !self.shared.session.may_connect(&target) {
                continue;
            }
            let Some(slot) = self.shared.session.slot() else { continue };
            debug!(%target, "the peer that asked for a rendezvous did not connect; trying from this side");
            self.live.insert(target);
            let origin = Origin::Outgoing { obfuscated: false, punched: true, other: self.others.remove(&target) };
            self.tasks.spawn(peer_task(target, origin, slot, self.shared.clone(), self.events.clone()));
        }
    }

    /// Closes connections where the session has more than a lowered
    /// limit allows: first those nothing is asked of, and of them those
    /// from which nothing came for longest.
    fn shed(&mut self) {
        let excess = self.shared.session.excess(self.peers.len());
        if excess == 0 {
            return;
        }
        let mut peers: Vec<(bool, Instant, SocketAddr)> = self.peers.iter().map(|(addr, peer)| (!peer.inflight.is_empty(), peer.last_data, *addr)).collect();
        peers.sort();
        for (_, _, addr) in peers.into_iter().take(excess) {
            debug!(%addr, "closing a connection beyond the lowered limit");
            self.drop_peer(addr);
        }
    }

    fn on_tick(&mut self) {
        self.return_rendezvous();
        self.shed();
        let unanswered = |held: &Held| held.since.elapsed() > HELD_PATIENCE || !self.peers.contains_key(&held.asked);
        let unanswered: Vec<u32> = self.held.iter().filter(|(_, held)| unanswered(held)).map(|(index, _)| *index).collect();
        unanswered.into_iter().for_each(|index| self.let_go(index));
        // Picks up what a rejected request left idle.
        self.fill_all();
        let snubbed: Vec<SocketAddr> =
            self.peers.iter().filter(|(_, p)| !p.inflight.is_empty() && p.last_data.elapsed() > SNUB_TIMEOUT).map(|(addr, _)| *addr).collect();
        for addr in snubbed {
            debug!(%addr, "dropping snubbed peer");
            self.drop_peer(addr);
        }
        if self.complete() {
            let full: Vec<(SocketAddr, Option<SocketAddr>)> =
                self.peers.iter().filter(|(_, peer)| peer.has.is_full()).map(|(addr, peer)| (*addr, peer.listen)).collect();
            for (addr, listen) in full {
                if let Some(listen) = listen {
                    if self.full.len() >= MAX_KNOWN_FULL {
                        self.full.clear();
                    }
                    self.full.insert(listen);
                }
                if let Some(listen) = listen.filter(|listen| self.seeds.len() < MAX_PEERS && !self.seeds.contains(listen)) {
                    self.seeds.push(listen);
                }
                self.drop_peer(addr);
            }
        }
        for addr in self.peers.keys().copied().collect::<Vec<_>>() {
            self.exchange_peers(addr);
        }
        // Once the download rests, note what the files look like.
        if self.complete() && !self.stamped && !self.stamping && self.active.is_empty() {
            self.stamping = true;
            let (shared, events) = (self.shared.clone(), self.events.clone());
            self.tasks.spawn(async move {
                if let Ok(Ok(stamps)) = spawn_blocking(move || shared.storage.stamps()).await {
                    let _ = events.send(Event::Stamped(stamps)).await;
                }
            });
        }
        self.yield_connections();
        // Candidates may have been waiting for a free connection slot.
        self.connect_more();
        let short_of_peers = !self.complete() && self.live.len() < FEW_PEERS && self.candidates.is_empty();
        if short_of_peers && self.early_announce.elapsed() >= EARLY_ANNOUNCE_INTERVAL {
            self.early_announce = Instant::now();
            self.shared.reannounce.notify_waiters();
        }
        self.ticks += 1;
        self.rechoke(self.ticks % 3 == 0);
        self.fill_all();
    }

    /// The choking algorithm: unchoke the interested peers with the best
    /// transfer rate over the last round (download rate while leeching,
    /// upload rate while seeding), plus one optimistic unchoke that rotates
    /// so that new peers get a chance to prove themselves.
    fn rechoke(&mut self, rotate_optimistic: bool) {
        let seeding = self.complete();
        let mut ranked: Vec<(u64, SocketAddr)> = Vec::new();
        for (addr, peer) in &mut self.peers {
            let uploaded = peer.uploaded.load(Ordering::Relaxed);
            let rate = if seeding { uploaded - peer.uploaded_mark } else { peer.round_down };
            peer.uploaded_mark = uploaded;
            peer.round_down = 0;
            if peer.peer_interested {
                ranked.push((rate, *addr));
            }
        }
        ranked.sort_unstable_by_key(|&(rate, _)| std::cmp::Reverse(rate));
        let mut unchoked: HashSet<SocketAddr> = ranked.iter().take(UPLOAD_SLOTS).map(|(_, addr)| *addr).collect();

        let others: Vec<SocketAddr> = ranked.iter().skip(UPLOAD_SLOTS).map(|(_, addr)| *addr).collect();
        if rotate_optimistic || !self.optimistic.is_some_and(|addr| others.contains(&addr)) {
            self.optimistic = (!others.is_empty()).then(|| others[rand::random_range(0..others.len())]);
        }
        unchoked.extend(self.optimistic);

        let mut dropped = Vec::new();
        for (addr, peer) in &mut self.peers {
            let choke = !unchoked.contains(addr);
            if choke != peer.choking_them {
                peer.choking_them = choke;
                if choke {
                    // What the peer asked for so far is no longer owed.
                    peer.cancelled.chokes.fetch_add(1, Ordering::Relaxed);
                    peer.cancelled.blocks.lock().expect("cancel lock").clear();
                }
                if !peer.send(if choke { Message::Choke } else { Message::Unchoke }) {
                    dropped.push(*addr);
                }
            }
        }
        dropped.into_iter().for_each(|addr| self.drop_peer(addr));
    }

    /// Forgets a peer and returns its outstanding blocks to the pool. The
    /// connection task ends once its command channel is dropped here.
    fn drop_peer(&mut self, addr: SocketAddr) {
        let Some(peer) = self.peers.remove(&addr) else { return };
        for index in peer.has.ones() {
            self.availability[index as usize] -= 1;
        }
        release(&mut self.active, &peer.inflight, addr);
        self.fill_all();
    }

    /// Handles a peer message. Returns `false` if the peer misbehaved or
    /// cannot keep up and must be dropped.
    fn on_message(&mut self, addr: SocketAddr, message: Message) -> bool {
        if let Message::Extended { id, payload } = &message {
            return self.on_extended(addr, *id, payload);
        }
        // Unchoke immediately if an upload slot is free, rather than making
        // the peer wait for the next choking round.
        let free_slot = self.peers.values().filter(|p| p.peer_interested && !p.choking_them).count() <= UPLOAD_SLOTS;
        let Some(peer) = self.peers.get_mut(&addr) else {
            return true; // late message from a peer already dropped
        };
        let all = message == Message::HaveAll;
        // A peer that has everything is of no use once we want nothing
        // more, and we are of none to it.
        let complete = self.satisfied.is_full();
        match message {
            Message::Choke => {
                peer.choking_us = true;
                if peer.fast && !peer.inflight.is_empty() {
                    // With the fast extension the peer answers each open
                    // request itself, with the block or a rejection.
                    return true;
                }
                release(&mut self.active, &peer.inflight, addr);
                peer.inflight.clear();
                self.fill_all();
                return true;
            }
            Message::Unchoke => peer.choking_us = false,
            Message::Interested => {
                peer.peer_interested = true;
                if peer.choking_them && free_slot {
                    peer.choking_them = false;
                    return peer.send(Message::Unchoke);
                }
                return true;
            }
            Message::NotInterested => {
                peer.peer_interested = false;
                if !peer.choking_them {
                    // Its upload slot is free for others at once, and what
                    // it asked for so far is no longer owed.
                    peer.choking_them = true;
                    peer.cancelled.chokes.fetch_add(1, Ordering::Relaxed);
                    peer.cancelled.blocks.lock().expect("cancel lock").clear();
                    return peer.send(Message::Choke);
                }
                return true;
            }
            Message::Have(index) => {
                if index >= self.have.len() {
                    return false;
                }
                if !peer.has.get(index) {
                    peer.has.set(index);
                    self.availability[index as usize] += 1;
                }
            }
            Message::Bitfield(bytes) => {
                let Some(bits) = Bitfield::from_bytes(&bytes, self.have.len()) else {
                    return false;
                };
                for index in peer.has.ones() {
                    self.availability[index as usize] -= 1;
                }
                for index in bits.ones() {
                    self.availability[index as usize] += 1;
                }
                peer.has = bits;
                // Two seeds have nothing for each other. The address the
                // peer can be reached at is remembered in case more files
                // are selected later; one that connected to us may still
                // be about to say it, so the next tick lets it go.
                if complete
                    && peer.has.is_full()
                    && let Some(listen) = peer.listen
                {
                    if self.full.len() >= MAX_KNOWN_FULL {
                        self.full.clear();
                    }
                    self.full.insert(listen);
                    if self.seeds.len() < MAX_PEERS && !self.seeds.contains(&listen) {
                        self.seeds.push(listen);
                    }
                    return false;
                }
            }
            Message::HaveAll | Message::HaveNone => {
                let mut bits = Bitfield::new(self.have.len());
                if all {
                    (0..bits.len()).for_each(|index| bits.set(index));
                }
                for index in peer.has.ones() {
                    self.availability[index as usize] -= 1;
                }
                for index in bits.ones() {
                    self.availability[index as usize] += 1;
                }
                peer.has = bits;
                // Two seeds have nothing for each other. The address the
                // peer can be reached at is remembered in case more files
                // are selected later; one that connected to us may still
                // be about to say it, so the next tick lets it go.
                if complete
                    && peer.has.is_full()
                    && let Some(listen) = peer.listen
                {
                    if self.full.len() >= MAX_KNOWN_FULL {
                        self.full.clear();
                    }
                    self.full.insert(listen);
                    if self.seeds.len() < MAX_PEERS && !self.seeds.contains(&listen) {
                        self.seeds.push(listen);
                    }
                    return false;
                }
            }
            Message::Reject(block) => {
                let Some(position) = peer.inflight.iter().position(|b| *b == block) else {
                    return true; // not asked for, or given up already
                };
                peer.inflight.swap_remove(position);
                if peer.choking_us {
                    // What it allowed while choking us it allows no more.
                    peer.allowed_in.remove(&block.index);
                    release_block(&mut self.active, block);
                    return true;
                }
                peer.rejects += 1;
                if peer.rejects > MAX_REJECTS {
                    return false; // unchoked, yet it serves nothing
                }
                if !peer.inflight.is_empty() {
                    release_block(&mut self.active, block);
                    return true;
                }
                // Nothing is owed by this peer any more: others may take
                // over its pieces. It is asked again at the next tick
                // rather than at once, so that a peer which keeps
                // rejecting is not asked in a tight loop.
                release(&mut self.active, &[block], addr);
                for other in self.peers.keys().copied().filter(|other| *other != addr).collect::<Vec<_>>() {
                    if !self.fill(other) {
                        self.drop_peer(other);
                    }
                }
                return true;
            }
            // Advice we do not act on: pieces are picked by rarity.
            Message::Suggest(_) => return true,
            // A piece that may be asked for while the peer chokes us.
            Message::AllowedFast(index) => {
                if !peer.fast || index >= self.have.len() || peer.allowed_in.len() >= MAX_ALLOWED_FAST {
                    return true;
                }
                peer.allowed_in.insert(index);
            }
            Message::Request(block) => {
                if peer.choking_them {
                    // One of the few pieces the peer may have regardless,
                    // each once.
                    let allowed = peer.allowed_out.contains(&block.index) && u64::from(block.length) <= peer.allowed_budget;
                    if !allowed {
                        // Raced with our choke. With the fast extension the
                        // peer is told that nothing will come.
                        if peer.fast {
                            let _ = peer.send(Message::Reject(block));
                        }
                        return true;
                    }
                }
                let valid = self.have.get(block.index)
                    && (1..=MAX_REQUEST_LENGTH).contains(&block.length)
                    && block.begin.checked_add(block.length).is_some_and(|end| end <= self.meta.piece_len(block.index));
                if !valid {
                    return false;
                }
                if peer.choking_them {
                    peer.allowed_budget -= u64::from(block.length);
                }
                // A new request for a block replaces an earlier cancellation.
                peer.cancelled.blocks.lock().expect("cancel lock").remove(&block);
                // If the queue is full the request is dropped; the peer will ask again.
                let _ = peer.tx.try_send(Command::Serve(block, peer.cancelled.chokes.load(Ordering::Relaxed)));
                return true;
            }
            Message::Piece { index, begin, data } => {
                let wanted = |b: &Block| b.index == index && b.begin == begin && b.length as usize == data.len();
                let Some(position) = peer.inflight.iter().position(wanted) else {
                    return true; // unsolicited or already released; ignore
                };
                peer.inflight.swap_remove(position);
                peer.last_data = Instant::now();
                peer.arrived.1 += 1;
                let since = peer.arrived.0.elapsed().as_secs_f64();
                if since >= 1.0 {
                    let wanted = (f64::from(peer.arrived.1) / since * PIPELINE_SECONDS) as usize;
                    peer.depth = wanted.clamp(PIPELINE, MAX_PIPELINE).min(peer.reqq);
                    peer.arrived = (Instant::now(), 0);
                }
                peer.rejects = 0;
                peer.round_down += data.len() as u64;
                peer.downloaded += data.len() as u64;
                self.shared.downloaded.fetch_add(data.len() as u64, Ordering::Relaxed);
                if let Some(piece) = self.active.get_mut(&index).filter(|p| !p.verifying) {
                    let begin = begin as usize;
                    piece.buf[begin..begin + data.len()].copy_from_slice(&data);
                    piece.sources[begin / BLOCK_SIZE as usize] = Some(addr.ip());
                    piece.blocks[begin / BLOCK_SIZE as usize] = BlockState::Done;
                    if piece.blocks.iter().all(|b| *b == BlockState::Done) {
                        self.verify(index);
                    }
                }
                // In endgame mode others were asked for the same block.
                let block = Block { index, begin, length: data.len() as u32 };
                for (other, peer) in &mut self.peers {
                    if *other != addr
                        && let Some(position) = peer.inflight.iter().position(|b| *b == block)
                    {
                        peer.inflight.swap_remove(position);
                        peer.send(Message::Cancel(block));
                        self.endgame.2 += 1;
                    }
                }
            }
            Message::Cancel(block) => {
                // The block may be waiting in the peer's queue; its
                // connection task skips it there.
                let mut cancelled = peer.cancelled.blocks.lock().expect("cancel lock");
                if cancelled.len() < MAX_CANCELLED {
                    cancelled.insert(block);
                }
                return true;
            }
            // The hashes between a piece and its file's root are not
            // handed out; a peer that needs them is told so at once and
            // asks another.
            Message::HashRequest(request) => {
                if let Some(peer) = self.peers.get_mut(&addr) {
                    if peer.hash_window.0.elapsed() >= Duration::from_secs(60) {
                        peer.hash_window = (Instant::now(), 0);
                    }
                    // The hashes of the blocks of a piece we have are
                    // worked out from the piece, off this task.
                    // A torrent with both kinds of hashes that is read the
                    // older way answers from its other reading.
                    let trees = self.meta.twin.as_deref().unwrap_or(&self.meta);
                    let blocks_of = trees.piece_of_block_request(&request).filter(|piece| self.have.get(*piece));
                    peer.hash_window.1 += if blocks_of.is_some() { BLOCK_HASHES_COST } else { 1 };
                    let within = peer.hash_window.1 <= HASH_REQUESTS_PER_MINUTE;
                    if let Some(piece) = blocks_of.filter(|_| within) {
                        let (meta, shared, tx) = (self.meta.clone(), self.shared.clone(), peer.tx.clone());
                        self.tasks.spawn(async move {
                            let asked = request.clone();
                            let answer = spawn_blocking(move || {
                                let trees = meta.twin.as_deref().unwrap_or(&meta);
                                let mut data = vec![0u8; trees.piece_len(piece) as usize];
                                shared.storage.read(piece_offset(trees, piece), &mut data).ok()?;
                                trees.block_hashes(&asked, piece, &data)
                            });
                            let reply = match answer.await {
                                Ok(Some(answer)) => Message::Hashes(answer),
                                _ => Message::HashReject(request),
                            };
                            let _ = tx.send(Command::Send(reply)).await;
                        });
                        return true;
                    }
                    let answer = trees.answer_hash_request(&request).filter(|_| within);
                    peer.send(match answer {
                        Some(answer) => Message::Hashes(answer),
                        None => Message::HashReject(request),
                    });
                }
                return true;
            }
            Message::Hashes(answer) => {
                self.on_block_hashes(addr, &answer[..48], Some(&answer));
                return true;
            }
            Message::HashReject(request) => {
                self.on_block_hashes(addr, &request, None);
                return true;
            }
            Message::KeepAlive | Message::Extended { .. } | Message::Unknown(_) => return true,
        }
        self.update_interest(addr) && self.fill(addr)
    }

    /// Works out the order in which new pieces are started: those of
    /// high-priority files first, then the rarest with ties in random
    /// order, or simply the first that is missing. Looking through every
    /// piece for each new one would be slow for large torrents, so the
    /// order is kept for a while; pieces finished since are skipped.
    fn replan(&mut self, sequential: bool, edges_first: bool) {
        let started = Instant::now();
        let mut plan: Vec<u32> = (0..self.have.len()).filter(|&index| !self.satisfied.get(index)).collect();
        let (rank, edges) = (&self.rank, &self.edges);
        let rank = |index: u32| if edges_first && edges.get(index) { RANK_EDGE } else { rank[index as usize] };
        if sequential {
            plan.sort_by_key(|&index| rank(index));
        } else {
            plan.shuffle(&mut rand::rng());
            plan.sort_by_key(|&index| (rank(index), self.availability[index as usize]));
        }
        self.plan = plan;
        self.plan_sequential = sequential;
        self.plan_edges = edges_first;
        self.plan_stale = false;
        self.plan_at = Instant::now();
        // The larger the torrent, the longer the order is kept.
        self.plan_age = PLAN_AGE.max(started.elapsed() * 20);
    }

    fn update_interest(&mut self, addr: SocketAddr) -> bool {
        let Some(peer) = self.peers.get_mut(&addr) else { return true };
        let wanted = peer.has.has_any_missing_from(&self.satisfied);
        if wanted == peer.interested {
            return true;
        }
        peer.interested = wanted;
        peer.send(if wanted { Message::Interested } else { Message::NotInterested })
    }

    /// Tops up the peer's request pipeline. Returns `false` if the peer's
    /// command queue is full, in which case it must be dropped.
    fn fill(&mut self, addr: SocketAddr) -> bool {
        // Endgame: every missing piece is already being downloaded.
        let needed = (self.have.len() - self.satisfied.count_ones()) as usize;
        let endgame = needed > 0 && self.active.len() >= needed;
        if endgame != self.endgame.0 {
            self.endgame.0 = endgame;
            debug!(on = endgame, pieces_missing = needed, asked_twice = self.endgame.1, cancelled = self.endgame.2, "endgame mode");
        }
        let sequential = self.shared.tuning.sequential.load(Ordering::Relaxed);
        // Nothing can be asked of a peer that chokes us and allows no
        // piece regardless, has nothing we lack, or has been asked for
        // enough. A download in order takes no piece out of turn, so it
        // leaves the allowed ones alone.
        let idle = |peer: &Peer| {
            (peer.choking_us && (sequential || peer.allowed_in.is_empty())) || !peer.interested || peer.inflight.len() >= peer.depth.max(ENDGAME_PIPELINE)
        };
        if self.peers.get(&addr).is_none_or(idle) {
            return true;
        }
        let edges_first = self.shared.tuning.edges_first.load(Ordering::Relaxed);
        let changed = self.plan_sequential != sequential || self.plan_edges != edges_first;
        if !endgame && (self.plan_stale || changed || self.plan_at.elapsed() > self.plan_age) {
            self.replan(sequential, edges_first);
        }
        // In endgame no piece is left to start.
        let plan: &[u32] = if endgame { &[] } else { &self.plan };
        let Some(peer) = self.peers.get_mut(&addr) else { return true };
        // While it chokes us, only the pieces it allows count as its own.
        let allowed = peer.choking_us.then(|| {
            let mut allowed = Bitfield::new(peer.has.len());
            peer.allowed_in.iter().filter(|index| peer.has.get(**index)).for_each(|index| allowed.set(*index));
            allowed
        });
        // Requests never take up the whole command queue: what the peer
        // asks of us goes through it as well.
        while peer.inflight.len() < peer.depth && peer.tx.capacity() > COMMAND_QUEUE / 4 {
            let single = |index: u32| self.suspects.contains_key(&index).then_some(addr);
            let picked = pick(&mut self.active, &self.satisfied, plan, allowed.as_ref().unwrap_or(&peer.has), &self.meta, addr, single);
            let Some(block) = picked else {
                break;
            };
            if peer.inflight.is_empty() {
                peer.last_data = Instant::now();
            }
            peer.inflight.push(block);
            if !peer.send(Message::Request(block)) {
                return false;
            }
        }
        // Rather than wait for a slow peer to deliver the last blocks, ask
        // this one for them as well; the first copy to arrive wins.
        while endgame && !peer.choking_us && peer.inflight.len() < ENDGAME_PIPELINE {
            let Some(block) = pick_duplicate(&self.active, &peer.has, &peer.inflight, &self.meta) else { break };
            if peer.inflight.is_empty() {
                peer.last_data = Instant::now();
            }
            peer.inflight.push(block);
            self.endgame.1 += 1;
            if !peer.send(Message::Request(block)) {
                return false;
            }
        }
        true
    }

    fn fill_all(&mut self) {
        let addrs: Vec<SocketAddr> = self.peers.keys().copied().collect();
        for addr in addrs {
            if !self.fill(addr) {
                self.drop_peer(addr);
            }
        }
    }

    /// Hashes a fully received piece off the async threads and, if it is
    /// correct, writes it to disk. The outcome returns as `Event::Verified`.
    fn verify(&mut self, index: u32) {
        let Some(piece) = self.active.get_mut(&index) else { return };
        piece.verifying = true;
        let data = std::mem::take(&mut piece.buf);
        let suspect = self.suspects.contains_key(&index);
        let (meta, shared, events) = (self.meta.clone(), self.shared.clone(), self.events.clone());
        self.tasks.spawn(async move {
            let job = spawn_blocking(move || {
                // For BitTorrent v2 the digests are the start of what the
                // file's tree holds for each block.
                let short = |block: &[u8]| -> [u8; 20] {
                    match meta.is_v2() {
                        true => sha2::Sha256::digest(block)[..20].try_into().expect("20 bytes"),
                        false => Sha1::digest(block).into(),
                    }
                };
                let digests = || data.chunks(BLOCK_SIZE as usize).map(short).collect();
                if !meta.piece_matches(index, &data) {
                    let digests = digests();
                    return Ok((false, digests, meta.is_v2().then_some(data)));
                }
                shared.storage.write(piece_offset(&meta, index), &data)?;
                Ok((true, if suspect { digests() } else { Vec::new() }, None))
            });
            let result = job.await.unwrap_or_else(|e| Err(std::io::Error::other(e)));
            let _ = events.send(Event::Verified { index, result }).await;
        });
    }
}

/// A readable client name from an Azureus-style peer id such as
/// `-TR4060-…`; other ids are untrusted bytes and yield "Unknown".
fn client_name(peer_id: &[u8; 20]) -> String {
    let known = [
        ("AT", "Athelion"),
        ("A2", "aria2"),
        ("AZ", "Vuze"),
        ("BI", "BiglyBT"),
        ("BT", "BitTorrent"),
        ("DE", "Deluge"),
        ("KT", "KTorrent"),
        ("LT", "libtorrent"),
        ("lt", "libtorrent"),
        ("qB", "qBittorrent"),
        ("TR", "Transmission"),
        ("UT", "uTorrent"),
        ("UW", "uTorrent Web"),
        ("WW", "WebTorrent"),
    ];
    let valid = peer_id[0] == b'-' && peer_id[7] == b'-' && peer_id[1..7].iter().all(u8::is_ascii_alphanumeric);
    if !valid {
        return "Unknown".to_owned();
    }
    let code = std::str::from_utf8(&peer_id[1..3]).unwrap_or_default();
    let version: Vec<String> = peer_id[3..7].iter().map(|b| (*b as char).to_string()).collect();
    match known.iter().find(|(known, _)| *known == code) {
        Some((_, name)) => format!("{name} {}", version.join(".")),
        None => format!("{code} {}", version.join(".")),
    }
}

/// Returns requested blocks to the pool after a choke or disconnect.
/// A piece that only this peer was to supply is started afresh.
fn release(active: &mut HashMap<u32, ActivePiece>, blocks: &[Block], addr: SocketAddr) {
    active.retain(|_, piece| piece.verifying || piece.owner != Some(addr));
    for block in blocks {
        if let Some(piece) = active.get_mut(&block.index) {
            let state = &mut piece.blocks[(block.begin / BLOCK_SIZE) as usize];
            if *state == BlockState::Requested {
                *state = BlockState::Missing;
            }
        }
    }
}

/// Makes one requested block available to be asked for again.
fn release_block(active: &mut HashMap<u32, ActivePiece>, block: Block) {
    if let Some(piece) = active.get_mut(&block.index) {
        let state = &mut piece.blocks[(block.begin / BLOCK_SIZE) as usize];
        if *state == BlockState::Requested {
            *state = BlockState::Missing;
        }
    }
}

fn block_at(meta: &Metainfo, index: u32, slot: usize) -> Block {
    let begin = slot as u32 * BLOCK_SIZE;
    Block { index, begin, length: BLOCK_SIZE.min(meta.data_len(index) - begin) }
}

/// How a connection is opened: as the session is set up, except that a
/// peer said to prefer obfuscation is offered it first where it would
/// otherwise be dialled in the clear. Such a peer may refuse anything else.
/// The pieces a peer at `ip` may fetch while choked (BEP 6): up to
/// [`ALLOWED_FAST`] of them, the same ones for every address in its /24
/// network and for nobody else.
fn allowed_fast(ip: std::net::Ipv4Addr, info_hash: &[u8; 20], pieces: u32) -> Vec<u32> {
    let wanted = ALLOWED_FAST.min(pieces as usize);
    let mut seed = (u32::from(ip) & 0xffff_ff00).to_be_bytes().to_vec();
    seed.extend(info_hash);
    let mut allowed = Vec::with_capacity(wanted);
    while allowed.len() < wanted {
        seed = Sha1::digest(&seed).to_vec();
        for part in seed.chunks_exact(4) {
            let index = u32::from_be_bytes(part.try_into().expect("4 bytes")) % pieces;
            if allowed.len() < wanted && !allowed.contains(&index) {
                allowed.push(index);
            }
        }
    }
    allowed
}

fn outgoing_mode(session: mse::Encryption, peer_prefers: bool) -> mse::Encryption {
    match (session, peer_prefers) {
        (mse::Encryption::Allow, true) => mse::Encryption::Prefer,
        (mode, _) => mode,
    }
}

/// The queue with the addresses named moved to its front; the order within
/// each part stays.
fn moved_to_front(queue: VecDeque<SocketAddr>, named: &[SocketAddr]) -> VecDeque<SocketAddr> {
    let (mut front, back): (VecDeque<SocketAddr>, VecDeque<SocketAddr>) = queue.into_iter().partition(|addr| named.contains(addr));
    front.extend(back);
    front
}

/// Reads every piece from disk and tells which match their hashes. One
/// thread reads, in order, and a few others hash what it read, as hashing
/// is the slower of the two on a fast disk; at most twice as many pieces
/// as there are hashing threads are held at a time.
fn check_pieces(storage: &Storage, meta: &Metainfo, cancelled: &AtomicBool, progress: &watch::Sender<Progress>) -> std::io::Result<Bitfield> {
    let count = meta.pieces.len() as u32;
    let hashers = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, CHECK_HASHERS);
    let (work, queue) = std::sync::mpsc::sync_channel::<(u32, Vec<u8>)>(hashers);
    let queue = Mutex::new(queue);
    let (verdicts, results) = std::sync::mpsc::channel::<(u32, Option<u64>)>();
    let mut have = Bitfield::new(count);
    let (mut checked, mut pieces_done, mut bytes_done) = (0u32, 0u32, 0u64);
    let mut note = |(index, matched): (u32, Option<u64>), have: &mut Bitfield| {
        checked += 1;
        if let Some(length) = matched {
            have.set(index);
            pieces_done += 1;
            bytes_done += length;
        }
        if checked % CHECK_REPORT_EVERY == 0 || checked == count {
            progress.send_modify(|p| (p.checked, p.pieces_done, p.bytes_done) = (checked, pieces_done, bytes_done));
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..hashers {
            let (queue, verdicts) = (&queue, verdicts.clone());
            scope.spawn(move || {
                loop {
                    let next = queue.lock().expect("check queue lock").recv();
                    let Ok((index, data)) = next else { break };
                    let matched = meta.piece_matches(index, &data).then_some(data.len() as u64);
                    if verdicts.send((index, matched)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(verdicts);
        let read = (|| {
            for index in 0..count {
                if cancelled.load(Ordering::Relaxed) {
                    return Err(std::io::Error::other("the check was stopped"));
                }
                let mut data = vec![0u8; meta.piece_len(index) as usize];
                storage.read(piece_offset(meta, index), &mut data)?;
                if work.send((index, data)).is_err() {
                    return Err(std::io::Error::other("the check ended early"));
                }
                while let Ok(verdict) = results.try_recv() {
                    note(verdict, &mut have);
                }
            }
            Ok(())
        })();
        // The hashing threads end when there is no more work.
        drop(work);
        for verdict in &results {
            note(verdict, &mut have);
        }
        read
    })?;
    Ok(have)
}

/// The tiers to announce to: at most [`MAX_TIERS`] at a time. Where a
/// torrent names more, the trackers of the further tiers join the last
/// one, where they are tried in turn when those before them fail, so that
/// none is left out.
fn fold_tiers(tiers: Vec<Vec<String>>) -> Vec<Vec<String>> {
    let mut tiers: Vec<Vec<String>> = tiers.into_iter().filter(|urls| !urls.is_empty()).collect();
    if tiers.len() > MAX_TIERS {
        let further: Vec<String> = tiers.drain(MAX_TIERS..).flatten().collect();
        let last = &mut tiers[MAX_TIERS - 1];
        for url in further {
            if !last.contains(&url) {
                last.push(url);
            }
        }
    }
    tiers
}

/// For endgame mode: a block that another peer was asked for and has not
/// delivered, which this peer has and was not asked for yet.
fn pick_duplicate(active: &HashMap<u32, ActivePiece>, peer_has: &Bitfield, inflight: &[Block], meta: &Metainfo) -> Option<Block> {
    let shared = active.iter().filter(|(index, piece)| !piece.verifying && piece.owner.is_none() && peer_has.get(**index));
    shared.into_iter().find_map(|(&index, piece)| {
        let pending = piece.blocks.iter().enumerate().filter(|(_, state)| **state == BlockState::Requested);
        pending.map(|(slot, _)| block_at(meta, index, slot)).find(|block| !inflight.contains(block))
    })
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

const WEB_SEED_OWNER: SocketAddr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0);
/// Web seeds used at once; each fetches one piece at a time.
const MAX_WEB_SEEDS_USED: usize = 3;
/// Failures in a row after which a web seed is given up.
const WEB_SEED_ATTEMPTS: u32 = 5;
const WEB_SEED_RETRY: Duration = Duration::from_secs(10);
/// How long a web seed that failed that often is left alone. After it,
/// one more failure sends it to rest again.
const WEB_SEED_REST: Duration = Duration::from_secs(600);
/// How long a web seed waits when there is no piece for it to fetch.
const WEB_SEED_IDLE: Duration = Duration::from_secs(5);

/// The address of file number `file` below a web seed's address (BEP 19):
/// for a single file the address itself, or the name appended to one that
/// ends in a slash; otherwise the torrent's name and the file's path.
fn web_seed_url(base: &str, meta: &Metainfo, file: usize) -> String {
    let encode = |text: &str| -> String {
        let keep = |byte: &u8| byte.is_ascii_alphanumeric() || b"-._~".contains(byte);
        text.bytes().map(|byte| if keep(&byte) { (byte as char).to_string() } else { format!("%{byte:02X}") }).collect()
    };
    let entry = &meta.files[file];
    // By the name the torrent gives the file, wherever it is kept.
    let single = meta.files.len() == 1 && entry.named() == std::path::Path::new(&meta.name);
    if single && !base.ends_with('/') {
        return base.to_owned();
    }
    let mut url = base.to_owned();
    if !url.ends_with('/') {
        url.push('/');
    }
    let parts: Vec<String> = entry.named().iter().map(|part| encode(&part.to_string_lossy())).collect();
    url.push_str(&parts.join("/"));
    url
}

/// Fetches one piece from a web seed, file by file. Padding files are not
/// asked for; they are zeros.
async fn fetch_web_piece(url: &str, meta: &Metainfo, shared: &Shared, index: u32, count: &(dyn Fn(usize) + Sync)) -> Result<Vec<u8>, tracker::Error> {
    let length = meta.piece_len(index) as usize;
    let start = piece_offset(meta, index);
    let end = start + length as u64;
    // The limits are waited for part by part as the answer comes in, as
    // for a peer: the server is read no faster than they allow.
    let group = shared.tuning.group();
    let mut limits = vec![&shared.tuning.down, &shared.session.down];
    limits.extend(group.as_ref().map(RateGroup::down));
    let mut data = vec![0u8; length];
    for (file, entry) in meta.files.iter().enumerate() {
        let (from, to) = (start.max(entry.offset), end.min(entry.offset + entry.length));
        if from >= to || entry.padding {
            continue;
        }
        let part = shared.session.trackers.fetch_range(&web_seed_url(url, meta, file), from - entry.offset, (to - from) as usize, &limits, count).await?;
        data[(from - start) as usize..(to - start) as usize].copy_from_slice(&part);
    }
    Ok(data)
}

/// Downloads pieces from one web seed for as long as the torrent is
/// downloading, one at a time, and hands them to the actor to be checked.
async fn web_seed_loop(
    seed: usize,
    url: String,
    meta: Arc<Metainfo>,
    shared: Arc<Shared>,
    events: mpsc::Sender<Event>,
    mut phase: watch::Receiver<Phase>,
    status: Arc<Mutex<Vec<WebSeedInfo>>>,
) {
    let note = |state: WebSeedState, delivered: bool| {
        if let Some(info) = status.lock().expect("web seed status lock").get_mut(seed) {
            info.state = state;
            info.pieces += u32::from(delivered);
        }
    };
    let mut failures = 0;
    loop {
        let stopped = match phase.wait_for(|phase| !matches!(phase, Phase::Seeding)).await {
            Ok(phase) => matches!(*phase, Phase::Stopped),
            Err(_) => true,
        };
        if stopped {
            return;
        }
        let (reply, answer) = oneshot::channel();
        if events.send(Event::WebWant { seed, reply }).await.is_err() {
            return;
        }
        let Ok(Some(index)) = answer.await else {
            tokio::time::sleep(WEB_SEED_IDLE).await;
            continue;
        };
        note(WebSeedState::Fetching, false);
        let count = |part: usize| {
            if let Some(info) = status.lock().expect("web seed status lock").get_mut(seed) {
                info.bytes += part as u64;
            }
        };
        let fetched = fetch_web_piece(&url, &meta, &shared, index, &count).await;
        let reason = fetched.as_ref().err().map(|error| match error {
            tracker::Error::Served(what) => (*what).to_owned(),
            other => other.to_string().chars().filter(|c| !c.is_control()).take(200).collect(),
        });
        if let Err(error) = &fetched {
            failures += 1;
            debug!(%error, index, failures, "a web seed could not deliver a piece");
        } else {
            failures = 0;
        }
        if let Some(info) = status.lock().expect("web seed status lock").get_mut(seed) {
            info.error = reason;
        }
        let (verdict, outcome) = oneshot::channel();
        if events.send(Event::WebPiece { seed, index, data: fetched.ok(), verdict }).await.is_err() {
            return;
        }
        // A seed whose piece fails its hash check is not asked again. No
        // answer means that the piece was not checked at all.
        let outcome = outcome.await;
        if outcome == Ok(false) {
            note(WebSeedState::Dropped, false);
            return;
        }
        if failures >= WEB_SEED_ATTEMPTS {
            // It may only be down for a while.
            warn!(seed, "a web seed failed repeatedly; it is left alone for a while");
            note(WebSeedState::Resting, false);
            tokio::time::sleep(WEB_SEED_REST).await;
            failures = WEB_SEED_ATTEMPTS - 1;
        } else if failures > 0 {
            note(WebSeedState::Failing, false);
            tokio::time::sleep(WEB_SEED_RETRY * failures).await;
        } else {
            note(WebSeedState::Idle, outcome == Ok(true));
        }
    }
}

/// Chooses the next block to request from a peer and marks it requested.
/// Pieces already in progress are finished first; otherwise the first
/// piece of `plan` that the peer has is started (see `Actor::replan`).
fn pick(
    active: &mut HashMap<u32, ActivePiece>,
    have: &Bitfield,
    plan: &[u32],
    peer_has: &Bitfield,
    meta: &Metainfo,
    addr: SocketAddr,
    owner_of: impl Fn(u32) -> Option<SocketAddr>,
) -> Option<Block> {
    for (&index, piece) in active.iter_mut() {
        if piece.verifying || !peer_has.get(index) || piece.owner.is_some_and(|owner| owner != addr) {
            continue;
        }
        if let Some(slot) = piece.blocks.iter().position(|b| *b == BlockState::Missing) {
            piece.blocks[slot] = BlockState::Requested;
            return Some(block_at(meta, index, slot));
        }
    }

    let index = plan.iter().copied().find(|&index| !have.get(index) && peer_has.get(index) && !active.contains_key(&index))?;

    // Padding at the end of a piece is not asked for: the buffer has it.
    let len = meta.piece_len(index);
    let mut blocks = vec![BlockState::Missing; meta.data_len(index).div_ceil(BLOCK_SIZE) as usize];
    blocks[0] = BlockState::Requested;
    let sources = vec![None; blocks.len()];
    active.insert(index, ActivePiece { buf: vec![0; len as usize], sources, owner: owner_of(index), blocks, verifying: false });
    Some(block_at(meta, index, 0))
}

enum Origin {
    /// Dialled from here. The peer may be said to prefer obfuscation, and
    /// may be one a rendezvous was arranged with, which uTP alone reaches.
    /// `other`: found under the torrent's other info-hash.
    Outgoing { obfuscated: bool, punched: bool, other: bool },
    /// Accepted by the session, which already read the peer's handshake:
    /// its id, whether it speaks the extension protocol and the fast
    /// extension, and whether it named the torrent's other info-hash.
    Incoming(Box<Link>, [u8; 20], bool, bool, bool),
    /// Greeted already, when it was asked for a magnet link's metadata.
    Adopted(Box<metadata::Kept>),
}

/// Runs one peer connection and always reports its end to the actor.
async fn peer_task(addr: SocketAddr, origin: Origin, slot: OwnedSemaphorePermit, shared: Arc<Shared>, events: mpsc::Sender<Event>) {
    if let Err(error) = peer_session(addr, origin, &shared, &events).await {
        debug!(%addr, %error, "peer connection ended");
    }
    drop(slot);
    let _ = events.send(Event::Disconnected { addr }).await;
}

async fn peer_session(addr: SocketAddr, origin: Origin, shared: &Arc<Shared>, events: &mpsc::Sender<Event>) -> Result<(), PeerError> {
    let other = match &origin {
        Origin::Outgoing { other, .. } | Origin::Incoming(.., other) => *other,
        Origin::Adopted(_) => false,
    };
    let info_hash = shared.hash(other);
    let ours = Handshake { reserved: RESERVED, info_hash, peer_id: shared.session.peer_id };
    let outgoing = match &origin {
        Origin::Outgoing { .. } => true,
        Origin::Incoming(..) => false,
        Origin::Adopted(kept) => kept.outgoing,
    };
    let mut heard = Vec::new();
    let greeted = matches!(origin, Origin::Adopted(_));
    let (link, peer_id, extended, fast) = match origin {
        Origin::Adopted(kept) => {
            let kept = *kept;
            heard = kept.heard;
            (kept.link, kept.peer_id, true, kept.fast)
        }
        Origin::Outgoing { obfuscated, punched, .. } => {
            let mode = outgoing_mode(shared.session.encryption(), obfuscated);
            let utp = shared.session.utp.as_ref();
            let mut only_utp = punched;
            let (stream, bytes) = loop {
                let mut stream = Box::new(mse::connect(addr, &info_hash, mode, utp, only_utp).await?);
                let mut bytes = [0u8; HANDSHAKE_LEN];
                let greeted = async {
                    stream.writer.write_all(&ours.to_bytes()).await?;
                    timeout(CONNECT_TIMEOUT, stream.reader.read_exact(&mut bytes)).await.map_err(|_| PeerError::Timeout)??;
                    Ok::<_, PeerError>(())
                };
                match greeted.await {
                    Ok(()) => break (stream, bytes),
                    // A peer that takes a TCP connection only to close it
                    // may speak uTP alone: it is tried that way, once.
                    Err(_) if !only_utp && !stream.utp && utp.is_some() => only_utp = true,
                    Err(error) => return Err(error),
                }
            };
            let theirs = Handshake::from_bytes(&bytes)?;
            if theirs.info_hash != info_hash {
                return Err(PeerError::InfoHashMismatch);
            }
            if theirs.peer_id == ours.peer_id {
                return Err(PeerError::SelfConnection);
            }
            (stream, theirs.peer_id, theirs.supports_extensions(), theirs.supports_fast())
        }
        Origin::Incoming(mut stream, peer_id, extended, fast, _) => {
            stream.writer.write_all(&ours.to_bytes()).await?;
            (stream, peer_id, extended, fast)
        }
    };
    let (encrypted, utp) = (link.encrypted, link.utp);
    let mut reader = BufReader::new(link.reader);
    let mut writer = BufWriter::new(link.writer);
    if extended {
        let handshake = ext::handshake(Some(shared.info.len()), shared.session.public_port(), !shared.private, shared.holepunch(), !shared.session.anonymous);
        wire::write_message(&mut writer, &handshake).await?;
        writer.flush().await?;
    }

    let uploaded = Arc::new(AtomicU64::new(0));
    let cancelled = Cancelled::default();
    let (tx, mut commands) = mpsc::channel(COMMAND_QUEUE);
    let connected =
        Event::Connected { addr, peer_id, outgoing, other, encrypted, utp, fast, greeted, tx, uploaded: uploaded.clone(), cancelled: cancelled.clone() };
    if events.send(connected).await.is_err() {
        return Ok(());
    }
    // What an adopted peer said before, as if it said it now.
    for message in heard {
        if events.send(Event::Message { addr, message }).await.is_err() {
            return Ok(());
        }
    }

    // The limits this peer has for itself, down and up; their rates are
    // taken from the session each time, so a change reaches every peer.
    let own = (RateLimiter::new(0), RateLimiter::new(0));
    let write_loop = async {
        loop {
            match timeout(KEEPALIVE_INTERVAL, commands.recv()).await {
                Ok(Some(command)) => {
                    let mut next = Some(command);
                    while let Some(command) = next {
                        execute(&mut writer, command, shared, &uploaded, &cancelled, fast, &own.1).await?;
                        next = commands.try_recv().ok();
                    }
                }
                Ok(None) => return Ok(()), // dropped by the actor
                Err(_) => wire::write_message(&mut writer, &Message::KeepAlive).await?,
            }
            writer.flush().await?;
        }
    };
    let read_loop = async {
        loop {
            let message = timeout(READ_TIMEOUT, wire::read_message(&mut reader, shared.max_message)).await.map_err(|_| PeerError::Timeout)??;
            // Reading more slowly makes the peer send more slowly.
            if let Message::Piece { data, .. } = &message {
                let amount = data.len() as u64;
                own.0.set(shared.session.per_peer.0.load(Ordering::Relaxed));
                own.0.acquire(amount).await;
                shared.tuning.down.acquire(amount).await;
                if let Some(group) = shared.tuning.group() {
                    group.down().acquire(amount).await;
                }
                shared.session.down.acquire(amount).await;
            }
            if events.send(Event::Message { addr, message }).await.is_err() {
                return Ok(());
            }
        }
    };
    tokio::select! {
        result = write_loop => result,
        result = read_loop => result,
    }
}

async fn execute<W: AsyncWrite + Unpin>(
    writer: &mut W,
    command: Command,
    shared: &Arc<Shared>,
    uploaded: &AtomicU64,
    withdrawn: &Withdrawn,
    fast: bool,
    own: &RateLimiter,
) -> Result<(), PeerError> {
    let message = match command {
        Command::Send(message) => message,
        Command::Serve(block, chokes) => {
            let cancelled = withdrawn.blocks.lock().expect("cancel lock").remove(&block);
            if cancelled || chokes != withdrawn.chokes.load(Ordering::Relaxed) {
                // The peer no longer wants it, or was choked. With the
                // fast extension every request gets an answer.
                if fast {
                    wire::write_message(writer, &Message::Reject(block)).await?;
                }
                return Ok(());
            }
            let offset = u64::from(block.index) * u64::from(shared.piece_length) + u64::from(block.begin);
            let source = shared.clone();
            let data = spawn_blocking(move || {
                let mut buf = vec![0u8; block.length as usize];
                source.storage.read(offset, &mut buf).map(|()| buf)
            })
            .await
            .map_err(std::io::Error::other)??;
            let amount = data.len() as u64;
            own.set(shared.session.per_peer.1.load(Ordering::Relaxed));
            own.acquire(amount).await;
            shared.tuning.up.acquire(amount).await;
            if let Some(group) = shared.tuning.group() {
                group.up().acquire(amount).await;
            }
            shared.session.up.acquire(amount).await;
            uploaded.fetch_add(data.len() as u64, Ordering::Relaxed);
            shared.uploaded.fetch_add(data.len() as u64, Ordering::Relaxed);
            Message::Piece { index: block.index, begin: block.begin, data }
        }
    };
    Ok(wire::write_message(writer, &message).await?)
}

/// Announces the torrent on the local network, at the start and every few
/// minutes, and has the peers that do the same reported to the torrent.
async fn lsd_loop(lsd: Arc<Lsd>, info_hash: [u8; 20], events: mpsc::Sender<Event>) {
    let _membership = lsd.join(info_hash, events.clone());
    loop {
        lsd.announce(&info_hash).await;
        // Not all at the same moment after a restart with many torrents.
        let wait = LSD_INTERVAL + Duration::from_millis(rand::random_range(0..30_000));
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = events.closed() => return,
        }
    }
}

/// A way into `events` for what looks for peers under the torrent's
/// other info-hash: the peers it finds are passed on as that swarm's.
fn other_swarm(events: mpsc::Sender<Event>) -> mpsc::Sender<Event> {
    let (found, mut finds) = mpsc::channel(16);
    tokio::spawn(async move {
        loop {
            let event = tokio::select! {
                event = finds.recv() => event,
                _ = events.closed() => None,
            };
            let passed = match event {
                Some(Event::Peers(peers)) => Event::OtherPeers(peers, false),
                Some(Event::LocalPeers(peers)) => Event::OtherPeers(peers, true),
                Some(_) => continue,
                None => return,
            };
            if events.send(passed).await.is_err() {
                return;
            }
        }
    });
    found
}

/// Looks for peers in the DHT and announces us there, periodically.
async fn dht_loop(dht: Arc<Dht>, info_hash: [u8; 20], shared: Arc<Shared>, events: mpsc::Sender<Event>) {
    loop {
        let early = events.clone();
        let forward = move |peers| {
            let _ = early.try_send(Event::Peers(peers));
        };
        let peers = dht.get_peers(info_hash, Some(shared.session.public_port()), forward).await;
        if events.is_closed() {
            return;
        }
        tokio::time::sleep(if peers.is_empty() { DHT_RETRY_INTERVAL } else { DHT_INTERVAL }).await;
    }
}

/// Announces to the first tracker of a tier that answers, then re-announces
/// at the interval it asks for, on completion, and when the torrent stops.
/// Text from a tracker, made safe to show: short and without control characters.
fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(200).collect()
}

async fn announce_loop(
    tier: Vec<String>,
    status: Arc<Mutex<Vec<TrackerInfo>>>,
    shared: Arc<Shared>,
    events: mpsc::Sender<Event>,
    mut phase: watch::Receiver<Phase>,
    mut retired: oneshot::Receiver<HashSet<String>>,
) {
    let mut seeding = *phase.borrow_and_update() == Phase::Seeding;
    let mut event = tracker::Event::Started;
    let mut reachable: Option<&String> = None;
    // Trackers within a tier are tried in random order, and the one that
    // answered is tried first from then on (BEP 12).
    let mut order: Vec<usize> = (0..tier.len()).collect();
    order.shuffle(&mut rand::rng());
    let mut last_scrape: Option<Instant> = None;
    // An address this client cannot announce to is said so once and then
    // left alone: asking again would change nothing.
    let usable: Vec<bool> = tier
        .iter()
        .enumerate()
        .map(|(at, url)| match tracker::check_url(url) {
            Ok(()) => true,
            Err(error) => {
                debug!(url, %error, "tracker left out");
                let info = &mut status.lock().expect("tracker status lock")[at];
                (info.state, info.error) = (TrackerState::Failed, Some(clean(&error.to_string())));
                false
            }
        })
        .collect();
    let mut warned = vec![false; tier.len()];
    // A tracker that says it does not know the torrent by its other
    // info-hash is not asked about that one again.
    let mut refused = vec![false; tier.len()];
    let mut told_of_other = false;
    let mut failed_rounds = 0u32;
    loop {
        let request = AnnounceRequest {
            info_hash: shared.info_hash,
            peer_id: shared.session.peer_id,
            port: shared.session.public_port(),
            uploaded: shared.uploaded.load(Ordering::Relaxed),
            downloaded: shared.downloaded.load(Ordering::Relaxed),
            left: shared.left.load(Ordering::Relaxed),
            event,
            require_encryption: shared.session.encryption() == mse::Encryption::Require,
        };
        if event == tracker::Event::Stopped {
            if let Some(url) = reachable {
                let _ = timeout(STOP_ANNOUNCE_TIMEOUT, async {
                    let _ = shared.session.trackers.announce(url, &request).await;
                    if let Some(other) = shared.other.filter(|_| told_of_other) {
                        let _ = shared.session.trackers.announce(url, &AnnounceRequest { info_hash: other, ..request.clone() }).await;
                    }
                })
                .await;
            }
            return;
        }

        let update = |at: usize, change: &dyn Fn(&mut TrackerInfo)| {
            change(&mut status.lock().expect("tracker status lock")[at]);
        };
        // A tier of which none answers is tried again after one minute,
        // then two, four and so on up to the longest interval.
        let mut wait = (MIN_ANNOUNCE_INTERVAL * 2u32.saturating_pow(failed_rounds.min(8))).min(MAX_ANNOUNCE_INTERVAL);
        let attempted = Instant::now();
        let mut answered = None;
        for position in 0..order.len() {
            let at = order[position];
            if !usable[at] {
                continue;
            }
            let url = &tier[at];
            update(at, &|info| info.state = TrackerState::Announcing);
            let result = shared.session.trackers.announce(url, &request).await;
            let now = SystemTime::now();
            match result {
                Ok(response) => {
                    debug!(url, peers = response.peers.len(), "tracker announce succeeded");
                    reachable = Some(url);
                    answered = Some(at);
                    warned[at] = false;
                    order[..=position].rotate_right(1);
                    wait = response.interval.clamp(MIN_ANNOUNCE_INTERVAL, MAX_ANNOUNCE_INTERVAL);
                    event = tracker::Event::None;
                    update(at, &|info| {
                        info.state = TrackerState::Working;
                        info.error = None;
                        info.peers = Some(response.peers.len() as u32);
                        // An announce that gives no counts leaves those of a scrape.
                        info.seeders = response.seeders.or(info.seeders);
                        info.leechers = response.leechers.or(info.leechers);
                        info.last_announce = Some(now);
                    });
                    if events.send(Event::Peers(response.peers)).await.is_err() {
                        return;
                    }
                    // The same is said under the torrent's other info-hash
                    // (BEP 52): that swarm's peers are with this tracker too.
                    told_of_other = false;
                    if let Some(other) = shared.other.filter(|_| !refused[at]) {
                        let request = AnnounceRequest { info_hash: other, ..request.clone() };
                        match shared.session.trackers.announce(url, &request).await {
                            Ok(response) => {
                                debug!(url, peers = response.peers.len(), "tracker announce under the other info-hash succeeded");
                                told_of_other = true;
                                if events.send(Event::OtherPeers(response.peers, false)).await.is_err() {
                                    return;
                                }
                            }
                            Err(tracker::Error::Failure(reason)) => {
                                debug!(url, reason, "the tracker refuses the torrent's other info-hash and is not asked about it again");
                                refused[at] = true;
                            }
                            Err(error) => debug!(url, %error, "tracker announce under the other info-hash failed"),
                        }
                    }
                    break;
                }
                Err(error) => {
                    // Said once for a tracker that keeps failing; the
                    // list of trackers shows the latest reason.
                    match std::mem::replace(&mut warned[at], true) {
                        false => warn!(url, %error, "tracker announce failed"),
                        true => debug!(url, %error, "tracker announce failed again"),
                    }
                    update(at, &|info| {
                        info.state = TrackerState::Failed;
                        info.error = Some(clean(&error.to_string()));
                        info.last_announce = Some(now);
                    });
                }
            }
        }
        failed_rounds = if answered.is_some() { 0 } else { failed_rounds + 1 };
        let next = SystemTime::now() + wait;
        status.lock().expect("tracker status lock").iter_mut().for_each(|info| info.next_announce = Some(next));

        // The tracker that answered is also asked for the size of the
        // swarm, while waiting and not too often.
        let due = answered.filter(|_| last_scrape.is_none_or(|at| at.elapsed() >= SCRAPE_INTERVAL));
        let scrape = async {
            match due {
                Some(at) => {
                    let asked = shared.session.trackers.scrape(&tier[at], &shared.info_hash);
                    timeout(SCRAPE_TIMEOUT, asked).await.ok().and_then(Result::ok).map(|counts| (at, counts))
                }
                None => std::future::pending().await,
            }
        };
        tokio::pin!(scrape);
        let mut scraped = false;

        let sleep = tokio::time::sleep(wait);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                result = &mut scrape, if !scraped => {
                    scraped = true;
                    last_scrape = Some(Instant::now());
                    if let Some((at, counts)) = result {
                        debug!(seeders = counts.seeders, leechers = counts.leechers, completed = counts.completed, "tracker scraped");
                        update(at, &|info| {
                            (info.seeders, info.leechers) = (Some(counts.seeders), Some(counts.leechers));
                            info.completed = Some(counts.completed);
                        });
                    }
                }
                // The tier was removed from the torrent's trackers.
                Ok(kept) = &mut retired => {
                    if reachable.is_some_and(|url| kept.contains(url)) {
                        return; // still announced to, from another tier
                    }
                    event = tracker::Event::Stopped;
                    break;
                }
                // An early announce on request, but not more than one a minute.
                _ = shared.reannounce.notified() => {
                    if attempted.elapsed() >= MIN_ANNOUNCE_INTERVAL {
                        break;
                    }
                }
                changed = phase.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    match *phase.borrow_and_update() {
                        Phase::Stopped => event = tracker::Event::Stopped,
                        Phase::Seeding if !seeding => {
                            seeding = true;
                            event = tracker::Event::Completed;
                        }
                        // More files were selected: announce again for peers.
                        Phase::Downloading => seeding = false,
                        _ => {}
                    }
                    break;
                }
            }
        }
    }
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
