//! Persistent state in a single redb file: torrents, resume data, the
//! password hash and login sessions. All methods block.

use crate::auth::SessionLife;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use redb::{Database, ReadableTable, ReadableTableMetadata, TableDefinition};
use serde::{Deserialize, Serialize};

/// Raw `.torrent` files by info-hash.
const TORRENT_FILES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("torrent_files");
/// Magnet links by info-hash, for torrents whose metadata has not been
/// fetched yet. A torrent has either a file or a magnet link.
const MAGNETS: TableDefinition<&[u8], &str> = TableDefinition::new("magnets");
/// JSON-encoded [`TorrentRecord`] by info-hash.
const TORRENT_RECORDS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("torrent_records");
/// Resume data (verified-piece bitfield) by info-hash.
const RESUME: TableDefinition<&[u8], &[u8]> = TableDefinition::new("resume");
const SETTINGS: TableDefinition<&str, &str> = TableDefinition::new("settings");
/// Expiry time (Unix seconds) by SHA-256 digest of the session token.
/// A login session that is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenSession {
    /// What the API calls it: the first characters of its digest.
    pub id: String,
    /// When it began, in Unix seconds.
    pub created: u64,
    /// When it lapses if it is not used again.
    pub expires: u64,
    /// When it ends whatever its use.
    pub ends: u64,
    /// Seconds it may go unused.
    pub idle: u64,
}

/// Per session: when it lapses if unused, when it began, when it ends in
/// any case, and how many seconds it may go unused (all Unix seconds
/// but the last).
const SESSIONS: TableDefinition<&[u8], (u64, u64, u64, u64)> = TableDefinition::new("sessions2");
/// Sessions as they were kept when each lasted thirty days; deleted.
const OLD_SESSIONS: TableDefinition<&[u8], u64> = TableDefinition::new("sessions");
/// SHA-256 digest of an API token → JSON of its name and creation time.
const API_TOKENS: TableDefinition<&[u8], &str> = TableDefinition::new("api_tokens");

/// An API token as it can be listed: the token itself is not stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApiToken {
    /// The start of the token's digest; identifies it without revealing it.
    pub id: String,
    pub name: String,
    pub created_at: u64,
    /// Whether the token may only read, not change anything.
    pub read_only: bool,
    /// Unix seconds after which the token is refused; `None` for never.
    pub expires_at: Option<u64>,
}

impl ApiToken {
    fn stored(digest: &[u8], stored: &str) -> Self {
        let stored: serde_json::Value = serde_json::from_str(stored).unwrap_or_default();
        ApiToken {
            id: token_id(digest),
            name: stored["name"].as_str().unwrap_or_default().to_owned(),
            created_at: stored["created_at"].as_u64().unwrap_or_default(),
            read_only: stored["read_only"].as_bool().unwrap_or(false),
            expires_at: stored["expires_at"].as_u64(),
        }
    }
}

pub(crate) fn token_id(digest: &[u8]) -> String {
    digest[..8].iter().map(|byte| format!("{byte:02x}")).collect()
}

const PASSWORD_HASH: &str = "password_hash";
const DHT_NODES: &str = "dht_nodes";
const RATE_LIMITS: &str = "rate_limits";
const SEED_LIMITS: &str = "seed_limits";
const MAX_DOWNLOADS: &str = "max_downloads";
const STALLED_MINUTES: &str = "queue_stalled_minutes";
const NETWORK: &str = "network";
const ALTERNATIVE_LIMITS: &str = "alternative_limits";
const PEER_LIMITS: &str = "peer_limits";
const LABELS: &str = "labels";
const TOTALS: &str = "totals";

/// A daily period on chosen days: between two times of day, given in
/// minutes after midnight in the daemon's time zone. A period whose end
/// is not after its start runs into the next day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Period {
    pub from_minute: u16,
    pub to_minute: u16,
    /// The days a period may begin on: bit 0 is Monday, bit 6 Sunday.
    pub days: u8,
}

impl Period {
    /// Whether the period covers a moment, given as the day of the week
    /// (Monday is 0) and the minute of the day.
    pub fn covers(&self, weekday: u8, minute: u16) -> bool {
        let on = |day: u8| self.days & (1 << (day % 7)) != 0;
        if self.from_minute < self.to_minute {
            on(weekday) && (self.from_minute..self.to_minute).contains(&minute)
        } else {
            (on(weekday) && minute >= self.from_minute) || (on(weekday + 6) && minute < self.to_minute)
        }
    }
}

/// What is set for the torrents under one label.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LabelSettings {
    /// Bytes per second for the label's torrents together; zero means
    /// unlimited.
    pub limit_down: u64,
    pub limit_up: u64,
    /// The colour the label is shown in, as `#rrggbb`.
    pub color: Option<String>,
    /// Where a torrent added under the label is saved, unless a directory
    /// is named for it.
    pub download_dir: Option<std::path::PathBuf>,
}

/// A second pair of rate limits, used on request or at set times.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Alternative {
    /// Bytes per second; zero means unlimited.
    pub limit_down: u64,
    pub limit_up: u64,
    /// In use now, whatever the schedule says.
    pub enabled: bool,
    /// In use between the two times of day, given in minutes after
    /// midnight in the daemon's time zone, on the chosen days. A period
    /// whose end is not after its start runs into the next day.
    pub scheduled: bool,
    pub from_minute: u16,
    pub to_minute: u16,
    /// The days a period may begin on: bit 0 is Monday, bit 6 Sunday.
    pub days: u8,
    /// Further periods, in use like the first while `scheduled` is set.
    pub more: Vec<Period>,
}

impl Alternative {
    /// Whether the schedule covers a moment, given as the day of the week
    /// (Monday is 0) and the minute of the day.
    pub fn covers(&self, weekday: u8, minute: u16) -> bool {
        let first = Period { from_minute: self.from_minute, to_minute: self.to_minute, days: self.days };
        self.scheduled && std::iter::once(&first).chain(&self.more).any(|period| period.covers(weekday, minute))
    }
}
const BANNED: &str = "banned";
const BANNED_RANGES: &str = "banned_ranges";

pub type Result<T> = std::result::Result<T, redb::Error>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentRecord {
    pub paused: bool,
    /// Unix seconds.
    pub added_at: u64,
    pub download_dir: PathBuf,
    /// Indices of files that are not to be downloaded.
    #[serde(default)]
    pub unwanted: Vec<usize>,
    /// Indices of files to download before the others.
    #[serde(default)]
    pub high: Vec<usize>,
    /// Tracker tiers set by the user in place of the torrent's own.
    #[serde(default)]
    pub trackers: Option<Vec<Vec<String>>>,
    /// The tiers as they were before trackers that kept failing were
    /// moved a tier later, while `trackers` has some of them moved.
    #[serde(default)]
    pub tracker_home: Option<Vec<Vec<String>>>,
    /// The trackers that `trackers` has away from where they belong.
    #[serde(default)]
    pub demoted_trackers: Vec<String>,
    /// Whether tiers kept by a release that moved trackers without
    /// noting where from (0.10.0, 0.10.1) were looked at for such.
    #[serde(default)]
    pub tracker_moves_known: bool,
    /// Web seeds set by the user in place of the torrent's own.
    #[serde(default)]
    pub web_seeds: Option<Vec<String>>,
    /// Payload bytes sent and received since the torrent was added.
    #[serde(default)]
    pub uploaded: u64,
    #[serde(default)]
    pub downloaded: u64,
    /// A label given by the user to group torrents.
    #[serde(default)]
    pub label: Option<String>,
    /// The torrent's place in the order in which downloads take their
    /// turn: lower goes first, and among equals the one added first.
    #[serde(default)]
    pub queue_rank: i64,
    /// Tags given by the user besides the label, in alphabetical order.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Files kept under another path than the torrent's own: the number
    /// of the file and its path below the download directory.
    #[serde(default)]
    pub places: Vec<(usize, PathBuf)>,
    /// The paths the files were being renamed to when this was written,
    /// as `places` would have them afterwards; set for the time of the
    /// renaming alone. Found at a start, the renaming was cut short.
    #[serde(default)]
    pub renaming_to: Option<Vec<(usize, PathBuf)>>,
    /// Download pieces in order instead of rarest first.
    #[serde(default)]
    pub sequential: bool,
    /// Download the first and the last piece of every file before the rest.
    #[serde(default)]
    pub edges_first: bool,
    /// Files to download after the others.
    #[serde(default)]
    pub low: Vec<usize>,
    /// Bytes per second for this torrent alone; zero means unlimited.
    #[serde(default)]
    pub limit_down: u64,
    #[serde(default)]
    pub limit_up: u64,
    /// Seeding limits of this torrent in place of the general ones; zero
    /// means that it seeds without that limit.
    #[serde(default)]
    pub seed_ratio_percent: Option<u32>,
    #[serde(default)]
    pub seed_minutes: Option<u32>,
    /// Seconds spent seeding since the torrent was added.
    #[serde(default)]
    pub seeded_secs: u64,
    /// Whether a seeding limit has stopped the torrent once; after that it
    /// seeds without limits if the user starts it again.
    #[serde(default)]
    pub seed_done: bool,
    /// Where the data is being moved to, from `download_dir`, until the
    /// move is finished; a move cut short is finished at the next start.
    #[serde(default)]
    pub moving_to: Option<PathBuf>,
    /// Where the data goes once the download is complete, if it is kept
    /// elsewhere until then.
    #[serde(default)]
    pub done_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    File(Vec<u8>),
    Magnet(String),
}

pub struct StoredTorrent {
    pub info_hash: [u8; 20],
    pub source: Source,
    pub record: TorrentRecord,
    pub resume: Option<Vec<u8>>,
}

pub struct Db(Database);

impl Db {
    /// Opens or creates the database, readable by the owner only.
    pub fn open(path: &Path) -> Result<Self> {
        let db = Database::create(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(redb::Error::Io)?;
        let tx = db.begin_write()?;
        tx.open_table(TORRENT_FILES)?;
        tx.open_table(MAGNETS)?;
        tx.open_table(TORRENT_RECORDS)?;
        tx.open_table(RESUME)?;
        tx.open_table(SETTINGS)?;
        tx.open_table(SESSIONS)?;
        tx.delete_table(OLD_SESSIONS)?;
        tx.open_table(API_TOKENS)?;
        tx.commit()?;
        Ok(Db(db))
    }

    pub fn torrents(&self) -> Result<Vec<StoredTorrent>> {
        let tx = self.0.begin_read()?;
        let files = tx.open_table(TORRENT_FILES)?;
        let magnets = tx.open_table(MAGNETS)?;
        let records = tx.open_table(TORRENT_RECORDS)?;
        let resume = tx.open_table(RESUME)?;
        let mut out = Vec::new();
        for item in records.iter()? {
            let (key, record) = item?;
            let Ok(info_hash) = <[u8; 20]>::try_from(key.value()) else { continue };
            let Ok(record) = serde_json::from_slice(record.value()) else { continue };
            let source = match (files.get(key.value())?, magnets.get(key.value())?) {
                (Some(file), _) => Source::File(file.value().to_vec()),
                (None, Some(magnet)) => Source::Magnet(magnet.value().to_owned()),
                (None, None) => continue,
            };
            out.push(StoredTorrent { info_hash, source, record, resume: resume.get(key.value())?.map(|r| r.value().to_vec()) });
        }
        Ok(out)
    }

    pub fn put_torrent(&self, info_hash: &[u8; 20], file: &[u8], record: &TorrentRecord) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(TORRENT_FILES)?.insert(&info_hash[..], file)?;
        tx.open_table(TORRENT_RECORDS)?.insert(&info_hash[..], &encode(record)[..])?;
        tx.commit()?;
        Ok(())
    }

    /// The `.torrent` file of a torrent, as it was added or fetched.
    pub fn torrent_file(&self, info_hash: &[u8; 20]) -> Result<Option<Vec<u8>>> {
        let tx = self.0.begin_read()?;
        Ok(tx.open_table(TORRENT_FILES)?.get(&info_hash[..])?.map(|file| file.value().to_vec()))
    }

    pub fn put_magnet(&self, info_hash: &[u8; 20], magnet: &str, record: &TorrentRecord) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(MAGNETS)?.insert(&info_hash[..], magnet)?;
        tx.open_table(TORRENT_RECORDS)?.insert(&info_hash[..], &encode(record)[..])?;
        tx.commit()?;
        Ok(())
    }

    /// Stores the `.torrent` files of magnet links whose metadata arrived.
    pub fn set_files(&self, entries: &[([u8; 20], Vec<u8>)]) -> Result<()> {
        let tx = self.0.begin_write()?;
        {
            let mut files = tx.open_table(TORRENT_FILES)?;
            let mut magnets = tx.open_table(MAGNETS)?;
            let records = tx.open_table(TORRENT_RECORDS)?;
            for (info_hash, file) in entries {
                // The torrent may have been removed in the meantime.
                if records.get(&info_hash[..])?.is_some() {
                    files.insert(&info_hash[..], &file[..])?;
                    magnets.remove(&info_hash[..])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Updates a torrent's record and, if given, its resume data.
    pub fn update_torrent(&self, info_hash: &[u8; 20], record: &TorrentRecord, resume: Option<&[u8]>) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(TORRENT_RECORDS)?.insert(&info_hash[..], &encode(record)[..])?;
        if let Some(resume) = resume {
            tx.open_table(RESUME)?.insert(&info_hash[..], resume)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_records(&self, entries: &[([u8; 20], TorrentRecord)]) -> Result<()> {
        let tx = self.0.begin_write()?;
        {
            let mut table = tx.open_table(TORRENT_RECORDS)?;
            for (info_hash, record) in entries {
                table.insert(&info_hash[..], &encode(record)[..])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_resume(&self, entries: &[([u8; 20], Vec<u8>)]) -> Result<()> {
        let tx = self.0.begin_write()?;
        {
            let mut table = tx.open_table(RESUME)?;
            for (info_hash, resume) in entries {
                table.insert(&info_hash[..], &resume[..])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn remove_torrent(&self, info_hash: &[u8; 20]) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(TORRENT_FILES)?.remove(&info_hash[..])?;
        tx.open_table(MAGNETS)?.remove(&info_hash[..])?;
        tx.open_table(TORRENT_RECORDS)?.remove(&info_hash[..])?;
        tx.open_table(RESUME)?.remove(&info_hash[..])?;
        tx.commit()?;
        Ok(())
    }

    /// DHT nodes known when the daemon last ran.
    pub fn dht_nodes(&self) -> Result<Vec<std::net::SocketAddr>> {
        let tx = self.0.begin_read()?;
        let stored = tx.open_table(SETTINGS)?.get(DHT_NODES)?.map(|v| v.value().to_owned());
        Ok(stored.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default())
    }

    pub fn set_dht_nodes(&self, nodes: &[std::net::SocketAddr]) -> Result<()> {
        let tx = self.0.begin_write()?;
        let json = serde_json::to_string(nodes).expect("addresses serialise");
        tx.open_table(SETTINGS)?.insert(DHT_NODES, json.as_str())?;
        tx.commit()?;
        Ok(())
    }

    /// Addresses banned on request, until the ban is lifted.
    pub fn banned(&self) -> Result<Vec<std::net::IpAddr>> {
        let tx = self.0.begin_read()?;
        let stored = tx.open_table(SETTINGS)?.get(BANNED)?.map(|v| v.value().to_owned());
        Ok(stored.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default())
    }

    /// Address ranges banned on request, in CIDR notation.
    pub fn banned_ranges(&self) -> Result<Vec<String>> {
        let tx = self.0.begin_read()?;
        let stored = tx.open_table(SETTINGS)?.get(BANNED_RANGES)?.map(|v| v.value().to_owned());
        Ok(stored.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default())
    }

    pub fn set_banned(&self, addresses: &[std::net::IpAddr], ranges: &[String]) -> Result<()> {
        let tx = self.0.begin_write()?;
        {
            let mut table = tx.open_table(SETTINGS)?;
            let json = serde_json::to_string(addresses).expect("addresses serialise");
            table.insert(BANNED, json.as_str())?;
            let json = serde_json::to_string(ranges).expect("ranges serialise");
            table.insert(BANNED_RANGES, json.as_str())?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The open login sessions, the one that lapses first at the front.
    pub fn sessions(&self, now: u64) -> Result<Vec<OpenSession>> {
        let tx = self.0.begin_read()?;
        let mut sessions = Vec::new();
        for entry in tx.open_table(SESSIONS)?.iter()? {
            let (digest, session) = entry?;
            let (expires, created, ends, idle) = session.value();
            if expires > now {
                sessions.push(OpenSession { id: token_id(digest.value()), created, expires, ends, idle });
            }
        }
        sessions.sort_by(|a, b| (a.expires, &a.id).cmp(&(b.expires, &b.id)));
        Ok(sessions)
    }

    /// Ends the session with this identifier. Returns whether there was one.
    pub fn remove_session_id(&self, id: &str) -> Result<bool> {
        let tx = self.0.begin_write()?;
        let removed = {
            let mut table = tx.open_table(SESSIONS)?;
            let mut found = false;
            table.retain(|digest, _| {
                let matches = token_id(digest) == id;
                found |= matches;
                !matches
            })?;
            found
        };
        tx.commit()?;
        Ok(removed)
    }

    /// The download and upload limits in bytes per second; zero means
    /// unlimited.
    pub fn rate_limits(&self) -> Result<(u64, u64)> {
        let tx = self.0.begin_read()?;
        let stored = tx.open_table(SETTINGS)?.get(RATE_LIMITS)?.map(|v| v.value().to_owned());
        Ok(stored.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or((0, 0)))
    }

    pub fn set_rate_limits(&self, down: u64, up: u64) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(SETTINGS)?.insert(RATE_LIMITS, format!("[{down},{up}]").as_str())?;
        tx.commit()?;
        Ok(())
    }

    /// The network settings chosen through the API, if any were; they go
    /// before the configuration file's.
    pub fn network(&self) -> Result<Option<crate::config::Network>> {
        let tx = self.0.begin_read()?;
        let stored = tx.open_table(SETTINGS)?.get(NETWORK)?.map(|v| v.value().to_owned());
        // Settings an older version wrote and this one cannot read are as good as none.
        Ok(stored.and_then(|json| serde_json::from_str(&json).ok()))
    }

    pub fn set_network(&self, network: Option<&crate::config::Network>) -> Result<()> {
        let tx = self.0.begin_write()?;
        {
            let mut table = tx.open_table(SETTINGS)?;
            match network {
                Some(network) => table.insert(NETWORK, serde_json::to_string(network).expect("plain data").as_str())?,
                None => table.remove(NETWORK)?,
            };
        }
        tx.commit()?;
        Ok(())
    }

    /// The general seeding limits as (ratio in percent, minutes, minutes
    /// without upload, what is done at a limit as a number); zero means
    /// none, and for the last, stopping.
    pub fn seed_limits(&self) -> Result<(u32, u32, u32, u32)> {
        let tx = self.0.begin_read()?;
        let stored = tx.open_table(SETTINGS)?.get(SEED_LIMITS)?.map(|v| v.value().to_owned());
        // Older versions kept the first two alone.
        let stored: Vec<u32> = stored.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default();
        let at = |index: usize| stored.get(index).copied().unwrap_or(0);
        Ok((at(0), at(1), at(2), at(3)))
    }

    pub fn set_seed_limits(&self, ratio_percent: u32, minutes: u32, idle_minutes: u32, action: u32) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(SETTINGS)?.insert(SEED_LIMITS, format!("[{ratio_percent},{minutes},{idle_minutes},{action}]").as_str())?;
        tx.commit()?;
        Ok(())
    }

    /// How many torrents may download at once; zero means any number.
    pub fn max_downloads(&self) -> Result<u32> {
        let tx = self.0.begin_read()?;
        let stored = tx.open_table(SETTINGS)?.get(MAX_DOWNLOADS)?.map(|v| v.value().to_owned());
        Ok(stored.and_then(|text| text.parse().ok()).unwrap_or(0))
    }

    pub fn set_max_downloads(&self, torrents: u32) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(SETTINGS)?.insert(MAX_DOWNLOADS, torrents.to_string().as_str())?;
        tx.commit()?;
        Ok(())
    }

    /// After how many minutes without receiving anything a download no
    /// longer takes a place among those allowed at once; zero means never.
    pub fn queue_stalled_minutes(&self) -> Result<u32> {
        let tx = self.0.begin_read()?;
        let stored = tx.open_table(SETTINGS)?.get(STALLED_MINUTES)?.map(|v| v.value().to_owned());
        Ok(stored.and_then(|text| text.parse().ok()).unwrap_or(0))
    }

    pub fn set_queue_stalled_minutes(&self, minutes: u32) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(SETTINGS)?.insert(STALLED_MINUTES, minutes.to_string().as_str())?;
        tx.commit()?;
        Ok(())
    }

    /// The rate limits for a single peer, `(down, up)`; zero means none.
    pub fn peer_rate_limits(&self) -> Result<(u64, u64)> {
        let tx = self.0.begin_read()?;
        let stored = tx.open_table(SETTINGS)?.get(PEER_LIMITS)?.map(|v| v.value().to_owned());
        Ok(stored.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or((0, 0)))
    }

    pub fn set_peer_rate_limits(&self, down: u64, up: u64) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(SETTINGS)?.insert(PEER_LIMITS, format!("[{down},{up}]").as_str())?;
        tx.commit()?;
        Ok(())
    }

    /// The payload bytes received and sent by all torrents since the count
    /// began, and when that was (in Unix seconds): `(down, up, since)`.
    pub fn totals(&self) -> Result<Option<(u64, u64, u64)>> {
        let tx = self.0.begin_read()?;
        let stored = tx.open_table(SETTINGS)?.get(TOTALS)?.map(|v| v.value().to_owned());
        Ok(stored.and_then(|json| serde_json::from_str(&json).ok()))
    }

    pub fn set_totals(&self, down: u64, up: u64, since: u64) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(SETTINGS)?.insert(TOTALS, format!("[{down},{up},{since}]").as_str())?;
        tx.commit()?;
        Ok(())
    }

    /// What is set for labels, by label.
    pub fn labels(&self) -> Result<std::collections::BTreeMap<String, LabelSettings>> {
        let tx = self.0.begin_read()?;
        let stored = tx.open_table(SETTINGS)?.get(LABELS)?.map(|v| v.value().to_owned());
        Ok(stored.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default())
    }

    pub fn set_labels(&self, labels: &std::collections::BTreeMap<String, LabelSettings>) -> Result<()> {
        let json = serde_json::to_string(labels).expect("plain data serialises");
        let tx = self.0.begin_write()?;
        tx.open_table(SETTINGS)?.insert(LABELS, json.as_str())?;
        tx.commit()?;
        Ok(())
    }

    /// The alternative rate limits; none are in use until they are set.
    pub fn alternative_limits(&self) -> Result<Alternative> {
        let tx = self.0.begin_read()?;
        let stored = tx.open_table(SETTINGS)?.get(ALTERNATIVE_LIMITS)?.map(|v| v.value().to_owned());
        Ok(stored.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default())
    }

    pub fn set_alternative_limits(&self, limits: &Alternative) -> Result<()> {
        let json = serde_json::to_string(limits).expect("plain data serialises");
        let tx = self.0.begin_write()?;
        tx.open_table(SETTINGS)?.insert(ALTERNATIVE_LIMITS, json.as_str())?;
        tx.commit()?;
        Ok(())
    }

    pub fn password_hash(&self) -> Result<Option<String>> {
        let tx = self.0.begin_read()?;
        Ok(tx.open_table(SETTINGS)?.get(PASSWORD_HASH)?.map(|v| v.value().to_owned()))
    }

    /// Stores a new password hash and invalidates every login session.
    pub fn set_password_hash(&self, hash: &str) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(SETTINGS)?.insert(PASSWORD_HASH, hash)?;
        tx.open_table(SESSIONS)?.retain(|_, _| false)?;
        tx.commit()?;
        Ok(())
    }

    /// Opens a session at `now` that lasts as `life` says.
    pub fn add_session(&self, digest: &[u8; 32], now: u64, life: SessionLife) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(SESSIONS)?.insert(&digest[..], (now + life.idle.min(life.max), now, now + life.max, life.idle))?;
        tx.commit()?;
        Ok(())
    }

    /// Whether the session is open at `now`. Being asked is use: the
    /// session then lasts its idle time from `now`, though never past
    /// its end.
    pub fn session_valid(&self, digest: &[u8; 32], now: u64) -> Result<bool> {
        let Some((expires, created, ends, idle)) = self.session(digest)? else { return Ok(false) };
        if expires <= now {
            return Ok(false);
        }
        let renewed = (now + idle).min(ends);
        if renewed >= expires + crate::auth::SESSION_RENEW_STEP.min(idle / 2) && renewed > expires {
            let tx = self.0.begin_write()?;
            {
                let mut table = tx.open_table(SESSIONS)?;
                // Not if it was ended meanwhile.
                if table.get(&digest[..])?.is_some() {
                    table.insert(&digest[..], (renewed, created, ends, idle))?;
                }
            }
            tx.commit()?;
        }
        Ok(true)
    }

    fn session(&self, digest: &[u8; 32]) -> Result<Option<(u64, u64, u64, u64)>> {
        let tx = self.0.begin_read()?;
        Ok(tx.open_table(SESSIONS)?.get(&digest[..])?.map(|session| session.value()))
    }

    /// How long the session was to last when it was opened, if it is open.
    pub fn session_life(&self, digest: &[u8; 32], now: u64) -> Result<Option<SessionLife>> {
        let session = self.session(digest)?.filter(|session| session.0 > now);
        Ok(session.map(|(_, created, ends, idle)| SessionLife { idle, max: ends - created }))
    }

    pub fn remove_session(&self, digest: &[u8; 32]) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(SESSIONS)?.remove(&digest[..])?;
        tx.commit()?;
        Ok(())
    }

    /// Removes every session except `keep`.
    pub fn remove_other_sessions(&self, keep: &[u8; 32]) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(SESSIONS)?.retain(|digest, _| digest == keep)?;
        tx.commit()?;
        Ok(())
    }

    /// Stores a new API token unless `limit` tokens exist already. Only
    /// the name, the time and the restrictions of `token` are used.
    pub fn add_api_token(&self, digest: &[u8; 32], token: &ApiToken, limit: usize) -> Result<Option<ApiToken>> {
        let tx = self.0.begin_write()?;
        {
            let mut table = tx.open_table(API_TOKENS)?;
            if table.len()? as usize >= limit {
                return Ok(None);
            }
            let stored = serde_json::json!({
                "name": token.name,
                "created_at": token.created_at,
                "read_only": token.read_only,
                "expires_at": token.expires_at,
            });
            table.insert(&digest[..], stored.to_string().as_str())?;
        }
        tx.commit()?;
        Ok(Some(ApiToken { id: token_id(digest), ..token.clone() }))
    }

    pub fn api_tokens(&self) -> Result<Vec<ApiToken>> {
        let tx = self.0.begin_read()?;
        let mut tokens = Vec::new();
        for entry in tx.open_table(API_TOKENS)?.iter()? {
            let (digest, stored) = entry?;
            tokens.push(ApiToken::stored(digest.value(), stored.value()));
        }
        // (Those of one second by name: their ids are digests, in no order one could read.)
        tokens.sort_by(|a, b| (a.created_at, &a.name, &a.id).cmp(&(b.created_at, &b.name, &b.id)));
        Ok(tokens)
    }

    /// The token with this digest, unless it has expired.
    pub fn api_token(&self, digest: &[u8; 32], now: u64) -> Result<Option<ApiToken>> {
        let tx = self.0.begin_read()?;
        let token = tx.open_table(API_TOKENS)?.get(&digest[..])?.map(|stored| ApiToken::stored(digest, stored.value()));
        Ok(token.filter(|token| token.expires_at.is_none_or(|expires| expires > now)))
    }

    /// Revokes every API token.
    pub fn remove_api_tokens(&self) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(API_TOKENS)?.retain(|_, _| false)?;
        tx.commit()?;
        Ok(())
    }

    /// Revokes the token with this id. Returns whether there was one.
    pub fn remove_api_token(&self, id: &str) -> Result<bool> {
        let tx = self.0.begin_write()?;
        let removed = {
            let mut table = tx.open_table(API_TOKENS)?;
            let mut found = false;
            table.retain(|digest, _| {
                let matches = token_id(digest) == id;
                found |= matches;
                !matches
            })?;
            found
        };
        tx.commit()?;
        Ok(removed)
    }

    pub fn purge_expired_sessions(&self, now: u64) -> Result<()> {
        let tx = self.0.begin_write()?;
        tx.open_table(SESSIONS)?.retain(|_, session| session.0 > now)?;
        tx.commit()?;
        Ok(())
    }
}

fn encode(record: &TorrentRecord) -> Vec<u8> {
    serde_json::to_vec(record).expect("a record always serialises")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str) -> (Db, PathBuf) {
        let path = std::env::temp_dir().join(format!("athelion-db-{}-{name}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        (Db::open(&path).unwrap(), path)
    }

    #[test]
    fn stores_torrents_and_resume_data() {
        let (db, path) = temp_db("torrents");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        let mut record = TorrentRecord {
            paused: false,
            added_at: 5,
            download_dir: "/d".into(),
            unwanted: vec![2],
            high: vec![1],
            low: Vec::new(),
            edges_first: false,
            tags: Vec::new(),
            places: vec![(1, "t/renamed".into())],
            renaming_to: None,
            queue_rank: 0,
            trackers: None,
            tracker_home: None,
            demoted_trackers: Vec::new(),
            tracker_moves_known: false,
            web_seeds: None,
            uploaded: 7,
            downloaded: 9,
            label: Some("films".into()),
            sequential: true,
            limit_down: 1,
            limit_up: 2,
            seed_ratio_percent: Some(150),
            seed_minutes: None,
            seeded_secs: 60,
            seed_done: false,
            moving_to: None,
            done_dir: None,
        };
        let old: TorrentRecord = serde_json::from_str(r#"{"paused":true,"added_at":1,"download_dir":"/d"}"#).unwrap();
        assert!(old.unwanted.is_empty() && old.high.is_empty() && old.trackers.is_none(), "records written before file selection existed still load");
        db.put_torrent(&[1; 20], b"file", &record).unwrap();
        record.paused = true;
        db.update_torrent(&[1; 20], &record, None).unwrap();
        db.set_resume(&[([1; 20], vec![0xf0])]).unwrap();

        let stored = db.torrents().unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].info_hash, [1; 20]);
        assert_eq!(stored[0].source, Source::File(b"file".to_vec()));
        assert_eq!(stored[0].record, record);
        assert_eq!(stored[0].resume.as_deref(), Some(&[0xf0][..]));

        // A magnet link is replaced by its file once the metadata arrives.
        db.put_magnet(&[2; 20], "magnet:?xt=urn:btih:02", &record).unwrap();
        let magnet = |db: &Db| db.torrents().unwrap().into_iter().find(|t| t.info_hash == [2; 20]).unwrap().source;
        assert_eq!(magnet(&db), Source::Magnet("magnet:?xt=urn:btih:02".into()));
        db.set_files(&[([2; 20], b"fetched".to_vec()), ([3; 20], b"removed meanwhile".to_vec())]).unwrap();
        assert_eq!(magnet(&db), Source::File(b"fetched".to_vec()));
        assert_eq!(db.torrents().unwrap().len(), 2);

        db.remove_torrent(&[1; 20]).unwrap();
        db.remove_torrent(&[2; 20]).unwrap();
        assert!(db.torrents().unwrap().is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn sessions_expire_and_die_with_the_password() {
        let (db, path) = temp_db("sessions");
        assert_eq!(db.password_hash().unwrap(), None);
        db.set_password_hash("hash-1").unwrap();
        assert_eq!(db.password_hash().unwrap().as_deref(), Some("hash-1"));

        // Unused, a session ends after its idle time.
        let life = |idle, max| SessionLife { idle, max };
        db.add_session(&[7; 32], 0, life(100, 100)).unwrap();
        assert!(db.session_valid(&[7; 32], 99).unwrap());
        assert!(!db.session_valid(&[7; 32], 100).unwrap(), "expired");
        assert!(!db.session_valid(&[8; 32], 0).unwrap(), "unknown");

        db.add_session(&[9; 32], 0, life(50, 50)).unwrap();
        db.purge_expired_sessions(60).unwrap();
        assert!(!db.session_valid(&[9; 32], 0).unwrap());
        assert!(db.session_valid(&[7; 32], 0).unwrap());

        // Use moves the end, but not past the longest a session lasts.
        db.add_session(&[6; 32], 1000, life(3600, 10_000)).unwrap();
        assert_eq!(db.session_life(&[6; 32], 1000).unwrap(), Some(life(3600, 10_000)));
        assert!(db.session_valid(&[6; 32], 1100).unwrap());
        assert_eq!(db.sessions(1100).unwrap().last().unwrap().expires, 4600, "a step too small to write down");
        assert!(db.session_valid(&[6; 32], 4000).unwrap());
        assert_eq!(db.sessions(4000).unwrap().last().unwrap().expires, 7600);
        assert!(!db.session_valid(&[6; 32], 7600).unwrap(), "an hour unused");
        db.add_session(&[6; 32], 1000, life(3600, 10_000)).unwrap();
        for now in [4000, 7000, 10_000, 10_999] {
            assert!(db.session_valid(&[6; 32], now).unwrap(), "used at {now}");
        }
        assert_eq!(db.sessions(10_999).unwrap().last().unwrap().expires, 11_000);
        assert!(!db.session_valid(&[6; 32], 11_000).unwrap(), "its end, whatever the use");
        db.remove_session(&[6; 32]).unwrap();

        assert_eq!(db.rate_limits().unwrap(), (0, 0));
        db.set_rate_limits(1_000_000, 50_000).unwrap();
        assert_eq!(db.rate_limits().unwrap(), (1_000_000, 50_000));
        assert_eq!(db.totals().unwrap(), None);
        db.set_totals(7, 9, 1_700_000_000).unwrap();
        assert_eq!(db.totals().unwrap(), Some((7, 9, 1_700_000_000)));
        assert_eq!(db.peer_rate_limits().unwrap(), (0, 0));
        db.set_peer_rate_limits(3, 4).unwrap();
        assert_eq!(db.peer_rate_limits().unwrap(), (3, 4));
        assert_eq!(db.alternative_limits().unwrap(), Alternative::default());
        let night = Alternative { limit_down: 5, scheduled: true, from_minute: 1380, to_minute: 360, days: 0b001_1111, ..Alternative::default() };
        db.set_alternative_limits(&night).unwrap();
        assert_eq!(db.alternative_limits().unwrap(), night);
        // From 23:00 to 06:00, beginning on weekdays: Friday night runs
        // into Saturday morning, Sunday night is not covered.
        assert!(night.covers(0, 1380) && night.covers(1, 359) && night.covers(5, 100));
        assert!(!night.covers(0, 1379) && !night.covers(1, 360) && !night.covers(5, 1400) && !night.covers(6, 1400));
        assert!(!night.covers(0, 100), "Monday morning would belong to Sunday night");
        let day = Alternative { scheduled: true, from_minute: 480, to_minute: 1020, days: 0b100_0001, ..Alternative::default() };
        assert!(day.covers(0, 480) && day.covers(6, 1019) && !day.covers(6, 1020) && !day.covers(1, 600));
        let always = Alternative { scheduled: true, days: 0b111_1111, ..Alternative::default() };
        assert!(always.covers(3, 0) && always.covers(3, 1439));
        assert!(!Alternative { scheduled: false, ..always }.covers(3, 0));
        assert_eq!(db.seed_limits().unwrap(), (0, 0, 0, 0));
        db.set_seed_limits(150, 2880, 90, 1).unwrap();
        assert_eq!(db.seed_limits().unwrap(), (150, 2880, 90, 1));
        assert_eq!(db.max_downloads().unwrap(), 0);
        db.set_max_downloads(3).unwrap();
        assert_eq!(db.max_downloads().unwrap(), 3);
        assert_eq!(db.queue_stalled_minutes().unwrap(), 0);
        db.set_queue_stalled_minutes(10).unwrap();
        assert_eq!(db.queue_stalled_minutes().unwrap(), 10);

        assert!(db.banned().unwrap().is_empty());
        db.set_banned(&["192.0.2.7".parse().unwrap(), "2001:db8::7".parse().unwrap()], &["198.51.100.0/24".into()]).unwrap();
        assert_eq!(db.banned().unwrap().len(), 2);
        assert_eq!(db.banned_ranges().unwrap(), ["198.51.100.0/24"]);
        assert!(db.dht_nodes().unwrap().is_empty());
        db.set_dht_nodes(&["192.0.2.1:6881".parse().unwrap()]).unwrap();
        assert_eq!(db.dht_nodes().unwrap(), ["192.0.2.1:6881".parse::<std::net::SocketAddr>().unwrap()]);

        db.set_password_hash("hash-2").unwrap();
        assert!(!db.session_valid(&[7; 32], 0).unwrap(), "password change logs everyone out");
        db.add_session(&[7; 32], 0, life(100, 100)).unwrap();
        db.add_session(&[8; 32], 0, life(90, 90)).unwrap();
        db.add_session(&[9; 32], 0, life(10, 10)).unwrap();
        let open = db.sessions(50).unwrap();
        assert_eq!(open.iter().map(|session| session.expires).collect::<Vec<_>>(), [90, 100], "without the expired one");
        assert!(db.remove_session_id(&open[0].id).unwrap());
        assert!(!db.remove_session_id(&open[0].id).unwrap());
        assert!(!db.session_valid(&[8; 32], 0).unwrap());
        db.remove_session(&[7; 32]).unwrap();
        assert!(!db.session_valid(&[7; 32], 0).unwrap());
        std::fs::remove_file(path).unwrap();
    }
}
