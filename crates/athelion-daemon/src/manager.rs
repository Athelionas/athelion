//! Owns the torrents of the daemon: starts and stops them in the core
//! session, persists them, and produces the views served by the API.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use athelion_core::bitfield::Bitfield;
use athelion_core::magnet::{self, Magnet};
use athelion_core::metainfo::{self, Metainfo};
use athelion_core::resume;
use athelion_core::session::RateGroup;
use athelion_core::session::{Network, Session};
use athelion_core::storage;
use athelion_core::torrent::{Options, PeerInfo, Priority, Progress, State, Torrent, TrackerInfo, TrackerMove, TrackerState, WebSeedState, wanted_pieces};
use athelion_core::tracker;
use serde::{Deserialize, Serialize};
use tokio::task::{JoinSet, spawn_blocking};
use tracing::{info, warn};

use crate::auth::hex;
pub use crate::db::Alternative;
use crate::db::{self, Db, LabelSettings, Source, TorrentRecord};

/// How long shutdown waits for torrents to announce their stop.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(8);
/// A torrent that failed, for example because the disk is full, is started
/// again after this long.
const RETRY_INTERVAL: Duration = Duration::from_secs(5 * 60);
const MAX_PATH_LENGTH: usize = 1024;
const MAX_LABEL_LENGTH: usize = 32;
/// The most tags a torrent can have.
pub const MAX_TAGS: usize = 8;
/// Labels that can have settings of their own.
const MAX_LABELS_SET: usize = 256;
/// Periods of the alternative rate limits besides the first.
/// How many completion programs run at once, and how long one may take.
const MAX_PROGRAMS: usize = 4;
const PROGRAM_TIMEOUT: Duration = Duration::from_secs(300);
/// The most peers that can be named for a torrent in one request.
pub const MAX_PEERS_NAMED: usize = 16;
const MAX_MORE_PERIODS: usize = 7;

pub use athelion_core::InfoHash;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not a valid torrent: {0}")]
    Invalid(#[from] metainfo::Error),
    #[error("{0}")]
    Magnet(#[from] magnet::Error),
    #[error("this torrent has already been added")]
    Duplicate,
    #[error("the torrent's metadata has not arrived yet")]
    Pending,
    #[error("the torrent has no file with index {0}")]
    NoSuchFile(usize),
    #[error("the torrent has no file or directory at that path")]
    NoSuchPath,
    #[error("{0}")]
    Place(#[from] metainfo::PlaceError),
    #[error("not a tracker address this client can use (http, https or udp): {0}")]
    BadTracker(String),
    #[error("too many trackers: at most {MAX_TIERS} tiers of {MAX_TIER_SIZE} trackers each")]
    TooManyTrackers,
    #[error("not a web seed this client can use (an http or https address): {0}")]
    BadWebSeed(String),
    #[error("too many web seeds: at most {MAX_WEB_SEEDS}")]
    TooManyWebSeeds,
    #[error("between one and {MAX_PEERS_NAMED} peers can be named at a time")]
    BadPeers,
    #[error("{0}")]
    BadDirectory(String),
    #[error("the data could not be moved: {0}")]
    Move(String),
    #[error("the torrent's data is being moved; try again when that is done")]
    Moving,
    #[error("a label has at most {MAX_LABEL_LENGTH} characters, none of them control characters")]
    BadLabel,
    #[error("a torrent has at most {MAX_TAGS} tags, each as a label is: at most {MAX_LABEL_LENGTH} characters, none of them control characters or commas")]
    BadTags,
    #[error("a colour is given as `#` and six hexadecimal digits")]
    BadColor,
    #[error("no more labels can have settings: at most {MAX_LABELS_SET}")]
    TooManyLabels,
    #[error("no more addresses can be banned")]
    TooManyBans,
    #[error("this address is not banned")]
    NotBanned,
    #[error("no such torrent")]
    NotFound,
    #[error("{0}")]
    BadCreation(String),
    #[error("too many torrents are being made; wait for one to finish or drop one")]
    TooManyCreations,
    #[error("no such torrent in the making")]
    NoSuchCreation,
    #[error("the torrent is not made yet")]
    CreationUnfinished,
    #[error("database error: {0}")]
    Db(#[from] redb::Error),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TorrentView {
    /// Hex-encoded info-hash.
    pub id: String,
    pub name: String,
    /// `metadata` (a magnet link waiting for its metadata), `checking`,
    /// `downloading`, `queued` (waiting for its turn to download), `seeding`,
    /// `paused`, `moving` or `error`.
    pub state: &'static str,
    pub error: Option<String>,
    pub size: u64,
    /// Bytes in the pieces of the files selected for download, and how
    /// many of those are still missing.
    pub wanted: u64,
    pub left: u64,
    pub bytes_done: u64,
    pub pieces_done: u32,
    /// Pieces examined so far while the state is `checking`.
    pub checked: u32,
    pub pieces_total: u32,
    /// Payload bytes sent and received since the torrent was added.
    pub uploaded: u64,
    pub downloaded: u64,
    /// Bytes per second over the last second.
    pub rate_down: u64,
    pub rate_up: u64,
    pub peers: usize,
    /// Unix seconds.
    pub added_at: u64,
    pub private: bool,
    /// The user's label for grouping torrents.
    pub label: Option<String>,
    /// The user's tags, of which a torrent can have several.
    pub tags: Vec<String>,
    /// Whether a seeding limit stopped the torrent.
    pub finished: bool,
    /// Its place among the torrents that download or wait to, from 1:
    /// the order in which they take their turn. `None` for the others.
    pub queue_place: Option<u32>,
}

/// Where a torrent is moved to in the order of downloads.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QueueMove {
    /// Before all others.
    Top,
    /// One place earlier.
    Up,
    /// One place later.
    Down,
    /// After all others.
    Bottom,
}

/// What the user can set for one torrent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TorrentOptions {
    /// Download pieces in order instead of rarest first.
    pub sequential: bool,
    /// Download the first and the last piece of every file before the
    /// rest; may be left out, which means no.
    #[serde(default)]
    pub edges_first: bool,
    /// Bytes per second for this torrent alone; zero means unlimited.
    pub limit_down: u64,
    pub limit_up: u64,
    /// Seeding limits in place of the general ones: `null` follows those,
    /// zero seeds without that limit.
    pub seed_ratio_percent: Option<u32>,
    pub seed_minutes: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TorrentDetail {
    #[serde(flatten)]
    pub summary: TorrentView,
    pub download_dir: PathBuf,
    pub piece_length: u32,
    /// Whether this is a BitTorrent v2 torrent (BEP 52).
    pub v2: bool,
    pub comment: Option<String>,
    pub created_by: Option<String>,
    pub creation_date: Option<i64>,
    pub trackers: Vec<Vec<String>>,
    /// Addresses the torrent names as web seeds (BEP 19); the first few
    /// are used besides the peers.
    pub web_seeds: Vec<String>,
    pub files: Vec<FileView>,
    pub options: TorrentOptions,
    /// Seconds spent seeding since the torrent was added.
    pub seeded_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileView {
    /// The file's position in the torrent, by which it is selected.
    /// Padding files are left out, so the numbers can have gaps.
    pub index: usize,
    pub path: PathBuf,
    pub size: u64,
    /// Bytes of the file in verified pieces.
    pub done: u64,
    /// Whether the file is selected for download.
    pub wanted: bool,
    /// Whether the file is downloaded before the others.
    pub high: bool,
    /// Whether the file is downloaded after the others.
    pub low: bool,
}

/// What a torrent file holds, told before it is added.
#[derive(Debug, Clone, Serialize)]
pub struct Inspected {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub private: bool,
    /// Whether the torrent is in the list already.
    pub present: bool,
    pub files: Vec<InspectedFile>,
}

/// A file of a torrent that is not added yet.
#[derive(Debug, Clone, Serialize)]
pub struct InspectedFile {
    /// The number by which the file is selected once the torrent is added.
    pub index: usize,
    pub path: PathBuf,
    pub size: u64,
}

/// A web seed of a torrent and how it is doing.
#[derive(Debug, Clone, Serialize)]
pub struct WebSeedView {
    pub url: String,
    pub state: &'static str,
    /// Pieces it delivered since the torrent started.
    pub pieces: u32,
    /// Bytes received from it since the torrent started.
    pub bytes: u64,
    /// Why its last request failed, until one succeeds.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrackerView {
    pub url: String,
    pub tier: usize,
    /// `idle` (not contacted), `announcing`, `working`, `failed`, or
    /// `inactive` while the torrent is not running.
    pub state: &'static str,
    pub error: Option<String>,
    /// Figures from the last successful announce.
    pub peers: Option<u32>,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    /// Downloads the tracker saw complete, if it answers such questions.
    pub completed: Option<u32>,
    /// Unix timestamps in seconds.
    pub last_announce: Option<u64>,
    pub next_announce: Option<u64>,
    /// Whether the tracker was moved here from an earlier tier because
    /// it kept failing.
    pub moved: bool,
}

const MAX_TIERS: usize = 16;
const MAX_TIER_SIZE: usize = 8;
/// As many as a torrent file may name.
const MAX_WEB_SEEDS: usize = 8;
const MAX_WEB_SEED_LENGTH: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BanView {
    /// One address, or a range in CIDR notation.
    pub address: String,
    /// `true` for a ban made on request, which lasts until it is lifted.
    pub permanent: bool,
    /// Seconds until a ban for corrupt data ends.
    pub expires_in: Option<u64>,
}

/// What a ban applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BanTarget {
    Address(IpAddr),
    Range(Network),
}

/// A directory in one of the locations, as the directory browser shows it.
#[derive(Debug, Clone, Serialize)]
pub struct DirectoryView {
    /// The directory listed.
    pub path: PathBuf,
    /// The one above it, unless that is outside the locations.
    pub parent: Option<PathBuf>,
    /// Whether it is there yet; one that is not is made when used.
    pub exists: bool,
    /// The names of the directories in it, in alphabetical order.
    pub directories: Vec<String>,
    /// The files in it, in alphabetical order, where they were asked for.
    pub files: Vec<FileListed>,
    /// Whether there were more than are listed.
    pub truncated: bool,
}

/// A file in a directory of one of the locations.
#[derive(Debug, Clone, Serialize)]
pub struct FileListed {
    pub name: String,
    pub size: u64,
}

/// No more directories than this are listed for one.
const MAX_LISTED_DIRECTORIES: usize = 2000;

/// Where torrents may be saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Locations {
    /// Used unless another directory is asked for.
    pub default: PathBuf,
    /// Further directories; like the default, including what is below them.
    pub allowed: Vec<PathBuf>,
    /// Where downloads are kept until they are complete, if anywhere else
    /// than in their place.
    pub incomplete: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerView {
    pub address: String,
    pub client: String,
    pub outgoing: bool,
    /// Whether the connection is obfuscated.
    pub encrypted: bool,
    /// Whether the connection runs over uTP rather than TCP.
    pub utp: bool,
    /// Whether the connection is a WebRTC data channel.
    pub webrtc: bool,
    /// Share of the torrent the peer has, from 0 to 1.
    pub progress: f64,
    /// Bytes received from and sent to the peer on this connection.
    pub downloaded: u64,
    pub uploaded: u64,
    pub choking_us: bool,
    pub interested: bool,
    pub choking_them: bool,
    pub peer_interested: bool,
    /// Whether the peer is of the torrent's other swarm: that of the
    /// info-hash a torrent with both kinds of hashes is not listed by.
    pub other_swarm: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// Bytes per second for all torrents together; zero means unlimited.
    pub limit_down: u64,
    pub limit_up: u64,
    /// Bytes per second for each single peer; zero means unlimited.
    #[serde(default)]
    pub peer_limit_down: u64,
    #[serde(default)]
    pub peer_limit_up: u64,
    /// A torrent stops seeding when it has uploaded this share of its size,
    /// in percent, or has seeded for this many minutes, whichever comes
    /// first; zero means no such limit.
    #[serde(default)]
    pub seed_ratio_percent: u32,
    #[serde(default)]
    pub seed_minutes: u32,
    /// A torrent also stops seeding when it has sent nothing for this
    /// many minutes on end; zero means no such limit.
    #[serde(default)]
    pub seed_idle_minutes: u32,
    /// What is done with a torrent that reaches a seeding limit.
    #[serde(default)]
    pub seed_action: SeedAction,
    /// Other rate limits for certain times; see [`Alternative`].
    #[serde(default)]
    pub alternative: Alternative,
    /// How many torrents may download at once; the others wait their turn
    /// in the order they were added. Zero means any number.
    #[serde(default)]
    pub max_downloads: u32,
    /// A download that has received nothing for this many minutes on end
    /// keeps running but no longer takes one of those places, so that the
    /// next in line starts; it takes its place again when data comes.
    /// Zero means never: a download without peers keeps its place.
    #[serde(default)]
    pub queue_stalled_minutes: u32,
}

/// What is done with a torrent that has seeded enough.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedAction {
    /// It is stopped and stays in the list, as "finished".
    #[default]
    Stop,
    /// It is taken from the list; its data stays.
    Remove,
    /// It is taken from the list and its data is deleted.
    RemoveWithData,
}

impl SeedAction {
    fn from_number(number: u32) -> Self {
        match number {
            1 => SeedAction::Remove,
            2 => SeedAction::RemoveWithData,
            _ => SeedAction::Stop,
        }
    }
}

/// The general seeding limits; zero means no such limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SeedLimits {
    ratio_percent: u32,
    minutes: u32,
    idle_minutes: u32,
    action: SeedAction,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusView {
    pub version: &'static str,
    /// The port peers connect to.
    pub peer_port: u16,
    /// DHT nodes known to answer; `null` if the DHT is switched off.
    pub dht_nodes: Option<usize>,
    pub local_discovery: bool,
    /// The public port the router maps to ours; `null` without a mapping.
    pub mapped_port: Option<u16>,
    /// Seconds since a peer on the Internet last opened a TCP connection
    /// to the port, over IPv4 and over IPv6; `null` if none has since
    /// the daemon started, which does not say that none can.
    pub reached_ipv4_secs: Option<u64>,
    pub reached_ipv6_secs: Option<u64>,
    pub torrents: usize,
    /// Peer connections of all torrents together.
    pub peers: usize,
}

/// How a torrent is to be added.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct NewTorrent {
    /// Where to save the torrent, if not in the default directory.
    #[serde(default)]
    pub download_dir: Option<PathBuf>,
    /// Added without starting it, for example to choose its files first.
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub label: Option<String>,
}

/// A label as it is stored: trimmed, `None` if empty; refused if it is too
/// long or holds control characters.
pub fn checked_label(label: Option<String>) -> Result<Option<String>, Error> {
    let label = label.map(|text| text.trim().to_owned()).filter(|text| !text.is_empty());
    if label.as_ref().is_some_and(|text| text.chars().count() > MAX_LABEL_LENGTH || text.chars().any(char::is_control)) {
        return Err(Error::BadLabel);
    }
    Ok(label)
}

/// Rates over time, oldest first: one reading for every `step_secs`
/// seconds, each the average of that time in bytes per second.
#[derive(Debug, Clone, Serialize)]
pub struct RateSeries {
    pub step_secs: u32,
    pub down: Vec<u64>,
    pub up: Vec<u64>,
}

/// The rates of all torrents together, kept in memory since the daemon
/// started, and what was transferred in all.
#[derive(Debug, Clone, Serialize)]
pub struct HistoryView {
    /// The last five minutes, second by second.
    pub recent: RateSeries,
    /// The last day, minute by minute.
    pub day: RateSeries,
    /// Payload bytes received and sent since `totals_since` (Unix
    /// seconds), over restarts of the daemon.
    pub total_downloaded: u64,
    pub total_uploaded: u64,
    pub totals_since: u64,
}

/// Readings of two rates, kept up to a number, averaged over a step.
#[derive(Debug)]
struct Series {
    step: u32,
    most: usize,
    readings: VecDeque<(u64, u64)>,
    /// The sum of what came since the last reading, and from how many seconds.
    pending: (u64, u64, u32),
}

impl Series {
    fn new(step: u32, most: usize) -> Self {
        Series { step, most, readings: VecDeque::new(), pending: (0, 0, 0) }
    }

    /// Takes in the bytes of one second.
    fn add(&mut self, down: u64, up: u64) {
        self.pending = (self.pending.0 + down, self.pending.1 + up, self.pending.2 + 1);
        if self.pending.2 >= self.step {
            let step = u64::from(self.step);
            self.readings.push_back((self.pending.0 / step, self.pending.1 / step));
            self.pending = (0, 0, 0);
            if self.readings.len() > self.most {
                self.readings.pop_front();
            }
        }
    }

    fn view(&self) -> RateSeries {
        RateSeries {
            step_secs: self.step,
            down: self.readings.iter().map(|reading| reading.0).collect(),
            up: self.readings.iter().map(|reading| reading.1).collect(),
        }
    }
}

/// The rates of all torrents together over time, and the totals.
struct History {
    recent: Series,
    day: Series,
    total: (u64, u64),
    since: u64,
    /// The totals as they were last stored.
    stored: (u64, u64),
}

/// A torrent's rates are kept for half an hour, in steps of this many seconds.
const TORRENT_HISTORY_STEP: u32 = 15;
const TORRENT_HISTORY_READINGS: usize = 120;
/// The totals are written this often while they grow.
const TOTALS_SAVE_INTERVAL: u64 = 60;

/// A label with what is set for it and how many torrents carry it.
#[derive(Debug, Clone, Serialize)]
pub struct LabelView {
    pub name: String,
    #[serde(flatten)]
    pub settings: LabelSettings,
    pub torrents: usize,
}

/// What is set for a label, with the group its torrents share limits in;
/// there is a group only while there is a limit.
struct Label {
    settings: LabelSettings,
    group: Option<RateGroup>,
}

impl Label {
    fn new(settings: LabelSettings) -> Self {
        let limited = settings.limit_down > 0 || settings.limit_up > 0;
        Label { group: limited.then(|| RateGroup::new(settings.limit_down, settings.limit_up)), settings }
    }
}

/// The limits, and what follows from them at the moment.
#[derive(Debug, Clone, Serialize)]
pub struct LimitsView {
    #[serde(flatten)]
    pub limits: Limits,
    /// Whether the alternative rate limits are the ones in use.
    pub alternative_active: bool,
    /// The rate limits in use at the moment.
    pub effective_limit_down: u64,
    pub effective_limit_up: u64,
    /// The time zone the schedule is read in, as the daemon sees it.
    pub time_zone: String,
}

/// The rate limits to choose from, and the choice in effect.
struct Rates {
    normal: (u64, u64),
    alternative: Alternative,
    active: bool,
}

/// The day of the week (Monday is 0) and the minute of the day, in the
/// system's time zone.
fn local_time() -> (u8, u16) {
    let now = jiff::ZonedDateTime::now();
    (now.weekday().to_monday_zero_offset() as u8, now.hour() as u16 * 60 + now.minute() as u16)
}

fn time_zone() -> String {
    let now = jiff::ZonedDateTime::now();
    match now.time_zone().iana_name() {
        Some(name) => name.to_owned(),
        None => format!("UTC{}", now.offset()),
    }
}

const MINUTES_IN_A_DAY: u16 = 24 * 60;
/// Limits beyond this are certainly mistakes (about 8 Tbit/s).
const MAX_LIMIT: u64 = 1 << 40;
/// A ratio of 10 000 and ten years of seeding.
const MAX_SEED_RATIO_PERCENT: u32 = 1_000_000;
const MAX_SEED_MINUTES: u32 = 10 * 366 * 24 * 60;
/// The most torrents the limit on downloads at once can be set to.
const MAX_DOWNLOADS: u32 = 10_000;
/// How much seeding time may go unsaved between two writes.
const SEEDED_SAVE_INTERVAL: u64 = 300;

struct Entry {
    id: InfoHash,
    /// `None` for a magnet link whose metadata has not arrived yet.
    meta: Option<Arc<Metainfo>>,
    /// The link the torrent was added by, until its metadata is stored.
    magnet: Option<Magnet>,
    record: TorrentRecord,
    /// `None` while paused, or if starting failed.
    handle: Option<Torrent>,
    /// Peers named while it was not running, for when it is.
    named: Vec<std::net::SocketAddr>,
    /// Latest known progress; survives pausing.
    last: Progress,
    resume: Option<Vec<u8>>,
    /// `pieces_done` at the time resume data was last written to disk.
    saved_pieces: u32,
    /// A mark of the resume data last written to disk: it also changes
    /// when the same pieces are recorded with the state of the files.
    saved_resume: u64,
    /// The transfer totals last written to disk.
    saved_totals: (u64, u64),
    /// The seeding time last written to disk.
    saved_seeded: u64,
    rate_down: u64,
    rate_up: u64,
    /// Seconds on end it has seeded without sending anything.
    quiet_secs: u64,
    /// Seconds on end for which the torrent has been downloading and has
    /// received nothing.
    stalled_secs: u64,
    /// Its rates over the last half hour that it ran.
    rates: Series,
    /// Whether it was seen with data still to fetch since the daemon
    /// started: its completion is then one to tell of.
    was_incomplete: bool,
    /// While its data is being moved to another directory.
    moving: bool,
    /// While it is being stopped in order to check its data again.
    restarting: bool,
    /// While it waits for its turn to download, stopped; in memory only.
    queued: bool,
    /// While it runs, though paused, only to fetch the metadata of its
    /// magnet link, so that its files can be chosen.
    only_metadata: bool,
    /// The limits it shares with the other torrents of its label.
    group: Option<RateGroup>,
    /// What the trackers last said, kept while the torrent is stopped; in
    /// memory only.
    trackers_seen: Vec<TrackerInfo>,
    /// Since when the torrent has been in the error state.
    failed_since: Option<Instant>,
}

impl Entry {
    fn new(meta: Metainfo, record: TorrentRecord, resume: Option<Vec<u8>>) -> Self {
        // Files renamed by hand are where the record says.
        let meta = match meta.placed(&record.places) {
            Ok(placed) => placed,
            Err(error) => {
                warn!(id = hex(&meta.info_hash), %error, "the recorded paths of the torrent's files cannot be used; it has its own");
                meta
            }
        };
        // Until the torrent runs, what is known comes from the resume data.
        let pieces_total = meta.pieces.len() as u32;
        let have = resume.as_deref().and_then(|bytes| resume::pieces(bytes, pieces_total));
        let have = have.unwrap_or_else(|| Bitfield::new(pieces_total));
        let (pieces_done, bytes_done) = (have.count_ones(), have.ones().map(|i| u64::from(meta.piece_len(i))).sum());
        let (bytes_wanted, bytes_left) = selection_sizes(&meta, &record.unwanted, &have);
        let mut last = Progress::new(State::Checking);
        (last.pieces_done, last.pieces_total) = (pieces_done, pieces_total);
        (last.bytes_done, last.bytes_total) = (bytes_done, meta.total_length);
        (last.bytes_wanted, last.bytes_left) = (bytes_wanted, bytes_left);
        Entry {
            id: meta.info_hash,
            meta: Some(Arc::new(meta)),
            magnet: None,
            record,
            handle: None,
            named: Vec::new(),
            last,
            resume,
            saved_pieces: pieces_done,
            saved_resume: 0,
            saved_totals: (0, 0),
            saved_seeded: 0,
            rate_down: 0,
            rate_up: 0,
            quiet_secs: 0,
            stalled_secs: 0,
            rates: Series::new(TORRENT_HISTORY_STEP, TORRENT_HISTORY_READINGS),
            was_incomplete: false,
            moving: false,
            restarting: false,
            queued: false,
            only_metadata: false,
            group: None,
            trackers_seen: Vec::new(),
            failed_since: None,
        }
        .with_saved_totals()
    }

    fn from_magnet(magnet: Magnet, record: TorrentRecord) -> Self {
        let last = Progress::new(State::Metadata);
        Entry {
            id: magnet.info_hash,
            meta: None,
            magnet: Some(magnet),
            record,
            handle: None,
            named: Vec::new(),
            last,
            resume: None,
            saved_pieces: 0,
            saved_resume: 0,
            saved_totals: (0, 0),
            saved_seeded: 0,
            rate_down: 0,
            rate_up: 0,
            quiet_secs: 0,
            stalled_secs: 0,
            rates: Series::new(TORRENT_HISTORY_STEP, TORRENT_HISTORY_READINGS),
            was_incomplete: false,
            moving: false,
            restarting: false,
            queued: false,
            only_metadata: false,
            group: None,
            trackers_seen: Vec::new(),
            failed_since: None,
        }
        .with_saved_totals()
    }

    fn with_saved_totals(mut self) -> Self {
        self.saved_totals = self.totals();
        self.saved_seeded = self.record.seeded_secs;
        self
    }

    fn options(&self) -> TorrentOptions {
        let record = &self.record;
        TorrentOptions {
            sequential: record.sequential,
            edges_first: record.edges_first,
            limit_down: record.limit_down,
            limit_up: record.limit_up,
            seed_ratio_percent: record.seed_ratio_percent,
            seed_minutes: record.seed_minutes,
        }
    }

    /// Whether the torrent is seeding and has reached one of its seeding
    /// limits, given the general ones as (ratio in percent, minutes).
    fn seeded_enough(&self, general: SeedLimits) -> bool {
        if self.handle.is_none() || self.last.state != State::Seeding || self.record.seed_done {
            return false;
        }
        let ratio = self.record.seed_ratio_percent.unwrap_or(general.ratio_percent);
        let minutes = self.record.seed_minutes.unwrap_or(general.minutes);
        if general.idle_minutes > 0 && self.quiet_secs >= u64::from(general.idle_minutes) * 60 {
            return true;
        }
        let (uploaded, downloaded) = self.totals();
        // Data that was already on disk counts as if it had been downloaded.
        let base = u128::from(downloaded.max(self.last.bytes_done));
        (ratio > 0 && base > 0 && u128::from(uploaded) * 100 >= base * u128::from(ratio)) || (minutes > 0 && self.record.seeded_secs >= u64::from(minutes) * 60)
    }

    /// Bytes sent and received since the torrent was added: those of
    /// earlier runs plus the current one.
    fn totals(&self) -> (u64, u64) {
        (self.record.uploaded + self.last.uploaded, self.record.downloaded + self.last.downloaded)
    }

    /// Takes the torrent out of the session, keeping its totals.
    fn take_handle(&mut self) -> Option<Torrent> {
        (self.record.uploaded, self.record.downloaded) = self.totals();
        (self.last.uploaded, self.last.downloaded) = (0, 0);
        self.only_metadata = false;
        self.handle.take()
    }

    /// The record as it is to be stored, including the current run.
    fn stored(&self) -> TorrentRecord {
        let (uploaded, downloaded) = self.totals();
        TorrentRecord { uploaded, downloaded, ..self.record.clone() }
    }

    /// The tracker tiers in use: the user's, else the torrent's own.
    fn tiers(&self) -> Vec<Vec<String>> {
        match (&self.record.trackers, &self.meta, &self.magnet) {
            (Some(tiers), _, _) => tiers.clone(),
            (None, Some(meta), _) => meta.trackers.clone(),
            (None, None, Some(magnet)) => magnet.trackers.iter().map(|url| vec![url.clone()]).collect(),
            (None, None, None) => Vec::new(),
        }
    }

    /// Releases 0.10.0 and 0.10.1 moved trackers that kept failing a tier
    /// later and kept the tiers so, without noting where the trackers
    /// came from. Where the tiers kept are the torrent's own with some
    /// trackers moved later, those are taken to have been moved, so that
    /// they can go back. A torrent is told so when it starts; `settled`
    /// says that the record is about to be stored, after which this is
    /// not looked at again.
    fn note_earlier_moves(&mut self, settled: bool) {
        let known = self.record.tracker_moves_known;
        self.record.tracker_moves_known |= settled;
        if known || self.record.tracker_home.is_some() {
            return;
        }
        if let (Some(kept), Some(meta)) = (&self.record.trackers, &self.meta)
            && let Some(away) = moved_later(&meta.trackers, kept).filter(|away| !away.is_empty())
        {
            (self.record.tracker_home, self.record.demoted_trackers) = (Some(meta.trackers.clone()), away);
        }
    }

    fn name(&self) -> String {
        match (&self.meta, &self.magnet) {
            (Some(meta), _) => meta.name.clone(),
            (None, Some(Magnet { name: Some(name), .. })) => name.clone(),
            _ => hex(&self.id),
        }
    }

    fn start(&mut self, session: &Session) {
        self.start_as(session, false);
    }

    /// Starts a magnet link that was added paused just far enough to
    /// learn what it holds.
    fn start_for_metadata(&mut self, session: &Session) {
        self.start_as(session, true);
    }

    fn start_as(&mut self, session: &Session, metadata_only: bool) {
        self.queued = false;
        self.only_metadata = metadata_only;
        // With its data in two places it cannot run; the move comes first.
        if self.record.moving_to.is_some() {
            return;
        }
        let mut options = Options::new(&self.record.download_dir);
        // The peers a link named are tried whenever it starts, also
        // once its metadata is there; they are not kept over a restart
        // of the daemon.
        options.peers = self.magnet.as_ref().map(|magnet| magnet.peers.clone()).unwrap_or_default();
        options.resume = self.resume.clone();
        options.file_priorities = priorities(&self.record.unwanted, &self.record.high, &self.record.low);
        self.note_earlier_moves(false);
        options.trackers = self.record.trackers.clone();
        options.tracker_home = self.record.tracker_home.clone();
        options.demoted_trackers = self.record.demoted_trackers.clone();
        // Web seeds set by hand take the place of the torrent's own.
        options.web_seeds = self.record.web_seeds.clone();
        (options.sequential, options.edges_first) = (self.record.sequential, self.record.edges_first);
        (options.limit_down, options.limit_up) = (self.record.limit_down, self.record.limit_up);
        options.group = self.group.clone();
        options.metadata_only = metadata_only;
        let started = match (&self.meta, &self.magnet) {
            (Some(meta), _) => session.add((**meta).clone(), options),
            (None, Some(magnet)) => {
                // Trackers edited since the link was added replace its own.
                let mut magnet = magnet.clone();
                if let Some(seeds) = &self.record.web_seeds {
                    magnet.web_seeds = seeds.clone();
                }
                if let Some(tiers) = &self.record.trackers {
                    magnet.trackers = tiers.iter().flatten().cloned().collect();
                }
                session.add_magnet(magnet, options)
            }
            (None, None) => return,
        };
        (self.last.error, self.failed_since) = (None, None);
        match started {
            Ok(handle) => {
                if !self.named.is_empty() {
                    handle.add_peers(std::mem::take(&mut self.named));
                }
                self.handle = Some(handle);
            }
            Err(error) => warn!(name = self.name(), %error, "could not start torrent"),
        }
    }

    /// Pulls the latest progress and resume data from the running torrent
    /// and updates the transfer rates, which assume one call per second.
    /// Returns the `.torrent` file of a magnet link when its metadata has
    /// just arrived, so that it can be stored.
    fn refresh(&mut self) -> Option<Vec<u8>> {
        let Some(handle) = &self.handle else {
            (self.rate_down, self.rate_up) = (0, 0);
            // Not seeding, so not seeding in vain either.
            (self.quiet_secs, self.stalled_secs) = (0, 0);
            // Neither paused nor running: starting it failed.
            if !self.record.paused && !self.moving && !self.restarting && !self.queued {
                self.failed_since.get_or_insert_with(Instant::now);
            }
            return None;
        };
        let now = handle.progress().borrow().clone();
        self.rate_down = now.downloaded.saturating_sub(self.last.downloaded);
        self.rate_up = now.uploaded.saturating_sub(self.last.uploaded);
        self.last = now;
        match self.last.state {
            State::Error => drop(self.failed_since.get_or_insert_with(Instant::now)),
            _ => self.failed_since = None,
        }
        self.stalled_secs = if self.last.state == State::Downloading && self.rate_down == 0 { self.stalled_secs + 1 } else { 0 };
        match self.last.state {
            State::Seeding => {
                self.record.seeded_secs += 1;
                self.quiet_secs = if self.rate_up == 0 { self.quiet_secs + 1 } else { 0 };
            }
            // More was selected or a check found damage: the limits count again.
            State::Downloading => {
                self.record.seed_done = false;
                self.quiet_secs = 0;
            }
            _ => {}
        }
        if let Some(resume) = handle.resume_data() {
            self.resume = Some(resume);
        }
        if self.meta.is_none()
            && let Some(file) = handle.torrent_file()
            && let Ok(meta) = match self.magnet.as_ref().map(|magnet| magnet.info_hash) {
                Some(known) => Metainfo::from_bytes_known_as(&file, &known),
                None => Metainfo::from_bytes(&file),
            }
        {
            // The link may have asked for some of the files only; the
            // torrent itself applied that when the metadata arrived.
            if let (Some(magnet), true) = (&self.magnet, self.record.unwanted.is_empty()) {
                self.record.unwanted = magnet.unwanted(meta.files.len());
            }
            self.meta = Some(Arc::new(meta));
            return Some(file);
        }
        None
    }

    /// Whether the torrent runs and has received nothing for so long that
    /// it gives up its place among the downloads allowed at once; never
    /// with `minutes` at zero.
    fn stalled(&self, minutes: u32) -> bool {
        minutes > 0 && self.handle.is_some() && self.stalled_secs >= u64::from(minutes) * 60
    }

    /// Whether the torrent takes one of the places for downloads: it runs
    /// or waits for its turn, and has something left to fetch.
    fn downloads(&self) -> bool {
        let stopped = self.record.paused || self.moving || self.record.moving_to.is_some();
        let failed = self.last.state == State::Error || (self.handle.is_none() && !self.queued && !self.restarting);
        !stopped && !failed && (self.meta.is_none() || self.last.bytes_left > 0)
    }

    fn view(&self) -> TorrentView {
        let state = match (&self.handle, self.record.paused, self.last.state) {
            _ if self.moving => "moving",
            // Stopping takes a moment; the check is as good as under way.
            _ if self.restarting && !self.record.paused => "checking",
            (None, true, _) => "paused",
            (None, false, _) if self.queued => "queued",
            (None, false, _) | (_, _, State::Error) => "error",
            (_, _, State::Metadata) => "metadata",
            (_, _, State::Checking) => "checking",
            (_, _, State::Downloading) => "downloading",
            (_, _, State::Seeding) => "seeding",
            // A state of a later version of the library.
            _ => "checking",
        };
        let failed_to_start = self.handle.is_none() && !self.record.paused && !self.moving && !self.restarting && !self.queued;
        let (uploaded, downloaded) = self.totals();
        TorrentView {
            id: hex(&self.id),
            name: self.name(),
            state,
            error: self.last.error.clone().or(failed_to_start.then(|| "the torrent could not be started".to_owned())),
            size: self.meta.as_ref().map_or(0, |meta| meta.total_length),
            wanted: self.last.bytes_wanted,
            left: self.last.bytes_left,
            bytes_done: self.last.bytes_done,
            pieces_done: self.last.pieces_done,
            checked: self.last.checked,
            pieces_total: self.last.pieces_total,
            uploaded,
            downloaded,
            rate_down: self.rate_down,
            rate_up: self.rate_up,
            peers: if self.handle.is_some() { self.last.peers } else { 0 },
            added_at: self.record.added_at,
            private: self.meta.as_ref().is_some_and(|meta| meta.private),
            label: self.record.label.clone(),
            tags: self.record.tags.clone(),
            finished: self.handle.is_none() && self.record.paused && self.record.seed_done,
            queue_place: None,
        }
    }
}

pub struct Manager {
    session: Session,
    db: Arc<Db>,
    locations: Locations,
    /// The general seeding limits as (ratio in percent, minutes).
    seed_limits: Mutex<SeedLimits>,
    /// How many torrents may download at once; zero means any number.
    max_downloads: AtomicU32,
    /// See [`Limits::queue_stalled_minutes`].
    stalled_minutes: AtomicU32,
    rates: Mutex<Rates>,
    /// Never held across an await, nor while `torrents` is held.
    history: Mutex<History>,
    /// Seconds counted towards the next writing of the totals.
    unsaved_secs: AtomicU32,
    /// What is set for labels. Never held across an await, and never
    /// taken while `torrents` is held.
    labels: Mutex<BTreeMap<String, Label>>,
    /// The program run when a download completes, with its arguments.
    on_complete: std::sync::OnceLock<Vec<String>>,
    /// Not more of them at once than this allows.
    programs: Arc<tokio::sync::Semaphore>,
    /// Never held across an await.
    torrents: Mutex<BTreeMap<InfoHash, Entry>>,
    /// Serialises operations that change the set of running torrents, so
    /// that, for example, a resume cannot race with a pause still stopping.
    operations: tokio::sync::Mutex<()>,
    /// Set when the daemon stops: a copy under way gives up at once and
    /// is finished at the next start.
    pub(crate) stopping: Arc<AtomicBool>,
    /// Torrents in the making. Never held across an await.
    creations: Mutex<crate::creation::Creations>,
    /// One torrent is hashed at a time.
    pub(crate) creating: Arc<tokio::sync::Semaphore>,
}

/// The trackers that `kept` has in a later tier than `own`, if `kept` is
/// `own` with nothing changed but trackers moved to later tiers: every
/// tier of `kept` then holds trackers of one tier of `own`, which come
/// later from tier to tier, and after them, where a moved tracker is
/// put, only such as `own` has earlier. `None` for any other
/// arrangement, which somebody made by hand.
fn moved_later(own: &[Vec<String>], kept: &[Vec<String>]) -> Option<Vec<String>> {
    let at_home = |url: &String| own.iter().position(|tier| tier.contains(url));
    let (mut named, mut theirs): (Vec<&String>, Vec<&String>) = (own.iter().flatten().collect(), kept.iter().flatten().collect());
    named.sort();
    theirs.sort();
    if named != theirs || named.windows(2).any(|pair| pair[0] == pair[1]) {
        return None;
    }
    let (mut away, mut last) = (Vec::new(), None);
    for tier in kept {
        let latest = tier.iter().filter_map(at_home).max()?;
        if last.is_some_and(|last| latest <= last) {
            return None;
        }
        last = Some(latest);
        let stayed = tier.iter().take_while(|url| at_home(url) == Some(latest)).count();
        if tier[stayed..].iter().any(|url| at_home(url) == Some(latest)) {
            return None;
        }
        away.extend(tier[stayed..].iter().cloned());
    }
    Some(away)
}

impl Manager {
    /// Loads the stored torrents and starts those that are not paused.
    pub async fn load(session: Session, db: Arc<Db>, locations: Locations) -> Result<Arc<Self>, Error> {
        let stored = blocking(&db, |db| db.torrents()).await?;
        let (ratio_percent, minutes, idle_minutes, action) = blocking(&db, |db| db.seed_limits()).await?;
        let seed_limits = SeedLimits { ratio_percent, minutes, idle_minutes, action: SeedAction::from_number(action) };
        let alternative = blocking(&db, |db| db.alternative_limits()).await?;
        let rates = Rates { normal: session.rate_limits(), alternative, active: false };
        // The totals count from the first start that kept them.
        let totals = blocking(&db, |db| db.totals()).await?.unwrap_or((0, 0, unix_now()));
        let (peer_down, peer_up) = blocking(&db, |db| db.peer_rate_limits()).await?;
        session.set_peer_rate_limits(peer_down, peer_up);
        let labels: BTreeMap<String, Label> = blocking(&db, |db| db.labels()).await?.into_iter().map(|(name, settings)| (name, Label::new(settings))).collect();
        let mut torrents = BTreeMap::new();
        let mut unfinished = Vec::new();
        let mut settled = Vec::new();
        for mut item in stored {
            let skip = |error: &dyn std::fmt::Display| {
                warn!(id = hex(&item.info_hash), %error, "skipping unreadable stored torrent");
            };
            let mut entry = match &item.source {
                Source::File(file) => match Metainfo::from_bytes_known_as(file, &item.info_hash) {
                    Ok(meta) => {
                        // A renaming that was cut short: each file is taken where it is.
                        if let Some(intended) = item.record.renaming_to.take() {
                            item.record.places = settled_places(&meta, &item.record, &intended);
                            settled.push((item.info_hash, item.record.clone()));
                        }
                        Entry::new(meta, item.record, item.resume)
                    }
                    Err(error) => {
                        skip(&error);
                        continue;
                    }
                },
                Source::Magnet(uri) => match Magnet::parse(uri) {
                    Ok(magnet) => Entry::from_magnet(magnet, item.record),
                    Err(error) => {
                        skip(&error);
                        continue;
                    }
                },
            };
            entry.group = entry.record.label.as_ref().and_then(|label| labels.get(label)?.group.clone());
            // A move that was cut short is finished first.
            if entry.record.moving_to.is_some() {
                entry.moving = true;
                unfinished.push(item.info_hash);
            } else if !entry.record.paused {
                // One that was never checked is checked before it can wait.
                match entry.resume.is_some() || entry.meta.is_none() {
                    true => entry.queued = true,
                    false => entry.start(&session),
                }
            }
            torrents.insert(item.info_hash, entry);
        }
        if !settled.is_empty() {
            blocking(&db, move |db| db.set_records(&settled)).await?;
        }
        // Those beyond the number of downloads allowed at once wait; the
        // others start.
        let max_downloads = blocking(&db, |db| db.max_downloads()).await?;
        let stalled_minutes = blocking(&db, |db| db.queue_stalled_minutes()).await?;
        let wait = waiting(&torrents, max_downloads, stalled_minutes);
        for (id, entry) in torrents.iter_mut().filter(|(_, entry)| entry.queued) {
            if !wait.contains(id) {
                entry.start(&session);
            }
        }
        let manager = Manager {
            session,
            db,
            locations,
            seed_limits: Mutex::new(seed_limits),
            max_downloads: AtomicU32::new(max_downloads),
            stalled_minutes: AtomicU32::new(stalled_minutes),
            rates: Mutex::new(rates),
            labels: Mutex::new(labels),
            on_complete: std::sync::OnceLock::new(),
            programs: Arc::new(tokio::sync::Semaphore::new(MAX_PROGRAMS)),
            history: Mutex::new(History {
                recent: Series::new(1, 300),
                day: Series::new(60, 1440),
                total: (totals.0, totals.1),
                since: totals.2,
                stored: (totals.0, totals.1),
            }),
            unsaved_secs: AtomicU32::new(0),
            torrents: Mutex::new(torrents),
            operations: tokio::sync::Mutex::new(()),
            stopping: Arc::new(AtomicBool::new(false)),
            creations: Mutex::default(),
            creating: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        manager.apply_rates();
        let manager = Arc::new(manager);
        for id in unfinished {
            let manager = manager.clone();
            tokio::spawn(async move {
                warn!(id = hex(&id), "finishing a move of data that was cut short");
                if let Err(error) = manager.carry_out(id).await {
                    warn!(id = hex(&id), %error, "the move could not be finished");
                }
            });
        }
        Ok(manager)
    }

    /// Puts the rate limits in effect that belong to this moment: the
    /// alternative ones while they are switched on or scheduled.
    fn apply_rates(&self) {
        let mut rates = self.rates.lock().expect("rates lock");
        let (weekday, minute) = local_time();
        let alternative = rates.alternative.clone();
        let active = alternative.enabled || alternative.covers(weekday, minute);
        if active != rates.active {
            info!(active, "the alternative rate limits changed state");
        }
        rates.active = active;
        let wanted = if active { (alternative.limit_down, alternative.limit_up) } else { rates.normal };
        if self.session.rate_limits() != wanted {
            self.session.set_rate_limits(wanted.0, wanted.1);
        }
    }

    fn torrents(&self) -> std::sync::MutexGuard<'_, BTreeMap<InfoHash, Entry>> {
        self.torrents.lock().expect("torrent map lock")
    }

    pub fn list(&self) -> Vec<TorrentView> {
        let torrents = self.torrents();
        let places: BTreeMap<InfoHash, u32> = queue_order(&torrents).into_iter().zip(1..).collect();
        torrents.iter().map(|(id, entry)| TorrentView { queue_place: places.get(id).copied(), ..entry.view() }).collect()
    }

    /// Moves a torrent in the order in which downloads take their turn.
    /// The order is that of all torrents, so that a place is kept while a
    /// torrent is paused; a move by one place passes over the torrents
    /// that do not download.
    pub async fn move_in_queue(&self, id: &InfoHash, to: QueueMove) -> Result<(), Error> {
        let records: Vec<(InfoHash, TorrentRecord)> = {
            let mut torrents = self.torrents();
            if !torrents.contains_key(id) {
                return Err(Error::NotFound);
            }
            let mut order: Vec<InfoHash> = {
                let mut keyed: Vec<_> = torrents.iter().map(|(id, entry)| (entry.record.queue_rank, entry.record.added_at, *id)).collect();
                keyed.sort_unstable();
                keyed.into_iter().map(|(_, _, id)| id).collect()
            };
            let at = order.iter().position(|other| other == id).expect("the torrent is in the order");
            let counts = |other: &InfoHash| torrents.get(other).is_some_and(Entry::downloads);
            let target = match to {
                QueueMove::Top => 0,
                QueueMove::Bottom => order.len() - 1,
                QueueMove::Up => order[..at].iter().rposition(counts).unwrap_or(at),
                QueueMove::Down => order[at + 1..].iter().position(counts).map_or(at, |ahead| at + 1 + ahead),
            };
            let moved = order.remove(at);
            order.insert(target, moved);
            let mut changed = Vec::new();
            for (rank, id) in order.into_iter().enumerate() {
                let entry = torrents.get_mut(&id).expect("the torrent is in the list");
                if entry.record.queue_rank != rank as i64 {
                    entry.record.queue_rank = rank as i64;
                    changed.push((id, entry.stored()));
                }
            }
            changed
        };
        blocking(&self.db, move |db| db.set_records(&records)).await?;
        self.queue().await;
        Ok(())
    }

    pub fn detail(&self, id: &InfoHash) -> Option<TorrentDetail> {
        let torrents = self.torrents();
        let entry = torrents.get(id)?;
        let summary = entry.view();
        let download_dir = entry.record.download_dir.clone();
        Some(match &entry.meta {
            Some(meta) => TorrentDetail {
                summary,
                download_dir,
                piece_length: meta.piece_length,
                v2: meta.is_v2(),
                comment: meta.comment.clone(),
                created_by: meta.created_by.clone(),
                creation_date: meta.creation_date,
                trackers: entry.tiers(),
                web_seeds: meta.web_seeds.clone(),
                files: file_views(meta, &entry.record, entry.resume.as_deref()),
                options: entry.options(),
                seeded_secs: entry.record.seeded_secs,
            },
            // Only what the magnet link itself says is known so far.
            None => TorrentDetail {
                summary,
                download_dir,
                piece_length: 0,
                v2: false,
                comment: None,
                created_by: None,
                creation_date: None,
                trackers: entry.tiers(),
                web_seeds: entry.magnet.as_ref().map(|magnet| magnet.web_seeds.clone()).unwrap_or_default(),
                files: Vec::new(),
                options: entry.options(),
                seeded_secs: entry.record.seeded_secs,
            },
        })
    }

    /// Which pieces a torrent has, as a bitfield with the first piece in
    /// the highest bit of the first byte, and how many pieces there are.
    pub async fn pieces(&self, id: &InfoHash) -> Option<(u32, Vec<u8>, Vec<u8>, Vec<u8>)> {
        let (total, have, fetching, absent) = {
            let torrents = self.torrents();
            let entry = torrents.get(id)?;
            let total = entry.meta.as_ref().map_or(0, |meta| meta.pieces.len() as u32);
            let have = entry.resume.as_deref().and_then(|bytes| resume::pieces(bytes, total));
            let handle = entry.handle.as_ref();
            (total, have.unwrap_or_else(|| Bitfield::new(total)), handle.map(Torrent::fetching), handle.map(Torrent::absent))
        };
        // Which of the others are on their way.
        let mut underway = Bitfield::new(total);
        if let Some(fetching) = fetching {
            fetching.await.into_iter().filter(|index| *index < total).for_each(|index| underway.set(index));
        }
        // And which nobody connected has: none, where that is not known.
        let size = underway.as_bytes().len();
        let absent = match absent {
            Some(absent) => absent.await.map(|field| field.as_bytes().to_vec()),
            None => None,
        };
        let absent = absent.filter(|field| field.len() == size).unwrap_or_else(|| vec![0; size]);
        Some((total, have.as_bytes().to_vec(), underway.as_bytes().to_vec(), absent))
    }

    /// Adds a torrent from the contents of a `.torrent` file and starts it,
    /// saving to `dir` or else to the default directory.
    pub async fn add(&self, file: Vec<u8>, new: NewTorrent) -> Result<InfoHash, Error> {
        let _guard = self.operations.lock().await;
        let meta = Metainfo::from_bytes(&file)?;
        let id = meta.info_hash;
        if self.torrents().contains_key(&id) {
            return Err(Error::Duplicate);
        }
        let record = self.new_record(new, Some(&meta.name)).await?;
        let stored = record.clone();
        blocking(&self.db, move |db| db.put_torrent(&id, &file, &stored)).await?;

        self.admit(id, Entry::new(meta, record, None));
        Ok(id)
    }

    /// Reads a torrent file without adding it, so that its files can be
    /// chosen first. Padding files are left out, as in the details.
    pub fn inspect(&self, file: &[u8]) -> Result<Inspected, Error> {
        let meta = Metainfo::from_bytes(file)?;
        let files = meta.files.iter().enumerate().filter(|(_, file)| !file.padding);
        Ok(Inspected {
            id: hex(&meta.info_hash),
            present: self.torrents().contains_key(&meta.info_hash),
            files: files.map(|(index, file)| InspectedFile { index, path: file.path.clone(), size: file.length }).collect(),
            name: meta.name,
            size: meta.total_length,
            private: meta.private,
        })
    }

    /// Adds a torrent by magnet link. Its metadata is fetched from peers.
    pub async fn add_magnet(&self, uri: &str, new: NewTorrent) -> Result<InfoHash, Error> {
        let _guard = self.operations.lock().await;
        let magnet = Magnet::parse(uri)?;
        let id = magnet.info_hash;
        if self.torrents().contains_key(&id) {
            return Err(Error::Duplicate);
        }
        let record = self.new_record(new, None).await?;
        let (stored, uri) = (record.clone(), uri.trim().to_owned());
        blocking(&self.db, move |db| db.put_magnet(&id, &uri, &stored)).await?;

        self.admit(id, Entry::from_magnet(magnet, record));
        Ok(id)
    }

    /// The record of a torrent about to be added; fails if the directory
    /// or the label asked for is not acceptable.
    async fn new_record(&self, new: NewTorrent, name: Option<&str>) -> Result<TorrentRecord, Error> {
        let label = checked_label(new.label)?;
        // Without a directory of its own it goes where its label says.
        let labelled = || self.labels.lock().expect("labels lock").get(label.as_ref()?)?.settings.download_dir.clone();
        let requested = new.download_dir.or_else(labelled);
        let download_dir = self.place(requested).await?;
        // With a directory for incomplete downloads the data is kept there
        // first, unless something of that name is in its place already: a
        // torrent added again for data that is there is checked where it is.
        let present = match name {
            Some(name) => {
                let path = download_dir.join(name);
                spawn_blocking(move || path.symlink_metadata().is_ok()).await.expect("checking task panicked")
            }
            None => false,
        };
        let (download_dir, done_dir) = match &self.locations.incomplete {
            Some(incomplete) if !present && *incomplete != download_dir => (incomplete.clone(), Some(download_dir)),
            _ => (download_dir, None),
        };
        Ok(TorrentRecord {
            paused: new.paused,
            added_at: unix_now(),
            download_dir,
            unwanted: Vec::new(),
            high: Vec::new(),
            trackers: None,
            tracker_home: None,
            demoted_trackers: Vec::new(),
            tracker_moves_known: true,
            web_seeds: None,
            uploaded: 0,
            downloaded: 0,
            label,
            tags: Vec::new(),
            places: Vec::new(),
            renaming_to: None,
            // After all that have a place already, and after those added
            // before it: the second of its adding does not tell them apart.
            queue_rank: self
                .torrents()
                .values()
                .map(|entry| entry.record.queue_rank)
                .filter(|rank| *rank >= NEW_RANK)
                .max()
                .map_or(NEW_RANK, |rank| rank.saturating_add(1)),
            sequential: false,
            edges_first: false,
            low: Vec::new(),
            limit_down: 0,
            limit_up: 0,
            seed_ratio_percent: None,
            seed_minutes: None,
            seeded_secs: 0,
            seed_done: false,
            moving_to: None,
            done_dir,
        })
    }

    /// Changes a torrent's own limits and piece order at once and stores them.
    pub async fn set_options(&self, id: &InfoHash, options: TorrentOptions) -> Result<(), Error> {
        let record = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
            let record = &mut entry.record;
            let seeding = (
                options.seed_ratio_percent.map(|percent| percent.min(MAX_SEED_RATIO_PERCENT)),
                options.seed_minutes.map(|minutes| minutes.min(MAX_SEED_MINUTES)),
            );
            // New seeding limits apply even if earlier ones were reached.
            if seeding != (record.seed_ratio_percent, record.seed_minutes) {
                record.seed_done = false;
            }
            (record.seed_ratio_percent, record.seed_minutes) = seeding;
            record.sequential = options.sequential;
            record.edges_first = options.edges_first;
            (record.limit_down, record.limit_up) = (options.limit_down.min(MAX_LIMIT), options.limit_up.min(MAX_LIMIT));
            if let Some(handle) = &entry.handle {
                handle.set_sequential(record.sequential);
                handle.set_edges_first(record.edges_first);
                handle.set_rate_limits(record.limit_down, record.limit_up);
            }
            entry.stored()
        };
        let id = *id;
        Ok(blocking(&self.db, move |db| db.update_torrent(&id, &record, None)).await?)
    }

    /// Sets or, with `None` or an empty text, removes a torrent's label.
    pub async fn set_label(&self, id: &InfoHash, label: Option<String>) -> Result<(), Error> {
        let label = checked_label(label)?;
        let group = self.group_of(label.as_deref());
        let record = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
            entry.record.label = label;
            // With the label go the limits its torrents share.
            entry.group = group.clone();
            if let Some(handle) = &entry.handle {
                handle.set_rate_group(group);
            }
            entry.stored()
        };
        let id = *id;
        Ok(blocking(&self.db, move |db| db.update_torrent(&id, &record, None)).await?)
    }

    /// Adds one tag to a torrent's tags, or takes it away.
    pub async fn change_tag(&self, id: &InfoHash, tag: &str, add: bool) -> Result<(), Error> {
        let mut tags = self.torrents().get(id).ok_or(Error::NotFound)?.record.tags.clone();
        tags.retain(|known| known != tag.trim());
        if add {
            tags.push(tag.to_owned());
        }
        self.set_tags(id, tags).await
    }

    /// Gives a torrent the tags named, in place of those it has. Tags
    /// only mark torrents: unlike a label they carry no settings.
    pub async fn set_tags(&self, id: &InfoHash, tags: Vec<String>) -> Result<(), Error> {
        let mut checked = BTreeSet::new();
        for tag in tags {
            match checked_label(Some(tag)) {
                Ok(Some(tag)) if !tag.contains(',') => checked.insert(tag),
                Ok(None) => continue,
                _ => return Err(Error::BadTags),
            };
        }
        if checked.len() > MAX_TAGS {
            return Err(Error::BadTags);
        }
        let record = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
            entry.record.tags = checked.into_iter().collect();
            entry.stored()
        };
        let id = *id;
        Ok(blocking(&self.db, move |db| db.update_torrent(&id, &record, None)).await?)
    }

    /// The group in which the torrents of a label share limits, if the
    /// label has any.
    fn group_of(&self, label: Option<&str>) -> Option<RateGroup> {
        self.labels.lock().expect("labels lock").get(label?)?.group.clone()
    }

    /// The labels that are in use or have settings, by name.
    pub fn labels(&self) -> Vec<LabelView> {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for entry in self.torrents().values() {
            if let Some(label) = &entry.record.label {
                *counts.entry(label.clone()).or_default() += 1;
            }
        }
        let labels = self.labels.lock().expect("labels lock");
        let names: BTreeSet<&String> = counts.keys().chain(labels.keys()).collect();
        let view = |name: &String| LabelView {
            name: name.clone(),
            settings: labels.get(name).map(|label| label.settings.clone()).unwrap_or_default(),
            torrents: counts.get(name).copied().unwrap_or(0),
        };
        names.into_iter().map(view).collect()
    }

    /// Sets the limits, the colour and the directory of a label, for the
    /// torrents that carry it now and those that will; with `None` the
    /// label has no settings any more. The torrents keep the label.
    pub async fn set_label_settings(&self, name: String, settings: Option<LabelSettings>) -> Result<(), Error> {
        let _guard = self.operations.lock().await;
        let name = checked_label(Some(name))?.ok_or(Error::BadLabel)?;
        let settings = match settings {
            Some(settings) => {
                let colored = |color: &String| color.len() == 7 && color.starts_with('#') && color[1..].bytes().all(|b| b.is_ascii_hexdigit());
                if settings.color.as_ref().is_some_and(|color| !colored(color)) {
                    return Err(Error::BadColor);
                }
                let download_dir = match settings.download_dir {
                    Some(dir) => Some(self.place(Some(dir)).await?),
                    None => None,
                };
                let limits = (settings.limit_down.min(MAX_LIMIT), settings.limit_up.min(MAX_LIMIT));
                let color = settings.color.map(|color| color.to_ascii_lowercase());
                Some(LabelSettings { limit_down: limits.0, limit_up: limits.1, color, download_dir })
            }
            None => None,
        };
        // Nothing set is the same as no settings.
        let settings = settings.filter(|settings| *settings != LabelSettings::default());
        let (group, stored) = {
            let mut labels = self.labels.lock().expect("labels lock");
            let group = match settings {
                Some(settings) => {
                    if !labels.contains_key(&name) && labels.len() >= MAX_LABELS_SET {
                        return Err(Error::TooManyLabels);
                    }
                    // The group there is keeps its torrents; only its limits change.
                    let group = match (labels.get(&name).and_then(|label| label.group.clone()), Label::new(settings.clone()).group) {
                        (Some(old), Some(_)) => {
                            old.set_limits(settings.limit_down, settings.limit_up);
                            Some(old)
                        }
                        (_, new) => new,
                    };
                    labels.insert(name.clone(), Label { settings, group: group.clone() });
                    group
                }
                None => {
                    labels.remove(&name);
                    None
                }
            };
            let stored: BTreeMap<String, LabelSettings> = labels.iter().map(|(name, label)| (name.clone(), label.settings.clone())).collect();
            (group, stored)
        };
        for entry in self.torrents().values_mut().filter(|entry| entry.record.label.as_deref() == Some(&name)) {
            entry.group = group.clone();
            if let Some(handle) = &entry.handle {
                handle.set_rate_group(group.clone());
            }
        }
        Ok(blocking(&self.db, move |db| db.set_labels(&stored)).await?)
    }

    /// Whether a torrent with this identifier is there.
    pub fn contains(&self, id: &InfoHash) -> bool {
        self.torrents().contains_key(id)
    }

    pub fn locations(&self) -> &Locations {
        &self.locations
    }

    /// What the daemon is and how it is connected.
    pub fn status(&self) -> StatusView {
        let torrents = self.torrents();
        let (ipv4, ipv6) = self.session.reached_from_outside();
        let ago = |at: Option<SystemTime>| at.map(|at| at.elapsed().map_or(0, |since| since.as_secs()));
        StatusView {
            version: env!("CARGO_PKG_VERSION"),
            peer_port: self.session.port(),
            dht_nodes: self.session.dht_node_count(),
            local_discovery: self.session.local_discovery(),
            mapped_port: self.session.mapped_port(),
            reached_ipv4_secs: ago(ipv4),
            reached_ipv6_secs: ago(ipv6),
            torrents: torrents.len(),
            peers: torrents.values().map(|entry| entry.last.peers).sum(),
        }
    }

    /// The rates of all torrents together over time, and the totals.
    pub fn history(&self) -> HistoryView {
        let history = self.history.lock().expect("history lock");
        HistoryView {
            recent: history.recent.view(),
            day: history.day.view(),
            total_downloaded: history.total.0,
            total_uploaded: history.total.1,
            totals_since: history.since,
        }
    }

    /// A torrent's rates over the last half hour that it ran.
    pub fn torrent_history(&self, id: &InfoHash) -> Result<RateSeries, Error> {
        Ok(self.torrents().get(id).ok_or(Error::NotFound)?.rates.view())
    }

    /// The directories in `requested` (the default location if `None`),
    /// for choosing where to save: names only, no files, and nothing
    /// outside the configured locations.
    pub async fn directories(&self, requested: Option<PathBuf>, files: bool) -> Result<DirectoryView, Error> {
        let dir = self.place(requested).await?;
        let roots = std::iter::once(&self.locations.default).chain(&self.locations.allowed);
        let parent = dir.parent().filter(|parent| roots.clone().any(|root| parent.starts_with(root))).map(Path::to_owned);
        let listed = dir.clone();
        let found = spawn_blocking(move || {
            let entries = match std::fs::read_dir(&listed) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            };
            // What a symbolic link points to is not listed: nothing is saved through one.
            let (mut names, mut found) = (Vec::new(), Vec::new());
            for entry in entries.filter_map(Result::ok) {
                let (Ok(kind), Ok(name)) = (entry.file_type(), entry.file_name().into_string()) else { continue };
                if kind.is_dir() {
                    names.push(name);
                } else if files && kind.is_file() {
                    found.push(FileListed { name, size: entry.metadata().map_or(0, |data| data.len()) });
                }
            }
            names.sort_by_key(|name| name.to_lowercase());
            found.sort_by_key(|file| file.name.to_lowercase());
            Ok(Some((names, found)))
        })
        .await
        .expect("listing task panicked")
        .map_err(|error| Error::BadDirectory(format!("the directory cannot be read: {error}")))?;
        let exists = found.is_some();
        let (mut directories, mut files) = found.unwrap_or_default();
        let truncated = directories.len() > MAX_LISTED_DIRECTORIES || files.len() > MAX_LISTED_DIRECTORIES;
        directories.truncate(MAX_LISTED_DIRECTORIES);
        files.truncate(MAX_LISTED_DIRECTORIES);
        Ok(DirectoryView { path: dir, parent, exists, directories, files, truncated })
    }

    /// Whether `path` is one of the configured locations itself.
    pub(crate) fn is_location(&self, path: &Path) -> bool {
        std::iter::once(&self.locations.default).chain(&self.locations.allowed).any(|root| root == path)
    }

    pub(crate) fn creations(&self) -> std::sync::MutexGuard<'_, crate::creation::Creations> {
        self.creations.lock().expect("creations lock poisoned")
    }

    /// Checks a directory asked for through the API: it must lie in one of
    /// the configured locations, without `..` or symbolic links on the way.
    /// A path to a file passes the same way.
    pub(crate) async fn place(&self, requested: Option<PathBuf>) -> Result<PathBuf, Error> {
        let Some(dir) = requested else { return Ok(self.locations.default.clone()) };
        let bad = |why: &str| Error::BadDirectory(why.to_owned());
        let plain = dir.components().all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
        if !dir.is_absolute() || !plain || dir.as_os_str().len() > MAX_PATH_LENGTH {
            return Err(bad("the directory must be an absolute path without `..`"));
        }
        // Rebuilt from its parts, so that `/a//b/` and `/a/b` are the same.
        let dir: PathBuf = dir.components().collect();
        let roots = std::iter::once(&self.locations.default).chain(&self.locations.allowed);
        let Some(root) = roots.filter(|root| dir.starts_with(root)).max_by_key(|root| root.as_os_str().len()) else {
            return Err(bad("the directory is outside the locations this daemon may save to"));
        };
        let (root, below) = (root.clone(), dir.strip_prefix(root).expect("checked above").to_owned());
        let checked = spawn_blocking(move || storage::resolve(&root, &below, false)).await.expect("path check panicked");
        match checked {
            Ok(_) => Ok(dir),
            Err(error) => Err(Error::BadDirectory(error.to_string())),
        }
    }

    /// Moves a torrent's data to another directory and continues there.
    /// Nothing is overwritten: the move is refused if a file is in the way.
    pub async fn relocate(&self, id: &InfoHash, dir: PathBuf) -> Result<(), Error> {
        let guard = self.operations.lock().await;
        let target = self.place(Some(dir)).await?;
        let meta = {
            let torrents = self.torrents();
            let entry = torrents.get(id).ok_or(Error::NotFound)?;
            if entry.moving || entry.record.moving_to.is_some() {
                return Err(Error::Moving);
            }
            if entry.record.download_dir == target {
                return Ok(());
            }
            entry.meta.clone()
        };
        // Nothing is touched, and nothing recorded, if a file is in the way.
        if let Some(meta) = meta {
            let to = target.clone();
            let free = spawn_blocking(move || unoccupied(&to, &meta)).await.expect("checking task panicked");
            free.map_err(|error| Error::Move(error.to_string()))?;
        }
        let (handle, fetched, record, resume) = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
            let fetched = entry.refresh();
            entry.moving = true;
            entry.record.moving_to = Some(target);
            // Moved by hand or because it is complete: either way it has its place.
            entry.record.done_dir = None;
            entry.saved_pieces = entry.last.pieces_done;
            (entry.take_handle(), fetched, entry.stored(), entry.resume.clone())
        };
        let id = *id;
        let resume = self.halt(&id, handle).await.or(resume);
        if let Some(file) = fetched {
            blocking(&self.db, move |db| db.set_files(&[(id, file)])).await?;
        }
        blocking(&self.db, move |db| db.update_torrent(&id, &record, resume.as_deref())).await?;
        // Other torrents are not kept waiting while the data is copied.
        drop(guard);
        self.carry_out(id).await
    }

    /// Gives a file of a torrent, or a directory of them, another path
    /// below its download directory: `from` is the path of the file or
    /// directory as it is now, `to` the one it gets. The torrent stops
    /// while its files are renamed and goes on where it was; what peers
    /// and web seeds are told does not change. Nothing is replaced: a
    /// file found in the way fails the whole step. A file that is in the
    /// new place already and not in the old one, renamed by hand, is taken
    /// as it is.
    pub async fn rename(&self, id: &InfoHash, from: &str, to: &str) -> Result<(), Error> {
        let _guard = self.operations.lock().await;
        let (meta, dir) = {
            let torrents = self.torrents();
            let entry = torrents.get(id).ok_or(Error::NotFound)?;
            if entry.moving || entry.record.moving_to.is_some() {
                return Err(Error::Moving);
            }
            (entry.meta.clone().ok_or(Error::Pending)?, entry.record.download_dir.clone())
        };
        let (from, to) = (Path::new(from), PathBuf::from(to));
        let real = meta.files.iter().enumerate().filter(|(_, file)| !file.padding);
        let changes: Vec<(usize, PathBuf)> = real
            .filter_map(|(index, file)| {
                let rest = file.path.strip_prefix(from).ok()?;
                Some((index, if rest.as_os_str().is_empty() { to.clone() } else { to.join(rest) }))
            })
            .collect();
        if changes.is_empty() || from.as_os_str().is_empty() {
            return Err(Error::NoSuchPath);
        }
        let placed = meta.placed(&changes)?;
        let changed = changes.iter().filter(|(index, path)| meta.files[*index].path != *path);
        let moves: Vec<(PathBuf, PathBuf)> = changed.map(|(index, path)| (meta.files[*index].path.clone(), path.clone())).collect();
        if moves.is_empty() {
            return Ok(());
        }
        // Nor where another torrent keeps a file, whether it is there yet or not.
        {
            let torrents = self.torrents();
            let others = torrents.iter().filter(|(other, entry)| *other != id && entry.record.download_dir == dir).filter_map(|(_, entry)| entry.meta.as_ref());
            let theirs: std::collections::HashSet<&Path> =
                others.flat_map(|meta| meta.files.iter().filter(|file| !file.padding).map(|file| file.path.as_path())).collect();
            if let Some((_, taken)) = moves.iter().find(|(_, new)| theirs.contains(new.as_path())) {
                return Err(Error::Move(format!("{} is a file of another torrent", dir.join(taken).display())));
            }
        }
        // Nothing is stopped if a file is in the way.
        let (at, planned) = (dir.clone(), moves.clone());
        let free = spawn_blocking(move || renames(&at, &planned).map(drop)).await.expect("checking task panicked");
        free.map_err(|error| Error::Move(error.to_string()))?;

        let (handle, fetched, resume) = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
            let fetched = entry.refresh();
            entry.saved_pieces = entry.last.pieces_done;
            (entry.take_handle(), fetched, entry.resume.clone())
        };
        let (id, ran) = (*id, handle.is_some());
        let resume = self.halt(&id, handle).await.or(resume);
        if let Some(file) = fetched {
            blocking(&self.db, move |db| db.set_files(&[(id, file)])).await?;
        }
        // What is about to be done is written down first: should the
        // daemon end before the record says where the files are, the next
        // start finds each of them where it is.
        let intent = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(&id).ok_or(Error::NotFound)?;
            entry.record.renaming_to = Some(placed.places());
            entry.stored()
        };
        blocking(&self.db, move |db| db.update_torrent(&id, &intent, None)).await?;
        let renamed = spawn_blocking(move || rename_files(&dir, &moves)).await.expect("renaming task panicked");
        let record = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(&id).ok_or(Error::NotFound)?;
            entry.record.renaming_to = None;
            if renamed.is_ok() {
                entry.record.places = placed.places();
                entry.meta = Some(Arc::new(placed));
            }
            if ran && !entry.record.paused && !self.stopping.load(Ordering::Relaxed) {
                entry.start(&self.session);
            }
            entry.stored()
        };
        blocking(&self.db, move |db| db.update_torrent(&id, &record, resume.as_deref())).await?;
        renamed.map_err(|error| Error::Move(error.to_string()))
    }

    /// Moves the data of a torrent to where its record says it is going,
    /// whether the move is new or was cut short, and starts the torrent
    /// again. Holds no lock while files are moved.
    async fn carry_out(&self, id: InfoHash) -> Result<(), Error> {
        let (meta, from, to) = {
            let torrents = self.torrents();
            let entry = torrents.get(&id).ok_or(Error::NotFound)?;
            let Some(to) = entry.record.moving_to.clone() else { return Ok(()) };
            (entry.meta.clone(), entry.record.download_dir.clone(), to)
        };
        let moved = match meta {
            Some(meta) => {
                // The directory left behind goes too if nothing else is in
                // it; the configured places themselves always stay.
                let kept = from == self.locations.default || self.locations.allowed.contains(&from) || self.locations.incomplete.as_ref() == Some(&from);
                let (to, stop) = (to.clone(), self.stopping.clone());
                spawn_blocking(move || {
                    move_files(&from, &to, &meta, &stop)?;
                    if !kept {
                        let _ = std::fs::remove_dir(&from);
                    }
                    Ok::<(), Halted>(())
                })
                .await
                .expect("moving task panicked")
            }
            None => Ok(()),
        };
        let _guard = self.operations.lock().await;
        let (record, resume) = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(&id).ok_or(Error::NotFound)?;
            entry.moving = false;
            match &moved {
                Ok(()) => {
                    entry.record.download_dir = to;
                    entry.record.moving_to = None;
                }
                Err(Halted::Undone(_)) => entry.record.moving_to = None,
                // The data is in two places: the record keeps saying where
                // it is going, and the torrent stays stopped until then.
                Err(Halted::Unfinished(error)) => {
                    entry.last.state = State::Error;
                    entry.last.error = Some(format!("its data is partly moved ({error}); resume it to finish the move"));
                }
            }
            if !entry.record.paused && !self.stopping.load(Ordering::Relaxed) {
                entry.start(&self.session);
            }
            (entry.stored(), entry.resume.clone())
        };
        blocking(&self.db, move |db| db.update_torrent(&id, &record, resume.as_deref())).await?;
        moved.map_err(|halted| match halted {
            Halted::Undone(error) | Halted::Unfinished(error) => Error::Move(error.to_string()),
        })
    }

    /// Changes how connections are made from now on, while the session
    /// runs: how they are obfuscated, how many there may be for all
    /// torrents together, and, where uTP is spoken, whether it is tried
    /// before TCP. Connections there are stay as they are.
    pub fn set_connections(&self, encryption: athelion_core::session::Encryption, max_connections: usize, utp_first: Option<bool>) {
        self.session.set_encryption(encryption);
        self.session.set_max_connections(max_connections);
        if let Some(first) = utp_first {
            self.session.set_utp_first(first);
        }
    }

    /// The addresses whose connections are refused.
    pub fn bans(&self) -> Vec<BanView> {
        let view = |ban: athelion_core::session::Ban| BanView {
            address: ban.address.to_string(),
            permanent: ban.remaining.is_none(),
            expires_in: ban.remaining.map(|left| left.as_secs()),
        };
        let range = |range: Network| BanView { address: range.to_string(), permanent: true, expires_in: None };
        let ranges = self.session.banned_ranges().into_iter().map(range);
        self.session.bans().into_iter().map(view).chain(ranges).collect()
    }

    /// Bans an address or a range until the ban is lifted, and disconnects it.
    pub async fn ban(&self, target: BanTarget) -> Result<(), Error> {
        let kept = match target {
            BanTarget::Address(address) => self.session.ban(address),
            BanTarget::Range(range) => self.session.ban_range(range),
        };
        if !kept {
            return Err(Error::TooManyBans);
        }
        self.store_bans().await
    }

    pub async fn unban(&self, target: BanTarget) -> Result<(), Error> {
        let lifted = match target {
            BanTarget::Address(address) => self.session.unban(address),
            BanTarget::Range(range) => self.session.unban_range(range),
        };
        if !lifted {
            return Err(Error::NotBanned);
        }
        self.store_bans().await
    }

    /// Only bans made on request outlive a restart.
    async fn store_bans(&self) -> Result<(), Error> {
        let permanent = self.session.bans().into_iter().filter(|ban| ban.remaining.is_none());
        let kept: Vec<IpAddr> = permanent.map(|ban| ban.address).collect();
        let ranges: Vec<String> = self.session.banned_ranges().iter().map(Network::to_string).collect();
        Ok(blocking(&self.db, move |db| db.set_banned(&kept, &ranges)).await?)
    }

    /// Starts torrents again that have been in the error state for a while.
    /// Call it regularly; it does nothing while another operation runs.
    pub async fn retry_failed(&self) {
        let Ok(_guard) = self.operations.try_lock() else { return };
        let due: Vec<(InfoHash, Option<Torrent>)> = self
            .torrents()
            .iter_mut()
            .filter(|(_, entry)| !entry.record.paused && !entry.moving && entry.record.moving_to.is_none())
            .filter(|(_, entry)| entry.failed_since.is_some_and(|since| since.elapsed() >= RETRY_INTERVAL))
            .map(|(id, entry)| (*id, entry.take_handle()))
            .collect();
        for (id, handle) in due {
            self.halt(&id, handle).await;
            if let Some(entry) = self.torrents().get_mut(&id) {
                warn!(name = entry.name(), "trying a failed torrent again");
                entry.start(&self.session);
            }
        }
    }

    /// Chooses which files of a torrent to download, by the indices of
    /// those to leave out, and which of the others to fetch first. Data
    /// already downloaded is kept.
    pub async fn set_files(&self, id: &InfoHash, mut unwanted: Vec<usize>, mut high: Vec<usize>, mut low: Vec<usize>) -> Result<(), Error> {
        let _guard = self.operations.lock().await;
        unwanted.sort_unstable();
        unwanted.dedup();
        high.sort_unstable();
        high.dedup();
        high.retain(|index| !unwanted.contains(index));
        // First wins over last where a file is named both.
        low.sort_unstable();
        low.dedup();
        low.retain(|index| !unwanted.contains(index) && !high.contains(index));
        let record = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
            let meta = entry.meta.clone().ok_or(Error::Pending)?;
            if let Some(index) = unwanted.iter().chain(&high).chain(&low).find(|index| **index >= meta.files.len()) {
                return Err(Error::NoSuchFile(*index));
            }
            entry.record.unwanted = unwanted.clone();
            entry.record.high = high.clone();
            entry.record.low = low.clone();
            match &entry.handle {
                Some(handle) => handle.set_file_priorities(&priorities(&unwanted, &high, &low)),
                // Not running: show the new totals already.
                None => {
                    let have = entry.resume.as_deref().and_then(|b| resume::pieces(b, meta.pieces.len() as u32));
                    let have = have.unwrap_or_else(|| Bitfield::new(meta.pieces.len() as u32));
                    (entry.last.bytes_wanted, entry.last.bytes_left) = selection_sizes(&meta, &unwanted, &have);
                }
            }
            entry.record.clone()
        };
        let id = *id;
        Ok(blocking(&self.db, move |db| db.update_torrent(&id, &record, None)).await?)
    }

    /// The peers a torrent is connected to. They are not stored anywhere.
    pub async fn peers(&self, id: &InfoHash) -> Result<Vec<PeerView>, Error> {
        let (listing, pieces_total) = {
            let torrents = self.torrents();
            let entry = torrents.get(id).ok_or(Error::NotFound)?;
            (entry.handle.as_ref().map(Torrent::peers), entry.last.pieces_total.max(1))
        };
        let peers: Vec<PeerInfo> = match listing {
            Some(listing) => listing.await,
            None => Vec::new(),
        };
        let mut views: Vec<PeerView> = peers
            .into_iter()
            .map(|peer| PeerView {
                address: peer.addr.to_string(),
                client: peer.client,
                outgoing: peer.outgoing,
                encrypted: peer.encrypted,
                utp: peer.utp,
                webrtc: peer.webrtc,
                progress: f64::from(peer.pieces) / f64::from(pieces_total),
                downloaded: peer.downloaded,
                uploaded: peer.uploaded,
                choking_us: peer.choking_us,
                interested: peer.interested,
                choking_them: peer.choking_them,
                peer_interested: peer.peer_interested,
                other_swarm: peer.other_swarm,
            })
            .collect();
        views.sort_by(|a, b| a.address.cmp(&b.address));
        Ok(views)
    }

    /// The trackers of a torrent with the outcome of their last announces.
    pub async fn trackers(&self, id: &InfoHash) -> Result<Vec<TrackerView>, Error> {
        let (listing, tiers, running, seen, away) = {
            let torrents = self.torrents();
            let entry = torrents.get(id).ok_or(Error::NotFound)?;
            let seen = if entry.handle.is_none() { entry.trackers_seen.clone() } else { Vec::new() };
            (entry.handle.as_ref().map(Torrent::trackers), entry.tiers(), entry.handle.is_some(), seen, entry.record.demoted_trackers.clone())
        };
        let away = &away;
        let live: Vec<TrackerInfo> = match listing {
            Some(listing) => listing.await,
            None => Vec::new(),
        };
        let unix = |time: Option<SystemTime>| time.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs());
        if !live.is_empty() {
            let view = |info: TrackerInfo| TrackerView {
                moved: away.contains(&info.url),
                url: info.url,
                tier: info.tier,
                state: match info.state {
                    TrackerState::Idle => "idle",
                    TrackerState::Announcing => "announcing",
                    TrackerState::Working => "working",
                    TrackerState::Failed => "failed",
                    _ => "idle",
                },
                error: info.error,
                peers: info.peers,
                seeders: info.seeders,
                leechers: info.leechers,
                completed: info.completed,
                last_announce: unix(info.last_announce),
                next_announce: unix(info.next_announce),
            };
            return Ok(live.into_iter().map(view).collect());
        }
        // Not running, being checked or waiting for metadata: the list alone.
        // For a stopped torrent, with what each tracker last said, if it
        // ran since the daemon started.
        let seen = &seen;
        let listed = tiers.into_iter().enumerate().flat_map(|(tier, urls)| {
            urls.into_iter().map(move |url| {
                let last = seen.iter().find(|info| info.url == url);
                TrackerView {
                    tier,
                    state: if running { "idle" } else { "inactive" },
                    error: None,
                    peers: last.and_then(|info| info.peers),
                    seeders: last.and_then(|info| info.seeders),
                    leechers: last.and_then(|info| info.leechers),
                    completed: last.and_then(|info| info.completed),
                    last_announce: last.and_then(|info| unix(info.last_announce)),
                    next_announce: None,
                    moved: away.contains(&url),
                    url,
                }
            })
        });
        Ok(listed.collect())
    }

    /// The web seeds of a torrent and how each is doing.
    pub async fn web_seeds(&self, id: &InfoHash) -> Result<Vec<WebSeedView>, Error> {
        let (listing, urls) = {
            let torrents = self.torrents();
            let entry = torrents.get(id).ok_or(Error::NotFound)?;
            let urls = match (&entry.record.web_seeds, &entry.meta, &entry.magnet) {
                (Some(seeds), _, _) => seeds.clone(),
                (None, Some(meta), _) => meta.web_seeds.clone(),
                (None, None, Some(magnet)) => magnet.web_seeds.clone(),
                (None, None, None) => Vec::new(),
            };
            (entry.handle.as_ref().map(Torrent::web_seeds), urls)
        };
        let live = match listing {
            Some(listing) => listing.await,
            None => Vec::new(),
        };
        if !live.is_empty() {
            let view = |seed: athelion_core::torrent::WebSeedInfo| WebSeedView {
                url: seed.url,
                state: match seed.state {
                    WebSeedState::Unused => "unused",
                    WebSeedState::Idle => "idle",
                    WebSeedState::Fetching => "fetching",
                    WebSeedState::Failing => "failing",
                    WebSeedState::Resting => "resting",
                    WebSeedState::Dropped => "dropped",
                    _ => "idle",
                },
                pieces: seed.pieces,
                bytes: seed.bytes,
                error: seed.error,
            };
            return Ok(live.into_iter().map(view).collect());
        }
        // Not running, being checked or waiting for metadata: the list alone.
        Ok(urls.into_iter().map(|url| WebSeedView { url, state: "inactive", pieces: 0, bytes: 0, error: None }).collect())
    }

    /// Replaces the tracker tiers of a torrent. Empty tiers are dropped and
    /// a tracker named twice is kept once.
    /// The torrent as a `.torrent` file, with the trackers as they are
    /// now, and a name to save it under.
    pub async fn torrent_file(&self, id: &InfoHash) -> Result<(String, Vec<u8>), Error> {
        let (name, tiers) = {
            let torrents = self.torrents();
            let entry = torrents.get(id).ok_or(Error::NotFound)?;
            if entry.meta.is_none() {
                return Err(Error::Pending);
            }
            (entry.name(), entry.tiers())
        };
        let id = *id;
        let file = blocking(&self.db, move |db| db.torrent_file(&id)).await?.ok_or(Error::Pending)?;
        Ok((name, Metainfo::with_trackers(&file, &tiers)?))
    }

    /// Sets the web seeds of a torrent in place of its own, or with `None`
    /// gives it back its own. A running torrent is started anew, which
    /// with its resume data takes a moment.
    pub async fn set_web_seeds(&self, id: &InfoHash, seeds: Option<Vec<String>>) -> Result<(), Error> {
        let _guard = self.operations.lock().await;
        let cleaned = seeds.map(Manager::checked_web_seeds).transpose()?;
        let (record, running) = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
            if entry.moving {
                return Err(Error::Moving);
            }
            if entry.record.web_seeds == cleaned {
                return Ok(());
            }
            entry.record.web_seeds = cleaned;
            let only_metadata = entry.only_metadata;
            (entry.record.clone(), entry.take_handle().map(|handle| (handle, only_metadata)))
        };
        if let Some((handle, only_metadata)) = running {
            self.halt(id, Some(handle)).await;
            if let Some(entry) = self.torrents().get_mut(id) {
                entry.start_as(&self.session, only_metadata);
            }
        }
        let id = *id;
        Ok(blocking(&self.db, move |db| db.update_torrent(&id, &record, None)).await?)
    }

    pub async fn set_trackers(&self, id: &InfoHash, tiers: Vec<Vec<String>>) -> Result<(), Error> {
        let _guard = self.operations.lock().await;
        let cleaned = Manager::checked_tiers(tiers)?;
        let (record, searching) = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
            // Set by hand, the tiers are where the trackers belong, but
            // for one that was moved for failing and is left alone here:
            // the torrent works that out the same way. Moves it made
            // just now are part of what is replaced.
            entry.note_earlier_moves(true);
            let before = entry.tiers();
            let _ = entry.handle.as_ref().map(Torrent::take_tracker_moves);
            let home = entry.record.tracker_home.as_ref().unwrap_or(&before);
            let (home, away) = tracker::rearrange(&before, &cleaned, home, &entry.record.demoted_trackers);
            entry.record.tracker_home = (!away.is_empty()).then_some(home);
            entry.record.demoted_trackers = away;
            entry.record.trackers = Some(cleaned.clone());
            // A link still looking for its metadata looks again, with the
            // new trackers.
            let only_metadata = entry.only_metadata;
            let searching = match (&entry.meta, &entry.handle) {
                (Some(_), Some(handle)) => {
                    handle.set_trackers(cleaned);
                    None
                }
                (None, Some(_)) => entry.take_handle().map(|handle| (handle, only_metadata)),
                _ => None,
            };
            (entry.record.clone(), searching)
        };
        if let Some((handle, only_metadata)) = searching {
            self.halt(id, Some(handle)).await;
            if let Some(entry) = self.torrents().get_mut(id) {
                entry.start_as(&self.session, only_metadata);
            }
        }
        let id = *id;
        Ok(blocking(&self.db, move |db| db.update_torrent(&id, &record, None)).await?)
    }

    /// Web seeds as they are stored: trimmed, each once; refused if one is
    /// not an `http` or `https` address or there are too many.
    pub(crate) fn checked_web_seeds(seeds: Vec<String>) -> Result<Vec<String>, Error> {
        let mut cleaned: Vec<String> = Vec::new();
        for url in seeds {
            let url = url.trim().to_owned();
            let web = url.starts_with("http://") || url.starts_with("https://");
            if !web || url.len() > MAX_WEB_SEED_LENGTH || url.chars().any(char::is_control) || tracker::check_url(&url).is_err() {
                // The rejected text is echoed back; keep it short.
                return Err(Error::BadWebSeed(url.chars().filter(|c| !c.is_control()).take(100).collect()));
            }
            if !cleaned.contains(&url) {
                cleaned.push(url);
            }
        }
        if cleaned.len() > MAX_WEB_SEEDS {
            return Err(Error::TooManyWebSeeds);
        }
        Ok(cleaned)
    }

    /// Tracker addresses as they are stored: trimmed, each once, empty
    /// tiers left out; refused if one cannot be used or there are too many.
    pub(crate) fn checked_tiers(tiers: Vec<Vec<String>>) -> Result<Vec<Vec<String>>, Error> {
        let mut seen = HashSet::new();
        let mut cleaned = Vec::new();
        for tier in tiers {
            let mut urls = Vec::new();
            for url in tier {
                let url = url.trim().to_owned();
                if tracker::check_url(&url).is_err() {
                    // The rejected text is echoed back; keep it short.
                    return Err(Error::BadTracker(url.chars().filter(|c| !c.is_control()).take(100).collect()));
                }
                if seen.insert(url.clone()) {
                    urls.push(url);
                }
            }
            if urls.len() > MAX_TIER_SIZE {
                return Err(Error::TooManyTrackers);
            }
            if !urls.is_empty() {
                cleaned.push(urls);
            }
        }
        if cleaned.len() > MAX_TIERS {
            return Err(Error::TooManyTrackers);
        }
        Ok(cleaned)
    }

    /// Closes a torrent's connection to a peer, without banning it.
    pub fn disconnect(&self, id: &InfoHash, peer: std::net::SocketAddr) -> Result<(), Error> {
        let torrents = self.torrents();
        let entry = torrents.get(id).ok_or(Error::NotFound)?;
        if let Some(handle) = &entry.handle {
            handle.disconnect(peer);
        }
        Ok(())
    }

    /// Has a torrent call on the peers named: at once if it is running,
    /// else when it next starts. They are subject
    /// to the same policy on addresses and the same bans as any peer.
    pub fn add_peers(&self, id: &InfoHash, peers: Vec<std::net::SocketAddr>) -> Result<(), Error> {
        if peers.is_empty() || peers.len() > MAX_PEERS_NAMED {
            return Err(Error::BadPeers);
        }
        let mut torrents = self.torrents();
        let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
        match &entry.handle {
            Some(handle) => handle.add_peers(peers),
            // Not running (yet): called on when it is. The last named are kept.
            None => {
                entry.named.extend(peers);
                let over = entry.named.len().saturating_sub(MAX_PEERS_NAMED);
                entry.named.drain(..over);
            }
        }
        Ok(())
    }

    /// Asks a running torrent to announce to its trackers now. Trackers
    /// announced to within the last minute are left alone.
    pub fn announce(&self, id: &InfoHash) -> Result<(), Error> {
        let torrents = self.torrents();
        let entry = torrents.get(id).ok_or(Error::NotFound)?;
        if let Some(handle) = &entry.handle {
            handle.reannounce();
        }
        Ok(())
    }

    /// Discards what is known about a torrent's data and verifies every
    /// piece on disk again: at once if it is running, otherwise when it is
    /// next resumed.
    pub async fn recheck(&self, id: &InfoHash) -> Result<(), Error> {
        let _guard = self.operations.lock().await;
        let handle = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
            if entry.meta.is_none() {
                return Err(Error::Pending);
            }
            if entry.moving || entry.record.moving_to.is_some() {
                return Err(Error::Moving);
            }
            // Until it runs again the torrent is neither paused nor failed,
            // and nothing of its old progress is shown.
            entry.restarting = true;
            entry.last.error = None;
            (entry.last.pieces_done, entry.last.checked, entry.last.bytes_done, entry.last.peers) = (0, 0, 0, 0);
            entry.take_handle()
        };
        if let Some(handle) = handle {
            handle.stop().await;
        }
        let record = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
            entry.restarting = false;
            entry.resume = None;
            entry.saved_pieces = 0;
            entry.last.state = State::Checking;
            entry.last.error = None;
            (entry.last.pieces_done, entry.last.checked, entry.last.bytes_done, entry.last.peers) = (0, 0, 0, 0);
            (entry.last.bytes_wanted, entry.last.bytes_left) = match &entry.meta {
                Some(meta) => selection_sizes(meta, &entry.record.unwanted, &Bitfield::new(meta.pieces.len() as u32)),
                None => (0, 0),
            };
            if !entry.record.paused {
                entry.start(&self.session);
            }
            entry.stored()
        };
        // Empty resume data is not trusted, so a restart checks again.
        let id = *id;
        Ok(blocking(&self.db, move |db| db.update_torrent(&id, &record, Some(&[]))).await?)
    }

    pub fn limits(&self) -> LimitsView {
        let seeding = *self.seed_limits.lock().expect("seed limits lock");
        let rates = self.rates.lock().expect("rates lock");
        let (limit_down, limit_up) = rates.normal;
        let (effective_limit_down, effective_limit_up) = self.session.rate_limits();
        LimitsView {
            effective_limit_down,
            effective_limit_up,
            limits: Limits {
                limit_down,
                limit_up,
                seed_ratio_percent: seeding.ratio_percent,
                seed_minutes: seeding.minutes,
                seed_idle_minutes: seeding.idle_minutes,
                seed_action: seeding.action,
                peer_limit_down: self.session.peer_rate_limits().0,
                peer_limit_up: self.session.peer_rate_limits().1,
                alternative: rates.alternative.clone(),
                max_downloads: self.max_downloads.load(Ordering::Relaxed),
                queue_stalled_minutes: self.stalled_minutes.load(Ordering::Relaxed),
            },
            alternative_active: rates.active,
            time_zone: time_zone(),
        }
    }

    /// Changes the transfer limits at once and stores them.
    pub async fn set_limits(&self, limits: Limits) -> Result<(), Error> {
        let (down, up) = (limits.limit_down.min(MAX_LIMIT), limits.limit_up.min(MAX_LIMIT));
        let seeding = SeedLimits {
            ratio_percent: limits.seed_ratio_percent.min(MAX_SEED_RATIO_PERCENT),
            minutes: limits.seed_minutes.min(MAX_SEED_MINUTES),
            idle_minutes: limits.seed_idle_minutes.min(MAX_SEED_MINUTES),
            action: limits.seed_action,
        };
        let alternative = Alternative {
            limit_down: limits.alternative.limit_down.min(MAX_LIMIT),
            limit_up: limits.alternative.limit_up.min(MAX_LIMIT),
            from_minute: limits.alternative.from_minute.min(MINUTES_IN_A_DAY - 1),
            to_minute: limits.alternative.to_minute.min(MINUTES_IN_A_DAY - 1),
            days: limits.alternative.days & 0x7f,
            more: (limits.alternative.more.iter().take(MAX_MORE_PERIODS))
                .map(|period| db::Period {
                    from_minute: period.from_minute.min(MINUTES_IN_A_DAY - 1),
                    to_minute: period.to_minute.min(MINUTES_IN_A_DAY - 1),
                    days: period.days & 0x7f,
                })
                .collect(),
            ..limits.alternative
        };
        let per_peer = (limits.peer_limit_down.min(MAX_LIMIT), limits.peer_limit_up.min(MAX_LIMIT));
        self.session.set_peer_rate_limits(per_peer.0, per_peer.1);
        {
            let mut rates = self.rates.lock().expect("rates lock");
            (rates.normal, rates.alternative) = ((down, up), alternative.clone());
        }
        self.apply_rates();
        *self.seed_limits.lock().expect("seed limits lock") = seeding;
        let max_downloads = limits.max_downloads.min(MAX_DOWNLOADS);
        self.max_downloads.store(max_downloads, Ordering::Relaxed);
        let stalled_minutes = limits.queue_stalled_minutes.min(MAX_SEED_MINUTES);
        self.stalled_minutes.store(stalled_minutes, Ordering::Relaxed);
        Ok(blocking(&self.db, move |db| {
            db.set_max_downloads(max_downloads)?;
            db.set_queue_stalled_minutes(stalled_minutes)?;
            db.set_rate_limits(down, up)?;
            db.set_peer_rate_limits(per_peer.0, per_peer.1)?;
            db.set_alternative_limits(&alternative)?;
            db.set_seed_limits(seeding.ratio_percent, seeding.minutes, seeding.idle_minutes, seeding.action as u32)
        })
        .await?)
    }

    /// Stops a torrent, keeping it in the list.
    pub async fn pause(&self, id: &InfoHash) -> Result<(), Error> {
        self.stop(id, false).await
    }

    /// Stops a torrent: for good until it is resumed, or, with `queue`,
    /// until it is its turn to download.
    async fn stop(&self, id: &InfoHash, queue: bool) -> Result<(), Error> {
        let _guard = self.operations.lock().await;
        let (handle, record, resume, fetched) = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
            // It may have been paused or stopped since the queue was looked at.
            if queue && (entry.record.paused || entry.handle.is_none() || entry.moving || entry.restarting) {
                return Ok(());
            }
            let fetched = entry.refresh();
            (entry.record.paused, entry.queued) = (!queue, queue);
            entry.saved_pieces = entry.last.pieces_done;
            let handle = entry.take_handle();
            entry.saved_totals = entry.totals();
            (handle, entry.record.clone(), entry.resume.clone(), fetched)
        };
        let id = *id;
        // What the trackers said stays on show while it is stopped.
        if let Some(handle) = &handle {
            let seen = handle.trackers().await;
            if let Some(entry) = self.torrents().get_mut(&id) {
                entry.trackers_seen = seen;
            }
        }
        let resume = self.halt(&id, handle).await.or(resume);
        if let Some(file) = fetched {
            blocking(&self.db, move |db| db.set_files(&[(id, file)])).await?;
        }
        Ok(blocking(&self.db, move |db| db.update_torrent(&id, &record, resume.as_deref())).await?)
    }

    pub async fn resume(&self, id: &InfoHash) -> Result<(), Error> {
        let guard = self.operations.lock().await;
        // A move that was cut short is finished before anything runs.
        let unfinished = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
            if entry.moving {
                return Err(Error::Moving);
            }
            let unfinished = entry.record.moving_to.is_some();
            if unfinished {
                (entry.moving, entry.record.paused, entry.failed_since) = (true, false, None);
                entry.last.error = None;
            }
            unfinished
        };
        if unfinished {
            drop(guard);
            return self.carry_out(*id).await;
        }
        let _guard = guard;
        // Resuming a torrent that failed starts it afresh.
        let failed = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
            match entry.last.state {
                State::Error => entry.take_handle(),
                // Run so far for its metadata alone: now for all of it.
                _ if entry.only_metadata => entry.take_handle(),
                _ => None,
            }
        };
        self.halt(id, failed).await;
        let record = {
            let mut torrents = self.torrents();
            let entry = torrents.get_mut(id).ok_or(Error::NotFound)?;
            entry.record.paused = false;
            if entry.handle.is_none() {
                if entry.last.state == State::Error {
                    entry.last.state = State::Checking;
                }
                entry.start(&self.session);
            }
            entry.stored()
        };
        let id = *id;
        Ok(blocking(&self.db, move |db| db.update_torrent(&id, &record, None)).await?)
    }

    /// Removes a torrent and optionally deletes its downloaded files.
    pub async fn remove(&self, id: &InfoHash, delete_data: bool) -> Result<(), Error> {
        let _guard = self.operations.lock().await;
        if self.torrents().get(id).ok_or(Error::NotFound)?.moving {
            return Err(Error::Moving);
        }
        let mut entry = self.torrents().remove(id).ok_or(Error::NotFound)?;
        if let Some(handle) = entry.handle.take() {
            handle.stop().await;
        }
        let id = *id;
        blocking(&self.db, move |db| db.remove_torrent(&id)).await?;
        if let (true, Some(meta)) = (delete_data, entry.meta.take()) {
            let _ = spawn_blocking(move || delete_files(&entry.record.download_dir, &meta)).await;
        }
        Ok(())
    }

    /// Refreshes progress and rates, and stores the metadata of magnet
    /// links as it arrives. Call once per second.
    pub async fn tick(&self) {
        self.apply_rates();
        let fetched: Vec<(InfoHash, Vec<u8>)> = self.torrents().iter_mut().filter_map(|(id, entry)| Some((*id, entry.refresh()?))).collect();
        if !fetched.is_empty() {
            // With the metadata goes what the link said of the files.
            let records: Vec<(InfoHash, TorrentRecord)> = {
                let torrents = self.torrents();
                fetched.iter().filter_map(|(id, _)| Some((*id, torrents.get(id)?.record.clone()))).collect()
            };
            let stored = blocking(&self.db, move |db| db.set_files(&fetched).and_then(|()| db.set_records(&records))).await;
            if let Err(error) = stored {
                warn!(%error, "could not store the metadata of a magnet link");
            }
        }
        // Trackers that a torrent moved a tier later, as they kept
        // failing, are kept there for the next start.
        // One that works again goes back the same way.
        let moved: Vec<(InfoHash, TorrentRecord)> = {
            let mut torrents = self.torrents();
            let moved = torrents.iter_mut().filter_map(|(id, entry)| {
                let moves = entry.handle.as_ref().map(Torrent::take_tracker_moves).unwrap_or_default();
                let before = (entry.record.trackers.clone(), entry.record.demoted_trackers.clone(), entry.record.tracker_moves_known);
                entry.note_earlier_moves(true);
                let mut tiers = entry.tiers();
                for tracker in moves {
                    let record = &mut entry.record;
                    match tracker {
                        TrackerMove::Demoted(url) => {
                            let home = tiers.clone();
                            if tracker::demote(&mut tiers, &url) {
                                record.tracker_home.get_or_insert(home);
                                if !record.demoted_trackers.contains(&url) {
                                    record.demoted_trackers.push(url);
                                }
                            }
                        }
                        TrackerMove::Promoted(url) => {
                            if let Some(home) = &record.tracker_home {
                                tracker::promote(&mut tiers, home, &record.demoted_trackers, &url);
                            }
                            record.demoted_trackers.retain(|other| *other != url);
                        }
                        _ => {}
                    }
                    record.trackers = Some(tiers.clone());
                    // All are back: the tiers are as they were.
                    if record.demoted_trackers.is_empty() {
                        record.tracker_home = None;
                    }
                }
                let after = (&entry.record.trackers, &entry.record.demoted_trackers, entry.record.tracker_moves_known);
                (after != (&before.0, &before.1, before.2)).then(|| (*id, entry.record.clone()))
            });
            moved.collect()
        };
        if !moved.is_empty()
            && let Err(error) = blocking(&self.db, move |db| db.set_records(&moved)).await
        {
            warn!(%error, "could not store the new order of a torrent's trackers");
        }
        // The rates of this second, for each torrent and for all together.
        let (down, up) = {
            let mut torrents = self.torrents();
            for entry in torrents.values_mut().filter(|entry| entry.handle.is_some()) {
                entry.rates.add(entry.rate_down, entry.rate_up);
            }
            torrents.values().fold((0, 0), |sum, entry| (sum.0 + entry.rate_down, sum.1 + entry.rate_up))
        };
        let unsaved = {
            let mut history = self.history.lock().expect("history lock");
            history.recent.add(down, up);
            history.day.add(down, up);
            history.total = (history.total.0 + down, history.total.1 + up);
            let due = self.unsaved_secs.fetch_add(1, Ordering::Relaxed) + 1 >= TOTALS_SAVE_INTERVAL as u32 || self.stopping.load(Ordering::Relaxed);
            (due && history.total != history.stored).then(|| {
                history.stored = history.total;
                (history.total, history.since)
            })
        };
        if let Some(((down, up), since)) = unsaved {
            self.unsaved_secs.store(0, Ordering::Relaxed);
            if let Err(error) = blocking(&self.db, move |db| db.set_totals(down, up, since)).await {
                warn!(%error, "could not store the transfer totals");
            }
        }
        // A link that ran for its metadata alone has it now, and rests.
        let rested: Vec<(InfoHash, Option<Torrent>)> = (self.torrents().iter_mut())
            .filter(|(_, entry)| entry.only_metadata && entry.meta.is_some())
            .map(|(id, entry)| (*id, entry.take_handle()))
            .collect();
        for (id, handle) in rested {
            self.halt(&id, handle).await;
        }
        // Torrents that have seeded enough are stopped, as if paused.
        let general = *self.seed_limits.lock().expect("seed limits lock");
        let finished: Vec<InfoHash> = self
            .torrents()
            .iter_mut()
            .filter(|(_, entry)| entry.seeded_enough(general))
            .map(|(id, entry)| {
                entry.record.seed_done = true;
                *id
            })
            .collect();
        for id in finished {
            let done = match general.action {
                SeedAction::Stop => self.pause(&id).await,
                SeedAction::Remove => self.remove(&id, false).await,
                SeedAction::RemoveWithData => self.remove(&id, true).await,
            };
            match done {
                Ok(()) if general.action != SeedAction::Stop => {
                    info!(id = hex(&id), with_data = general.action == SeedAction::RemoveWithData, "removed a torrent that has seeded enough");
                }
                Ok(()) => {}
                Err(error) => warn!(id = hex(&id), %error, "could not stop a torrent that has seeded enough"),
            }
        }
        self.queue().await;
    }

    /// Keeps at most the allowed number of torrents downloading: the ones
    /// added first go first, the others wait, stopped, and are shown as
    /// queued. A check that is under way is let finish first.
    async fn queue(&self) {
        let limit = self.max_downloads.load(Ordering::Relaxed);
        let hold: Vec<InfoHash> = {
            let mut torrents = self.torrents();
            let wait = waiting(&torrents, limit, self.stalled_minutes.load(Ordering::Relaxed));
            let mut hold = Vec::new();
            for (id, entry) in torrents.iter_mut() {
                match (wait.contains(id), entry.queued) {
                    (false, true) => entry.start(&self.session),
                    (true, false) if entry.handle.is_some() && !entry.restarting && entry.last.state != State::Checking => hold.push(*id),
                    _ => {}
                }
            }
            hold
        };
        for id in hold {
            if let Err(error) = self.stop(&id, true).await {
                warn!(id = hex(&id), %error, "could not stop a torrent that waits for its turn");
            }
        }
    }

    /// Takes a new torrent into the list and, unless it is paused, starts
    /// it: what is there of its data is checked before it is known whether
    /// it has anything to wait for.
    fn admit(&self, id: InfoHash, mut entry: Entry) {
        entry.group = self.group_of(entry.record.label.as_deref());
        if !entry.record.paused {
            entry.start(&self.session);
        } else if entry.meta.is_none() {
            // A link added paused still learns what it holds, so that its
            // files can be chosen before anything is downloaded.
            entry.start_for_metadata(&self.session);
        }
        self.torrents().insert(id, entry);
    }

    /// Names the program to run whenever a download completes, with its
    /// arguments; it can be set once. It is started without a shell, as
    /// the daemon's user, and is told of the torrent in its environment
    /// alone (`ATHELION_ID`, `ATHELION_NAME`, `ATHELION_DIR`), never in
    /// its arguments: a torrent's name is whatever its maker wrote.
    pub fn run_on_complete(&self, command: Vec<String>) {
        if !command.is_empty() {
            let _ = self.on_complete.set(command);
        }
    }

    /// Runs the completion program for the downloads that completed since
    /// the last call and are in their place. Call once per second, after
    /// [`Manager::place_completed`].
    pub fn tell_of_completed(&self) {
        let finished: Vec<(InfoHash, String, PathBuf)> = self
            .torrents()
            .iter_mut()
            .filter_map(|(id, entry)| {
                entry.handle.as_ref()?;
                match entry.last.state {
                    State::Downloading if entry.last.bytes_left > 0 => entry.was_incomplete = true,
                    State::Seeding if entry.was_incomplete && entry.record.done_dir.is_none() && !entry.moving && entry.record.moving_to.is_none() => {
                        entry.was_incomplete = false;
                        return Some((*id, entry.name(), entry.record.download_dir.clone()));
                    }
                    _ => {}
                }
                None
            })
            .collect();
        let Some(command) = self.on_complete.get() else { return };
        for (id, name, dir) in finished {
            let (command, turns) = (command.clone(), self.programs.clone());
            tokio::spawn(async move {
                let Ok(_turn) = turns.acquire_owned().await else { return };
                let mut program = tokio::process::Command::new(&command[0]);
                program.args(&command[1..]).env_clear().env("PATH", "/usr/local/bin:/usr/bin:/bin");
                program.env("ATHELION_ID", hex(&id)).env("ATHELION_NAME", &name).env("ATHELION_DIR", &dir);
                program.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true);
                match tokio::time::timeout(PROGRAM_TIMEOUT, program.status()).await {
                    Ok(Ok(status)) if status.success() => info!(id = hex(&id), "the completion program ran"),
                    Ok(Ok(status)) => warn!(id = hex(&id), %status, "the completion program failed"),
                    Ok(Err(error)) => warn!(id = hex(&id), %error, program = command[0], "the completion program could not be started"),
                    Err(_) => warn!(id = hex(&id), "the completion program took too long and was stopped"),
                }
            });
        }
    }

    /// Moves downloads that were kept elsewhere until complete to their
    /// place. Call once per second. A move across file systems takes as
    /// long as the copy, and later ones wait for it.
    pub async fn place_completed(&self) {
        let complete: Vec<(InfoHash, PathBuf)> = self
            .torrents()
            .iter()
            .filter(|(_, entry)| entry.handle.is_some() && !entry.moving && entry.record.moving_to.is_none())
            .filter(|(_, entry)| matches!(entry.last.state, State::Seeding))
            .filter_map(|(id, entry)| Some((*id, entry.record.done_dir.clone()?)))
            .collect();
        for (id, dir) in complete {
            let Err(error) = self.relocate(&id, dir).await else { continue };
            // Not tried again every second: it stays where it is, and can
            // be moved by hand once what is in the way is gone.
            warn!(id = hex(&id), %error, "a completed download could not be moved to its place");
            let record = self.torrents().get_mut(&id).map(|entry| {
                entry.record.done_dir = None;
                entry.record.clone()
            });
            if let Some(record) = record
                && let Err(error) = blocking(&self.db, move |db| db.set_records(&[(id, record)])).await
            {
                warn!(%error, "could not store a torrent's record");
            }
        }
    }

    /// Remembers the DHT nodes in use, so that the next start does not
    /// depend on the bootstrap nodes.
    pub async fn save_dht_nodes(&self) {
        let nodes = self.session.dht_nodes();
        if !nodes.is_empty()
            && let Err(error) = blocking(&self.db, move |db| db.set_dht_nodes(&nodes)).await
        {
            warn!(%error, "could not save the DHT nodes");
        }
    }

    /// Writes resume data for torrents that gained pieces since the last save.
    pub async fn save_resume(&self) -> Result<(), Error> {
        let changed: Vec<(InfoHash, Vec<u8>)> = self
            .torrents()
            .iter_mut()
            .filter_map(|(id, entry)| {
                // Without resume data (during a check) there is nothing to save yet.
                let resume = entry.resume.as_ref()?;
                let mark = {
                    use std::hash::{Hash, Hasher};
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    resume.hash(&mut hasher);
                    hasher.finish()
                };
                if entry.saved_pieces == entry.last.pieces_done && entry.saved_resume == mark {
                    return None;
                }
                (entry.saved_pieces, entry.saved_resume) = (entry.last.pieces_done, mark);
                Some((*id, resume.clone()))
            })
            .collect();
        let totals: Vec<(InfoHash, TorrentRecord)> = self
            .torrents()
            .iter_mut()
            .filter(|(_, entry)| entry.saved_totals != entry.totals() || entry.record.seeded_secs >= entry.saved_seeded + SEEDED_SAVE_INTERVAL)
            .map(|(id, entry)| {
                entry.saved_totals = entry.totals();
                entry.saved_seeded = entry.record.seeded_secs;
                (*id, entry.stored())
            })
            .collect();
        if !totals.is_empty() {
            blocking(&self.db, move |db| db.set_records(&totals)).await?;
        }
        if changed.is_empty() {
            return Ok(());
        }
        Ok(blocking(&self.db, move |db| db.set_resume(&changed)).await?)
    }

    /// Saves resume data and stops every torrent, announcing the stop to
    /// trackers within a bounded time.
    pub async fn shutdown(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        // First, and waited for: the daemon may be about to start anew in
        // this very process, which would leave the port open at the router.
        self.session.end_port_mapping().await;
        let _guard = self.operations.lock().await;
        self.tick().await;
        self.save_dht_nodes().await;
        if let Err(error) = self.save_resume().await {
            warn!(%error, "could not save resume data during shutdown");
        }
        let mut stopping = JoinSet::new();
        for (id, entry) in self.torrents().iter_mut() {
            if let Some(handle) = entry.handle.take() {
                let id = *id;
                stopping.spawn(async move { (id, handle.stop().await) });
            }
        }
        // The final resume data records what the files look like, so that
        // a change made while the daemon is down is noticed.
        let mut last: Vec<(InfoHash, Vec<u8>)> = Vec::new();
        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, async {
            while let Some(stopped) = stopping.join_next().await {
                if let Ok((id, Some(resume))) = stopped {
                    last.push((id, resume));
                }
            }
        })
        .await;
        if !last.is_empty()
            && let Err(error) = blocking(&self.db, move |db| db.set_resume(&last)).await
        {
            warn!(%error, "could not save resume data during shutdown");
        }
    }

    /// Stops a torrent taken out of its entry and keeps its final resume
    /// data, which records what its files look like.
    async fn halt(&self, id: &InfoHash, handle: Option<Torrent>) -> Option<Vec<u8>> {
        let resume = handle?.stop().await?;
        if let Some(entry) = self.torrents().get_mut(id) {
            entry.resume = Some(resume.clone());
        }
        Some(resume)
    }
}

/// The torrents that wait for their turn when at most `limit` may download
/// at once: all but the first `limit` in their order. None
/// when the limit is zero.
fn waiting(torrents: &BTreeMap<InfoHash, Entry>, limit: u32, stalled_minutes: u32) -> HashSet<InfoHash> {
    if limit == 0 {
        return HashSet::new();
    }
    // One that runs and gets nothing does not hold up the next in line.
    let counted = queue_order(torrents).into_iter().filter(|id| !torrents[id].stalled(stalled_minutes));
    counted.skip(limit as usize).collect()
}

/// The torrents that download or wait to, in the order in which they take
/// their turn: by the place given by hand, then as they were added.
/// The rank of the first torrent added after the queue was last put in order.
const NEW_RANK: i64 = i64::MAX / 2;

fn queue_order(torrents: &BTreeMap<InfoHash, Entry>) -> Vec<InfoHash> {
    let mut downloading: Vec<(i64, u64, InfoHash)> =
        torrents.iter().filter(|(_, entry)| entry.downloads()).map(|(id, entry)| (entry.record.queue_rank, entry.record.added_at, *id)).collect();
    downloading.sort_unstable();
    downloading.into_iter().map(|(_, _, id)| id).collect()
}

async fn blocking<T: Send + 'static>(db: &Arc<Db>, operation: impl FnOnce(&Db) -> db::Result<T> + Send + 'static) -> db::Result<T> {
    let db = db.clone();
    spawn_blocking(move || operation(&db)).await.expect("database task panicked")
}

/// Bytes in the pieces the selected files need, and how many of those
/// are not in `have`.
fn selection_sizes(meta: &Metainfo, unwanted: &[usize], have: &Bitfield) -> (u64, u64) {
    let wanted = wanted_pieces(meta, unwanted);
    let size = |pieces: &mut dyn Iterator<Item = u32>| pieces.map(|i| u64::from(meta.piece_len(i))).sum();
    (size(&mut wanted.ones()), size(&mut wanted.ones().filter(|i| !have.get(*i))))
}

/// The files of a torrent with how much of each is in verified pieces.
fn file_views(meta: &Metainfo, record: &TorrentRecord, resume: Option<&[u8]>) -> Vec<FileView> {
    let have = resume.and_then(|bytes| resume::pieces(bytes, meta.pieces.len() as u32));
    let piece_length = u64::from(meta.piece_length);
    let files = meta.files.iter().enumerate().filter(|(_, file)| !file.padding).map(|(index, file)| {
        let end = file.offset + file.length;
        let pieces = match file.length {
            0 => 0..0,
            _ => file.offset / piece_length..(end - 1) / piece_length + 1,
        };
        // The part of each verified piece that lies inside the file.
        let done = pieces
            .filter(|piece| have.as_ref().is_some_and(|have| have.get(*piece as u32)))
            .map(|piece| {
                let start = piece * piece_length;
                (start + u64::from(meta.piece_len(piece as u32))).min(end) - start.max(file.offset)
            })
            .sum();
        let wanted = !record.unwanted.contains(&index);
        let high = wanted && record.high.contains(&index);
        let low = wanted && !high && record.low.contains(&index);
        FileView { index, path: file.path.clone(), size: file.length, done, wanted, high, low }
    });
    files.collect()
}

/// The files of a record that are not downloaded as the others are, as
/// the library takes them. A file named both first and last counts as first.
fn priorities(unwanted: &[usize], high: &[usize], low: &[usize]) -> Vec<(usize, Priority)> {
    let of = |files: &[usize], priority| files.iter().map(move |file| (*file, priority)).collect::<Vec<_>>();
    [of(low, Priority::Low), of(high, Priority::High), of(unwanted, Priority::Skip)].concat()
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// How a move ended that did not succeed.
#[derive(Debug)]
enum Halted {
    /// Everything is back where it was.
    Undone(std::io::Error),
    /// Some files are in the new place and some in the old.
    Unfinished(std::io::Error),
}

/// The name a file is copied under until the copy is whole.
fn part_of(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".athelion-part");
    target.with_file_name(name)
}

/// The place of the unfinished copy beside `target`.
fn part_entry(target: &storage::Entry) -> std::io::Result<storage::Entry> {
    target.sibling(part_of(target.path()).file_name().unwrap_or_default().to_os_string())
}

/// The place `relative` names below `root`, or `None` where a directory
/// on the way is missing.
fn place(root: &Path, relative: &Path) -> std::io::Result<Option<storage::Entry>> {
    match storage::Entry::find(root, relative, false) {
        Ok(entry) => Ok(Some(entry)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Every place below its directory where a file of the torrent may be:
/// its own, and the one where it is kept out of sight while it is not
/// wanted.
fn stored_paths(meta: &Metainfo) -> Vec<PathBuf> {
    let files = meta.files.iter().filter(|file| !file.padding);
    files.flat_map(|file| [file.path.clone(), storage::aside_path(&file.path)]).collect()
}

/// Fails if a file of the torrent already exists below `to`.
fn unoccupied(to: &Path, meta: &Metainfo) -> std::io::Result<()> {
    for file in stored_paths(meta) {
        // A symbolic link there is refused, as an error of its own.
        if let Some(target) = place(to, &file)?
            && target.found()?.is_some()
        {
            let message = format!("{} already exists", target.path().display());
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, message));
        }
    }
    Ok(())
}

/// Where the files of a torrent are after a renaming that was cut short:
/// each under its new path if it is found there, and under its old one
/// if not. Nothing is renamed; a file that the end came upon under both
/// names, which are then two names of one file, loses the old one.
fn settled_places(meta: &Metainfo, record: &TorrentRecord, intended: &[(usize, PathBuf)]) -> Vec<(usize, PathBuf)> {
    use std::os::unix::fs::MetadataExt;
    let (Ok(old), Ok(new)) = (meta.placed(&record.places), meta.placed(intended)) else { return record.places.clone() };
    let dir = &record.download_dir;
    let is_there = |path: &Path| matches!(place(dir, path), Ok(Some(place)) if matches!(place.found(), Ok(Some(_))));
    let mut places = Vec::new();
    for (index, (was, now)) in old.files.iter().zip(&new.files).enumerate().filter(|(_, (was, _))| !was.padding) {
        let mut chosen = was;
        for (from, to) in [(was.path.clone(), now.path.clone()), (storage::aside_path(&was.path), storage::aside_path(&now.path))] {
            if from == to || !is_there(&to) {
                continue;
            }
            chosen = now;
            let same = |a: &std::fs::Metadata, b: &std::fs::Metadata| a.is_file() && (a.dev(), a.ino()) == (b.dev(), b.ino());
            if let (Ok(Some(stale)), Ok(a), Ok(b)) = (place(dir, &from), std::fs::symlink_metadata(dir.join(&from)), std::fs::symlink_metadata(dir.join(&to)))
                && same(&a, &b)
            {
                let _ = stale.remove_file();
            }
        }
        if chosen.origin.is_some() {
            places.push((index, chosen.path.clone()));
        }
    }
    // Should the two halves not go together, the files are looked for
    // where they were; what is elsewhere is then fetched or checked again.
    match meta.placed(&places) {
        Ok(_) => places,
        Err(error) => {
            warn!(id = hex(&meta.info_hash), %error, "a renaming that was cut short cannot be told apart; the files are taken to be where they were");
            record.places.clone()
        }
    }
}

/// What is to be renamed below `dir` for files to go from one path to
/// another: a file may be in its place or out of sight, and goes to the
/// same kind of place under its new path. One that is in neither needs
/// nothing. Fails if anything is where a file is to go, in sight or out.
fn renames(dir: &Path, moves: &[(PathBuf, PathBuf)]) -> std::io::Result<Vec<(PathBuf, PathBuf)>> {
    let is_there = |path: &Path| Ok::<_, std::io::Error>(matches!(place(dir, path)?, Some(place) if place.found()?.is_some()));
    let mut there = Vec::new();
    for (old, new) in moves {
        let pairs = [(old.clone(), new.clone()), (storage::aside_path(old), storage::aside_path(new))];
        let mut any = false;
        for (from, to) in &pairs {
            if is_there(from)? {
                any = true;
                there.push((from.clone(), to.clone()));
            }
        }
        if let Some((_, taken)) = pairs.iter().find(|(_, to)| any && is_there(to).unwrap_or(true)) {
            let message = format!("{} already exists", dir.join(taken).display());
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, message));
        }
    }
    Ok(there)
}

/// Renames files below `dir`, making the directories they go to and
/// removing those left empty. Nothing is replaced, and a failure is undone.
fn rename_files(dir: &Path, moves: &[(PathBuf, PathBuf)]) -> std::io::Result<()> {
    // Given its new name by a link, which never replaces a file that is
    // there; where the file system has no links, by renaming.
    rename_files_by(dir, moves, |source, target| match source.link(target) {
        Ok(()) => source.remove_file(),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(error),
        Err(_) => source.rename(target),
    })
}

/// [`rename_files`], with what gives one file its new name passed in.
fn rename_files_by(
    dir: &Path,
    moves: &[(PathBuf, PathBuf)],
    mut step: impl FnMut(&storage::Entry, &storage::Entry) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let there = renames(dir, moves)?;
    let mut done: Vec<(storage::Entry, storage::Entry)> = Vec::new();
    let outcome = (|| {
        for (old, new) in &there {
            let (source, target) = (storage::Entry::find(dir, old, false)?, storage::Entry::find(dir, new, true)?);
            step(&source, &target)?;
            done.push((source, target));
        }
        Ok(())
    })();
    if outcome.is_err() {
        for (source, target) in done.iter().rev() {
            let _ = target.rename(source);
        }
    }
    // The directories nothing is in any more, the deepest first: those
    // the files left, or after a failure those made for them.
    let left =
        if outcome.is_ok() { there.iter().map(|(old, _)| old.as_path()).collect::<Vec<_>>() } else { there.iter().map(|(_, new)| new.as_path()).collect() };
    let directories: BTreeSet<&Path> = left.iter().flat_map(|file| file.ancestors().skip(1)).filter(|path| !path.as_os_str().is_empty()).collect();
    for directory in directories.iter().rev() {
        if let Ok(Some(place)) = place(dir, directory) {
            let _ = place.remove_dir();
        }
    }
    outcome
}

/// Moves a torrent's files from one directory to another, creating
/// directories as needed and removing those left empty. Nothing is
/// overwritten. It can be run again after being cut short at any point:
/// a file is under its name in the new place only when it is whole there,
/// so one found in both places is whole in the new one and the old copy
/// goes. A failure other than being told to stop is undone.
fn move_files(from: &Path, to: &Path, meta: &Metainfo, stop: &AtomicBool) -> Result<(), Halted> {
    let files = stored_paths(meta);
    let files: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    let mut moved: Vec<(storage::Entry, storage::Entry)> = Vec::new();
    // Whether an earlier run already moved some: then undoing this run
    // alone would not put everything back.
    let mut begun_before = false;
    let outcome = (|| {
        std::fs::create_dir_all(to)?;
        for file in &files {
            let source = place(from, file)?;
            let here = match &source {
                Some(source) => source.found()?,
                None => None,
            };
            // Nothing is made in the new place for a file that is in
            // neither, which is so for one of its two possible places.
            let Some(target) = (match here {
                Some(_) => Some(storage::Entry::find(to, file, true)?),
                None => place(to, file)?,
            }) else {
                continue;
            };
            let _ = part_entry(&target)?.remove_file();
            match (source.zip(here), target.found()?) {
                // A torrent that never ran has no files yet.
                (None, None) => {}
                (None, Some(_)) => begun_before = true,
                (Some((source, here)), Some(there)) => {
                    if here.len != there.len {
                        let message = format!("{} exists with another length", target.path().display());
                        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, message));
                    }
                    begun_before = true;
                    source.remove_file()?;
                }
                (Some((source, _)), None) => {
                    move_file(&source, &target, stop)?;
                    moved.push((source, target));
                }
            }
        }
        Ok(())
    })();
    if let Err(error) = outcome {
        if begun_before || error.kind() == std::io::ErrorKind::Interrupted {
            return Err(Halted::Unfinished(error));
        }
        let never = AtomicBool::new(false);
        for (source, target) in moved.iter().rev() {
            if move_file(target, source, &never).is_err() {
                return Err(Halted::Unfinished(error));
            }
        }
        return Err(Halted::Undone(error));
    }
    let directories: BTreeSet<&Path> = files.iter().flat_map(|file| file.ancestors().skip(1)).filter(|p| !p.as_os_str().is_empty()).collect();
    for directory in directories.iter().rev() {
        if let Ok(Some(place)) = place(from, directory) {
            let _ = place.remove_dir();
        }
    }
    Ok(())
}

/// Renames a file, or copies it and deletes the original where the two
/// places are on different file systems.
fn move_file(source: &storage::Entry, target: &storage::Entry, stop: &AtomicBool) -> std::io::Result<()> {
    match source.rename(target) {
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => copy_across(source, target, stop),
        outcome => outcome,
    }
}

/// Copies a file to another file system and deletes the original. The
/// copy is made under another name and given its own once it is whole.
fn copy_across(source: &storage::Entry, target: &storage::Entry, stop: &AtomicBool) -> std::io::Result<()> {
    let part = part_entry(target)?;
    let _ = part.remove_file();
    // Given its name by a link, which never replaces a file that is there;
    // where the file system has no links, by renaming.
    let named = copy_sparse(source, &part, stop).and_then(|()| match part.link(target) {
        Ok(()) => part.remove_file(),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(error),
        Err(_) => part.rename(target),
    });
    if let Err(error) = named {
        let _ = part.remove_file();
        return Err(error);
    }
    source.remove_file()
}

/// Copies a file, leaving out stretches of zeros so that the parts of a
/// download that are not there yet take no room in the copy either.
/// Gives up with `Interrupted` when `stop` is set.
fn copy_sparse(source: &storage::Entry, target: &storage::Entry, stop: &AtomicBool) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    const STRETCH: usize = 64 * 1024;
    let mut from = source.open(storage::Open::Read)?;
    let mut to = target.open(storage::Open::CreateNew)?;
    let mut buffer = vec![0u8; STRETCH];
    let mut length = 0u64;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "the daemon is stopping"));
        }
        // Whole stretches, so that a hole in the source stays aligned.
        let mut filled = 0;
        while filled < STRETCH {
            match from.read(&mut buffer[filled..])? {
                0 => break,
                read => filled += read,
            }
        }
        if filled == 0 {
            break;
        }
        match buffer[..filled].iter().all(|byte| *byte == 0) {
            true => {
                to.seek(SeekFrom::Current(filled as i64))?;
            }
            false => to.write_all(&buffer[..filled])?,
        }
        length += filled as u64;
    }
    // A hole at the end is made by the length alone.
    to.set_len(length)?;
    let found = from.metadata()?;
    to.set_permissions(found.permissions())?;
    // The time the source was last written to goes with it, as it does
    // when a file is renamed: the resume data names it, and with another
    // time the whole torrent would be checked after the move. Where the
    // target keeps times more coarsely, that check is what happens.
    to.set_modified(found.modified()?)?;
    to.sync_all()
}

/// Deletes a torrent's files and then any directories left empty. Paths in
/// `meta` were validated on parsing, so they cannot leave `dir`, and
/// nothing is deleted through a symbolic link.
fn delete_files(dir: &Path, meta: &Metainfo) {
    let mut directories = BTreeSet::new();
    for file in stored_paths(meta) {
        // A directory cannot be deleted this way, so what is not the
        // torrent's file stays.
        if let Ok(Some(place)) = place(dir, &file) {
            let _ = place.remove_file();
        }
        directories.extend(file.ancestors().skip(1).filter(|p| !p.as_os_str().is_empty()).map(Path::to_owned));
    }
    // Reverse lexical order visits children before their parents;
    // `remove_dir` refuses directories that still have other content.
    for directory in directories.iter().rev() {
        if let Ok(Some(place)) = place(dir, directory) {
            let _ = place.remove_dir();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_tiers_whose_trackers_were_moved_later() {
        let tiers = |text: &str| -> Vec<Vec<String>> { text.split('|').map(|tier| tier.split(',').map(str::to_owned).collect()).collect() };
        let own = tiers("a,b|c|d");
        let moved = |kept: &str| moved_later(&own, &tiers(kept));
        assert_eq!(moved("a,b|c|d"), Some(Vec::new()));
        assert_eq!(moved("b|c,a|d"), Some(vec!["a".to_owned()]));
        assert_eq!(moved("b|c|d,a"), Some(vec!["a".to_owned()]));
        assert_eq!(moved("c,a,b|d"), Some(vec!["a".to_owned(), "b".to_owned()]));
        assert_eq!(moved("d,a,b,c"), Some(vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]));
        // Made by hand: a tracker earlier than it was, another order of
        // the tiers, other trackers.
        assert_eq!(moved("a,b,c|d"), None);
        assert_eq!(moved("c|a,b|d"), None);
        assert_eq!(moved("a,b|c"), None);
        assert_eq!(moved("a,b|c|d,x"), None);
        assert_eq!(moved("a|b|c|d"), None);
    }
    use std::os::unix::fs::MetadataExt;

    /// The file at `path`, held by its directory.
    fn at(path: &Path) -> storage::Entry {
        storage::Entry::find(path.parent().unwrap(), Path::new(path.file_name().unwrap()), false).unwrap()
    }

    #[test]
    fn copies_a_file_with_its_holes() {
        let dir = std::env::temp_dir().join(format!("athelion-copy-sparse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Data, a long hole, data not on a stretch boundary, and a hole at the end.
        let mut content = vec![0u8; 12 * 1024 * 1024 + 4321];
        content[..5000].fill(1);
        content[7 * 1024 * 1024 + 77..7 * 1024 * 1024 + 9000].fill(2);
        let (source, target) = (dir.join("source"), dir.join("target"));
        {
            use std::io::{Seek, SeekFrom, Write};
            let mut file = std::fs::File::create(&source).unwrap();
            file.write_all(&content[..5000]).unwrap();
            file.seek(SeekFrom::Start(7 * 1024 * 1024 + 77)).unwrap();
            file.write_all(&content[7 * 1024 * 1024 + 77..7 * 1024 * 1024 + 9000]).unwrap();
            file.set_len(content.len() as u64).unwrap();
        }
        let go = AtomicBool::new(false);
        copy_sparse(&at(&source), &at(&target), &go).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), content);
        // Far less room than the length, where the file system keeps holes at all.
        let (before, after) = (std::fs::metadata(&source).unwrap().blocks(), std::fs::metadata(&target).unwrap().blocks());
        if before * 512 < 1024 * 1024 {
            assert!(after * 512 < 1024 * 1024, "the copy takes {} bytes", after * 512);
        }
        // An existing file is not written over.
        assert!(copy_sparse(&at(&source), &at(&target), &go).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn three_files() -> Metainfo {
        let mut torrent = b"d4:infod5:filesld6:lengthi3e4:pathl1:aeed6:lengthi3e4:pathl3:sub1:beed6:lengthi3e4:pathl1:ceee".to_vec();
        torrent.extend_from_slice(b"4:name1:t12:piece lengthi16384e6:pieces20:xxxxxxxxxxxxxxxxxxxxee");
        Metainfo::from_bytes(&torrent).unwrap()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("athelion-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A file kept out of sight because it is not wanted is moved and
    /// deleted with the rest, and its hidden directory with it.
    #[test]
    fn moves_and_deletes_what_is_kept_out_of_sight() {
        let dir = scratch("move-aside");
        let (from, to) = (dir.join("from"), dir.join("to"));
        let meta = three_files();
        let put = |path: PathBuf, content: &[u8]| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        put(from.join("t/a"), b"one");
        put(from.join("t/.athelion-skipped/sub/b"), b"two");
        put(from.join("t/c"), b"333");
        unoccupied(&to, &meta).unwrap();
        move_files(&from, &to, &meta, &AtomicBool::new(false)).unwrap();
        assert_eq!(std::fs::read(to.join("t/a")).unwrap(), b"one");
        assert_eq!(std::fs::read(to.join("t/.athelion-skipped/sub/b")).unwrap(), b"two");
        assert!(!to.join("t/sub").exists(), "nothing is made where the file is not");
        assert!(!from.join("t").exists(), "the old place is empty");
        assert!(unoccupied(&to, &meta).is_err());
        // Something that is not the torrent's stays, and so its directory.
        put(to.join("t/notes"), b"mine");
        delete_files(&to, &meta);
        let left: Vec<_> = std::fs::read_dir(to.join("t")).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(left, ["notes"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A renaming that fails part of the way is undone: the files that
    /// had their new names have their old ones again, and the directories
    /// made for them are gone.
    #[test]
    fn undoes_a_renaming_that_fails_part_of_the_way() {
        let dir = scratch("rename-undone");
        let put = |path: &str, content: &[u8]| {
            std::fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
            std::fs::write(dir.join(path), content).unwrap();
        };
        put("t/a", b"one");
        put("t/.athelion-skipped/b", b"two");
        put("t/c", b"three");
        let moves: Vec<(PathBuf, PathBuf)> =
            [("t/a", "new/deep/a"), ("t/b", "new/deep/b"), ("t/c", "new/other/c")].map(|(old, new)| (old.into(), new.into())).into();
        // The first two are given their new names as always; the third
        // fails as a full or failing disk would have it.
        let mut steps = 0;
        let failed = rename_files_by(&dir, &moves, |source, target| {
            steps += 1;
            if steps == 3 {
                assert!(dir.join("new/deep/a").is_file() && !dir.join("t/a").exists(), "the first two were renamed");
                assert!(!dir.join("t/.athelion-skipped/b").exists());
                return Err(std::io::Error::other("no room"));
            }
            source.link(target)?;
            source.remove_file()
        });
        assert_eq!(failed.unwrap_err().to_string(), "no room");
        assert_eq!(steps, 3);
        assert_eq!(std::fs::read(dir.join("t/a")).unwrap(), b"one");
        assert_eq!(std::fs::read(dir.join("t/.athelion-skipped/b")).unwrap(), b"two");
        assert_eq!(std::fs::read(dir.join("t/c")).unwrap(), b"three");
        assert!(!dir.join("new").exists(), "the directories made for them are gone");
        let files = |below: &str| std::fs::read_dir(dir.join(below)).unwrap().count();
        assert_eq!((files(""), files("t")), (1, 3), "and nothing else is left");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Renaming takes a file from wherever it is, in its place or out of
    /// sight, and replaces nothing.
    #[test]
    fn renames_what_is_there_and_replaces_nothing() {
        let dir = scratch("rename");
        let put = |path: &str, content: &[u8]| {
            std::fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
            std::fs::write(dir.join(path), content).unwrap();
        };
        let pair = |old: &str, new: &str| [(PathBuf::from(old), PathBuf::from(new))];
        put("t/a", b"one");
        put("t/.athelion-skipped/sub/b", b"two");
        let moves: Vec<_> = pair("t/a", "t/new/a").into_iter().chain(pair("t/sub/b", "t/new/b")).collect();
        rename_files(&dir, &moves).unwrap();
        assert_eq!(std::fs::read(dir.join("t/new/a")).unwrap(), b"one");
        assert_eq!(std::fs::read(dir.join("t/.athelion-skipped/new/b")).unwrap(), b"two", "kept out of sight under its new name");
        assert!(!dir.join("t/a").exists() && !dir.join("t/.athelion-skipped/sub").exists() && !dir.join("t/new/b").exists());

        // A file in the way: nothing is touched.
        put("t/taken", b"another's");
        let moves: Vec<_> = pair("t/new/a", "t/x").into_iter().chain(pair("t/new/b", "t/taken")).collect();
        assert_eq!(rename_files(&dir, &moves).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        assert!(dir.join("t/new/a").exists() && !dir.join("t/x").exists() && dir.join("t/.athelion-skipped/new/b").exists());
        // A file where a directory is needed: refused as well, with
        // nothing renamed and nothing made.
        put("t/plain", b"a file");
        let moves: Vec<_> = pair("t/new/a", "t/made/a").into_iter().chain(pair("t/new/b", "t/plain/b")).collect();
        assert!(rename_files(&dir, &moves).is_err());
        assert_eq!(std::fs::read(dir.join("t/.athelion-skipped/new/b")).unwrap(), b"two");
        assert_eq!(std::fs::read(dir.join("t/new/a")).unwrap(), b"one");
        assert!(!dir.join("t/made").exists(), "the directory made for it is gone again");
        assert_eq!(std::fs::read(dir.join("t/taken")).unwrap(), b"another's");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A move that was cut short at any point is finished by running it again.
    #[test]
    fn finishes_a_move_from_wherever_it_stopped() {
        let dir = scratch("move-again");
        let (from, to) = (dir.join("from"), dir.join("to"));
        let meta = three_files();
        let paths: Vec<&Path> = meta.files.iter().map(|file| file.path.as_path()).collect();
        let put = |base: &Path, file: &Path, content: &[u8]| {
            let path = base.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        // The first was moved; the second was copied whole but its
        // original not yet deleted; the third was being copied.
        put(&to, paths[0], b"one");
        put(&from, paths[1], b"two");
        put(&to, paths[1], b"two");
        put(&from, paths[2], b"333");
        put(&to, &part_of(paths[2]), b"3");
        let go = AtomicBool::new(false);
        move_files(&from, &to, &meta, &go).unwrap();
        for (path, content) in paths.iter().zip([b"one", b"two", b"333"]) {
            assert_eq!(std::fs::read(to.join(path)).unwrap(), content);
            assert!(!from.join(path).exists());
            assert!(!to.join(part_of(path)).exists());
        }
        // Nothing left to do is not an error either.
        move_files(&from, &to, &meta, &go).unwrap();

        // A file of another length in the way is not taken for a copy, and
        // nothing is deleted on its account.
        let (from, to) = (dir.join("from2"), dir.join("to2"));
        put(&from, paths[0], b"one");
        put(&to, paths[0], b"other");
        assert!(matches!(move_files(&from, &to, &meta, &go), Err(Halted::Undone(_))), "nothing was done, so nothing is left over");
        assert_eq!(std::fs::read(from.join(paths[0])).unwrap(), b"one");
        assert_eq!(std::fs::read(to.join(paths[0])).unwrap(), b"other");

        // A failure on the way of a fresh move is undone.
        let (from, to) = (dir.join("from3"), dir.join("to3"));
        put(&from, paths[0], b"one");
        put(&from, paths[2], b"333");
        // A directory where the third file should go.
        std::fs::create_dir_all(to.join(paths[2])).unwrap();
        std::fs::write(to.join(paths[2]).join("x"), b"x").unwrap();
        assert!(matches!(move_files(&from, &to, &meta, &go), Err(Halted::Undone(_))));
        assert!(!to.join(paths[0]).exists());
        assert_eq!(std::fs::read(from.join(paths[0])).unwrap(), b"one", "put back");
        assert_eq!(std::fs::read(from.join(paths[2])).unwrap(), b"333");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Between file systems: the copy bears its name only when whole, and
    /// a copy told to stop leaves the original and no trace.
    #[test]
    fn copies_to_another_file_system_all_or_nothing() {
        let here = scratch("across");
        let there = PathBuf::from(format!("/dev/shm/athelion-across-{}", std::process::id()));
        if std::fs::create_dir_all(&there).is_err() || std::fs::metadata(&there).unwrap().dev() == std::fs::metadata(&here).unwrap().dev() {
            return; // no second file system to try it on
        }
        let (source, target) = (here.join("file"), there.join("file"));
        let content: Vec<u8> = (0..300_000u32).map(|n| (n % 251) as u8).collect();
        std::fs::write(&source, &content).unwrap();
        // Written to some time ago, as a finished download was.
        let written = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&source).unwrap().set_modified(written).unwrap();
        let written = std::fs::metadata(&source).unwrap().modified().unwrap();
        // The name says that the file systems differ.
        assert_eq!(std::fs::rename(&source, &target).unwrap_err().kind(), std::io::ErrorKind::CrossesDevices);

        let stop = AtomicBool::new(true);
        assert_eq!(move_file(&at(&source), &at(&target), &stop).unwrap_err().kind(), std::io::ErrorKind::Interrupted);
        assert!(source.exists() && !target.exists() && !part_of(&target).exists());

        stop.store(false, Ordering::Relaxed);
        move_file(&at(&source), &at(&target), &stop).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), content);
        assert!(!source.exists() && !part_of(&target).exists());
        assert_eq!(std::fs::metadata(&target).unwrap().modified().unwrap(), written, "the time of the last write goes with the file");

        // A file that is there is not replaced.
        std::fs::write(&source, b"new").unwrap();
        assert!(move_file(&at(&source), &at(&target), &stop).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), content);
        assert_eq!(std::fs::read(&source).unwrap(), b"new");
        std::fs::remove_dir_all(&here).unwrap();
        std::fs::remove_dir_all(&there).unwrap();
    }
}
