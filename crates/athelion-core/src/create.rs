//! Making a torrent file from data on disk (BEP 3).
//!
//! A single file becomes a single-file torrent, a directory a torrent of
//! every regular file below it. The result is the bencoded content of a
//! `.torrent` file, which [`crate::metainfo::Metainfo::from_bytes`] reads
//! back. Only the first version of the format is written; BitTorrent v2
//! and torrents with both kinds of hashes are read by this crate but not
//! made by it.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use sha1::{Digest, Sha1};

use crate::bencode::Item;

/// The smallest piece length chosen or accepted, 16 KiB: one block.
pub const MIN_PIECE_LENGTH: u32 = 16 * 1024;
/// The largest piece length chosen or accepted, 16 MiB.
pub const MAX_PIECE_LENGTH: u32 = 16 * 1024 * 1024;
/// The number of pieces a piece length is chosen for when none is given.
const TARGET_PIECES: u64 = 1500;
/// The most files a torrent is made of, as many as this crate reads.
const MAX_FILES: usize = 100_000;

/// What goes into a torrent beside the data itself.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// The name in the torrent, a single path component; the name of the
    /// file or directory if not given.
    pub name: Option<String>,
    /// Bytes per piece, a power of two from [`MIN_PIECE_LENGTH`] to
    /// [`MAX_PIECE_LENGTH`]; chosen by the size of the data if not given.
    pub piece_length: Option<u32>,
    /// Tracker addresses in tiers (BEP 12), tried tier by tier.
    pub trackers: Vec<Vec<String>>,
    /// Addresses the data can also be fetched from over HTTP (BEP 19).
    pub web_seeds: Vec<String>,
    /// Marks the torrent private (BEP 27): clients then find peers through
    /// its trackers alone, not through the DHT, peer exchange or local
    /// discovery.
    pub private: bool,
    /// Free text for whoever opens the torrent.
    pub comment: Option<String>,
    /// A tag some private trackers ask for, stored as `source` in the info
    /// dictionary; it changes the info-hash.
    pub source: Option<String>,
}

/// Why a torrent could not be made.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Reading the data failed.
    #[error("{path}: {error}")]
    Io {
        /// The file or directory that could not be read.
        path: PathBuf,
        /// What the system said.
        error: std::io::Error,
    },
    /// The path is neither a regular file nor a directory.
    #[error("{0} is neither a file nor a directory")]
    NotData(PathBuf),
    /// There is no data: an empty file, or a directory without files in it.
    #[error("there is nothing to share: no file with content")]
    Empty,
    /// A file name that is not valid UTF-8 cannot be written to a torrent.
    #[error("{0}: the name is not valid UTF-8")]
    Name(PathBuf),
    /// The piece length is not a power of two within the limits.
    #[error("the piece length must be a power of two from 16 KiB to 16 MiB")]
    PieceLength,
    /// The name asked for is not a single path component.
    #[error("the name must be a single path component")]
    BadName,
    /// More files than a torrent may have.
    #[error("too many files: at most 100000")]
    TooManyFiles,
    /// A file changed its size while it was read.
    #[error("{0} changed while it was read")]
    Changed(PathBuf),
}

/// The piece length chosen for `total` bytes of data when none is asked
/// for: the smallest power of two that gives at most about 1500 pieces.
pub fn piece_length_for(total: u64) -> u32 {
    let mut length = MIN_PIECE_LENGTH;
    while length < MAX_PIECE_LENGTH && total / u64::from(length) > TARGET_PIECES {
        length *= 2;
    }
    length
}

/// Makes a torrent of the file or directory at `path` and returns the
/// content of the `.torrent` file. `progress` is called with the bytes
/// hashed so far and the total as the data is read, which takes as long
/// as reading it all once. Symbolic links are left out, files are taken
/// in the order of their paths, and nothing is written anywhere.
///
/// This reads files and blocks; from asynchronous code call it on a
/// thread that may block.
pub fn create(path: &Path, options: &Options, mut progress: impl FnMut(u64, u64)) -> Result<Vec<u8>, Error> {
    let io = |at: &Path| {
        let at = at.to_owned();
        move |error| Error::Io { path: at, error }
    };
    let metadata = std::fs::symlink_metadata(path).map_err(io(path))?;
    let name = match &options.name {
        Some(name) => name.clone(),
        None => {
            let whole = path.canonicalize().map_err(io(path))?;
            whole.file_name().and_then(|name| name.to_str()).ok_or_else(|| Error::Name(path.to_owned()))?.to_owned()
        }
    };
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return Err(Error::BadName);
    }

    // Every file with its path inside the torrent; none for a single file.
    let mut files: Vec<(PathBuf, Vec<String>, u64)> = Vec::new();
    let single = metadata.is_file();
    if single {
        files.push((path.to_owned(), Vec::new(), metadata.len()));
    } else if metadata.is_dir() {
        collect(path, &mut Vec::new(), &mut files)?;
        files.sort_by(|a, b| a.1.cmp(&b.1));
    } else {
        return Err(Error::NotData(path.to_owned()));
    }
    let total: u64 = files.iter().map(|file| file.2).sum();
    if total == 0 {
        return Err(Error::Empty);
    }
    let piece_length = options.piece_length.unwrap_or_else(|| piece_length_for(total));
    if !piece_length.is_power_of_two() || !(MIN_PIECE_LENGTH..=MAX_PIECE_LENGTH).contains(&piece_length) {
        return Err(Error::PieceLength);
    }

    // The files are hashed as one run of bytes, cut into pieces.
    let mut pieces = Vec::with_capacity((total.div_ceil(u64::from(piece_length)) * 20) as usize);
    let mut hasher = Sha1::new();
    let (mut in_piece, mut done) = (0usize, 0u64);
    let mut buffer = vec![0u8; 1 << 20];
    for (at, _, length) in &files {
        let mut file = File::open(at).map_err(io(at))?;
        let mut left = *length;
        while left > 0 {
            let want = buffer.len().min(left as usize).min(piece_length as usize - in_piece);
            let got = file.read(&mut buffer[..want]).map_err(io(at))?;
            if got == 0 {
                return Err(Error::Changed(at.clone()));
            }
            hasher.update(&buffer[..got]);
            in_piece += got;
            left -= got as u64;
            done += got as u64;
            if in_piece == piece_length as usize {
                pieces.extend_from_slice(&hasher.finalize_reset());
                in_piece = 0;
            }
            progress(done, total);
        }
    }
    if in_piece > 0 {
        pieces.extend_from_slice(&hasher.finalize());
    }

    let mut info = vec![("name", Item::bytes(&name)), ("piece length", Item::Int(i64::from(piece_length))), ("pieces", Item::Bytes(pieces))];
    if single {
        info.push(("length", Item::Int(total as i64)));
    } else {
        let list = files.iter().map(|(_, inside, length)| {
            let path = Item::List(inside.iter().map(Item::bytes).collect());
            Item::dict([("length", Item::Int(*length as i64)), ("path", path)])
        });
        info.push(("files", Item::List(list.collect())));
    }
    if options.private {
        info.push(("private", Item::Int(1)));
    }
    if let Some(source) = &options.source {
        info.push(("source", Item::bytes(source)));
    }

    let mut top = vec![("info", Item::dict(info))];
    let tiers: Vec<&Vec<String>> = options.trackers.iter().filter(|tier| !tier.is_empty()).collect();
    if let Some(first) = tiers.first() {
        top.push(("announce", Item::bytes(&first[0])));
        let list = tiers.iter().map(|tier| Item::List(tier.iter().map(Item::bytes).collect()));
        top.push(("announce-list", Item::List(list.collect())));
    }
    if !options.web_seeds.is_empty() {
        top.push(("url-list", Item::List(options.web_seeds.iter().map(Item::bytes).collect())));
    }
    if let Some(comment) = &options.comment {
        top.push(("comment", Item::bytes(comment)));
    }
    top.push(("created by", Item::bytes(concat!("Athelion ", env!("CARGO_PKG_VERSION")))));
    Ok(Item::dict(top).encode())
}

/// Gathers the regular files below `dir` that have content, with their
/// paths inside the torrent. Empty files carry no data and are left out,
/// as are symbolic links and everything that is not a file or directory.
fn collect(dir: &Path, inside: &mut Vec<String>, files: &mut Vec<(PathBuf, Vec<String>, u64)>) -> Result<(), Error> {
    let io = |error| Error::Io { path: dir.to_owned(), error };
    for entry in std::fs::read_dir(dir).map_err(io)? {
        let entry = entry.map_err(io)?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| Error::Io { path: path.clone(), error })?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { return Err(Error::Name(path)) };
        inside.push(name);
        if metadata.is_dir() {
            collect(&path, inside, files)?;
        } else if metadata.is_file() && metadata.len() > 0 {
            if files.len() == MAX_FILES {
                return Err(Error::TooManyFiles);
            }
            files.push((path, inside.clone(), metadata.len()));
        }
        inside.pop();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metainfo::Metainfo;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("athelion-create-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn chooses_a_piece_length_by_size() {
        assert_eq!(piece_length_for(1), MIN_PIECE_LENGTH);
        assert_eq!(piece_length_for(1500 * 16 * 1024), MIN_PIECE_LENGTH);
        assert_eq!(piece_length_for(1500 * 16 * 1024 + 16 * 1024), 2 * MIN_PIECE_LENGTH);
        assert_eq!(piece_length_for(4 << 30), 4 * 1024 * 1024);
        assert_eq!(piece_length_for(u64::MAX), MAX_PIECE_LENGTH);
    }

    #[test]
    fn makes_a_single_file_torrent_that_reads_back() {
        let dir = scratch("single");
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(dir.join("mock.bin"), &data).unwrap();
        let options = Options {
            piece_length: Some(32 * 1024),
            trackers: vec![vec!["http://tracker.example.invalid/announce".into()], vec![], vec!["udp://b.example.invalid:6969".into()]],
            web_seeds: vec!["http://mirror.example.invalid/mock.bin".into()],
            private: true,
            comment: Some("mock data".into()),
            ..Options::default()
        };
        let mut seen = Vec::new();
        let torrent = create(&dir.join("mock.bin"), &options, |done, total| seen.push((done, total))).unwrap();
        let meta = Metainfo::from_bytes(&torrent).unwrap();
        assert_eq!((meta.name.as_str(), meta.total_length, meta.piece_length), ("mock.bin", 100_000, 32 * 1024));
        assert_eq!(meta.pieces.len(), 4);
        for (index, piece) in data.chunks(32 * 1024).enumerate() {
            assert!(meta.piece_matches(index as u32, piece), "piece {index}");
        }
        assert!(meta.private);
        // The empty tier is dropped.
        assert_eq!(meta.trackers.len(), 2);
        assert_eq!(meta.web_seeds, ["http://mirror.example.invalid/mock.bin"]);
        assert_eq!(seen.last(), Some(&(100_000, 100_000)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn makes_a_torrent_of_a_directory_in_the_order_of_its_paths() {
        let dir = scratch("many");
        let root = dir.join("album");
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::write(root.join("b/two"), vec![2u8; 20_000]).unwrap();
        std::fs::write(root.join("a"), vec![1u8; 20_000]).unwrap();
        std::fs::write(root.join("empty"), b"").unwrap();
        std::os::unix::fs::symlink(root.join("a"), root.join("link")).unwrap();
        let torrent = create(&root, &Options::default(), |_, _| {}).unwrap();
        let meta = Metainfo::from_bytes(&torrent).unwrap();
        assert_eq!((meta.name.as_str(), meta.total_length, meta.piece_length), ("album", 40_000, MIN_PIECE_LENGTH));
        let paths: Vec<String> = meta.files.iter().map(|file| file.path.to_str().unwrap().to_owned()).collect();
        assert_eq!(paths, ["album/a", "album/b/two"], "sorted, without the empty file and the link");
        // The pieces run across the files.
        let mut whole = vec![1u8; 20_000];
        whole.extend(vec![2u8; 20_000]);
        assert!(meta.piece_matches(1, &whole[16384..32768]));
        // The same data gives the same torrent, whatever the order on disk.
        assert_eq!(create(&root, &Options::default(), |_, _| {}).unwrap(), torrent);
        // Another name, and a source tag, give another info-hash.
        let renamed = Options { name: Some("other".into()), source: Some("TEST".into()), ..Options::default() };
        let other = Metainfo::from_bytes(&create(&root, &renamed, |_, _| {}).unwrap()).unwrap();
        assert_eq!(other.name, "other");
        assert_ne!(other.info_hash, meta.info_hash);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_what_cannot_be_a_torrent() {
        let dir = scratch("refuses");
        std::fs::write(dir.join("empty"), b"").unwrap();
        std::fs::write(dir.join("some"), b"data").unwrap();
        assert!(matches!(create(&dir.join("empty"), &Options::default(), |_, _| {}), Err(Error::Empty)));
        assert!(matches!(create(&dir.join("absent"), &Options::default(), |_, _| {}), Err(Error::Io { .. })));
        for piece_length in [0, 1000, 8 * 1024, 32 * 1024 * 1024] {
            let options = Options { piece_length: Some(piece_length), ..Options::default() };
            assert!(matches!(create(&dir.join("some"), &options, |_, _| {}), Err(Error::PieceLength)), "{piece_length}");
        }
        for name in ["", "..", "a/b"] {
            let options = Options { name: Some(name.into()), ..Options::default() };
            assert!(matches!(create(&dir.join("some"), &options, |_, _| {}), Err(Error::BadName)), "{name:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
