//! Piece bitfield in the wire format of BEP 3 (most significant bit first).

/// A fixed number of bits, one per piece, stored as they are sent in a `bitfield` message. Spare bits of the last
/// byte are always zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitfield {
    bytes: Vec<u8>,
    len: u32,
}

impl Bitfield {
    /// A bitfield of `len` bits, none of them set.
    pub fn new(len: u32) -> Self {
        Bitfield { bytes: vec![0; len.div_ceil(8) as usize], len }
    }

    /// Parses a bitfield received from a peer. Returns `None` if the length
    /// does not match or any spare bit is set.
    pub fn from_bytes(bytes: &[u8], len: u32) -> Option<Self> {
        if bytes.len() != len.div_ceil(8) as usize {
            return None;
        }
        if !len.is_multiple_of(8) && bytes[bytes.len() - 1] & (0xff >> (len % 8)) != 0 {
            return None;
        }
        Some(Bitfield { bytes: bytes.to_vec(), len })
    }

    /// The bytes in wire format: `len` bits rounded up to whole bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The number of bits (pieces), not of bytes.
    pub fn len(&self) -> u32 {
        self.len
    }

    /// True if the bitfield has no bits at all, not if none of them is set.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether the bit is set. An `index` out of range is not set.
    pub fn get(&self, index: u32) -> bool {
        index < self.len && self.bytes[(index / 8) as usize] & (0x80 >> (index % 8)) != 0
    }

    /// Sets a bit. Panics if `index` is out of range.
    pub fn set(&mut self, index: u32) {
        assert!(index < self.len, "bit {index} out of range");
        self.bytes[(index / 8) as usize] |= 0x80 >> (index % 8);
    }

    /// The number of bits set.
    pub fn count_ones(&self) -> u32 {
        self.bytes.iter().map(|b| b.count_ones()).sum()
    }

    /// True if every bit is set.
    pub fn is_full(&self) -> bool {
        self.count_ones() == self.len
    }

    /// The indices of the bits set, in ascending order.
    pub fn ones(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.len).filter(|&i| self.get(i))
    }

    /// True if this bitfield has at least one bit that `other` lacks. A
    /// bit beyond the length of `other` is one that it lacks.
    pub fn has_any_missing_from(&self, other: &Bitfield) -> bool {
        self.bytes.iter().enumerate().any(|(at, a)| a & !other.bytes.get(at).copied().unwrap_or(0) != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_and_reads_bits_msb_first() {
        let mut bits = Bitfield::new(10);
        bits.set(0);
        bits.set(9);
        assert_eq!(bits.as_bytes(), [0b1000_0000, 0b0100_0000]);
        assert!(bits.get(0) && bits.get(9) && !bits.get(1) && !bits.get(10));
        assert_eq!(bits.count_ones(), 2);
        assert_eq!(bits.ones().collect::<Vec<_>>(), [0, 9]);
    }

    #[test]
    fn validates_peer_bitfields() {
        assert!(Bitfield::from_bytes(&[0xff, 0xc0], 10).is_some());
        assert!(Bitfield::from_bytes(&[0xff, 0xe0], 10).is_none(), "spare bit set");
        assert!(Bitfield::from_bytes(&[0xff], 10).is_none(), "too short");
        assert!(Bitfield::from_bytes(&[0xff, 0, 0], 10).is_none(), "too long");
        assert!(Bitfield::from_bytes(&[0xff], 8).unwrap().is_full());
    }

    #[test]
    fn detects_interesting_peers() {
        let mut ours = Bitfield::new(8);
        let mut theirs = Bitfield::new(8);
        theirs.set(3);
        assert!(theirs.has_any_missing_from(&ours));
        ours.set(3);
        assert!(!theirs.has_any_missing_from(&ours));
        // Of different lengths: what the shorter one cannot hold, it lacks.
        let (mut long, short) = (Bitfield::new(20), Bitfield::new(4));
        assert!(!long.has_any_missing_from(&short) && !short.has_any_missing_from(&long));
        long.set(17);
        assert!(long.has_any_missing_from(&short) && !short.has_any_missing_from(&long));
    }
}
