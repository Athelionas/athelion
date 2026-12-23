//! What a torrent is known by.

/// The 20 bytes a torrent is known by to trackers, the DHT and peers: the
/// SHA-1 of its `info` dictionary or, for BitTorrent v2, the first 20
/// bytes of the SHA-256 of it.
pub type InfoHash = [u8; 20];

/// Every hash of a torrent's `info` dictionary that is known: the SHA-1
/// of the first version of the format, the SHA-256 of BitTorrent v2, or
/// both for a torrent that is written both ways. At least one is there.
///
/// A torrent with both is two swarms, one under each hash, of the same
/// data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InfoHashes {
    sha1: Option<[u8; 20]>,
    sha256: Option<[u8; 32]>,
}

impl InfoHashes {
    /// Of a torrent of the first version of the format.
    pub fn v1(sha1: [u8; 20]) -> Self {
        InfoHashes { sha1: Some(sha1), sha256: None }
    }

    /// Of a BitTorrent v2 torrent.
    pub fn v2(sha256: [u8; 32]) -> Self {
        InfoHashes { sha1: None, sha256: Some(sha256) }
    }

    /// Of a torrent written both ways.
    pub fn hybrid(sha1: [u8; 20], sha256: [u8; 32]) -> Self {
        InfoHashes { sha1: Some(sha1), sha256: Some(sha256) }
    }

    /// The SHA-1 info-hash, if the torrent has one.
    pub fn sha1(&self) -> Option<[u8; 20]> {
        self.sha1
    }

    /// The whole SHA-256 info-hash, if the torrent has one.
    pub fn sha256(&self) -> Option<[u8; 32]> {
        self.sha256
    }

    /// What the BitTorrent v2 swarm knows the torrent by: the first 20
    /// bytes of the SHA-256 info-hash.
    pub fn truncated(&self) -> Option<InfoHash> {
        self.sha256.map(|whole| whole[..20].try_into().expect("20 bytes"))
    }

    /// Whether both hashes are known.
    pub fn is_hybrid(&self) -> bool {
        self.sha1.is_some() && self.sha256.is_some()
    }

    /// The one a torrent is known by first: the SHA-1 where there is one,
    /// which more clients speak.
    pub fn primary(&self) -> InfoHash {
        self.sha1.or(self.truncated()).expect("one hash at least")
    }

    /// What each swarm of the torrent knows it by, the primary first.
    pub fn swarms(&self) -> impl Iterator<Item = InfoHash> {
        self.sha1.into_iter().chain(self.truncated())
    }

    /// Whether a swarm of the torrent knows it by `hash`.
    pub fn contains(&self, hash: &InfoHash) -> bool {
        self.swarms().any(|known| known == *hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_swarms_of_each_kind() {
        let (older, newer) = ([1u8; 20], [2u8; 32]);
        let cut = [2u8; 20];
        assert_eq!(InfoHashes::v1(older).swarms().collect::<Vec<_>>(), [older]);
        assert_eq!(InfoHashes::v2(newer).swarms().collect::<Vec<_>>(), [cut]);
        let both = InfoHashes::hybrid(older, newer);
        assert_eq!(both.swarms().collect::<Vec<_>>(), [older, cut]);
        assert_eq!((both.primary(), InfoHashes::v2(newer).primary()), (older, cut));
        assert!(both.is_hybrid() && both.contains(&cut) && both.contains(&older) && !both.contains(&[3; 20]));
        assert!(!InfoHashes::v1(older).is_hybrid() && InfoHashes::v1(older).truncated().is_none());
    }
}
