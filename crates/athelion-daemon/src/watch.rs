//! A directory watched for torrent files, which are added as they appear.
//!
//! A file named `*.torrent` is added with the defaults once its size has
//! stayed the same from one look to the next, so that one still being
//! written is not read half. It is then renamed: to `*.torrent.added`, also
//! when the torrent was there already, or to `*.torrent.refused` when it is
//! not a torrent this daemon takes, with the reason in the log. A file
//! named `*.magnet` is treated alike: its first line that is not empty is
//! taken for a magnet link. Nothing in the directory is deleted, and what
//! is below it is not looked at.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tracing::{info, warn};

use crate::manager::{Error, Manager, NewTorrent};

/// How often the directory is looked at.
const INTERVAL: Duration = Duration::from_secs(5);
/// The largest torrent file read, as for one sent through the API.
const MAX_TORRENT_FILE: u64 = 32 * 1024 * 1024;

/// What was seen of the directory so far.
#[derive(Default)]
pub struct Watch {
    /// Size and time of change of each candidate at the last look.
    seen: HashMap<PathBuf, (u64, Option<SystemTime>)>,
    /// Files dealt with that could not be renamed, so as not to deal with
    /// them at every look.
    left: HashSet<PathBuf>,
    /// Whether a failure to read the directory was reported already.
    unreadable: bool,
}

/// Looks at the directory for as long as the daemon runs.
pub async fn run(manager: std::sync::Arc<Manager>, dir: PathBuf) {
    let mut watch = Watch::default();
    let mut interval = tokio::time::interval(INTERVAL);
    loop {
        interval.tick().await;
        watch.look(&manager, &dir).await;
    }
}

impl Watch {
    /// One look: adds the torrent files that have settled since the last.
    pub async fn look(&mut self, manager: &Manager, dir: &Path) {
        let listed = {
            let dir = dir.to_owned();
            tokio::task::spawn_blocking(move || candidates(&dir)).await.expect("listing a directory does not panic")
        };
        let found = match listed {
            Ok(found) => found,
            Err(error) => {
                if !self.unreadable {
                    warn!(dir = %dir.display(), %error, "the watched directory cannot be read");
                }
                self.unreadable = true;
                return;
            }
        };
        self.unreadable = false;
        let before = std::mem::take(&mut self.seen);
        self.left.retain(|path| found.iter().any(|(other, ..)| other == path));
        for (path, size, changed) in found {
            let settled = before.get(&path) == Some(&(size, changed));
            self.seen.insert(path.clone(), (size, changed));
            if !settled || self.left.contains(&path) {
                continue;
            }
            let outcome = match size > MAX_TORRENT_FILE {
                true => Err("the file is larger than 32 MiB".to_owned()),
                false => match read(path.clone()).await {
                    Ok(bytes) => {
                        let added = match path.extension().is_some_and(|extension| extension == "magnet") {
                            // A magnet link: the first line of the file that is not empty.
                            true => {
                                let text = String::from_utf8_lossy(&bytes);
                                let link = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
                                manager.add_magnet(link, NewTorrent::default()).await
                            }
                            false => manager.add(bytes, NewTorrent::default()).await,
                        };
                        match added {
                            Ok(_) => Ok("added"),
                            Err(Error::Duplicate) => Ok("there already"),
                            Err(error) => Err(error.to_string()),
                        }
                    }
                    // It may have been taken away in the meantime.
                    Err(error) => Err(error.to_string()),
                },
            };
            let suffix = match &outcome {
                Ok(how) => {
                    info!(file = %path.display(), "torrent from the watched directory: {how}");
                    "added"
                }
                Err(reason) => {
                    warn!(file = %path.display(), %reason, "torrent file in the watched directory refused");
                    "refused"
                }
            };
            let mut to = path.clone().into_os_string();
            to.push(format!(".{suffix}"));
            if let Err(error) = std::fs::rename(&path, &to) {
                warn!(file = %path.display(), %error, "the file could not be renamed and is left as it is");
                self.left.insert(path);
            }
        }
    }
}

/// Reads a file on a thread that may block.
async fn read(path: PathBuf) -> std::io::Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || std::fs::read(path)).await.expect("reading a file does not panic")
}

/// The regular files directly in `dir` named `*.torrent` or `*.magnet`, with their size
/// and time of change. Symbolic links are passed over.
fn candidates(dir: &Path) -> std::io::Result<Vec<(PathBuf, u64, Option<SystemTime>)>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "torrent" && extension != "magnet") {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else { continue };
        if metadata.is_file() {
            found.push((path, metadata.len(), metadata.modified().ok()));
        }
    }
    found.sort();
    Ok(found)
}
