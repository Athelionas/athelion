//! Resume data: which pieces are verified and, when it was taken at a
//! quiet moment, what the files looked like, so that a later start can
//! tell whether they were changed in between.

use crate::bitfield::Bitfield;

/// A file's length and modification time (seconds and nanoseconds since
/// the Unix epoch).
pub(crate) type Stamp = (u64, i64, u32);

const MAGIC: &[u8; 4] = b"ATR1";
const STAMP_LEN: usize = 20;

/// The verified pieces, followed by the stamps of the stored files if
/// they are known to match those pieces.
pub(crate) fn encode(have: &Bitfield, stamps: Option<&[Stamp]>) -> Vec<u8> {
    let mut bytes = have.as_bytes().to_vec();
    if let Some(stamps) = stamps {
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&(stamps.len() as u32).to_be_bytes());
        for (length, seconds, nanos) in stamps {
            bytes.extend_from_slice(&length.to_be_bytes());
            bytes.extend_from_slice(&seconds.to_be_bytes());
            bytes.extend_from_slice(&nanos.to_be_bytes());
        }
    }
    bytes
}

/// Reads resume data for a torrent of `pieces` pieces. Data without
/// stamps, as written while a torrent is being changed or by earlier
/// versions, is accepted too.
pub(crate) fn decode(resume: &[u8], pieces: u32) -> Option<(Bitfield, Option<Vec<Stamp>>)> {
    let (have, rest) = resume.split_at_checked(pieces.div_ceil(8) as usize)?;
    let have = Bitfield::from_bytes(have, pieces)?;
    if rest.is_empty() {
        return Some((have, None));
    }
    let rest = rest.strip_prefix(MAGIC)?;
    let (count, rest) = rest.split_first_chunk::<4>()?;
    if rest.len() != (u32::from_be_bytes(*count) as usize).checked_mul(STAMP_LEN)? {
        return None;
    }
    let stamp = |chunk: &[u8]| {
        let length = u64::from_be_bytes(chunk[..8].try_into().expect("eight bytes"));
        let seconds = i64::from_be_bytes(chunk[8..16].try_into().expect("eight bytes"));
        let nanos = u32::from_be_bytes(chunk[16..].try_into().expect("four bytes"));
        (length, seconds, nanos)
    };
    Some((have, Some(rest.chunks_exact(STAMP_LEN).map(stamp).collect())))
}

/// The verified pieces alone.
pub fn pieces(resume: &[u8], pieces: u32) -> Option<Bitfield> {
    decode(resume, pieces).map(|(have, _)| have)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_with_and_without_stamps() {
        let mut have = Bitfield::new(10);
        have.set(3);
        have.set(9);
        let plain = encode(&have, None);
        assert_eq!(plain, have.as_bytes());
        assert_eq!(decode(&plain, 10), Some((have.clone(), None)));

        let stamps = vec![(5, 1_700_000_000, 123), (0, -1, 0)];
        let stamped = encode(&have, Some(&stamps));
        assert_eq!(decode(&stamped, 10), Some((have.clone(), Some(stamps))));
        assert_eq!(pieces(&stamped, 10), Some(have.clone()));
        assert_eq!(decode(&encode(&have, Some(&[])), 10), Some((have, Some(Vec::new()))));

        // Wrong piece counts and damaged trailers are refused as a whole.
        assert_eq!(decode(&stamped, 20), None);
        assert_eq!(decode(&stamped[..stamped.len() - 1], 10), None);
        assert_eq!(decode(&[plain.as_slice(), b"XXXX\0\0\0\0"].concat(), 10), None);
        assert_eq!(decode(&[plain.as_slice(), b"ATR1\xff\xff\xff\xff"].concat(), 10), None);
        assert_eq!(decode(&[], 10), None);
    }
}
