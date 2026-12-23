//! Magnet links (BEP 9): `magnet:?xt=urn:btih:<info-hash>&dn=…&tr=…`, and
//! those of BitTorrent v2 (BEP 52), `xt=urn:btmh:1220<SHA-256>`.

use crate::{InfoHash, InfoHashes};
use std::net::SocketAddr;

/// Trackers taken from one link. Links are untrusted and each tracker costs
/// requests, so the list is capped.
const MAX_TRACKERS: usize = 32;
const MAX_PEERS: usize = 16;
/// Ranges of files taken from a link's selection.
const MAX_SELECTED: usize = 1000;
const MAX_WEB_SEEDS: usize = 8;
/// Addresses of the torrent file taken from one link.
const MAX_SOURCES: usize = 4;

/// What a magnet link says about a torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Magnet {
    /// The info-hash the torrent is known by to trackers, the DHT and peers: the SHA-1 info-hash (`urn:btih:`) if
    /// the link has one.
    /// A link to BitTorrent v2 alone has the first 20 bytes of its SHA-256 here.
    pub info_hash: InfoHash,
    /// Every hash the link names (`urn:btih:`, `urn:btmh:`). With both,
    /// the torrent is joined as the older kind, which more peers speak,
    /// and its metadata must have both hashes.
    pub hashes: InfoHashes,
    /// The display name, a hint only; the real name comes with the metadata.
    pub name: Option<String>,
    /// Tracker URLs given in the link (`tr`), without repetitions and capped in number. They are not checked here.
    pub trackers: Vec<String>,
    /// Peer addresses given in the link (`x.pe`).
    pub peers: Vec<SocketAddr>,
    /// Web seed addresses given in the link (`ws`).
    pub web_seeds: Vec<String>,
    /// Addresses of the torrent file given in the link (`xs`), those
    /// that are `http` or `https`. What they serve is used only if it
    /// has the link's info-hash.
    pub sources: Vec<String>,
    /// The files the link asks for (`so`, BEP 53), as ranges of their
    /// numbers with both ends included; empty for all of them.
    pub select_only: Vec<(usize, usize)>,
}

impl std::str::FromStr for Magnet {
    type Err = Error;

    fn from_str(uri: &str) -> Result<Self, Error> {
        Magnet::parse(uri)
    }
}

impl Magnet {
    /// The files the link does not ask for, of a torrent with `files` of
    /// them. A selection that names no file of the torrent is no
    /// selection, and nothing is left out.
    pub fn unwanted(&self, files: usize) -> Vec<usize> {
        let asked = |index: usize| self.select_only.iter().any(|(from, to)| (*from..=*to).contains(&index));
        let unwanted: Vec<usize> = (0..files).filter(|index| !asked(*index)).collect();
        if self.select_only.is_empty() || unwanted.len() == files { Vec::new() } else { unwanted }
    }
}

/// Why a text is not a usable magnet link.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The text does not start with `magnet:?`.
    #[error("not a magnet link")]
    NotMagnet,
    /// The link has neither a `urn:btih:` nor a `urn:btmh:` topic.
    #[error("the magnet link has no info-hash")]
    NoInfoHash,
    /// An info-hash is not 40 hexadecimal digits or 32 base32 characters (`urn:btih:`), or not a SHA-256
    /// multihash of 64 hexadecimal digits after `1220` (`urn:btmh:`).
    #[error("the magnet link's info-hash is malformed")]
    BadInfoHash,
}

impl Magnet {
    /// Parses a magnet link. Parameters it does not know are passed over, as are malformed values other than
    /// the info-hash.
    pub fn parse(uri: &str) -> Result<Self, Error> {
        let uri = uri.trim();
        let query = uri.get(..8).filter(|p| p.eq_ignore_ascii_case("magnet:?")).map(|_| &uri[8..]);
        let query = query.ok_or(Error::NotMagnet)?;

        let (mut info_hash, mut newer) = (None, None);
        let (mut name, mut trackers, mut peers, mut web_seeds) = (None, Vec::new(), Vec::new(), Vec::new());
        let mut sources: Vec<String> = Vec::new();
        let mut select_only: Vec<(usize, usize)> = Vec::new();
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = percent_decode(value);
            // Keys may carry an index, as in `tr.1`.
            match key.split_once('.').filter(|(_, n)| n.bytes().all(|b| b.is_ascii_digit())).map_or(key, |(k, _)| k) {
                "xt" => {
                    if let Some(hash) = value.get(..9).filter(|p| p.eq_ignore_ascii_case("urn:btih:")).map(|_| &value[9..]) {
                        info_hash = Some(parse_hash(hash).ok_or(Error::BadInfoHash)?);
                    }
                    // A multihash: 0x12 for SHA-256, 0x20 for its length.
                    if let Some(hash) = value.get(..9).filter(|p| p.eq_ignore_ascii_case("urn:btmh:")).map(|_| &value[9..]) {
                        let digits = hash.strip_prefix("1220").filter(|digits| digits.len() == 64 && digits.is_ascii());
                        let mut whole = [0u8; 32];
                        for (slot, pair) in whole.iter_mut().zip(digits.ok_or(Error::BadInfoHash)?.as_bytes().chunks_exact(2)) {
                            let pair = std::str::from_utf8(pair).map_err(|_| Error::BadInfoHash)?;
                            *slot = u8::from_str_radix(pair, 16).map_err(|_| Error::BadInfoHash)?;
                        }
                        newer = Some(whole);
                    }
                }
                "dn" if !value.is_empty() => name = Some(value),
                "tr" if !value.is_empty() && trackers.len() < MAX_TRACKERS && !trackers.contains(&value) => trackers.push(value),
                "x.pe" if peers.len() < MAX_PEERS => peers.extend(value.parse::<SocketAddr>().ok()),
                // Which of them are usable is decided when the torrent file is read.
                "ws" if !value.is_empty() && web_seeds.len() < MAX_WEB_SEEDS && !web_seeds.contains(&value) => web_seeds.push(value),
                "xs" if sources.len() < MAX_SOURCES && !sources.contains(&value) => {
                    let scheme = value.split_once("://").map(|(scheme, _)| scheme.to_ascii_lowercase());
                    if matches!(scheme.as_deref(), Some("http" | "https")) {
                        sources.push(value);
                    }
                }
                // Numbers and ranges of them, as in `0,2,4-6`; what is
                // not one of the two is passed over.
                "so" => {
                    for part in value.split(',').take(MAX_SELECTED - select_only.len()) {
                        let (from, to) = part.split_once('-').unwrap_or((part, part));
                        if let (Ok(from), Ok(to)) = (from.trim().parse::<usize>(), to.trim().parse::<usize>())
                            && from <= to
                        {
                            select_only.push((from, to));
                        }
                    }
                }
                _ => {}
            }
        }
        // A link with both names a torrent with both kinds of hashes; it
        // is joined as the older kind, which more peers speak.
        let hashes = match (info_hash, newer) {
            (Some(older), Some(whole)) => InfoHashes::hybrid(older, whole),
            (Some(older), None) => InfoHashes::v1(older),
            (None, Some(whole)) => InfoHashes::v2(whole),
            (None, None) => return Err(Error::NoInfoHash),
        };
        Ok(Magnet { info_hash: hashes.primary(), hashes, name, trackers, peers, web_seeds, sources, select_only })
    }
}

/// The info-hash as 40 hexadecimal digits or 32 base32 characters.
fn parse_hash(text: &str) -> Option<[u8; 20]> {
    let bytes = text.as_bytes();
    let mut out = [0u8; 20];
    match bytes.len() {
        40 => {
            for (slot, pair) in out.iter_mut().zip(bytes.chunks_exact(2)) {
                *slot = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
            }
        }
        32 => {
            let (mut acc, mut bits, mut at) = (0u32, 0, 0);
            for byte in bytes {
                let digit = match byte.to_ascii_uppercase() {
                    c @ b'A'..=b'Z' => c - b'A',
                    c @ b'2'..=b'7' => c - b'2' + 26,
                    _ => return None,
                };
                acc = (acc << 5) | u32::from(digit);
                bits += 5;
                if bits >= 8 {
                    bits -= 8;
                    out[at] = (acc >> bits) as u8;
                    at += 1;
                }
            }
        }
        _ => return None,
    }
    Some(out)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|b| (*b as char).to_digit(16));
        match (bytes[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                i += 3;
                continue;
            }
            (b'+', ..) => out.push(b' '),
            (byte, ..) => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "c12fe1c06bba254a9dc9f519b335aa7c1367a88a";

    #[test]
    fn parses_a_full_link() {
        let uri = format!(
            "magnet:?xt=urn:btih:{HEX}&dn=Field+Recordings%20Vol.%203&tr=udp%3A%2F%2Ftracker.example.net%3A6969\
             &tr.1=https://tracker.example.org/announce&tr=udp%3A%2F%2Ftracker.example.net%3A6969&x.pe=192.0.2.7:6881\
             &ws=https%3A%2F%2Fmirror.example.org%2Ffiles%2F&ws=https%3A%2F%2Fmirror.example.org%2Ffiles%2F"
        );
        let magnet = Magnet::parse(&uri).unwrap();
        assert_eq!(magnet.info_hash[..3], [0xc1, 0x2f, 0xe1]);
        assert_eq!(magnet.name.as_deref(), Some("Field Recordings Vol. 3"));
        assert_eq!(magnet.trackers, ["udp://tracker.example.net:6969", "https://tracker.example.org/announce"]);
        assert_eq!(magnet.peers, ["192.0.2.7:6881".parse::<SocketAddr>().unwrap()]);
        assert_eq!(magnet.web_seeds, ["https://mirror.example.org/files/"]);
    }

    #[test]
    fn reads_which_files_a_link_asks_for() {
        let link = |so: &str| Magnet::parse(&format!("magnet:?xt=urn:btih:{HEX}&so={so}")).unwrap();
        assert_eq!(link("0,2,4-6").select_only, [(0, 0), (2, 2), (4, 6)]);
        assert_eq!(link("0,2,4-6").unwanted(8), [1, 3, 7]);
        // What is not a number or a range is passed over; a selection
        // that names no file of the torrent leaves nothing out.
        assert_eq!(link("x,3-1,-,1").select_only, [(1, 1)]);
        assert_eq!(link("7-9").unwanted(5), Vec::<usize>::new());
        assert_eq!(link("").unwanted(5), Vec::<usize>::new());
        assert_eq!(Magnet::parse(&format!("magnet:?xt=urn:btih:{HEX}")).unwrap().unwanted(5), Vec::<usize>::new());
        let many = (0..3000).map(|n| (2 * n).to_string()).collect::<Vec<_>>().join(",");
        assert_eq!(link(&many).select_only.len(), 1000);
    }

    #[test]
    fn accepts_base32_and_matches_hex() {
        let hex = Magnet::parse(&format!("magnet:?xt=urn:btih:{HEX}")).unwrap();
        let base32 = Magnet::parse("MAGNET:?xt=urn:btih:YEX6DQDLXISUVHOJ6UM3GNNKPQJWPKEK").unwrap();
        assert_eq!(hex.info_hash, base32.info_hash);
        assert!(hex.trackers.is_empty() && hex.name.is_none());
    }

    #[test]
    fn rejects_bad_links() {
        assert_eq!(Magnet::parse("https://example.org/"), Err(Error::NotMagnet));
        assert_eq!(Magnet::parse("magnet:?dn=x"), Err(Error::NoInfoHash));
        assert_eq!(Magnet::parse("magnet:?xt=urn:btih:abc"), Err(Error::BadInfoHash));
        assert_eq!(Magnet::parse(&format!("magnet:?xt=urn:btih:{}", "z".repeat(40))), Err(Error::BadInfoHash));
        // A v2-only link has no v1 info-hash.
        assert_eq!(Magnet::parse(&format!("magnet:?xt=urn:btmh:1220{HEX}")), Err(Error::BadInfoHash));
        assert_eq!(Magnet::parse(&format!("magnet:?xt=urn:btmh:1120{HEX}{HEX}")), Err(Error::BadInfoHash));
        assert_eq!(Magnet::parse("magnet:?xt=urn:sha1:abc&dn=x"), Err(Error::NoInfoHash));

        // BitTorrent v2: the whole hash is kept, and its start stands in
        // where 20 bytes are wanted. With both kinds, the older one counts.
        let whole = format!("{HEX}{}", &HEX[..24]);
        let newer = Magnet::parse(&format!("magnet:?xt=urn:btmh:1220{whole}")).unwrap();
        assert_eq!(newer.info_hash, Magnet::parse(&format!("magnet:?xt=urn:btih:{HEX}")).unwrap().info_hash);
        assert_eq!(newer.hashes.sha256().map(|hash| hash[20..].to_vec()), Some(newer.info_hash[..12].to_vec()));
        assert_eq!(newer.hashes.sha1(), None);
        let both = Magnet::parse(&format!("magnet:?xt=urn:btmh:1220{whole}&xt=urn:btih:{}", "ab".repeat(20))).unwrap();
        assert_eq!((both.info_hash, both.hashes.sha1(), both.hashes.is_hybrid()), ([0xab; 20], Some([0xab; 20]), true));
    }
}
