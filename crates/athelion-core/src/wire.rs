//! Peer wire protocol: handshake and message framing (BEP 3).

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Size of a requested block. Every mainstream client uses 16 KiB and many
/// reject anything larger.
pub const BLOCK_SIZE: u32 = 16 * 1024;

/// The length of a handshake in bytes.
pub const HANDSHAKE_LEN: usize = 68;
/// Reserved bits we set: the extension protocol (BEP 10).
pub(crate) const RESERVED: [u8; 8] = [0, 0, 0, 0, 0, 0x10, 0, 0x04];
/// The reserved bytes of a peer that speaks the extension protocol
/// without the fast extension, as some do that only want metadata.
const RESERVED_METADATA: [u8; 8] = [0, 0, 0, 0, 0, 0x10, 0, 0];
const PROTOCOL: &[u8; 19] = b"BitTorrent protocol";

/// Why reading or writing the peer protocol failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Reading from or writing to the connection failed.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    /// The first bytes are not those of the BitTorrent protocol.
    #[error("not a BitTorrent handshake")]
    BadHandshake,
    /// A message is announced with a body of this many bytes, more than the reader accepts.
    #[error("message of {0} bytes exceeds the limit")]
    TooLarge(usize),
    /// The body of the message with this id does not have the form the id calls for.
    #[error("malformed message with id {0}")]
    Malformed(u8),
}

/// Why a connection to a peer ended, as the rest of the crate sees it.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PeerError {
    #[error("{0}")]
    Wire(#[from] Error),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    /// The peer did not connect or answer in time.
    #[error("peer timed out")]
    Timeout,
    /// The peer's handshake names a torrent other than the one expected.
    #[error("peer serves a different torrent")]
    InfoHashMismatch,
    /// The peer's id is our own: the connection leads back to this client.
    #[error("connected to ourselves")]
    SelfConnection,
    /// The peer cannot or will not provide the metadata of the torrent (BEP 9), or the hashes that go with it.
    #[error("peer cannot provide the torrent's metadata")]
    NoMetadata,
}

/// The handshake that opens a peer connection in both directions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handshake {
    /// The reserved bytes, whose bits announce extensions.
    pub reserved: [u8; 8],
    /// The info-hash of the torrent the connection is for.
    pub info_hash: [u8; 20],
    /// The sender's peer id.
    pub peer_id: [u8; 20],
}

impl Handshake {
    /// The handshake this crate sends: with the extension protocol
    /// (BEP 10) and the fast extension (BEP 6) announced.
    pub fn new(info_hash: [u8; 20], peer_id: [u8; 20]) -> Self {
        Handshake { reserved: RESERVED, info_hash, peer_id }
    }

    /// The handshake of a peer that speaks the extension protocol
    /// without the fast extension, as some do that only want metadata.
    pub fn without_fast(info_hash: [u8; 20], peer_id: [u8; 20]) -> Self {
        Handshake { reserved: RESERVED_METADATA, info_hash, peer_id }
    }

    /// Whether the peer speaks the extension protocol (BEP 10).
    pub fn supports_extensions(&self) -> bool {
        self.reserved[5] & 0x10 != 0
    }

    /// Whether the peer speaks the fast extension (BEP 6).
    pub fn supports_fast(&self) -> bool {
        self.reserved[7] & 0x04 != 0
    }

    /// The handshake as it is sent.
    pub fn to_bytes(&self) -> [u8; HANDSHAKE_LEN] {
        let mut out = [0u8; HANDSHAKE_LEN];
        out[0] = PROTOCOL.len() as u8;
        out[1..20].copy_from_slice(PROTOCOL);
        out[20..28].copy_from_slice(&self.reserved);
        out[28..48].copy_from_slice(&self.info_hash);
        out[48..68].copy_from_slice(&self.peer_id);
        out
    }

    /// Parses a handshake. Only the protocol name is checked; the info-hash and peer id are for the caller to judge.
    pub fn from_bytes(bytes: &[u8; HANDSHAKE_LEN]) -> Result<Self, Error> {
        if bytes[0] as usize != PROTOCOL.len() || &bytes[1..20] != PROTOCOL {
            return Err(Error::BadHandshake);
        }
        Ok(Handshake {
            reserved: bytes[20..28].try_into().expect("8 bytes"),
            info_hash: bytes[28..48].try_into().expect("20 bytes"),
            peer_id: bytes[48..68].try_into().expect("20 bytes"),
        })
    }
}

/// A block of a piece, as addressed by `request` and `cancel` messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Block {
    /// The index of the piece.
    pub index: u32,
    /// The offset of the block within the piece, in bytes.
    pub begin: u32,
    /// The length of the block in bytes.
    pub length: u32,
}

/// A message of the peer wire protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Message {
    /// An empty message that only keeps the connection open.
    KeepAlive,
    /// The sender will not serve requests until it unchokes.
    Choke,
    /// The sender will serve requests.
    Unchoke,
    /// The sender wants pieces the receiver has.
    Interested,
    /// The sender wants nothing the receiver has.
    NotInterested,
    /// The sender now has the piece with this index.
    Have(u32),
    /// The pieces the sender has, most significant bit first; see [`crate::bitfield::Bitfield`].
    Bitfield(Vec<u8>),
    /// A request for a block.
    Request(Block),
    /// A block of data, sent in answer to a request.
    Piece {
        /// The index of the piece.
        index: u32,
        /// The offset of the block within the piece, in bytes.
        begin: u32,
        /// The block itself.
        data: Vec<u8>,
    },
    /// Withdraws an earlier request for a block.
    Cancel(Block),
    /// Fast extension: a piece the peer would like us to fetch.
    Suggest(u32),
    /// Fast extension: the peer has every piece.
    HaveAll,
    /// Fast extension: the peer has no piece.
    HaveNone,
    /// Fast extension: a request that will not be served.
    Reject(Block),
    /// Fast extension: a piece that may be requested while choked.
    AllowedFast(u32),
    /// An extension protocol message (BEP 10). Id 0 is the handshake.
    Extended {
        /// The extended message id; which extension it stands for is agreed in the extension handshake.
        id: u8,
        /// The body, bencoded for most extensions.
        payload: Vec<u8>,
    },
    /// BitTorrent v2: a request for hashes of a file's tree. The 48 bytes
    /// name the file, the layer and the range.
    HashRequest(Vec<u8>),
    /// BitTorrent v2: the request named, followed by the hashes asked for.
    Hashes(Vec<u8>),
    /// BitTorrent v2: the request named will not be served.
    HashReject(Vec<u8>),
    /// A message type this implementation does not handle; it is skipped.
    Unknown(u8),
}

impl Message {
    /// Appends the framed message (length prefix included) to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut frame = |id: u8, parts: &[&[u8]]| {
            let len: usize = 1 + parts.iter().map(|p| p.len()).sum::<usize>();
            out.extend_from_slice(&(len as u32).to_be_bytes());
            out.push(id);
            parts.iter().for_each(|p| out.extend_from_slice(p));
        };
        let block = |b: &Block| [b.index.to_be_bytes(), b.begin.to_be_bytes(), b.length.to_be_bytes()].concat();
        match self {
            Message::KeepAlive => out.extend_from_slice(&[0; 4]),
            Message::Choke => frame(0, &[]),
            Message::Unchoke => frame(1, &[]),
            Message::Interested => frame(2, &[]),
            Message::NotInterested => frame(3, &[]),
            Message::Have(index) => frame(4, &[&index.to_be_bytes()]),
            Message::Bitfield(bits) => frame(5, &[bits]),
            Message::Request(b) => frame(6, &[&block(b)]),
            Message::Piece { index, begin, data } => frame(7, &[&index.to_be_bytes(), &begin.to_be_bytes(), data]),
            Message::Cancel(b) => frame(8, &[&block(b)]),
            Message::Suggest(index) => frame(13, &[&index.to_be_bytes()]),
            Message::HaveAll => frame(14, &[]),
            Message::HaveNone => frame(15, &[]),
            Message::Reject(b) => frame(16, &[&block(b)]),
            Message::AllowedFast(index) => frame(17, &[&index.to_be_bytes()]),
            Message::Extended { id, payload } => frame(20, &[&[*id], payload]),
            Message::HashRequest(request) => frame(21, &[request]),
            Message::Hashes(answer) => frame(22, &[answer]),
            Message::HashReject(request) => frame(23, &[request]),
            Message::Unknown(id) => frame(*id, &[]),
        }
    }

    /// Decodes a message body (everything after the length prefix).
    pub fn decode(body: &[u8]) -> Result<Self, Error> {
        let Some((&id, payload)) = body.split_first() else {
            return Ok(Message::KeepAlive);
        };
        let malformed = Error::Malformed(id);
        let u32_at = |i: usize| u32::from_be_bytes(payload[i..i + 4].try_into().expect("4 bytes"));
        let block = || Block { index: u32_at(0), begin: u32_at(4), length: u32_at(8) };
        Ok(match (id, payload.len()) {
            (0, 0) => Message::Choke,
            (1, 0) => Message::Unchoke,
            (2, 0) => Message::Interested,
            (3, 0) => Message::NotInterested,
            (4, 4) => Message::Have(u32_at(0)),
            (5, _) => Message::Bitfield(payload.to_vec()),
            (6, 12) => Message::Request(block()),
            (7, 8..) => Message::Piece { index: u32_at(0), begin: u32_at(4), data: payload[8..].to_vec() },
            (8, 12) => Message::Cancel(block()),
            (13, 4) => Message::Suggest(u32_at(0)),
            (14, 0) => Message::HaveAll,
            (15, 0) => Message::HaveNone,
            (16, 12) => Message::Reject(block()),
            (17, 4) => Message::AllowedFast(u32_at(0)),
            (20, 1..) => Message::Extended { id: payload[0], payload: payload[1..].to_vec() },
            (21, 48) => Message::HashRequest(payload.to_vec()),
            (22, 48..) if (payload.len() - 48) % 32 == 0 => Message::Hashes(payload.to_vec()),
            (23, 48) => Message::HashReject(payload.to_vec()),
            (0..=8 | 13..=17 | 20, _) => return Err(malformed),
            _ => Message::Unknown(id),
        })
    }
}

/// Reads one message, refusing bodies longer than `max_len` bytes.
pub async fn read_message<R: AsyncRead + Unpin>(reader: &mut R, max_len: usize) -> Result<Message, Error> {
    let len = reader.read_u32().await? as usize;
    if len > max_len {
        return Err(Error::TooLarge(len));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    Message::decode(&body)
}

/// Writes one message without flushing.
pub async fn write_message<W: AsyncWrite + Unpin>(writer: &mut W, message: &Message) -> io::Result<()> {
    let mut frame = Vec::new();
    message.encode(&mut frame);
    writer.write_all(&frame).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_round_trips() {
        let hs = Handshake { reserved: [0; 8], info_hash: [7; 20], peer_id: [9; 20] };
        let bytes = hs.to_bytes();
        assert_eq!(&bytes[..20], b"\x13BitTorrent protocol");
        assert_eq!(Handshake::from_bytes(&bytes).unwrap(), hs);

        let mut bad = bytes;
        bad[1] = b'b';
        assert!(matches!(Handshake::from_bytes(&bad), Err(Error::BadHandshake)));
    }

    #[test]
    fn messages_round_trip() {
        let block = Block { index: 1, begin: 16384, length: 16384 };
        let messages = [
            Message::KeepAlive,
            Message::Choke,
            Message::Unchoke,
            Message::Interested,
            Message::NotInterested,
            Message::Have(42),
            Message::Bitfield(vec![0xf0, 0x01]),
            Message::Request(block),
            Message::Piece { index: 3, begin: 0, data: vec![1, 2, 3] },
            Message::Cancel(block),
            Message::Suggest(7),
            Message::HaveAll,
            Message::HaveNone,
            Message::Reject(block),
            Message::AllowedFast(9),
            Message::Extended { id: 3, payload: b"d1:ai1ee".to_vec() },
        ];
        for message in messages {
            let mut frame = Vec::new();
            message.encode(&mut frame);
            let len = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
            assert_eq!(len, frame.len() - 4);
            assert_eq!(Message::decode(&frame[4..]).unwrap(), message);
        }
    }

    #[test]
    fn encodes_the_documented_layout() {
        let mut frame = Vec::new();
        Message::Request(Block { index: 1, begin: 2, length: 3 }).encode(&mut frame);
        assert_eq!(frame, [0, 0, 0, 13, 6, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3]);
    }

    #[test]
    fn rejects_malformed_and_skips_unknown() {
        assert!(matches!(Message::decode(&[4, 0, 0]), Err(Error::Malformed(4))));
        assert!(matches!(Message::decode(&[0, 1]), Err(Error::Malformed(0))));
        assert!(matches!(Message::decode(&[7, 0, 0, 0]), Err(Error::Malformed(7))));
        assert!(matches!(Message::decode(&[20]), Err(Error::Malformed(20))));
        assert_eq!(Message::decode(&[21, 1, 2, 3]).unwrap(), Message::Unknown(21));
    }

    #[tokio::test]
    async fn read_enforces_the_size_limit() {
        let mut frame = Vec::new();
        Message::Bitfield(vec![0; 100]).encode(&mut frame);
        assert!(matches!(read_message(&mut &frame[..], 50).await, Err(Error::TooLarge(101))));
        assert!(read_message(&mut &frame[..], 101).await.is_ok());
    }
}
