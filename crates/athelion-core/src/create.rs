//! Making a torrent file from data on disk (BEP 3, BEP 52).
//!
//! A single file becomes a single-file torrent, a directory a torrent of
//! every regular file below it. The result is the bencoded content of a
//! `.torrent` file, which [`crate::metainfo::Metainfo::from_bytes`] reads
//! back. The first version of the format is written unless
//! [`Options::format`] asks for BitTorrent v2 or for both at once.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use sha1::{Digest, Sha1};
use sha2::Sha256;

use crate::InfoHashes;
use crate::bencode::Item;
use crate::metainfo::{Metainfo, empty_branch, merkle_root};

/// The block whose hashes are the leaves of a v2 file's tree.
const BLOCK: usize = 16 * 1024;

/// The smallest piece length chosen or accepted, 16 KiB: one block.
pub const MIN_PIECE_LENGTH: u32 = 16 * 1024;
/// The largest piece length chosen or accepted, 16 MiB.
pub const MAX_PIECE_LENGTH: u32 = 16 * 1024 * 1024;
/// The number of pieces a piece length is chosen for when none is given.
const TARGET_PIECES: u64 = 1500;
/// The most files a torrent is made of, as many as this crate reads.
const MAX_FILES: usize = 100_000;

/// Which version of the format a torrent is written in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Format {
    /// The first version (BEP 3), which every client reads.
    #[default]
    V1,
    /// BitTorrent v2 alone (BEP 52): a tree of SHA-256 hashes for each
    /// file. Clients that know only the first version cannot open it.
    V2,
    /// Both at once: one file that older and newer clients read, each as
    /// its own swarm. Between the files there is padding, so that each
    /// begins with a piece.
    Hybrid,
}

/// What goes into a torrent beside the data itself.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Options {
    /// The version of the format written.
    pub format: Format,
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

/// How far the making of a torrent is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Progress {
    /// Bytes of the data read and hashed so far.
    pub bytes_done: u64,
    /// Bytes of the data in all.
    pub bytes_total: u64,
}

/// A torrent that was made.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Created {
    /// The content of the `.torrent` file.
    pub bytes: Vec<u8>,
    /// What the torrent is known by.
    pub hashes: InfoHashes,
}

/// Why a torrent could not be made.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Reading the data failed.
    #[error("{path}: {source}")]
    Io {
        /// The file or directory that could not be read.
        path: PathBuf,
        /// What the system said.
        source: std::io::Error,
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
    /// The caller stopped the work before it was done.
    #[error("stopped before the torrent was made")]
    Stopped,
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
/// content of the `.torrent` file with its hashes. `progress` is called
/// as the data is read, which takes as long
/// as reading it all once; when it answers [`ControlFlow::Break`] the work
/// is given up with [`Error::Stopped`]. Symbolic links are left out, files are taken
/// in the order of their paths, and nothing is written anywhere.
///
/// This reads files and blocks; from asynchronous code call it on a
/// thread that may block.
pub fn create(path: &Path, options: &Options, mut progress: impl FnMut(Progress) -> ControlFlow<()>) -> Result<Created, Error> {
    let io = |at: &Path| {
        let at = at.to_owned();
        move |source| Error::Io { path: at, source }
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

    let (older, newer) = (options.format != Format::V2, options.format != Format::V1);
    let per_piece = (piece_length / BLOCK as u32) as usize;

    // For the first version the files are hashed as one run of bytes, cut
    // into pieces; for the second each file by itself, in blocks whose
    // hashes make a tree. With both, zeros fill the run up to the next
    // piece after each file but the last, so that the pieces are the same
    // in both.
    let mut pieces = Vec::with_capacity(if older { (total.div_ceil(u64::from(piece_length)) * 20) as usize } else { 0 });
    let mut hasher = Sha1::new();
    let (mut in_piece, mut done) = (0usize, 0u64);
    let mut buffer = vec![0u8; 1 << 20];
    // Of each file: the root of its tree, and the hashes of its pieces if
    // it has more than one.
    let mut trees: Vec<([u8; 32], Vec<[u8; 32]>)> = Vec::new();
    let mut padding: Vec<u64> = Vec::new();
    // The last file that has data: none after it needs the run filled up.
    let last = files.iter().rposition(|file| file.2 > 0).unwrap_or(0);
    for (number, (at, _, length)) in files.iter().enumerate() {
        // A file without data is named and takes no place among the pieces.
        if *length == 0 {
            trees.push(([0; 32], Vec::new()));
            padding.push(0);
            continue;
        }
        let mut file = File::open(at).map_err(io(at))?;
        let mut left = *length;
        let mut blocks: Vec<[u8; 32]> = Vec::new();
        let (mut block, mut in_block) = (Sha256::new(), 0usize);
        while left > 0 {
            let mut want = buffer.len().min(left as usize).min(piece_length as usize - in_piece);
            if newer {
                want = want.min(BLOCK - in_block);
            }
            let got = file.read(&mut buffer[..want]).map_err(io(at))?;
            if got == 0 {
                return Err(Error::Changed(at.clone()));
            }
            if older {
                hasher.update(&buffer[..got]);
            }
            if newer {
                block.update(&buffer[..got]);
                in_block += got;
                if in_block == BLOCK {
                    blocks.push(block.finalize_reset().into());
                    in_block = 0;
                }
            }
            in_piece += got;
            left -= got as u64;
            done += got as u64;
            if in_piece == piece_length as usize {
                if older {
                    pieces.extend_from_slice(&hasher.finalize_reset());
                }
                in_piece = 0;
            }
            if progress(Progress { bytes_done: done, bytes_total: total }).is_break() {
                return Err(Error::Stopped);
            }
        }
        if newer {
            if in_block > 0 {
                blocks.push(block.finalize().into());
            }
            trees.push(if *length <= u64::from(piece_length) {
                let width = blocks.len().next_power_of_two();
                (merkle_root(blocks, width, [0; 32]), Vec::new())
            } else {
                let layer: Vec<[u8; 32]> = blocks.chunks(per_piece).map(|piece| merkle_root(piece.to_vec(), per_piece, [0; 32])).collect();
                let width = layer.len().next_power_of_two();
                (merkle_root(layer.clone(), width, empty_branch(per_piece.trailing_zeros())), layer)
            });
            // Each file begins with a piece.
            let short = if in_piece > 0 { piece_length as usize - in_piece } else { 0 };
            if older && number < last && short > 0 {
                hasher.update(vec![0u8; short]);
                pieces.extend_from_slice(&hasher.finalize_reset());
                padding.push(short as u64);
            } else {
                padding.push(0);
            }
            if number < last {
                in_piece = 0;
            }
        }
    }
    if older && in_piece > 0 {
        pieces.extend_from_slice(&hasher.finalize());
    }

    let mut info = vec![("name", Item::bytes(&name)), ("piece length", Item::Int(i64::from(piece_length)))];
    if older {
        info.push(("pieces", Item::Bytes(pieces)));
        if single {
            info.push(("length", Item::Int(total as i64)));
        } else {
            let mut list = Vec::new();
            for (number, (_, inside, length)) in files.iter().enumerate() {
                let path = Item::List(inside.iter().map(Item::bytes).collect());
                list.push(Item::dict([("length", Item::Int(*length as i64)), ("path", path)]));
                if let Some(pad) = padding.get(number).copied().filter(|pad| *pad > 0) {
                    let path = Item::List(vec![Item::bytes(".pad"), Item::bytes(pad.to_string())]);
                    list.push(Item::dict([("attr", Item::bytes("p")), ("length", Item::Int(pad as i64)), ("path", path)]));
                }
            }
            info.push(("files", Item::List(list)));
        }
    }
    let mut layers: BTreeMap<Vec<u8>, Item> = BTreeMap::new();
    if newer {
        let mut tree: BTreeMap<Vec<u8>, Item> = BTreeMap::new();
        for ((_, inside, length), (root, layer)) in files.iter().zip(&trees) {
            // A file without data has no tree and so no root.
            let leaf = match length {
                0 => Item::dict([("length", Item::Int(0))]),
                _ => Item::dict([("length", Item::Int(*length as i64)), ("pieces root", Item::bytes(root))]),
            };
            let own = [name.clone()];
            plant(&mut tree, if single { &own } else { inside }, Item::dict([("", leaf)]));
            if *length > 0 && !layer.is_empty() {
                layers.insert(root.to_vec(), Item::Bytes(layer.concat()));
            }
        }
        info.push(("file tree", Item::Dict(tree)));
        info.push(("meta version", Item::Int(2)));
    }
    if options.private {
        info.push(("private", Item::Int(1)));
    }
    if let Some(source) = &options.source {
        info.push(("source", Item::bytes(source)));
    }

    let mut top = vec![("info", Item::dict(info))];
    if newer {
        top.push(("piece layers", Item::Dict(layers)));
    }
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
    let bytes = Item::dict(top).encode();
    let hashes = Metainfo::from_bytes(&bytes).expect("a torrent made here is read here").hashes;
    Ok(Created { bytes, hashes })
}

/// Puts `leaf` at `path` in the tree of files of a v2 torrent, making the
/// directories on the way.
fn plant(tree: &mut BTreeMap<Vec<u8>, Item>, path: &[String], leaf: Item) {
    match path {
        [] => {}
        [name] => {
            tree.insert(name.as_bytes().to_vec(), leaf);
        }
        [directory, rest @ ..] => {
            if let Item::Dict(below) = tree.entry(directory.as_bytes().to_vec()).or_insert_with(|| Item::Dict(BTreeMap::new())) {
                plant(below, rest, leaf);
            }
        }
    }
}

/// Gathers the regular files below `dir` that have content, with their
/// paths inside the torrent. Empty files carry no data and are left out,
/// as are symbolic links and everything that is not a file or directory.
fn collect(dir: &Path, inside: &mut Vec<String>, files: &mut Vec<(PathBuf, Vec<String>, u64)>) -> Result<(), Error> {
    let io = |source| Error::Io { path: dir.to_owned(), source };
    for entry in std::fs::read_dir(dir).map_err(io)? {
        let entry = entry.map_err(io)?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path).map_err(|source| Error::Io { path: path.clone(), source })?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { return Err(Error::Name(path)) };
        inside.push(name);
        if metadata.is_dir() {
            collect(&path, inside, files)?;
        } else if metadata.is_file() {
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
        let watch = |at: Progress| {
            seen.push((at.bytes_done, at.bytes_total));
            ControlFlow::Continue(())
        };
        let torrent = create(&dir.join("mock.bin"), &options, watch).unwrap().bytes;
        let mut calls = 0;
        let stop = |_| {
            calls += 1;
            ControlFlow::Break(())
        };
        assert!(matches!(create(&dir.join("mock.bin"), &options, stop), Err(Error::Stopped)));
        assert_eq!(calls, 1, "nothing is read after the stop");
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

    /// Files without data are named in every format, and take no place
    /// among the pieces: the torrent is of the directory as it is.
    #[test]
    fn names_the_files_without_data() {
        let dir = scratch("empties");
        let root = dir.join("pack");
        std::fs::create_dir_all(root.join("m")).unwrap();
        std::fs::write(root.join("a"), vec![1u8; 20_000]).unwrap();
        std::fs::write(root.join("b"), b"").unwrap();
        std::fs::write(root.join("m/none"), b"").unwrap();
        std::fs::write(root.join("n"), vec![2u8; 30_000]).unwrap();
        std::fs::write(root.join("z"), b"").unwrap();
        let named = |meta: &Metainfo| -> Vec<(String, u64)> {
            let files = meta.files.iter().filter(|file| !file.padding);
            files.map(|file| (file.path.to_str().unwrap().to_owned(), file.length)).collect()
        };
        let expected: Vec<(String, u64)> =
            [("pack/a", 20_000), ("pack/b", 0), ("pack/m/none", 0), ("pack/n", 30_000), ("pack/z", 0)].map(|(path, length)| (path.to_owned(), length)).into();
        let plain = Metainfo::from_bytes(&create(&root, &Options::default(), |_| ControlFlow::Continue(())).unwrap().bytes).unwrap();
        assert_eq!((named(&plain), plain.total_length), (expected.clone(), 50_000));
        for format in [Format::V2, Format::Hybrid] {
            let torrent = create(&root, &Options { format, ..Options::default() }, |_| ControlFlow::Continue(())).unwrap().bytes;
            let meta = Metainfo::from_bytes(&torrent).unwrap();
            assert_eq!(named(&meta), expected, "{format:?}");
            // One file of data is followed by another: only the first is filled up to a piece.
            let pads = meta.files.iter().filter(|file| file.padding).count();
            assert_eq!(pads, usize::from(format == Format::Hybrid), "{format:?}");
        }
        // Without any data there is nothing to make a torrent of.
        std::fs::remove_file(root.join("a")).unwrap();
        std::fs::remove_file(root.join("n")).unwrap();
        assert!(matches!(create(&root, &Options::default(), |_| ControlFlow::Continue(())), Err(Error::Empty)));
        std::fs::remove_dir_all(dir).unwrap();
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
        let torrent = create(&root, &Options::default(), |_| ControlFlow::Continue(())).unwrap().bytes;
        let meta = Metainfo::from_bytes(&torrent).unwrap();
        assert_eq!((meta.name.as_str(), meta.total_length, meta.piece_length), ("album", 40_000, MIN_PIECE_LENGTH));
        let paths: Vec<String> = meta.files.iter().map(|file| file.path.to_str().unwrap().to_owned()).collect();
        assert_eq!(paths, ["album/a", "album/b/two", "album/empty"], "sorted, with the empty file and without the link");
        // The pieces run across the files.
        let mut whole = vec![1u8; 20_000];
        whole.extend(vec![2u8; 20_000]);
        assert!(meta.piece_matches(1, &whole[16384..32768]));
        // The same data gives the same torrent, whatever the order on disk.
        assert_eq!(create(&root, &Options::default(), |_| ControlFlow::Continue(())).unwrap().bytes, torrent);
        // Another name, and a source tag, give another info-hash.
        let renamed = Options { name: Some("other".into()), source: Some("TEST".into()), ..Options::default() };
        let other = Metainfo::from_bytes(&create(&root, &renamed, |_| ControlFlow::Continue(())).unwrap().bytes).unwrap();
        assert_eq!(other.name, "other");
        assert_ne!(other.info_hash, meta.info_hash);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_directory_of_one_file_stays_a_directory_in_every_format() {
        let dir = scratch("one-inside");
        std::fs::create_dir_all(dir.join("folder")).unwrap();
        std::fs::write(dir.join("folder/one.bin"), vec![7u8; 40_000]).unwrap();
        std::fs::write(dir.join("alone.bin"), vec![7u8; 40_000]).unwrap();
        for format in [Format::V1, Format::V2, Format::Hybrid] {
            let options = Options { format, ..Options::default() };
            let read = |path: &Path| {
                let bytes = create(path, &options, |_| ControlFlow::Continue(())).unwrap().bytes;
                let meta = if format == Format::V1 { Metainfo::from_bytes(&bytes) } else { Metainfo::from_bytes_v2(&bytes) }.unwrap();
                meta.files.iter().filter(|file| !file.padding).map(|file| file.path.to_str().unwrap().to_owned()).collect::<Vec<_>>()
            };
            assert_eq!(read(&dir.join("folder")), ["folder/one.bin"], "{format:?}");
            assert_eq!(read(&dir.join("alone.bin")), ["alone.bin"], "{format:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn writes_the_second_version_and_both_at_once() {
        let dir = scratch("newer");
        let root = dir.join("set");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let contents: [(&str, Vec<u8>); 3] =
            [("a", (0..70_000u32).map(|i| (i % 251) as u8).collect()), ("b", vec![7u8; 100]), ("sub/c", (0..32_768u32).map(|i| (i % 13) as u8).collect())];
        for (path, data) in &contents {
            std::fs::write(root.join(path), data).unwrap();
        }
        let piece = 32 * 1024;
        let options = |format| Options { format, piece_length: Some(piece), ..Options::default() };

        // The second version alone: each file begins with a piece, and
        // every piece of every file is the one its tree says.
        let newer = Metainfo::from_bytes(&create(&root, &options(Format::V2), |_| ControlFlow::Continue(())).unwrap().bytes).unwrap();
        let is_newer = |meta: &Metainfo| matches!(meta.pieces, crate::metainfo::Pieces::V2 { .. });
        assert!(is_newer(&newer) && newer.twin.is_none());
        let check = |meta: &Metainfo| {
            let mut index = 0;
            for (path, data) in &contents {
                assert!(meta.files.iter().any(|file| file.path.to_str() == Some(&format!("set/{path}"))), "{path}");
                for part in data.chunks(piece as usize) {
                    let mut whole = part.to_vec();
                    // What the first version hashes of a piece includes the padding.
                    if !is_newer(meta) && index + 1 < meta.pieces.len() as u32 {
                        whole.resize(piece as usize, 0);
                    }
                    assert!(meta.piece_matches(index, &whole), "{path} piece {index}");
                    index += 1;
                }
            }
            assert_eq!(index as usize, meta.pieces.len());
        };
        check(&newer);

        // Both at once: the same pieces read either way, and each reading
        // knows the other.
        let both = create(&root, &options(Format::Hybrid), |_| ControlFlow::Continue(())).unwrap().bytes;
        let (as_older, as_newer) = (Metainfo::from_bytes(&both).unwrap(), Metainfo::from_bytes_v2(&both).unwrap());
        assert!(!is_newer(&as_older) && as_older.twin.is_some(), "the older reading knows the newer");
        assert_eq!(as_newer.info_hash, as_older.twin.as_ref().unwrap().info_hash);
        assert!(is_newer(&as_newer));
        check(&as_older);
        check(&as_newer);

        // One file: no padding, and the name is the file's.
        let single = create(&root.join("a"), &options(Format::Hybrid), |_| ControlFlow::Continue(())).unwrap().bytes;
        let single = Metainfo::from_bytes(&single).unwrap();
        assert_eq!((single.name.as_str(), single.files.len(), single.twin.is_some()), ("a", 1, true));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_what_cannot_be_a_torrent() {
        let dir = scratch("refuses");
        std::fs::write(dir.join("empty"), b"").unwrap();
        std::fs::write(dir.join("some"), b"data").unwrap();
        assert!(matches!(create(&dir.join("empty"), &Options::default(), |_| ControlFlow::Continue(())), Err(Error::Empty)));
        assert!(matches!(create(&dir.join("absent"), &Options::default(), |_| ControlFlow::Continue(())), Err(Error::Io { .. })));
        for piece_length in [0, 1000, 8 * 1024, 32 * 1024 * 1024] {
            let options = Options { piece_length: Some(piece_length), ..Options::default() };
            assert!(matches!(create(&dir.join("some"), &options, |_| ControlFlow::Continue(())), Err(Error::PieceLength)), "{piece_length}");
        }
        for name in ["", "..", "a/b"] {
            let options = Options { name: Some(name.into()), ..Options::default() };
            assert!(matches!(create(&dir.join("some"), &options, |_| ControlFlow::Continue(())), Err(Error::BadName)), "{name:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
