//! Torrents made of data that is already in one of the locations: asked
//! for through the API, hashed in the background, kept in memory until
//! fetched or dropped, and on request added to seed from where the data is.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use athelion_core::create::{self, Format, MAX_PIECE_LENGTH, MIN_PIECE_LENGTH};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;
use tracing::{info, warn};

use crate::auth::hex;
use crate::manager::{Error, Manager, NewTorrent, checked_label};

/// No more than this many are remembered; the oldest that is over makes
/// room for a new one.
const MAX_KEPT: usize = 16;
/// The longest comment, in characters.
const MAX_COMMENT_LENGTH: usize = 1000;
/// The longest source tag, in characters.
const MAX_SOURCE_LENGTH: usize = 100;

/// What a torrent is to be made of and with.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewCreation {
    /// The file or directory, inside one of the locations.
    pub path: PathBuf,
    /// `v1` (the default), `v2` or `hybrid`.
    #[serde(default)]
    pub format: FormatName,
    /// Bytes per piece, a power of two; chosen by the size if not given.
    #[serde(default)]
    pub piece_length: Option<u32>,
    #[serde(default)]
    pub trackers: Vec<Vec<String>>,
    #[serde(default)]
    pub web_seeds: Vec<String>,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    /// Add the torrent here once it is made, to seed the data where it is.
    #[serde(default)]
    pub add: bool,
    /// The label of the torrent added.
    #[serde(default)]
    pub label: Option<String>,
}

/// The version of the format, as the API names it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FormatName {
    #[default]
    V1,
    V2,
    Hybrid,
}

impl From<FormatName> for Format {
    fn from(name: FormatName) -> Format {
        match name {
            FormatName::V1 => Format::V1,
            FormatName::V2 => Format::V2,
            FormatName::Hybrid => Format::Hybrid,
        }
    }
}

/// How far a torrent in the making is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Another one is being hashed first.
    Waiting,
    Hashing,
    Done,
    Failed,
    Stopped,
}

/// A torrent in the making, or made, as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub struct CreationView {
    pub id: u64,
    pub path: PathBuf,
    pub format: FormatName,
    pub stage: Stage,
    /// Bytes hashed so far, and all there are (zero until that is known).
    pub done: u64,
    pub total: u64,
    /// Why it failed, or why the torrent made could not be added.
    pub error: Option<String>,
    /// The info-hash of the torrent made, as the list of torrents has it.
    pub torrent: Option<String>,
    /// Whether it was added here.
    pub added: bool,
    pub started_at: u64,
}

struct Creation {
    view: CreationView,
    counted: Arc<(AtomicU64, AtomicU64)>,
    stop: Arc<AtomicBool>,
    file: Option<Arc<Vec<u8>>>,
}

/// The torrents in the making and those made since the daemon started.
#[derive(Default)]
pub struct Creations {
    next: u64,
    all: BTreeMap<u64, Creation>,
}

impl Manager {
    /// Starts making a torrent of a file or directory in one of the
    /// locations and returns the number it is known by from then on.
    pub async fn create(self: &Arc<Self>, new: NewCreation) -> Result<u64, Error> {
        let bad = |why: &str| Error::BadCreation(why.to_owned());
        let path = self.place(Some(new.path.clone())).await?;
        if self.is_location(&path) {
            return Err(bad("choose a file or directory inside a location, not the location itself"));
        }
        let looked = path.clone();
        let kind = spawn_blocking(move || std::fs::symlink_metadata(looked)).await.expect("the look at the path panicked");
        if !kind.is_ok_and(|kind| kind.is_file() || kind.is_dir()) {
            return Err(bad("there is no file or directory at that path"));
        }
        if new.piece_length.is_some_and(|length| !length.is_power_of_two() || !(MIN_PIECE_LENGTH..=MAX_PIECE_LENGTH).contains(&length)) {
            return Err(bad("the piece length must be a power of two from 16 KiB to 16 MiB"));
        }
        let text = |value: Option<String>, most: usize, what: &str| {
            let value = value.map(|text| text.trim().to_owned()).filter(|text| !text.is_empty());
            match value.as_ref().is_some_and(|text| text.chars().count() > most || text.chars().any(|c| c.is_control() && c != '\n')) {
                true => Err(Error::BadCreation(format!("{what} has at most {most} characters, none of them control characters"))),
                false => Ok(value),
            }
        };
        let options = {
            let mut it = create::Options::default();
            it.format = new.format.into();
            it.name = None;
            it.piece_length = new.piece_length;
            it.trackers = Manager::checked_tiers(new.trackers)?;
            it.web_seeds = Manager::checked_web_seeds(new.web_seeds)?;
            it.private = new.private;
            it.comment = text(new.comment, MAX_COMMENT_LENGTH, "the comment")?;
            it.source = text(new.source, MAX_SOURCE_LENGTH, "the source tag")?;
            it
        };
        let label = checked_label(new.label)?;

        let counted = Arc::new((AtomicU64::new(0), AtomicU64::new(0)));
        let stop = Arc::new(AtomicBool::new(false));
        let id = {
            let mut creations = self.creations();
            if creations.all.len() >= MAX_KEPT {
                let over = creations.all.iter().find(|(_, creation)| !matches!(creation.view.stage, Stage::Waiting | Stage::Hashing));
                let Some((&oldest, _)) = over else { return Err(Error::TooManyCreations) };
                creations.all.remove(&oldest);
            }
            creations.next += 1;
            let id = creations.next;
            let view = CreationView {
                id,
                path: path.clone(),
                format: new.format,
                stage: Stage::Waiting,
                done: 0,
                total: 0,
                error: None,
                torrent: None,
                added: false,
                started_at: crate::manager::unix_now(),
            };
            creations.all.insert(id, Creation { view, counted: counted.clone(), stop: stop.clone(), file: None });
            id
        };

        let manager = self.clone();
        tokio::spawn(async move {
            let Ok(_turn) = manager.creating.clone().acquire_owned().await else { return };
            if !manager.creation(id, |creation| creation.view.stage = Stage::Hashing) {
                return;
            }
            let (stopping, data) = (manager.stopping.clone(), path.clone());
            let made = spawn_blocking(move || {
                create::create(&data, &options, |at| {
                    counted.0.store(at.bytes_done, Ordering::Relaxed);
                    counted.1.store(at.bytes_total, Ordering::Relaxed);
                    match stop.load(Ordering::Relaxed) || stopping.load(Ordering::Relaxed) {
                        true => std::ops::ControlFlow::Break(()),
                        false => std::ops::ControlFlow::Continue(()),
                    }
                })
            })
            .await
            .expect("making a torrent panicked");
            let (file, torrent) = match made {
                Ok(made) => (made.bytes, Some(hex(&made.hashes.primary()))),
                Err(error) => {
                    let stage = if matches!(error, create::Error::Stopped) { Stage::Stopped } else { Stage::Failed };
                    if stage == Stage::Failed {
                        warn!(path = %path.display(), %error, "a torrent could not be made");
                    }
                    manager.creation(id, |creation| (creation.view.stage, creation.view.error) = (stage, (stage == Stage::Failed).then(|| error.to_string())));
                    return;
                }
            };
            info!(path = %path.display(), torrent = torrent.as_deref(), "made a torrent");
            // Kept before it is added, so that it can be fetched whatever comes of that.
            // It is done once it is known what came of adding it: whoever
            // sees it done sees that too.
            let kept = manager.creation(id, |creation| {
                if !new.add {
                    creation.view.stage = Stage::Done;
                }
                creation.view.torrent = torrent.clone();
                creation.file = Some(Arc::new(file.clone()));
            });
            if !kept || !new.add {
                return;
            }
            let download_dir = path.parent().map(ToOwned::to_owned);
            let added = manager.add(file, NewTorrent { download_dir, paused: false, label }).await;
            manager.creation(id, |creation| {
                creation.view.stage = Stage::Done;
                match added {
                    Ok(_) => creation.view.added = true,
                    Err(error) => creation.view.error = Some(format!("the torrent was made, but not added: {error}")),
                }
            });
        });
        Ok(id)
    }

    /// The torrents in the making and those made, oldest first.
    pub fn creations_view(&self) -> Vec<CreationView> {
        let creations = self.creations();
        let view = |creation: &Creation| {
            let mut view = creation.view.clone();
            if matches!(view.stage, Stage::Hashing | Stage::Stopped | Stage::Failed) {
                (view.done, view.total) = (creation.counted.0.load(Ordering::Relaxed), creation.counted.1.load(Ordering::Relaxed));
            } else if view.stage == Stage::Done {
                view.total = creation.counted.1.load(Ordering::Relaxed);
                view.done = view.total;
            }
            view
        };
        creations.all.values().map(view).collect()
    }

    /// The torrent file a creation made, and the name of its data.
    pub fn creation_file(&self, id: u64) -> Result<(String, Arc<Vec<u8>>), Error> {
        let creations = self.creations();
        let creation = creations.all.get(&id).ok_or(Error::NoSuchCreation)?;
        let name = Path::new(&creation.view.path).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        Ok((name, creation.file.clone().ok_or(Error::CreationUnfinished)?))
    }

    /// Forgets a creation; one that is under way stops reading.
    pub fn drop_creation(&self, id: u64) -> Result<(), Error> {
        let creation = self.creations().all.remove(&id).ok_or(Error::NoSuchCreation)?;
        creation.stop.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Changes a creation that is still remembered; `false` if it is not.
    fn creation(&self, id: u64, change: impl FnOnce(&mut Creation)) -> bool {
        self.creations().all.get_mut(&id).map(change).is_some()
    }
}
