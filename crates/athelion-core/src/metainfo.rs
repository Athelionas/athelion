//! Parsing and validation of `.torrent` metainfo files: the format
//! itself (BEP 3), tracker tiers (BEP 12), web seeds (BEP 19), the private
//! flag (BEP 27), padding files (BEP 47) and BitTorrent v2 with its trees
//! of hashes (BEP 52).
//!
//! A torrent file is untrusted. In particular, file paths are validated
//! component by component so that nothing can ever resolve outside the
//! download directory; a torrent with an unsafe path is rejected outright.

use std::path::PathBuf;
use std::sync::Arc;

use sha1::{Digest, Sha1};
use sha2::Sha256;

use crate::bencode::{self, Dict, Item, Value};
use crate::{InfoHash, InfoHashes};

/// Upper bound on the piece length. Real torrents stay far below this; the
/// limit keeps a hostile torrent from forcing huge per-piece buffers.
pub(crate) const MAX_PIECE_LENGTH: u32 = 256 * 1024 * 1024;

/// The size of the blocks BitTorrent v2 hashes a file in.
const V2_BLOCK: usize = 16 * 1024;

/// What each piece must hash to.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Pieces {
    /// The SHA-1 of the piece (BEP 3).
    V1(Vec<[u8; 20]>),
    /// BitTorrent v2 (BEP 52): for each piece the root of a tree of
    /// SHA-256 hashes over its 16 KiB blocks, and where the pieces of
    /// each file that has more than one are among them.
    V2 {
        /// For each piece of the torrent, the root of the tree over its blocks.
        roots: Vec<[u8; 32]>,
        /// For each file with more than one piece, where its pieces are among `roots`.
        layers: Vec<Layer>,
    },
}

/// The hashes of the pieces of one file of a BitTorrent v2 torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layer {
    /// The root of the file's whole tree, by which peers ask for it.
    pub root: [u8; 32],
    /// The file's first piece and the number of its pieces.
    pub first: u32,
    /// The number of the file's pieces.
    pub count: u32,
}

/// The blocks of one piece within the tree of its file.
struct Branch<'a> {
    /// The root peers know the tree by.
    root: [u8; 32],
    /// The piece's first block, counted from the file's first.
    first: u32,
    /// Blocks the piece's part of the tree is wide.
    width: u32,
    /// Levels of the whole tree above the blocks.
    height: u32,
    /// The hashes of the file's pieces, if it has more than one.
    layer: Option<&'a Layer>,
}

/// The most hashes a peer may ask for at once (BEP 52).
const MAX_HASHES: u32 = 512;

impl Pieces {
    /// The number of pieces.
    pub fn len(&self) -> usize {
        match self {
            Pieces::V1(hashes) => hashes.len(),
            Pieces::V2 { roots, .. } => roots.len(),
        }
    }

    /// True if there are no pieces.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The contents of a `.torrent` file, validated.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Metainfo {
    /// What the torrent is known by to trackers, the DHT and peers: the
    /// SHA-1 of the raw bencoded `info` dictionary or, for BitTorrent
    /// v2, the first 20 bytes of its SHA-256.
    ///
    /// A torrent written both ways is known by two; this is the one of
    /// the reading at hand, and [`Metainfo::hashes`] has both.
    pub info_hash: InfoHash,
    /// Every hash the torrent is known by in this reading: one, or both
    /// for a torrent written both ways whose two swarms are joined.
    pub hashes: InfoHashes,
    /// The torrent's name: the file name of a single-file torrent, the top directory of the others.
    pub name: String,
    /// The length of every piece but the last, in bytes.
    pub piece_length: u32,
    /// The expected hash of each piece.
    pub pieces: Pieces,
    /// Files in torrent order. Paths are relative and already validated.
    pub files: Vec<FileEntry>,
    /// The length of the torrent's data in bytes.
    pub total_length: u64,
    /// Tracker URLs grouped into tiers (BEP 12).
    pub trackers: Vec<Vec<String>>,
    /// HTTP or HTTPS addresses that serve the files themselves (BEP 19).
    pub web_seeds: Vec<String>,
    /// Whether the torrent is private (BEP 27): its peers are to come from its trackers only.
    pub private: bool,
    /// The free-text comment of the file, if it has one.
    pub comment: Option<String>,
    /// The program that made the file, if it says.
    pub created_by: Option<String>,
    /// Seconds since the Unix epoch.
    pub creation_date: Option<i64>,
    /// The raw bencoded `info` dictionary, served to peers that start from
    /// a magnet link (BEP 9).
    pub info: Arc<[u8]>,
    /// For a torrent with both kinds of hashes that is read the older
    /// way: the same torrent read as BitTorrent v2, if both readings tell
    /// of the same files in the same places. Its info-hash is the other
    /// one the torrent is known by, and its trees answer the peers that
    /// know it by that.
    pub(crate) twin: Option<Box<Metainfo>>,
}

/// One file of a torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FileEntry {
    /// The path relative to the download directory, the torrent's name included for a multi-file torrent.
    pub path: PathBuf,
    /// The length of the file in bytes.
    pub length: u64,
    /// Offset of the file's first byte within the torrent's data.
    pub offset: u64,
    /// A padding file (BEP 47): zeros that align the next file to a piece
    /// boundary. It is neither stored nor offered for selection.
    pub padding: bool,
    /// The path the torrent itself gives the file, where it is kept under
    /// another one (see [`Metainfo::placed`]); `None` where `path` is the
    /// torrent's own.
    pub origin: Option<PathBuf>,
}

impl FileEntry {
    /// The path the torrent itself gives the file, whatever it is kept
    /// under. A web seed serves the file under this one.
    pub fn named(&self) -> &std::path::Path {
        self.origin.as_deref().unwrap_or(&self.path)
    }
}

/// Why files could not be kept under the paths asked for.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PlaceError {
    /// The torrent has no file of this number, or it is padding.
    #[error("the torrent has no file number {0}")]
    NoSuchFile(usize),
    /// The path is empty, absolute, too long, leads out of the directory,
    /// or holds a name that is not safe to make.
    #[error("{0} cannot be the path of a file")]
    Unsafe(String),
    /// Two files would be in one place, or one inside the other.
    #[error("{0} would be the place of more than one file")]
    Clash(String),
}

/// The longest path a file is kept under, in bytes, and the most
/// directories above it.
const MAX_PLACE_LENGTH: usize = 1024;
const MAX_PLACE_DEPTH: usize = 32;

/// Why a `.torrent` file was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The file is not valid bencode.
    #[error("malformed bencode: {0}")]
    Bencode(#[from] bencode::Error),
    /// The named field is missing or is of the wrong type.
    #[error("missing or mistyped field `{0}`")]
    Missing(&'static str),
    /// The named field or property has a value that cannot be right.
    #[error("invalid {0}")]
    Invalid(&'static str),
    /// A file path has the component given, which could lead outside the download directory.
    #[error("unsafe path component {0:?}")]
    UnsafePath(String),
    /// The torrent is well-formed but of a kind this implementation does not handle.
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
}

impl Metainfo {
    /// For a torrent written both ways and read the older way: the same
    /// torrent read as BitTorrent v2, if both readings tell of the same
    /// files in the same places. That is the torrent's other swarm.
    pub fn v2_reading(&self) -> Option<&Metainfo> {
        self.twin.as_deref()
    }

    /// Length in bytes of the piece at `index`. Only the last piece may
    /// be shorter than `piece_length`; in BitTorrent v2 every file starts
    /// a piece, so the last piece of each file may be.
    pub fn piece_len(&self, index: u32) -> u32 {
        let start = u64::from(index) * u64::from(self.piece_length);
        if self.is_v2() {
            let file = self.files.get(self.files.partition_point(|file| file.offset + file.length <= start));
            return file.map_or(0, |file| (file.offset + file.length).saturating_sub(start).min(u64::from(self.piece_length)) as u32);
        }
        let rest = self.total_length.saturating_sub(start);
        rest.min(u64::from(self.piece_length)) as u32
    }

    /// How much of the piece at `index`, from its start, comes before the
    /// padding at its end (BEP 47): what is asked of peers, since padding
    /// is zero by definition and a peer that knows the torrent as
    /// BitTorrent v2 has none. A piece of nothing but padding counts whole.
    pub fn data_len(&self, index: u32) -> u32 {
        let len = self.piece_len(index);
        if self.is_v2() {
            return len;
        }
        let start = u64::from(index) * u64::from(self.piece_length);
        let mut end = start + u64::from(len);
        let mut at = self.files.partition_point(|file| file.offset < end);
        while at > 0 && end > start {
            let file = &self.files[at - 1];
            if file.length > 0 {
                if !file.padding {
                    break;
                }
                end = file.offset.max(start);
            }
            at -= 1;
        }
        if end == start { len } else { (end - start) as u32 }
    }

    /// Whether this is a BitTorrent v2 torrent (BEP 52).
    pub fn is_v2(&self) -> bool {
        matches!(self.pieces, Pieces::V2 { .. })
    }

    /// Answers a peer's request for hashes of a file's tree (BEP 52):
    /// the request followed by the hashes, or `None` if it is one that
    /// is not served. Only the hashes of pieces are handed out, with as
    /// much of the way up to the file's root as was asked for.
    pub fn answer_hash_request(&self, request: &[u8]) -> Option<Vec<u8>> {
        let Pieces::V2 { roots, layers } = &self.pieces else { return None };
        if request.len() != 48 {
            return None;
        }
        let number = |at: usize| u32::from_be_bytes(request[at..at + 4].try_into().expect("4 bytes"));
        let (base, index, length, proof_layers) = (number(32), number(36), number(40), number(44));
        let layer = layers.iter().find(|layer| layer.root[..] == request[..32])?;
        let width = layer.count.next_power_of_two();
        let in_range = index.checked_add(length).is_some_and(|end| end <= width);
        if base != (self.piece_length / V2_BLOCK as u32).trailing_zeros()
            || !length.is_power_of_two()
            || !(2..=MAX_HASHES).contains(&length)
            || index % length != 0
            || !in_range
            || proof_layers >= width.trailing_zeros()
        {
            return None;
        }
        let filler = empty_branch(base);
        let hashes = &roots[layer.first as usize..(layer.first + layer.count) as usize];
        let at = |index: u32| hashes.get(index as usize).copied().unwrap_or(filler);
        let mut answer = request.to_vec();
        (index..index + length).for_each(|index| answer.extend(at(index)));
        // What the asked-for hashes lead to needs, at each level above
        // them, the branch beside it to go on towards the root. Levels
        // are counted from the one above the hashes; those the hashes
        // themselves fill are left out.
        let (mut span, mut position) = (length, index / length);
        for _ in length.trailing_zeros() - 1..proof_layers {
            let beside = (position ^ 1) * span;
            let branch: Vec<[u8; 32]> = (beside..(beside + span).min(layer.count)).map(at).collect();
            answer.extend(merkle_root(branch, span as usize, filler));
            (span, position) = (span * 2, position / 2);
        }
        Some(answer)
    }

    /// Where the blocks of the piece at `index` are in the tree of their
    /// file.
    fn branch(&self, index: u32) -> Option<Branch<'_>> {
        let Pieces::V2 { roots, layers } = &self.pieces else { return None };
        let per_piece = self.piece_length / V2_BLOCK as u32;
        if let Some(layer) = layers.iter().find(|layer| (layer.first..layer.first + layer.count).contains(&index)) {
            let height = per_piece.trailing_zeros() + layer.count.next_power_of_two().trailing_zeros();
            return Some(Branch { root: layer.root, first: (index - layer.first) * per_piece, width: per_piece, height, layer: Some(layer) });
        }
        // The tree of a file that fits one piece is only as wide as the
        // file needs, and the piece's hash is its root.
        let root = *roots.get(index as usize)?;
        let width = self.piece_len(index).div_ceil(V2_BLOCK as u32).next_power_of_two();
        Some(Branch { root, first: 0, width, height: width.trailing_zeros(), layer: None })
    }

    /// The request (BEP 52) for the hashes of the blocks of the piece at
    /// `index` and nothing above them: the piece's own hash is known.
    /// `None` for a piece of a single block, which is its own hash.
    pub fn block_hashes_request(&self, index: u32) -> Option<Vec<u8>> {
        let branch = self.branch(index).filter(|branch| branch.width >= 2)?;
        Some([&branch.root[..], &0u32.to_be_bytes(), &branch.first.to_be_bytes(), &branch.width.to_be_bytes(), &0u32.to_be_bytes()].concat())
    }

    /// The piece whose blocks a request for hashes names, if it asks for
    /// exactly the blocks of one piece. Their hashes are not kept, so
    /// answering takes the piece itself: see [`Metainfo::block_hashes`].
    pub fn piece_of_block_request(&self, request: &[u8]) -> Option<u32> {
        let Pieces::V2 { roots, layers } = &self.pieces else { return None };
        if request.len() != 48 {
            return None;
        }
        let number = |at: usize| u32::from_be_bytes(request[at..at + 4].try_into().expect("4 bytes"));
        let (base, index, length, proof_layers) = (number(32), number(36), number(40), number(44));
        let per_piece = self.piece_length / V2_BLOCK as u32;
        let piece = match layers.iter().find(|layer| layer.root[..] == request[..32]) {
            Some(layer) => Some(index / per_piece).filter(|piece| *piece < layer.count).map(|piece| layer.first + piece)?,
            None => roots.iter().position(|root| root[..] == request[..32])? as u32,
        };
        let branch = self.branch(piece)?;
        let exact = branch.root[..] == request[..32] && branch.first == index && branch.width == length && length >= 2;
        (base == 0 && exact && proof_layers < branch.height).then_some(piece)
    }

    /// Answers a request for the hashes of the blocks of `piece`, which
    /// is `data`, as [`Metainfo::piece_of_block_request`] found it.
    pub fn block_hashes(&self, request: &[u8], piece: u32, data: &[u8]) -> Option<Vec<u8>> {
        let Pieces::V2 { roots, .. } = &self.pieces else { return None };
        let branch = self.branch(piece)?;
        let proof_layers = u32::from_be_bytes(request.get(44..48)?.try_into().expect("4 bytes"));
        let mut answer = request.to_vec();
        let mut leaves: Vec<[u8; 32]> = data.chunks(V2_BLOCK).map(|block| Sha256::digest(block).into()).collect();
        leaves.resize(branch.width as usize, [0; 32]);
        leaves.iter().for_each(|leaf| answer.extend(leaf));
        // Above the piece the way to the root is as for hashes of pieces.
        if let Some(layer) = branch.layer {
            let filler = empty_branch(branch.width.trailing_zeros());
            let hashes = &roots[layer.first as usize..(layer.first + layer.count) as usize];
            let at = |index: u32| hashes.get(index as usize).copied().unwrap_or(filler);
            let (mut span, mut position) = (1u32, piece - layer.first);
            for _ in branch.width.trailing_zeros() - 1..proof_layers {
                let beside = (position ^ 1) * span;
                let beside: Vec<[u8; 32]> = (beside..(beside + span).min(layer.count)).map(at).collect();
                answer.extend(merkle_root(beside, span as usize, filler));
                (span, position) = (span * 2, position / 2);
            }
        }
        Some(answer)
    }

    /// Which blocks of a piece that failed its check are wrong, given the
    /// first 20 bytes of the SHA-256 of each block as it arrived and a
    /// peer's answer to [`Metainfo::block_hashes_request`]. `None` if the
    /// answer does not lead to the piece's hash.
    pub fn wrong_blocks(&self, index: u32, arrived: &[[u8; 20]], answer: &[u8]) -> Option<Vec<usize>> {
        let Pieces::V2 { roots, .. } = &self.pieces else { return None };
        let branch = self.branch(index)?;
        let leaves: Vec<[u8; 32]> = answer.get(48..)?.chunks_exact(32).take(branch.width as usize).map(|leaf| leaf.try_into().expect("32 bytes")).collect();
        if leaves.len() != branch.width as usize || merkle_root(leaves.clone(), leaves.len(), [0; 32]) != *roots.get(index as usize)? {
            return None;
        }
        Some(arrived.iter().zip(&leaves).enumerate().filter(|(_, (arrived, leaf))| arrived[..] != leaf[..20]).map(|(block, _)| block).collect())
    }

    /// Whether `data` is the piece at `index`.
    pub fn piece_matches(&self, index: u32, data: &[u8]) -> bool {
        match &self.pieces {
            Pieces::V1(hashes) => hashes.get(index as usize).is_some_and(|hash| <[u8; 20]>::from(Sha1::digest(data)) == *hash),
            Pieces::V2 { roots, .. } => {
                let start = u64::from(index) * u64::from(self.piece_length);
                let file = self.files.get(self.files.partition_point(|file| file.offset + file.length <= start));
                let blocks: Vec<[u8; 32]> = data.chunks(V2_BLOCK).map(|block| Sha256::digest(block).into()).collect();
                // The tree of a file that fits one piece is only as wide
                // as the file needs; otherwise a piece is a whole branch.
                let width = match file.is_some_and(|file| file.length <= u64::from(self.piece_length)) {
                    true => blocks.len().next_power_of_two(),
                    false => self.piece_length as usize / V2_BLOCK,
                };
                roots.get(index as usize).is_some_and(|root| merkle_root(blocks, width, [0; 32]) == *root)
            }
        }
    }

    /// Reads a torrent file. One that carries both kinds of hashes is
    /// read as the older kind, which more peers speak.
    pub fn from_bytes(data: &[u8]) -> Result<Self, Error> {
        Self::read(data, false)
    }

    /// As [`Metainfo::from_bytes`], but a torrent that carries both kinds
    /// of hashes is read as BitTorrent v2. That is another swarm, with
    /// another info-hash.
    pub fn from_bytes_v2(data: &[u8]) -> Result<Self, Error> {
        Self::read(data, true)
    }

    /// Reads a torrent file as the kind that has the info-hash given,
    /// for one that carries both kinds of hashes; as
    /// [`Metainfo::from_bytes`] if neither has it.
    pub fn from_bytes_known_as(data: &[u8], info_hash: &InfoHash) -> Result<Self, Error> {
        let read = Self::read(data, false)?;
        if read.info_hash != *info_hash
            && let Ok(newer) = Self::read(data, true)
            && newer.info_hash == *info_hash
        {
            return Ok(newer);
        }
        Ok(read)
    }

    fn read(data: &[u8], prefer_v2: bool) -> Result<Self, Error> {
        let root = bencode::decode(data)?;
        let root = root.as_dict().ok_or(Error::Invalid("root value"))?;
        let info = root.get("info").and_then(Value::as_dict).ok_or(Error::Missing("info"))?;

        let name = info.get("name").and_then(Value::as_bytes).ok_or(Error::Missing("name")).and_then(component)?;

        let piece_length = info.get("piece length").and_then(Value::as_int).ok_or(Error::Missing("piece length"))?;
        let piece_length = u32::try_from(piece_length).ok().filter(|n| (1..=MAX_PIECE_LENGTH).contains(n)).ok_or(Error::Invalid("piece length"))?;

        let v2 = match info.get("meta version").map(Value::as_int) {
            None => false,
            Some(Some(2)) => true,
            Some(_) => return Err(Error::Unsupported("a meta version other than 2")),
        };
        let (pieces, files, total_length) = match info.get("pieces").and_then(Value::as_bytes) {
            Some(pieces) if !(v2 && prefer_v2) => {
                if pieces.is_empty() || pieces.len() % 20 != 0 {
                    return Err(Error::Invalid("pieces"));
                }
                let pieces: Vec<[u8; 20]> = pieces.chunks_exact(20).map(|c| c.try_into().expect("chunk is 20 bytes")).collect();
                let (files, total_length) = files(info, &name)?;
                if total_length == 0 {
                    return Err(Error::Invalid("total length"));
                }
                if pieces.len() as u64 != total_length.div_ceil(u64::from(piece_length)) {
                    return Err(Error::Invalid("piece count for the total length"));
                }
                (Pieces::V1(pieces), files, total_length)
            }
            _ if v2 => {
                let (roots, layers, files, total_length) = files_v2(root, info, &name, piece_length)?;
                (Pieces::V2 { roots, layers }, files, total_length)
            }
            _ => return Err(Error::Missing("pieces")),
        };
        if total_length == 0 {
            return Err(Error::Invalid("total length"));
        }
        let is_v2 = matches!(pieces, Pieces::V2 { .. });
        let info_hash_v2: Option<[u8; 32]> = is_v2.then(|| Sha256::digest(info.raw()).into());
        // A torrent with both kinds of hashes, read the older way: the
        // newer reading goes with it if it tells of the same files, so
        // that nothing can be one thing to some peers and another to others.
        let twin = (v2 && !is_v2)
            .then(|| Self::read(data, true).ok())
            .flatten()
            .filter(|newer| pieces.len() == newer.pieces.len() && same_files(&files, &newer.files))
            .map(Box::new);

        let text = |key: &str| root.get(key).and_then(Value::as_bytes).map(|b| String::from_utf8_lossy(b).into_owned());

        let hashes = match (info_hash_v2, twin.as_ref().and_then(|newer| newer.hashes.sha256())) {
            (Some(whole), _) => InfoHashes::v2(whole),
            (None, Some(whole)) => InfoHashes::hybrid(Sha1::digest(info.raw()).into(), whole),
            (None, None) => InfoHashes::v1(Sha1::digest(info.raw()).into()),
        };

        Ok(Metainfo {
            info_hash: hashes.primary(),
            hashes,
            name,
            piece_length,
            pieces,
            files,
            total_length,
            trackers: trackers(root),
            web_seeds: web_seeds(root),
            private: info.get("private").and_then(Value::as_int) == Some(1),
            comment: text("comment"),
            created_by: text("created by"),
            creation_date: root.get("creation date").and_then(Value::as_int),
            info: info.raw().into(),
            twin,
        })
    }

    /// The same torrent with some of its files kept under other paths
    /// below the download directory: `places` gives the number of a file
    /// and its new path, the top directory included. Nothing else about
    /// the torrent changes: its hashes, what peers are told, and the paths
    /// a web seed is asked for stay the torrent's own. A file given the
    /// path the torrent itself has for it is simply back where it was.
    ///
    /// Refused where a path is not safe to make, or where two files would
    /// share a place.
    pub fn placed(&self, places: &[(usize, PathBuf)]) -> Result<Metainfo, PlaceError> {
        let mut placed = self.clone();
        for (index, path) in places {
            let entry = placed.files.get_mut(*index).filter(|entry| !entry.padding).ok_or(PlaceError::NoSuchFile(*index))?;
            let shown = || PlaceError::Unsafe(path.display().to_string());
            let parts: Vec<_> = path.components().collect();
            let fine = |part: &std::path::Component<'_>| match part {
                std::path::Component::Normal(name) => {
                    name.len() <= 255 && name.to_str().is_some_and(|name| name != crate::storage::ASIDE_DIR && component(name.as_bytes()).is_ok())
                }
                _ => false,
            };
            // Compared as written: `a/./b` and `a//b` are not taken for `a/b`.
            let plain = path.to_str().is_some_and(|text| text.split('/').count() == parts.len());
            if parts.is_empty() || parts.len() > MAX_PLACE_DEPTH + 1 || path.as_os_str().len() > MAX_PLACE_LENGTH || !plain || !parts.iter().all(fine) {
                return Err(shown());
            }
            let own = entry.origin.take().unwrap_or_else(|| entry.path.clone());
            entry.path = path.clone();
            entry.origin = (own != *path).then_some(own);
        }
        // No two files in one place, and none where another needs a directory.
        let mut paths: Vec<&PathBuf> = placed.files.iter().filter(|entry| !entry.padding).map(|entry| &entry.path).collect();
        paths.sort();
        if let Some(both) = paths.windows(2).find(|both| both[1].starts_with(both[0])) {
            return Err(PlaceError::Clash(both[0].display().to_string()));
        }
        // The other reading of a torrent with both kinds of hashes tells
        // of the same files, without the padding between them.
        if let Some(twin) = placed.twin.as_deref_mut() {
            let real = placed.files.iter().filter(|entry| !entry.padding);
            for (entry, other) in real.zip(twin.files.iter_mut().filter(|entry| !entry.padding)) {
                (other.path, other.origin) = (entry.path.clone(), entry.origin.clone());
            }
        }
        Ok(placed)
    }

    /// The files kept under another path than the torrent's own, as
    /// [`Metainfo::placed`] takes them.
    pub fn places(&self) -> Vec<(usize, PathBuf)> {
        let moved = self.files.iter().enumerate().filter(|(_, entry)| entry.origin.is_some());
        moved.map(|(index, entry)| (index, entry.path.clone())).collect()
    }

    /// The bytes of a `.torrent` file with its trackers replaced by
    /// `tiers`. Everything else is kept byte for byte, so the torrent
    /// stays the same one.
    pub fn with_trackers(file: &[u8], tiers: &[Vec<String>]) -> Result<Vec<u8>, Error> {
        bencode::decode(file).map_err(Error::Bencode)?.as_dict().ok_or(Error::Invalid("not a dictionary"))?;
        // The keys and values as they are written, one after the other.
        let mut entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut rest = &file[1..];
        while rest.first() != Some(&b'e') {
            let (key, after) = bencode::decode_prefix(rest).map_err(Error::Bencode)?;
            let key = key.as_bytes().ok_or(Error::Invalid("a key is not a string"))?;
            let (_, beyond) = bencode::decode_prefix(after).map_err(Error::Bencode)?;
            if key != b"announce" && key != b"announce-list" {
                entries.push((key.to_vec(), after[..after.len() - beyond.len()].to_vec()));
            }
            rest = beyond;
        }
        if let Some(first) = tiers.first().and_then(|tier| tier.first()) {
            entries.push((b"announce".to_vec(), Item::bytes(first).encode()));
            let list = tiers.iter().map(|tier| Item::List(tier.iter().map(Item::bytes).collect())).collect();
            entries.push((b"announce-list".to_vec(), Item::List(list).encode()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut out = b"d".to_vec();
        for (key, value) in entries {
            Item::bytes(key).encode_into(&mut out);
            out.extend(value);
        }
        out.push(b'e');
        Ok(out)
    }

    /// Builds the bytes of a `.torrent` file from a raw `info` dictionary,
    /// as obtained from peers for a magnet link, and tracker URLs. A
    /// BitTorrent v2 torrent needs its `piece layers` as well, encoded.
    pub(crate) fn torrent_file(info: &[u8], trackers: &[String], web_seeds: &[String], piece_layers: Option<&[u8]>) -> Vec<u8> {
        let mut out = b"d".to_vec();
        if !trackers.is_empty() {
            let tiers = trackers.iter().map(|url| Item::List(vec![Item::bytes(url)])).collect();
            out.extend_from_slice(b"13:announce-list");
            Item::List(tiers).encode_into(&mut out);
        }
        out.extend_from_slice(b"4:info");
        out.extend_from_slice(info);
        if let Some(layers) = piece_layers {
            out.extend_from_slice(b"12:piece layers");
            out.extend_from_slice(layers);
        }
        if !web_seeds.is_empty() {
            out.extend_from_slice(b"8:url-list");
            Item::List(web_seeds.iter().map(Item::bytes).collect()).encode_into(&mut out);
        }
        out.push(b'e');
        out
    }
}

fn pair(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    Sha256::new().chain_update(left).chain_update(right).finalize().into()
}

/// The root of the binary tree over `hashes`, which is `width` wide (a
/// power of two): what is missing on the right is taken to be `filler`.
pub(crate) fn merkle_root(mut hashes: Vec<[u8; 32]>, mut width: usize, mut filler: [u8; 32]) -> [u8; 32] {
    while width > 1 {
        if hashes.len() % 2 == 1 {
            hashes.push(filler);
        }
        hashes = hashes.chunks_exact(2).map(|both| pair(&both[0], &both[1])).collect();
        filler = pair(&filler, &filler);
        width /= 2;
    }
    hashes.first().copied().unwrap_or(filler)
}

/// The hash of a branch that holds no data at all, `height` levels
/// above the blocks.
pub(crate) fn empty_branch(height: u32) -> [u8; 32] {
    (0..height).fold([0u8; 32], |hash, _| pair(&hash, &hash))
}

/// Whether `hashes`, the `chunk`th run of that many in a layer of a
/// file's tree, lead to `root` by way of `beside`: the branch beside
/// them at each level above, lowest first.
pub(crate) fn leads_to_root(root: &[u8; 32], chunk: u32, hashes: &[[u8; 32]], beside: &[[u8; 32]], filler: [u8; 32]) -> bool {
    let mut top = merkle_root(hashes.to_vec(), hashes.len(), filler);
    let mut position = chunk;
    for other in beside {
        top = if position.is_multiple_of(2) { pair(&top, other) } else { pair(other, &top) };
        position /= 2;
    }
    top == *root
}

/// What must be asked from peers before a BitTorrent v2 torrent can be
/// read from its `info` dictionary alone: the piece length, and for each
/// file of more than one piece the root of its tree and the number of
/// its pieces.
#[allow(clippy::type_complexity)]
pub(crate) fn layers_needed(info: &[u8]) -> Result<(u32, Vec<([u8; 32], u32)>), Error> {
    let info = bencode::decode(info)?;
    let info = info.as_dict().ok_or(Error::Invalid("info"))?;
    let piece_length = info.get("piece length").and_then(Value::as_int).and_then(|n| u32::try_from(n).ok());
    let piece_length =
        piece_length.filter(|n| n.is_power_of_two() && (V2_BLOCK as u32..=MAX_PIECE_LENGTH).contains(n)).ok_or(Error::Invalid("piece length"))?;
    let tree = info.get("file tree").and_then(Value::as_dict).ok_or(Error::Missing("file tree"))?;
    let mut leaves = Vec::new();
    walk(tree, &mut Vec::new(), &mut leaves)?;
    let mut needed: Vec<([u8; 32], u32)> = Vec::new();
    for (_, length, root) in leaves {
        if length > u64::from(piece_length) {
            let count = u32::try_from(length.div_ceil(u64::from(piece_length))).map_err(|_| Error::Invalid("file length"))?;
            let root = root.ok_or(Error::Missing("pieces root"))?;
            if !needed.iter().any(|(known, _)| *known == root) {
                needed.push((root, count));
            }
        }
    }
    Ok((piece_length, needed))
}

/// Whether the files of a torrent read the older way, its padding left
/// out, are those of its BitTorrent v2 reading, each at the same place.
fn same_files(older: &[FileEntry], newer: &[FileEntry]) -> bool {
    let real: Vec<&FileEntry> = older.iter().filter(|file| !file.padding).collect();
    real.len() == newer.len()
        && real.iter().zip(newer).all(|(old, new)| old.path == new.path && old.length == new.length && (old.length == 0 || old.offset == new.offset))
}

/// The files of a BitTorrent v2 torrent (BEP 52) and the hash of each
/// piece. Every file starts a piece, so there are gaps between the files
/// that hold nothing and are never asked for. The hashes of the pieces
/// are outside the `info` dictionary; they are checked here against the
/// root each file has inside it.
#[allow(clippy::type_complexity)]
fn files_v2(root: &Dict<'_>, info: &Dict<'_>, name: &str, piece_length: u32) -> Result<(Vec<[u8; 32]>, Vec<Layer>, Vec<FileEntry>, u64), Error> {
    if !piece_length.is_power_of_two() || (piece_length as usize) < V2_BLOCK {
        return Err(Error::Invalid("piece length"));
    }
    let tree = info.get("file tree").and_then(Value::as_dict).ok_or(Error::Missing("file tree"))?;
    let mut leaves = Vec::new();
    walk(tree, &mut Vec::new(), &mut leaves)?;
    // A lone file at the top that bears the torrent's name is the torrent
    // itself; under another name it is the one file of a directory, as
    // the first version of the format tells the two apart.
    let single = leaves.len() == 1 && leaves[0].0.len() == 1 && std::path::Path::new(&leaves[0].0[0]) == std::path::Path::new(name);
    let layers = root.get("piece layers").and_then(Value::as_dict);
    let piece = u64::from(piece_length);
    let empty_piece = empty_branch((piece_length as usize / V2_BLOCK).trailing_zeros());

    let (mut roots, mut found, mut files) = (Vec::new(), Vec::new(), Vec::with_capacity(leaves.len()));
    let (mut offset, mut total) = (0u64, 0u64);
    for (parts, length, pieces_root) in leaves {
        let mut path = if single { PathBuf::new() } else { PathBuf::from(name) };
        path.extend(parts);
        files.push(FileEntry { path, length, offset, padding: false, origin: None });
        total = total.checked_add(length).ok_or(Error::Invalid("total length"))?;
        offset = length.div_ceil(piece).checked_mul(piece).and_then(|padded| offset.checked_add(padded)).ok_or(Error::Invalid("total length"))?;
        if length == 0 {
            continue;
        }
        let pieces_root = pieces_root.ok_or(Error::Missing("pieces root"))?;
        if length <= piece {
            roots.push(pieces_root);
            continue;
        }
        let layer = layers.and_then(|layers| layers.get(pieces_root)).and_then(Value::as_bytes).ok_or(Error::Missing("piece layers"))?;
        if layer.len() as u64 != length.div_ceil(piece) * 32 {
            return Err(Error::Invalid("piece layer for the length of its file"));
        }
        let hashes: Vec<[u8; 32]> = layer.chunks_exact(32).map(|c| c.try_into().expect("chunk is 32 bytes")).collect();
        if merkle_root(hashes.clone(), hashes.len().next_power_of_two(), empty_piece) != pieces_root {
            return Err(Error::Invalid("piece layer: it does not lead to the root of its file"));
        }
        if roots.len() + hashes.len() > u32::MAX as usize {
            return Err(Error::Invalid("piece count for the total length"));
        }
        found.push(Layer { root: pieces_root, first: roots.len() as u32, count: hashes.len() as u32 });
        roots.extend(hashes);
    }
    if offset / piece > u64::from(u32::MAX) || roots.len() as u64 != offset / piece {
        return Err(Error::Invalid("piece count for the total length"));
    }
    Ok((roots, found, files, total))
}

/// Collects the files below one directory of a v2 file tree: the parts
/// of each path, the length and the root of the file's hashes.
#[allow(clippy::type_complexity)]
fn walk(directory: &Dict<'_>, at: &mut Vec<String>, files: &mut Vec<(Vec<String>, u64, Option<[u8; 32]>)>) -> Result<(), Error> {
    for (key, value) in directory.iter() {
        let entry = value.as_dict().ok_or(Error::Invalid("file tree"))?;
        at.push(component(key)?);
        match entry.get("") {
            // A file: a directory whose only entry has no name.
            Some(file) => {
                let file = file.as_dict().ok_or(Error::Invalid("file tree"))?;
                let length = file.get("length").and_then(Value::as_int).and_then(|n| u64::try_from(n).ok()).ok_or(Error::Invalid("file length"))?;
                let pieces_root = match file.get("pieces root").map(|root| root.as_bytes().and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())) {
                    Some(None) => return Err(Error::Invalid("pieces root")),
                    Some(root) => root,
                    None => None,
                };
                files.push((at.clone(), length, pieces_root));
            }
            None => walk(entry, at, files)?,
        }
        at.pop();
    }
    Ok(())
}

fn files(info: &Dict<'_>, name: &str) -> Result<(Vec<FileEntry>, u64), Error> {
    let length = |v: &Value<'_>| v.as_int().and_then(|n| u64::try_from(n).ok()).ok_or(Error::Invalid("file length"));

    match (info.get("length"), info.get("files")) {
        (Some(len), None) => {
            let len = length(len)?;
            let file = FileEntry { path: PathBuf::from(name), length: len, offset: 0, padding: false, origin: None };
            Ok((vec![file], len))
        }
        (None, Some(list)) => {
            let list = list.as_list().ok_or(Error::Invalid("files"))?;
            let mut files = Vec::with_capacity(list.len());
            let mut offset = 0u64;
            for entry in list {
                let entry = entry.as_dict().ok_or(Error::Invalid("files entry"))?;
                let len = length(entry.get("length").ok_or(Error::Missing("length"))?)?;
                let parts = entry.get("path").and_then(Value::as_list).filter(|p| !p.is_empty()).ok_or(Error::Missing("path"))?;
                let mut path = PathBuf::from(name);
                for part in parts {
                    path.push(component(part.as_bytes().ok_or(Error::Invalid("path"))?)?);
                }
                let padding = entry.get("attr").and_then(Value::as_bytes).is_some_and(|attr| attr.contains(&b'p'));
                files.push(FileEntry { path, length: len, offset, padding, origin: None });
                offset = offset.checked_add(len).ok_or(Error::Invalid("total length"))?;
            }
            Ok((files, offset))
        }
        _ => Err(Error::Invalid("info: exactly one of `length` and `files` is required")),
    }
}

/// Validates a single path component taken from a torrent.
fn component(raw: &[u8]) -> Result<String, Error> {
    let unsafe_path = || Error::UnsafePath(String::from_utf8_lossy(raw).into_owned());
    let s = std::str::from_utf8(raw).map_err(|_| unsafe_path())?;
    let safe = !s.is_empty() && s != "." && s != ".." && !s.chars().any(|c| c == '/' || c == '\\' || c.is_control());
    if safe { Ok(s.to_owned()) } else { Err(unsafe_path()) }
}

/// Web seeds beyond this number are ignored.
const MAX_WEB_SEEDS: usize = 8;

/// The `url-list` of BEP 19: one address or a list of them. Only plain
/// HTTP and HTTPS addresses without credentials are kept.
fn web_seeds(root: &Dict<'_>) -> Vec<String> {
    let listed = match root.get("url-list") {
        Some(Value::List(urls)) => urls.iter().filter_map(Value::as_str).collect(),
        Some(single) => single.as_str().into_iter().collect(),
        None => Vec::new(),
    };
    let usable = |url: &&str| {
        let scheme = url.starts_with("http://") || url.starts_with("https://");
        scheme && url.len() <= 2048 && !url.contains('@') && !url.chars().any(|c| c.is_control() || c.is_whitespace())
    };
    let mut seeds: Vec<String> = listed.into_iter().filter(usable).map(str::to_owned).collect();
    seeds.dedup();
    seeds.truncate(MAX_WEB_SEEDS);
    seeds
}

fn trackers(root: &Dict<'_>) -> Vec<Vec<String>> {
    let tiers: Vec<Vec<String>> = root
        .get("announce-list")
        .and_then(Value::as_list)
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_list)
        .map(|tier| tier.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .filter(|tier: &Vec<String>| !tier.is_empty())
        .collect();
    if !tiers.is_empty() {
        return tiers;
    }
    root.get("announce").and_then(Value::as_str).map(|url| vec![vec![url.to_owned()]]).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bstr(s: &[u8]) -> Vec<u8> {
        let mut out = format!("{}:", s.len()).into_bytes();
        out.extend_from_slice(s);
        out
    }

    fn int(n: i64) -> Vec<u8> {
        format!("i{n}e").into_bytes()
    }

    fn dict(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut out = vec![b'd'];
        for (key, value) in entries {
            out.extend(bstr(key.as_bytes()));
            out.extend(value);
        }
        out.push(b'e');
        out
    }

    fn list(items: &[Vec<u8>]) -> Vec<u8> {
        let mut out = vec![b'l'];
        items.iter().for_each(|i| out.extend(i));
        out.push(b'e');
        out
    }

    fn file(length: i64, path: &[&str]) -> Vec<u8> {
        let parts: Vec<_> = path.iter().map(|p| bstr(p.as_bytes())).collect();
        dict(&[("length", int(length)), ("path", list(&parts))])
    }

    fn single_info(name: &str, length: i64, piece_count: usize) -> Vec<u8> {
        dict(&[("length", int(length)), ("name", bstr(name.as_bytes())), ("piece length", int(16384)), ("pieces", bstr(&vec![0xab; piece_count * 20]))])
    }

    fn multi_info(name: &str, files: &[Vec<u8>], piece_count: usize) -> Vec<u8> {
        dict(&[("files", list(files)), ("name", bstr(name.as_bytes())), ("piece length", int(16384)), ("pieces", bstr(&vec![0xab; piece_count * 20]))])
    }

    fn torrent(info: Vec<u8>) -> Vec<u8> {
        dict(&[("announce", bstr(b"http://tracker.test/announce")), ("info", info)])
    }

    #[test]
    fn keeps_files_under_other_paths() {
        let files = [("dir/x.txt", 10_000u64), ("dir/sub/y.txt", 30_000)];
        let list: String = files
            .iter()
            .map(|(path, length)| {
                let parts: String = path.split('/').map(|part| format!("{}:{part}", part.len())).collect();
                format!("d6:lengthi{length}e4:pathl{parts}ee")
            })
            .collect();
        let pieces = "x".repeat(40);
        let file = format!("d4:infod5:filesl{list}e4:name3:top12:piece lengthi32768e6:pieces40:{pieces}ee");
        let meta = Metainfo::from_bytes(file.as_bytes()).unwrap();
        assert!(meta.places().is_empty());

        let placed = meta.placed(&[(1, "other/deep/z.txt".into())]).unwrap();
        assert_eq!(placed.files[1].path, PathBuf::from("other/deep/z.txt"));
        assert_eq!(placed.files[1].named(), std::path::Path::new("top/dir/sub/y.txt"));
        assert_eq!(placed.places(), [(1, PathBuf::from("other/deep/z.txt"))]);
        assert_eq!((placed.info_hash, &placed.info), (meta.info_hash, &meta.info), "the torrent is the same one");
        // Placed again, the name the torrent gave is still known; given
        // that name back, the file is where it was.
        let again = placed.placed(&[(1, "top/y".into())]).unwrap();
        assert_eq!(again.files[1].named(), std::path::Path::new("top/dir/sub/y.txt"));
        assert_eq!(again.placed(&[(1, "top/dir/sub/y.txt".into())]).unwrap(), meta);

        for bad in ["", "/etc/x", "../x", "a/../x", "a/./x", "a//x", "a/", ".athelion-skipped/x", "a/.athelion-skipped", "a\\b", "a\nb"] {
            assert_eq!(meta.placed(&[(0, bad.into())]), Err(PlaceError::Unsafe(bad.into())), "{bad:?}");
        }
        assert!(matches!(meta.placed(&[(0, "n".repeat(256).into())]), Err(PlaceError::Unsafe(_))));
        assert_eq!(meta.placed(&[(2, "x".into())]), Err(PlaceError::NoSuchFile(2)));
        // Two files in one place, or one where the other needs a directory.
        assert!(matches!(meta.placed(&[(0, "top/dir/sub/y.txt".into())]), Err(PlaceError::Clash(_))));
        assert!(matches!(meta.placed(&[(0, "top/dir/sub".into())]), Err(PlaceError::Clash(_))));
        assert!(matches!(meta.placed(&[(1, "top/dir/x.txt/y".into())]), Err(PlaceError::Clash(_))));
        // Changing places at once is fine.
        let swapped = meta.placed(&[(0, "top/dir/sub/y.txt".into()), (1, "top/dir/x.txt".into())]).unwrap();
        assert_eq!(swapped.files[0].path, PathBuf::from("top/dir/sub/y.txt"));
    }

    #[test]
    fn replaces_the_trackers_and_nothing_else() {
        let file = b"d8:announce20:http://old.test/path7:comment4:mock4:infod6:lengthi3e4:name1:a12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaae8:url-listl17:http://seed.test/ee";
        let before = Metainfo::from_bytes(file).unwrap();
        let tiers = vec![vec!["udp://one.test:6969".to_owned(), "http://two.test/announce".to_owned()], vec!["http://three.test/announce".to_owned()]];
        let changed = Metainfo::with_trackers(file, &tiers).unwrap();
        let after = Metainfo::from_bytes(&changed).unwrap();
        assert_eq!((after.info_hash, &after.trackers, &after.web_seeds, &after.comment), (before.info_hash, &tiers, &before.web_seeds, &before.comment));
        assert!(changed.starts_with(b"d8:announce19:udp://one.test:696913:announce-listll19:"));
        // Without trackers neither key is written.
        let bare = Metainfo::with_trackers(&changed, &[]).unwrap();
        assert_eq!(bare, b"d7:comment4:mock4:infod6:lengthi3e4:name1:a12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaae8:url-listl17:http://seed.test/ee");
        assert!(Metainfo::with_trackers(b"le", &tiers).is_err() && Metainfo::with_trackers(b"d1:a", &tiers).is_err());
    }

    #[test]
    fn parses_single_file_torrent() {
        let info = single_info("a.bin", 40_000, 3);
        let meta = Metainfo::from_bytes(&torrent(info.clone())).unwrap();

        assert_eq!(meta.info_hash, <[u8; 20]>::from(Sha1::digest(&info)));
        assert_eq!(meta.name, "a.bin");
        assert_eq!(meta.piece_length, 16384);
        assert_eq!(meta.pieces.len(), 3);
        assert_eq!(meta.total_length, 40_000);
        assert_eq!(meta.files, [FileEntry { path: "a.bin".into(), length: 40_000, offset: 0, padding: false, origin: None }]);
        assert_eq!(meta.trackers, [["http://tracker.test/announce"]]);
        assert!(!meta.private);
    }

    #[test]
    fn parses_multi_file_torrent() {
        let files = [file(10_000, &["x.txt"]), file(0, &["empty"]), file(30_000, &["sub", "y.txt"])];
        let meta = Metainfo::from_bytes(&torrent(multi_info("dir", &files, 3))).unwrap();

        assert_eq!(meta.total_length, 40_000);
        assert_eq!(
            meta.files,
            [
                FileEntry { path: "dir/x.txt".into(), length: 10_000, offset: 0, padding: false, origin: None },
                FileEntry { path: "dir/empty".into(), length: 0, offset: 10_000, padding: false, origin: None },
                FileEntry { path: "dir/sub/y.txt".into(), length: 30_000, offset: 10_000, padding: false, origin: None },
            ]
        );
    }

    #[test]
    fn recognises_padding_files() {
        // 10 000 bytes, padding up to the piece boundary, then another file.
        let pad = dict(&[("attr", bstr(b"p")), ("length", int(6_384)), ("path", list(&[bstr(b".pad"), bstr(b"6384")]))]);
        let files = [file(10_000, &["x.txt"]), pad, file(16_384, &["y.txt"])];
        let meta = Metainfo::from_bytes(&torrent(multi_info("dir", &files, 2))).unwrap();
        assert_eq!(meta.files.iter().map(|f| f.padding).collect::<Vec<_>>(), [false, true, false]);
        assert_eq!(meta.files[2].offset, 16_384);
        // Padding never makes a piece wanted by itself.
        let wanted = crate::torrent::wanted_pieces(&meta, &[0]);
        assert_eq!((wanted.get(0), wanted.get(1)), (false, true));
    }

    #[test]
    fn announce_list_takes_precedence() {
        let tiers = list(&[list(&[bstr(b"udp://a.test:1"), bstr(b"udp://b.test:1")]), list(&[])]);
        let data = dict(&[("announce", bstr(b"http://ignored.test")), ("announce-list", tiers), ("info", single_info("a", 1, 1))]);
        let meta = Metainfo::from_bytes(&data).unwrap();
        assert_eq!(meta.trackers, [["udp://a.test:1", "udp://b.test:1"]]);
    }

    #[test]
    fn keeps_usable_web_seeds_and_writes_them_back() {
        let one = dict(&[("info", single_info("a", 1, 1)), ("url-list", bstr(b"https://mirror.example.org/a"))]);
        assert_eq!(Metainfo::from_bytes(&one).unwrap().web_seeds, ["https://mirror.example.org/a"]);

        let urls = ["http://mirror.example.org/", "ftp://mirror.example.org/", "https://user:secret@mirror.example.org/", "https://mirror.example.net/pub/"];
        let file = Metainfo::torrent_file(&single_info("a", 1, 1), &[], &urls.map(str::to_owned), None);
        let meta = Metainfo::from_bytes(&file).unwrap();
        assert_eq!(meta.web_seeds, ["http://mirror.example.org/", "https://mirror.example.net/pub/"]);
        assert!(Metainfo::from_bytes(&torrent(single_info("a", 1, 1))).unwrap().web_seeds.is_empty());
    }

    #[test]
    fn rejects_path_traversal() {
        for bad in ["..", ".", "", "a/b", "a\\b", "nul\0"] {
            let err = Metainfo::from_bytes(&torrent(multi_info("dir", &[file(1, &[bad])], 1)));
            assert!(matches!(err, Err(Error::UnsafePath(_))), "component {bad:?}");
        }
        for bad in ["..", "/etc", "../up"] {
            let err = Metainfo::from_bytes(&torrent(single_info(bad, 1, 1)));
            assert!(matches!(err, Err(Error::UnsafePath(_))), "name {bad:?}");
        }
    }

    #[test]
    fn rejects_inconsistent_sizes() {
        let parse = |info| Metainfo::from_bytes(&torrent(info)).unwrap_err();
        assert_eq!(parse(single_info("a", 40_000, 2)), Error::Invalid("piece count for the total length"));
        assert_eq!(parse(single_info("a", 0, 1)), Error::Invalid("total length"));
        assert_eq!(parse(single_info("a", -5, 1)), Error::Invalid("file length"));
        assert_eq!(parse(multi_info("d", &[file(i64::MAX, &["a"]), file(i64::MAX, &["b"]), file(2, &["c"])], 1)), Error::Invalid("total length"));
    }

    #[test]
    fn rejects_invalid_piece_length() {
        for bad in [0, -1, i64::from(MAX_PIECE_LENGTH) + 1] {
            let info = dict(&[("length", int(1)), ("name", bstr(b"a")), ("piece length", int(bad)), ("pieces", bstr(&[0; 20]))]);
            assert_eq!(Metainfo::from_bytes(&torrent(info)).unwrap_err(), Error::Invalid("piece length"));
        }
    }

    #[test]
    fn refuses_what_is_not_a_whole_v2_torrent() {
        let info = |version: i64| dict(&[("meta version", int(version)), ("name", bstr(b"a")), ("piece length", int(16384))]);
        assert_eq!(Metainfo::from_bytes(&torrent(info(2))).unwrap_err(), Error::Missing("file tree"));
        assert!(matches!(Metainfo::from_bytes(&torrent(info(3))), Err(Error::Unsupported(_))));
        // Pieces in BitTorrent v2 are a power of two, and no smaller than a block.
        for piece_length in [8192, 3 * 16384] {
            let info = dict(&[("file tree", dict(&[])), ("meta version", int(2)), ("name", bstr(b"a")), ("piece length", int(piece_length))]);
            assert_eq!(Metainfo::from_bytes(&torrent(info)).unwrap_err(), Error::Invalid("piece length"));
        }
    }

    #[test]
    fn builds_the_tree_over_what_is_there() {
        let hash = |n: u8| [n; 32];
        let zero = [0u8; 32];
        assert_eq!(merkle_root(vec![hash(1)], 1, zero), hash(1));
        assert_eq!(merkle_root(vec![hash(1), hash(2)], 2, zero), pair(&hash(1), &hash(2)));
        // Three of four: the fourth is the filler.
        let three = pair(&pair(&hash(1), &hash(2)), &pair(&hash(3), &zero));
        assert_eq!(merkle_root(vec![hash(1), hash(2), hash(3)], 4, zero), three);
        // One of four: the right half is the filler one level up.
        assert_eq!(merkle_root(vec![hash(1)], 4, zero), pair(&pair(&hash(1), &zero), &pair(&zero, &zero)));
    }
}
