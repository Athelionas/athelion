//! Message Stream Encryption, the obfuscation layer most BitTorrent clients
//! speak: a Diffie-Hellman exchange followed by RC4.
//!
//! It hides the protocol from casual inspection and nothing more. The key
//! exchange is unauthenticated, so an active attacker can sit in the
//! middle, and neither RC4 nor a 768-bit group meets current standards.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use num_bigint::BigUint;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::time::timeout;

use crate::utp::{self, Utp};
use crate::wire::HANDSHAKE_LEN;

/// How peer connections are protected against inspection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Encryption {
    /// Encrypted connections are accepted, but outgoing ones are plain,
    /// and a peer that offers both gets the handshake obfuscated and
    /// the stream after it plain. This costs the least processor time.
    Allow,
    /// Outgoing connections are tried encrypted first, then plain.
    #[default]
    Prefer,
    /// Only encrypted connections, in both directions.
    Require,
    /// As `Prefer`, but only the handshake is obfuscated where the peer
    /// agrees to it: both methods are offered, and of a peer's offer of
    /// both the plain stream is taken. What is transferred can then be
    /// read on the way, and costs no cipher; which torrent it belongs to
    /// stays hidden in the handshake. A peer that insists on the cipher
    /// gets it.
    Handshake,
}

const PRIME: &[u8; KEY_LEN] = b"\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xC9\x0F\xDA\xA2\x21\x68\xC2\x34\xC4\xC6\x62\x8B\x80\xDC\x1C\xD1\
\x29\x02\x4E\x08\x8A\x67\xCC\x74\x02\x0B\xBE\xA6\x3B\x13\x9B\x22\x51\x4A\x08\x79\x8E\x34\x04\xDD\
\xEF\x95\x19\xB3\xCD\x3A\x43\x1B\x30\x2B\x0A\x6D\xF2\x5F\x14\x37\x4F\xE1\x35\x6D\x6D\x51\xC2\x45\
\xE4\x85\xB5\x76\x62\x5E\x7E\xC6\xF4\x4C\x42\xE9\xA6\x3A\x36\x21\x00\x00\x00\x00\x00\x09\x05\x63";
const KEY_LEN: usize = 96;
const MAX_PAD: usize = 512;
const PLAINTEXT: u32 = 1;
const RC4: u32 = 2;
/// The start of an unencrypted connection.
const PLAIN_PREFIX: &[u8; 20] = b"\x13BitTorrent protocol";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest piece of a write that is encrypted in one go.
const MAX_CHUNK: usize = 32 * 1024;
/// How long one transport is tried alone before the other is tried beside it.
const UTP_DELAY: Duration = Duration::from_secs(2);

/// What carries a peer connection.
pub(crate) enum Transport {
    Tcp(TcpStream),
    Utp(utp::Stream),
    /// A WebRTC data channel, whose task is at the other end of this.
    #[cfg_attr(not(feature = "webrtc"), allow(dead_code))]
    Channel(DuplexStream),
}

impl From<TcpStream> for Transport {
    fn from(stream: TcpStream) -> Self {
        Transport::Tcp(stream)
    }
}

impl AsyncRead for Transport {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Transport::Tcp(stream) => Pin::new(stream).poll_read(cx, buf),
            Transport::Utp(stream) => Pin::new(stream).poll_read(cx, buf),
            Transport::Channel(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Transport {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Transport::Tcp(stream) => Pin::new(stream).poll_write(cx, buf),
            Transport::Utp(stream) => Pin::new(stream).poll_write(cx, buf),
            Transport::Channel(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Transport::Tcp(stream) => Pin::new(stream).poll_flush(cx),
            Transport::Utp(stream) => Pin::new(stream).poll_flush(cx),
            Transport::Channel(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Transport::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
            Transport::Utp(stream) => Pin::new(stream).poll_shutdown(cx),
            Transport::Channel(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

enum ReadSide {
    Tcp(OwnedReadHalf),
    Utp(ReadHalf<utp::Stream>),
    Channel(ReadHalf<DuplexStream>),
}

impl AsyncRead for ReadSide {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            ReadSide::Tcp(half) => Pin::new(half).poll_read(cx, buf),
            ReadSide::Utp(half) => Pin::new(half).poll_read(cx, buf),
            ReadSide::Channel(half) => Pin::new(half).poll_read(cx, buf),
        }
    }
}

enum WriteSide {
    Tcp(OwnedWriteHalf),
    Utp(WriteHalf<utp::Stream>),
    Channel(WriteHalf<DuplexStream>),
}

impl AsyncWrite for WriteSide {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            WriteSide::Tcp(half) => Pin::new(half).poll_write(cx, buf),
            WriteSide::Utp(half) => Pin::new(half).poll_write(cx, buf),
            WriteSide::Channel(half) => Pin::new(half).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            WriteSide::Tcp(half) => Pin::new(half).poll_flush(cx),
            WriteSide::Utp(half) => Pin::new(half).poll_flush(cx),
            WriteSide::Channel(half) => Pin::new(half).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            WriteSide::Tcp(half) => Pin::new(half).poll_shutdown(cx),
            WriteSide::Utp(half) => Pin::new(half).poll_shutdown(cx),
            WriteSide::Channel(half) => Pin::new(half).poll_shutdown(cx),
        }
    }
}

/// A peer connection, encrypted or not.
pub(crate) struct Link {
    pub reader: Reader,
    pub writer: Writer,
    pub encrypted: bool,
    /// Carried by uTP rather than TCP.
    pub utp: bool,
    /// Carried by a WebRTC data channel.
    pub webrtc: bool,
}

impl Link {
    fn new(stream: Transport, prefix: Vec<u8>, ciphers: Option<(Rc4, Rc4)>) -> Self {
        let (reader, writer, utp, webrtc) = match stream {
            Transport::Tcp(stream) => {
                let (reader, writer) = stream.into_split();
                (ReadSide::Tcp(reader), WriteSide::Tcp(writer), false, false)
            }
            Transport::Utp(stream) => {
                let (reader, writer) = tokio::io::split(stream);
                (ReadSide::Utp(reader), WriteSide::Utp(writer), true, false)
            }
            Transport::Channel(stream) => {
                let (reader, writer) = tokio::io::split(stream);
                (ReadSide::Channel(reader), WriteSide::Channel(writer), false, true)
            }
        };
        let encrypted = ciphers.is_some();
        let (decrypt, encrypt) = ciphers.unzip();
        Link {
            reader: Reader { inner: reader, prefix, taken: 0, cipher: decrypt },
            writer: Writer { inner: writer, cipher: encrypt, scratch: Vec::new(), sent: 0 },
            encrypted,
            utp,
            webrtc,
        }
    }

    /// A connection that is used as it is: a WebRTC data channel is
    /// encrypted below and takes no obfuscation.
    #[cfg_attr(not(feature = "webrtc"), allow(dead_code))]
    pub(crate) fn plain(stream: Transport) -> Self {
        Link::new(stream, Vec::new(), None)
    }
}

/// Opens a connection over TCP, or over uTP if that is offered. One of
/// the two is tried first, TCP unless the session says otherwise, and the
/// other where the first fails or takes its time.
async fn open(addr: SocketAddr, utp: Option<&Arc<Utp>>, only_utp: bool) -> io::Result<Transport> {
    if only_utp {
        let utp = utp.ok_or(io::ErrorKind::Unsupported)?;
        return Ok(Transport::Utp(utp.connect(addr).await?));
    }
    let over_tcp = async {
        let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await.map_err(|_| io::ErrorKind::TimedOut)??;
        Ok::<_, io::Error>(Transport::Tcp(stream))
    };
    let Some(utp) = utp else { return over_tcp.await };
    let over_utp = async { Ok::<_, io::Error>(Transport::Utp(utp.connect(addr).await?)) };
    match utp.first.load(std::sync::atomic::Ordering::Relaxed) {
        false => staggered(over_tcp, over_utp).await,
        true => staggered(over_utp, over_tcp).await,
    }
}

async fn staggered(first: impl Future<Output = io::Result<Transport>>, second: impl Future<Output = io::Result<Transport>>) -> io::Result<Transport> {
    tokio::pin!(first);
    match timeout(UTP_DELAY, &mut first).await {
        Ok(Ok(stream)) => return Ok(stream),
        Ok(Err(_)) => return second.await,
        Err(_) => {}
    }
    tokio::pin!(second);
    tokio::select! {
        outcome = &mut first => match outcome {
            Ok(stream) => Ok(stream),
            Err(_) => second.await,
        },
        outcome = &mut second => match outcome {
            Ok(stream) => Ok(stream),
            Err(_) => first.await,
        },
    }
}

/// Connects to a peer according to `mode`, over uTP as well if given,
/// or over uTP alone: a way through a router that a rendezvous opened
/// is of no use to TCP.
pub(crate) async fn connect(addr: SocketAddr, info_hash: &[u8; 20], mode: Encryption, utp: Option<&Arc<Utp>>, only_utp: bool) -> io::Result<Link> {
    let open = || open(addr, utp, only_utp);
    if mode == Encryption::Allow {
        return Ok(Link::new(open().await?, Vec::new(), None));
    }
    let stream = open().await?;
    let over_tcp = matches!(stream, Transport::Tcp(_));
    match timeout(HANDSHAKE_TIMEOUT, initiate(stream, info_hash, mode)).await {
        Ok(Ok(link)) => Ok(link),
        // A peer without encryption drops the connection; try again in the clear.
        Ok(Err(_)) | Err(_) if matches!(mode, Encryption::Prefer | Encryption::Handshake) => Ok(Link::new(open().await?, Vec::new(), None)),
        // So does a peer that takes TCP connections only to close them
        // and speaks uTP alone. In the clear the caller finds that out;
        // where encryption is insisted on, it is found out here.
        Ok(Err(_)) | Err(_) if over_tcp && utp.is_some() => {
            let stream = self::open(addr, utp, true).await?;
            timeout(HANDSHAKE_TIMEOUT, initiate(stream, info_hash, mode)).await.map_err(|_| io::ErrorKind::TimedOut)?
        }
        Ok(Err(error)) => Err(error),
        Err(_) => Err(io::ErrorKind::TimedOut.into()),
    }
}

/// Takes over an accepted connection. Returns the link and, if it is
/// encrypted, the info-hash it was set up for. `torrents` lists the
/// info-hashes this session serves.
pub(crate) async fn accept(stream: impl Into<Transport>, mode: Encryption, torrents: impl FnOnce() -> Vec<[u8; 20]>) -> io::Result<(Link, Option<[u8; 20]>)> {
    let mut stream = stream.into();
    // Long enough to tell the two kinds apart, and no longer than either.
    let mut start = [0u8; HANDSHAKE_LEN];
    stream.read_exact(&mut start).await?;
    if start.starts_with(PLAIN_PREFIX) {
        return match mode {
            Encryption::Require => Err(refused("unencrypted connections are not accepted")),
            _ => Ok((Link::new(stream, start.to_vec(), None), None)),
        };
    }
    let mut theirs = [0u8; KEY_LEN];
    theirs[..HANDSHAKE_LEN].copy_from_slice(&start);
    stream.read_exact(&mut theirs[HANDSHAKE_LEN..]).await?;
    let (link, info_hash) = respond(stream, &theirs, mode, torrents).await?;
    Ok((link, Some(info_hash)))
}

fn refused(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

struct KeyPair {
    secret: BigUint,
    public: [u8; KEY_LEN],
}

impl KeyPair {
    fn generate() -> Self {
        let secret = BigUint::from_bytes_be(&rand::random::<[u8; 20]>());
        let public = to_bytes(&BigUint::from(2u8).modpow(&secret, &BigUint::from_bytes_be(PRIME)));
        KeyPair { secret, public }
    }

    /// The shared secret, unless the peer's key is one of the values that
    /// would make it predictable.
    fn shared(&self, theirs: &[u8; KEY_LEN]) -> io::Result<[u8; KEY_LEN]> {
        let prime = BigUint::from_bytes_be(PRIME);
        let theirs = BigUint::from_bytes_be(theirs);
        if theirs < BigUint::from(2u8) || theirs >= &prime - 1u8 {
            return Err(refused("degenerate key"));
        }
        Ok(to_bytes(&theirs.modpow(&self.secret, &prime)))
    }
}

fn to_bytes(number: &BigUint) -> [u8; KEY_LEN] {
    let bytes = number.to_bytes_be();
    let mut out = [0u8; KEY_LEN];
    out[KEY_LEN - bytes.len()..].copy_from_slice(&bytes);
    out
}

fn hash(parts: &[&[u8]]) -> [u8; 20] {
    let mut sha = Sha1::new();
    parts.iter().for_each(|part| sha.update(part));
    sha.finalize().into()
}

fn padding() -> Vec<u8> {
    (0..rand::random_range(0..=MAX_PAD)).map(|_| rand::random()).collect()
}

/// Reads until the last bytes read equal `pattern`, giving up after
/// `limit` bytes. The bytes are read singly so that nothing after the
/// pattern is consumed.
async fn skip_to(stream: &mut Transport, pattern: &[u8], limit: usize) -> io::Result<()> {
    let mut window = vec![0u8; pattern.len()];
    stream.read_exact(&mut window).await?;
    for _ in 0..=limit - pattern.len() {
        if window == pattern {
            return Ok(());
        }
        window.rotate_left(1);
        *window.last_mut().expect("patterns are not empty") = stream.read_u8().await?;
    }
    Err(refused("no synchronisation point"))
}

async fn read_decrypted(stream: &mut Transport, cipher: &mut Rc4, len: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0u8; len];
    stream.read_exact(&mut bytes).await?;
    cipher.apply(&mut bytes);
    Ok(bytes)
}

/// The initiating side of the handshake.
async fn initiate(mut stream: Transport, info_hash: &[u8; 20], mode: Encryption) -> io::Result<Link> {
    let keys = KeyPair::generate();
    stream.write_all(&[&keys.public[..], &padding()].concat()).await?;
    let mut theirs = [0u8; KEY_LEN];
    stream.read_exact(&mut theirs).await?;
    let secret = keys.shared(&theirs)?;

    let mut encrypt = Rc4::new(&hash(&[b"keyA", &secret, info_hash]));
    let mut decrypt = Rc4::new(&hash(&[b"keyB", &secret, info_hash]));
    let mut message = hash(&[b"req1", &secret]).to_vec();
    let (torrent, proof) = (hash(&[b"req2", info_hash]), hash(&[b"req3", &secret]));
    message.extend(torrent.iter().zip(proof).map(|(a, b)| a ^ b));
    // The verification constant, the methods offered (RC4, and the plain
    // stream too where the handshake alone is to be obfuscated), no
    // padding and no initial payload.
    let offered = if mode == Encryption::Handshake { RC4 | PLAINTEXT } else { RC4 };
    let mut offer = [0u8; 16];
    offer[8..12].copy_from_slice(&offered.to_be_bytes());
    encrypt.apply(&mut offer);
    message.extend(offer);
    stream.write_all(&message).await?;

    // The answer follows the peer's padding and starts with the encrypted
    // verification constant.
    let mut constant = [0u8; 8];
    decrypt.apply(&mut constant);
    skip_to(&mut stream, &constant, MAX_PAD + constant.len()).await?;
    let answer = read_decrypted(&mut stream, &mut decrypt, 6).await?;
    let selected = u32::from_be_bytes(answer[..4].try_into().expect("4 bytes"));
    let pad = usize::from(u16::from_be_bytes([answer[4], answer[5]]));
    // One method, and one of those offered.
    if (selected != RC4 && selected != PLAINTEXT) || selected & offered == 0 || pad > MAX_PAD {
        return Err(refused("the peer selected no method that was offered"));
    }
    read_decrypted(&mut stream, &mut decrypt, pad).await?;
    let ciphers = (selected == RC4).then_some((decrypt, encrypt));
    Ok(Link::new(stream, Vec::new(), ciphers))
}

/// The receiving side of the handshake, after the peer's key was read.
async fn respond(mut stream: Transport, theirs: &[u8; KEY_LEN], mode: Encryption, torrents: impl FnOnce() -> Vec<[u8; 20]>) -> io::Result<(Link, [u8; 20])> {
    let keys = KeyPair::generate();
    let secret = keys.shared(theirs)?;
    stream.write_all(&[&keys.public[..], &padding()].concat()).await?;

    skip_to(&mut stream, &hash(&[b"req1", &secret]), MAX_PAD + 20).await?;
    let mut torrent = [0u8; 20];
    stream.read_exact(&mut torrent).await?;
    let proof = hash(&[b"req3", &secret]);
    torrent.iter_mut().zip(proof).for_each(|(a, b)| *a ^= b);
    let info_hash = torrents().into_iter().find(|info_hash| hash(&[b"req2", info_hash]) == torrent).ok_or_else(|| refused("unknown torrent"))?;

    let mut decrypt = Rc4::new(&hash(&[b"keyA", &secret, &info_hash]));
    let mut encrypt = Rc4::new(&hash(&[b"keyB", &secret, &info_hash]));
    let offer = read_decrypted(&mut stream, &mut decrypt, 14).await?;
    let offered = u32::from_be_bytes(offer[8..12].try_into().expect("4 bytes"));
    let pad = usize::from(u16::from_be_bytes([offer[12], offer[13]]));
    if offer[..8] != [0; 8] || pad > MAX_PAD {
        return Err(refused("bad verification constant"));
    }
    read_decrypted(&mut stream, &mut decrypt, pad).await?;
    let length = read_decrypted(&mut stream, &mut decrypt, 2).await?;
    // Payload sent along with the handshake; it is read again from the link.
    let early = read_decrypted(&mut stream, &mut decrypt, usize::from(u16::from_be_bytes([length[0], length[1]]))).await?;

    let selected = match (offered & RC4 != 0, offered & PLAINTEXT != 0, mode) {
        // Where obfuscation is only put up with, a peer that leaves the
        // choice gets the plain stream after the handshake: the cipher
        // costs more processor time than anything else in a transfer.
        (true, true, Encryption::Allow | Encryption::Handshake) => PLAINTEXT,
        (true, _, _) => RC4,
        (false, true, Encryption::Allow | Encryption::Prefer | Encryption::Handshake) => PLAINTEXT,
        _ => return Err(refused("no acceptable encryption method offered")),
    };
    let mut answer = [0u8; 14];
    answer[8..12].copy_from_slice(&selected.to_be_bytes());
    encrypt.apply(&mut answer);
    stream.write_all(&answer).await?;
    let ciphers = (selected == RC4).then_some((decrypt, encrypt));
    Ok((Link::new(stream, early, ciphers), info_hash))
}

/// The RC4 stream cipher with the first 1024 bytes of output discarded.
#[derive(Clone)]
struct Rc4 {
    state: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    fn new(key: &[u8]) -> Self {
        let mut cipher = Rc4::raw(key);
        cipher.apply(&mut [0u8; 1024]);
        cipher
    }

    fn raw(key: &[u8]) -> Self {
        let mut state: [u8; 256] = std::array::from_fn(|index| index as u8);
        let mut j = 0u8;
        for i in 0..256 {
            j = j.wrapping_add(state[i]).wrapping_add(key[i % key.len()]);
            state.swap(i, usize::from(j));
        }
        Rc4 { state, i: 0, j: 0 }
    }

    /// Every byte of an obfuscated transfer passes here, so the loop is
    /// written for the processor: what it counts stays in registers; the
    /// entry of the next turn is read before this turn's stores, and put
    /// right in the one case where a store changed it, so that a turn
    /// does not wait for the one before it to reach memory; and the key
    /// stream is gathered eight bytes at a time before the data is
    /// touched. (About two fifths less time than the plain loop.)
    fn apply(&mut self, data: &mut [u8]) {
        let (mut i, mut j) = (self.i, self.j);
        let state = &mut self.state;
        let mut next = state[usize::from(i.wrapping_add(1))];
        let mut turn = |state: &mut [u8; 256]| {
            i = i.wrapping_add(1);
            let first = next;
            j = j.wrapping_add(first);
            let second = state[usize::from(j)];
            let after = i.wrapping_add(1);
            let ahead = state[usize::from(after)];
            state[usize::from(i)] = second;
            state[usize::from(j)] = first;
            next = if j == after { first } else { ahead };
            state[usize::from(first.wrapping_add(second))]
        };
        let mut chunks = data.chunks_exact_mut(8);
        for chunk in &mut chunks {
            let mut key = [0u8; 8];
            for out in &mut key {
                *out = turn(state);
            }
            let word = u64::from_ne_bytes((&*chunk).try_into().expect("chunks of eight")) ^ u64::from_ne_bytes(key);
            chunk.copy_from_slice(&word.to_ne_bytes());
        }
        for byte in chunks.into_remainder() {
            *byte ^= turn(state);
        }
        (self.i, self.j) = (i, j);
    }
}

pub(crate) struct Reader {
    inner: ReadSide,
    /// Bytes read during the handshake that belong to the stream.
    prefix: Vec<u8>,
    taken: usize,
    cipher: Option<Rc4>,
}

impl AsyncRead for Reader {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.taken < this.prefix.len() {
            let count = buf.remaining().min(this.prefix.len() - this.taken);
            buf.put_slice(&this.prefix[this.taken..this.taken + count]);
            this.taken += count;
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        let result = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let (Poll::Ready(Ok(())), Some(cipher)) = (&result, &mut this.cipher) {
            cipher.apply(&mut buf.filled_mut()[before..]);
        }
        result
    }
}

pub(crate) struct Writer {
    inner: WriteSide,
    cipher: Option<Rc4>,
    /// The encrypted part being written, and how much of it is out.
    scratch: Vec<u8>,
    sent: usize,
}

impl AsyncWrite for Writer {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let Some(cipher) = &mut this.cipher else {
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        };
        // A part of what is to be written is encrypted once and held
        // until the socket has taken all of it; only then is it reported
        // as written. A caller that is told to wait comes back with the
        // same bytes, as `write_all` and a buffered writer do, and finds
        // them encrypted already.
        if this.scratch.is_empty() {
            this.scratch.extend_from_slice(&buf[..buf.len().min(MAX_CHUNK)]);
            cipher.apply(&mut this.scratch);
            this.sent = 0;
        }
        if this.scratch.len() > buf.len() {
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidInput, "a write was not taken up where it was left")));
        }
        while this.sent < this.scratch.len() {
            match Pin::new(&mut this.inner).poll_write(cx, &this.scratch[this.sent..]) {
                Poll::Ready(Ok(0)) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Poll::Ready(Ok(written)) => this.sent += written,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        }
        let written = this.scratch.len();
        this.scratch.clear();
        Poll::Ready(Ok(written))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    /// The loop is written for speed; the plain one of the textbooks
    /// says what it must give, for pieces of every length and wherever
    /// a stream is cut.
    #[test]
    fn rc4_gives_what_the_plain_loop_gives_however_the_stream_is_cut() {
        fn plain(state: &mut [u8; 256], i: &mut u8, j: &mut u8, data: &mut [u8]) {
            for byte in data {
                *i = i.wrapping_add(1);
                *j = j.wrapping_add(state[usize::from(*i)]);
                state.swap(usize::from(*i), usize::from(*j));
                *byte ^= state[usize::from(state[usize::from(*i)].wrapping_add(state[usize::from(*j)]))];
            }
        }
        for key in [&b"k"[..], b"a key of some length", &[0u8; 20], &[255u8; 16]] {
            let mut cipher = Rc4::raw(key);
            let (mut state, mut i, mut j) = (cipher.state, 0u8, 0u8);
            // Lengths around the eight bytes taken at a time, and long runs,
            // in which every case of the state comes up many times.
            let mut seed = 7u32;
            for length in (0..40).chain([255, 256, 257, 1000, 4093, 16384, 70001]).cycle().take(300) {
                let mut data: Vec<u8> = (0..length)
                    .map(|_| {
                        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                        (seed >> 16) as u8
                    })
                    .collect();
                let mut expected = data.clone();
                cipher.apply(&mut data);
                plain(&mut state, &mut i, &mut j, &mut expected);
                assert!(data == expected, "a piece of {length} bytes");
                assert_eq!((cipher.state, cipher.i, cipher.j), (state, i, j));
            }
        }
    }

    #[test]
    fn rc4_matches_the_published_vectors() {
        let mut data = *b"Plaintext";
        Rc4::raw(b"Key").apply(&mut data);
        assert_eq!(data, [0xBB, 0xF3, 0x16, 0xE8, 0xD9, 0x40, 0xAF, 0x0A, 0xD3]);
        let mut data = *b"Attack at dawn";
        Rc4::raw(b"Secret").apply(&mut data);
        assert_eq!(data, [0x45, 0xA0, 0x1F, 0x64, 0x5F, 0xC3, 0x5B, 0x38, 0x35, 0x52, 0x54, 0x4B, 0x9B, 0xF5]);
    }

    #[test]
    fn both_sides_derive_the_same_secret_and_refuse_weak_keys() {
        let (a, b) = (KeyPair::generate(), KeyPair::generate());
        assert_eq!(a.shared(&b.public).unwrap(), b.shared(&a.public).unwrap());
        let mut one = [0u8; KEY_LEN];
        one[KEY_LEN - 1] = 1;
        let mut minus_one = *PRIME;
        minus_one[KEY_LEN - 1] -= 1;
        for weak in [[0u8; KEY_LEN], one, minus_one, *PRIME] {
            assert!(a.shared(&weak).is_err());
        }
    }

    /// Connects two ends. The connecting side sends `greeting` at once, as
    /// the accepting side waits for the first bytes of the stream.
    async fn pair(connect_mode: Encryption, accept_mode: Encryption, greeting: &[u8]) -> (io::Result<Link>, io::Result<(Link, Option<[u8; 20]>)>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepting = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let outcome = accept(stream, accept_mode, || vec![[1; 20], [7; 20]]).await;
            // In "prefer" mode the initiator may come back unencrypted.
            match (outcome, listener.accept().await) {
                (Err(_), Ok((stream, _))) => accept(stream, accept_mode, Vec::new).await,
                (outcome, _) => outcome,
            }
        });
        let mut connected = connect(addr, &[7; 20], connect_mode, None, false).await;
        if let Ok(link) = &mut connected {
            link.writer.write_all(greeting).await.unwrap();
            // Only relevant when the second connection is not needed.
            let _ = TcpStream::connect(addr).await;
        }
        (connected, accepting.await.unwrap())
    }

    #[tokio::test]
    async fn encrypts_both_directions() {
        let (connected, accepted) = pair(Encryption::Require, Encryption::Require, b"").await;
        let (mut a, (mut b, info_hash)) = (connected.unwrap(), accepted.unwrap());
        assert_eq!(info_hash, Some([7; 20]));
        assert!(a.encrypted && b.encrypted);

        // Larger than one chunk, to cover partial writes.
        let outbound: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let sending = outbound.clone();
        let writer = tokio::spawn(async move {
            a.writer.write_all(&sending).await.unwrap();
            let mut reply = [0u8; 5];
            a.reader.read_exact(&mut reply).await.unwrap();
            reply
        });
        let mut inbound = vec![0u8; outbound.len()];
        b.reader.read_exact(&mut inbound).await.unwrap();
        assert_eq!(inbound, outbound);
        b.writer.write_all(b"reply").await.unwrap();
        assert_eq!(&writer.await.unwrap(), b"reply");
    }

    /// Whether each end of a connection set up in these modes ciphers the stream.
    async fn ciphered(connecting: Encryption, accepting: Encryption) -> (bool, bool) {
        let (connected, accepted) = pair(connecting, accepting, &[]).await;
        let (mut a, (mut b, info_hash)) = (connected.unwrap(), accepted.unwrap());
        assert!(info_hash.is_some(), "the handshake was obfuscated");
        // The stream carries data both ways, whatever was agreed.
        a.writer.write_all(b"\x13BitTorrent protocol, one way").await.unwrap();
        let mut got = [0u8; 29];
        b.reader.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"\x13BitTorrent protocol, one way");
        b.writer.write_all(b"and back").await.unwrap();
        let mut got = [0u8; 8];
        a.reader.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"and back");
        (a.encrypted, b.encrypted)
    }

    #[tokio::test]
    async fn the_handshake_alone_is_obfuscated_where_both_agree() {
        // Asked for by the one connecting: a peer that prefers the cipher keeps it.
        assert_eq!(ciphered(Encryption::Handshake, Encryption::Handshake).await, (false, false));
        assert_eq!(ciphered(Encryption::Handshake, Encryption::Allow).await, (false, false));
        assert_eq!(ciphered(Encryption::Handshake, Encryption::Prefer).await, (true, true));
        assert_eq!(ciphered(Encryption::Handshake, Encryption::Require).await, (true, true));
        // The others offer the cipher alone, and get it.
        assert_eq!(ciphered(Encryption::Prefer, Encryption::Handshake).await, (true, true));
        assert_eq!(ciphered(Encryption::Require, Encryption::Handshake).await, (true, true));
    }

    #[tokio::test]
    async fn plain_connections_follow_the_mode() {
        let mut greeting = [9u8; HANDSHAKE_LEN + 4];
        greeting[..PLAIN_PREFIX.len()].copy_from_slice(PLAIN_PREFIX);
        let (connected, accepted) = pair(Encryption::Allow, Encryption::Prefer, &greeting).await;
        let (a, (mut b, info_hash)) = (connected.unwrap(), accepted.unwrap());
        assert!(!a.encrypted && !b.encrypted && info_hash.is_none());
        // The bytes that identified the connection as plain are not lost.
        let mut start = [0u8; HANDSHAKE_LEN + 4];
        b.reader.read_exact(&mut start).await.unwrap();
        assert_eq!(start, greeting);

        let (_, accepted) = pair(Encryption::Allow, Encryption::Require, &greeting).await;
        assert!(accepted.is_err(), "plain connections are refused when encryption is required");
    }

    #[tokio::test]
    async fn refuses_unknown_torrents() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepting = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            accept(stream, Encryption::Prefer, || vec![[1; 20]]).await.map(|_| ())
        });
        assert!(connect(addr, &[7; 20], Encryption::Require, None, false).await.is_err());
        assert!(accepting.await.unwrap().is_err());
    }
}
