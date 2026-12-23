//! Fetching a torrent's metadata from peers, for torrents added by magnet
//! link (BEP 9). Peers are untrusted: the result is accepted only if its
//! hash equals the info-hash from the link. For BitTorrent v2 the hashes
//! of the pieces are not part of that; they are asked for next and
//! accepted only if they lead to the root each file has in the metadata.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::InfoHashes;
use crate::mse::{self, Link};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::debug;

use crate::ext::{self, MAX_METADATA_SIZE, METADATA_PIECE, MetadataMessage};
use crate::magnet::Magnet;
use crate::metainfo;
use crate::session::Inner as SessionInner;
use crate::torrent::{Event, Progress};
use crate::tracker::{self, AnnounceRequest};
use crate::wire::{self, HANDSHAKE_LEN, Handshake, Message, PeerError, RESERVED};
use tokio::sync::OwnedSemaphorePermit;

/// Peers asked for the metadata at the same time.
const MAX_CONNECTIONS: usize = 64;
/// Metadata pieces requested ahead from one peer.
const WINDOW: usize = 4;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(30);
/// Everything a peer may take to deliver the metadata.
const PEER_TIMEOUT: Duration = Duration::from_secs(120);
/// Largest message accepted while fetching; peers also send their bitfield.
const MAX_MESSAGE: usize = 1024 * 1024;
/// Peers that failed are forgotten after this long and may be tried again.
const RETRY_INTERVAL: Duration = Duration::from_secs(120);
const MAX_KNOWN_PEERS: usize = 2000;
/// How often a link is announced on the local network.
const LOCAL_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Piece hashes asked from a peer in one request (BEP 52).
const HASHES_AT_ONCE: u32 = 512;
/// Piece hashes taken for one torrent, at most: 64 MiB of them.
const MAX_PIECE_HASHES: u64 = 1 << 21;

/// What peers delivered for a magnet link.
pub(crate) struct Fetched {
    /// The raw `info` dictionary.
    pub info: Vec<u8>,
    /// The encoded `piece layers` of a BitTorrent v2 torrent.
    pub piece_layers: Option<Vec<u8>>,
    /// The port the peer that delivered it says it listens on.
    pub listens: Option<u16>,
    /// The connection it came over, for the download to go on with.
    pub kept: Option<Box<Kept>>,
}

/// A connection that delivered the metadata, with what the peer said on
/// it that the download needs to know: which pieces it has, above all.
pub(crate) struct Kept {
    pub addr: SocketAddr,
    pub link: Box<Link>,
    pub peer_id: [u8; 20],
    pub fast: bool,
    pub outgoing: bool,
    /// The peer's messages so far, other than those about the metadata.
    pub heard: Vec<Message>,
    /// Its place among the session's connections; filled in by the caller.
    pub slot: Option<OwnedSemaphorePermit>,
}

/// More messages than this from a peer before its metadata is whole, and
/// the connection is not kept: the download dials it afresh.
const MAX_HEARD: usize = 4096;

/// What has been verified so far, whichever peer it came from: the
/// metadata, and for BitTorrent v2 the piece hashes of each file by the
/// root of its tree. A peer that fails on the way spoils none of it.
#[derive(Default)]
struct Verified {
    info: OnceLock<Vec<u8>>,
    layers: Mutex<BTreeMap<[u8; 32], Vec<u8>>>,
}

/// Runs until some peer delivers the metadata. Returns the raw `info`
/// dictionary and the peers discovered on the way.
pub(crate) async fn fetch(
    magnet: &Magnet,
    extra_peers: &[SocketAddr],
    session: &Arc<SessionInner>,
    events: &mpsc::Sender<Event>,
    inbox: &mut mpsc::Receiver<Event>,
    progress: &watch::Sender<Progress>,
) -> (Fetched, Vec<SocketAddr>) {
    // A link to BitTorrent v2 alone is fetched as such; one with both
    // hashes is fetched the older way and held to the newer hash too.
    let info_hash = magnet.info_hash;
    let v2 = magnet.hashes.sha256().filter(|_| !magnet.hashes.is_hybrid());
    let hashes = magnet.hashes;
    let (found, mut discovered) = mpsc::channel::<Vec<SocketAddr>>(64);
    let mut discovery = JoinSet::new();
    for url in magnet.trackers.iter().filter(|url| !tracker::is_websocket(url)).cloned() {
        discovery.spawn(announce(url, info_hash, session.clone(), found.clone()));
    }
    // The link's WebSocket trackers introduce peers over WebRTC, where
    // the session meets such: they arrive in `inbox`, connected.
    #[cfg(feature = "webrtc")]
    let _signalling = crate::torrent::signal_for_link(&magnet.trackers, info_hash, session, events);
    for dht in session.dhts() {
        let (found, port) = (found.clone(), session.public_port());
        discovery.spawn(async move {
            loop {
                let early = found.clone();
                let forward = move |peers| {
                    let _ = early.try_send(peers);
                };
                let peers = dht.get_peers(info_hash, Some(port), forward).await;
                if found.is_closed() {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(if peers.is_empty() { 30 } else { 300 })).await;
            }
        });
    }

    // With local discovery on, the link is announced on the local network
    // like a torrent, and those that have it are heard or connect.
    // Whether the torrent is private is not known yet, as for the DHT.
    let _membership = session.lsd.as_ref().map(|lsd| lsd.join(info_hash, events.clone()));
    if let Some(lsd) = session.lsd.clone() {
        discovery.spawn(async move {
            loop {
                lsd.announce(&info_hash).await;
                tokio::time::sleep(LOCAL_INTERVAL + Duration::from_millis(rand::random_range(0..30_000))).await;
            }
        });
    }

    // The link may name where the torrent file is: what is served there
    // counts only if it has the link's info-hash, as with a peer. A link
    // to a v2 torrent alone is left to peers, which also have its piece
    // hashes.
    let (sourced_tx, mut sourced) = mpsc::channel::<Vec<u8>>(1);
    if v2.is_none() && !magnet.sources.is_empty() {
        let (sources, session) = (magnet.sources.clone(), session.clone());
        discovery.spawn(async move {
            for url in sources {
                match session.trackers.fetch_file(&url).await {
                    Ok(file) => match metainfo::Metainfo::from_bytes_known_as(&file, &info_hash) {
                        Ok(meta) if meta.info_hash == info_hash => {
                            let _ = sourced_tx.send(meta.info.to_vec()).await;
                            return;
                        }
                        Ok(_) => debug!("the torrent file a link names is another torrent's"),
                        Err(error) => debug!(%error, "what a link names as its torrent file is none"),
                    },
                    Err(error) => debug!(%error, "the torrent file a link names could not be fetched"),
                }
            }
        });
    }

    let mut known: HashSet<SocketAddr> = HashSet::new();
    let mut queue: VecDeque<SocketAddr> = VecDeque::new();
    // What each attempt yields, with the address dialled, if it was, and
    // the peer's address as seen.
    let mut active: JoinSet<(Option<SocketAddr>, SocketAddr, Option<Fetched>, OwnedSemaphorePermit)> = JoinSet::new();
    let verified = Arc::new(Verified::default());
    // Peers that had no metadata to give may still have the piece hashes
    // that a v2 torrent needs besides: they are asked once more when the
    // metadata is there.
    let mut without: Vec<SocketAddr> = Vec::new();
    let mut asked_again = v2.is_none();
    let mut retry = tokio::time::interval(RETRY_INTERVAL);
    let enqueue = |known: &mut HashSet<SocketAddr>, queue: &mut VecDeque<SocketAddr>, addrs: &[SocketAddr]| {
        for addr in addrs {
            if known.len() < MAX_KNOWN_PEERS && session.may_connect(addr) && known.insert(*addr) {
                queue.push_back(*addr);
            }
        }
    };
    // Peers the link names come from whoever wrote the link and are held
    // to the address policy; those the user named are not, as for a torrent.
    enqueue(&mut known, &mut queue, &magnet.peers);
    for addr in extra_peers {
        if addr.port() != 0 && !session.is_banned(&addr.ip()) && known.insert(*addr) {
            queue.push_back(*addr);
        }
    }

    loop {
        while active.len() < MAX_CONNECTIONS && !queue.is_empty() {
            // The session limits connections across all torrents.
            let Some(slot) = session.slot() else { break };
            let Some(addr) = queue.pop_front() else { break };
            let (session, verified) = (session.clone(), verified.clone());
            active.spawn(async move {
                let attempt = timeout(PEER_TIMEOUT, from_peer(addr, Origin::Outgoing, info_hash, hashes, v2, &session, &verified)).await;
                (Some(addr), addr, report(addr, attempt), slot)
            });
        }
        progress.send_if_modified(|p| std::mem::replace(&mut p.peers, active.len()) != active.len());

        tokio::select! {
            Some(addrs) = discovered.recv() => enqueue(&mut known, &mut queue, &addrs),
            Some(info) = sourced.recv() => {
                return (Fetched { info, piece_layers: None, listens: None, kept: None }, known.into_iter().collect());
            }
            Some(finished) = active.join_next() => {
                match finished {
                    Ok((_, remote, Some(mut info), slot)) => {
                        if let Some(kept) = &mut info.kept {
                            kept.slot = Some(slot);
                        }
                        // The peer that had it is one to download from. If
                        // it connected to us, it is reached at the port it
                        // says it listens on.
                        if let Some(port) = info.listens.filter(|port| *port != 0) {
                            known.insert(SocketAddr::new(remote.ip(), port));
                        }
                        return (info, known.into_iter().collect());
                    }
                    Ok((Some(addr), _, None, _)) if !asked_again && without.len() < MAX_CONNECTIONS => without.push(addr),
                    _ => {}
                }
                if !asked_again && verified.info.get().is_some() {
                    asked_again = true;
                    queue.extend(without.drain(..));
                }
            }
            Some(event) = inbox.recv() => match event {
                // A peer that connects to us may well have the metadata.
                Event::Incoming { addr, link, peer_id, fast, extended: true, slot, .. } if active.len() < MAX_CONNECTIONS * 2 => {
                    let (session, verified) = (session.clone(), verified.clone());
                    active.spawn(async move {
                        let attempt = timeout(PEER_TIMEOUT, from_peer(addr, Origin::Incoming(link, peer_id, fast), info_hash, hashes, v2, &session, &verified)).await;
                        (None, addr, report(addr, attempt), slot)
                    });
                }
                #[cfg(feature = "webrtc")]
                Event::Linked { addr, link, outgoing, slot } if active.len() < MAX_CONNECTIONS * 2 => {
                    let (session, verified) = (session.clone(), verified.clone());
                    active.spawn(async move {
                        let attempt = timeout(PEER_TIMEOUT, from_peer(addr, Origin::Linked(link, outgoing), info_hash, hashes, v2, &session, &verified)).await;
                        (None, addr, report(addr, attempt), slot)
                    });
                }
                // Heard on the local network: the address policy is for
                // what others tell us of the Internet, not for these.
                Event::LocalPeers(addrs) => {
                    for addr in addrs {
                        if known.len() < MAX_KNOWN_PEERS && addr.port() != 0 && !session.is_banned(&addr.ip()) && known.insert(addr) {
                            queue.push_back(addr);
                        }
                    }
                }
                _ => {}
            },
            _ = retry.tick() => {
                if queue.is_empty() && active.is_empty() {
                    known.clear();
                }
            }
        }
    }
}

fn report(addr: SocketAddr, attempt: Result<Result<Fetched, PeerError>, tokio::time::error::Elapsed>) -> Option<Fetched> {
    match attempt {
        Ok(Ok(info)) => Some(info),
        Ok(Err(error)) => {
            debug!(%addr, %error, "peer did not provide the metadata");
            None
        }
        Err(_) => None,
    }
}

/// Keeps announcing to one tracker and forwards the peers it returns.
async fn announce(url: String, info_hash: [u8; 20], session: Arc<SessionInner>, found: mpsc::Sender<Vec<SocketAddr>>) {
    loop {
        let request = AnnounceRequest {
            info_hash,
            peer_id: session.peer_id,
            port: session.public_port(),
            uploaded: 0,
            downloaded: 0,
            // The size is unknown until the metadata arrives.
            left: METADATA_PIECE as u64,
            // The torrent says `started` itself once it has its metadata;
            // a tracker must not hear it twice.
            event: tracker::Event::None,
            require_encryption: session.encryption() == mse::Encryption::Require,
        };
        let pause = match session.trackers.announce(&url, &request).await {
            Ok(response) => {
                if found.send(response.peers).await.is_err() {
                    return;
                }
                response.interval.clamp(Duration::from_secs(60), Duration::from_secs(1800))
            }
            Err(error) => {
                debug!(url, %error, "tracker announce failed");
                Duration::from_secs(120)
            }
        };
        tokio::time::sleep(pause).await;
    }
}

enum Origin {
    Outgoing,
    /// Accepted by the session, which already read the peer's handshake:
    /// with the peer's id and whether it speaks the fast extension.
    Incoming(Box<Link>, [u8; 20], bool),
    /// Open and not greeted by either side, as a WebRTC data channel is;
    /// and whether opening it was our doing.
    #[cfg(feature = "webrtc")]
    Linked(Box<Link>, bool),
}

/// Asks a peer for the hashes of the pieces of every file that has more
/// than one, and checks each answer against the root of the file's tree,
/// which the verified metadata holds. Returns them as `piece layers`.
/// Files whose hashes another peer already delivered are not asked for.
async fn piece_layers(
    reader: &mut mse::Reader,
    writer: &mut mse::Writer,
    info: &[u8],
    kept: &Mutex<BTreeMap<[u8; 32], Vec<u8>>>,
    heard: &mut Vec<Message>,
) -> Result<Vec<u8>, PeerError> {
    let (piece_length, needed) = metainfo::layers_needed(info).map_err(|_| PeerError::NoMetadata)?;
    if needed.iter().map(|(_, count)| u64::from(*count)).sum::<u64>() > MAX_PIECE_HASHES {
        return Err(PeerError::NoMetadata);
    }
    let base = (piece_length / 16384).trailing_zeros();
    let filler = metainfo::empty_branch(base);
    for (root, count) in needed {
        if kept.lock().expect("layers lock").contains_key(&root) {
            continue;
        }
        // The layer as wide as the tree is there; what lies beyond the
        // file is the hash of nothing.
        let width = count.next_power_of_two();
        let at_once = width.min(HASHES_AT_ONCE);
        let beside = (width / at_once).trailing_zeros() as usize;
        // Levels are counted from the one above the hashes asked for, and
        // the root is not one of them: this many reach up to just below it.
        let proof_layers = width.trailing_zeros() - 1;
        let mut layer = Vec::with_capacity(count as usize * 32);
        for index in (0..count).step_by(at_once as usize) {
            let request = [&root[..], &base.to_be_bytes(), &index.to_be_bytes(), &at_once.to_be_bytes(), &proof_layers.to_be_bytes()].concat();
            let mut frame = Vec::new();
            Message::HashRequest(request.clone()).encode(&mut frame);
            writer.write_all(&frame).await?;
            let answer = loop {
                let message = timeout(MESSAGE_TIMEOUT, wire::read_message(reader, MAX_MESSAGE)).await.map_err(|_| PeerError::Timeout)??;
                match message {
                    Message::Hashes(answer) if answer[..48] == request[..] => break answer,
                    Message::HashReject(rejected) if rejected == request => return Err(PeerError::NoMetadata),
                    other => heard.push(other),
                }
            };
            let hashes: Vec<[u8; 32]> = answer[48..].chunks_exact(32).map(|c| c.try_into().expect("chunk is 32 bytes")).collect();
            let run = at_once as usize;
            if hashes.len() != run + beside || !metainfo::leads_to_root(&root, index / at_once, &hashes[..run], &hashes[run..], filler) {
                return Err(PeerError::NoMetadata);
            }
            let wanted = (count - index).min(at_once) as usize;
            layer.extend(hashes[..wanted].iter().flatten());
        }
        kept.lock().expect("layers lock").insert(root, layer);
    }
    let mut encoded = b"d".to_vec();
    for (root, layer) in kept.lock().expect("layers lock").iter() {
        encoded.extend(b"32:");
        encoded.extend(root);
        encoded.extend(format!("{}:", layer.len()).bytes());
        encoded.extend(layer);
    }
    encoded.push(b'e');
    Ok(encoded)
}

async fn from_peer(
    addr: SocketAddr,
    origin: Origin,
    info_hash: [u8; 20],
    hashes: InfoHashes,
    v2: Option<[u8; 32]>,
    session: &SessionInner,
    verified: &Verified,
) -> Result<Fetched, PeerError> {
    // The handshake is that of a download, so that the connection can go
    // on to be one.
    let ours = Handshake { reserved: RESERVED, info_hash, peer_id: session.peer_id };
    let outgoing = match &origin {
        Origin::Outgoing => true,
        Origin::Incoming(..) => false,
        #[cfg(feature = "webrtc")]
        Origin::Linked(_, outgoing) => *outgoing,
    };
    let (mut link, peer_id, fast) = match origin {
        Origin::Outgoing => {
            let connecting = timeout(CONNECT_TIMEOUT, mse::connect(addr, &info_hash, session.encryption(), session.utp.as_ref(), false));
            let mut stream = Box::new(connecting.await.map_err(|_| PeerError::Timeout)??);
            stream.writer.write_all(&ours.to_bytes()).await?;
            let mut bytes = [0u8; HANDSHAKE_LEN];
            timeout(CONNECT_TIMEOUT, stream.reader.read_exact(&mut bytes)).await.map_err(|_| PeerError::Timeout)??;
            let theirs = Handshake::from_bytes(&bytes)?;
            if theirs.info_hash != info_hash {
                return Err(PeerError::InfoHashMismatch);
            }
            if theirs.peer_id == ours.peer_id {
                return Err(PeerError::SelfConnection);
            }
            if !theirs.supports_extensions() {
                return Err(PeerError::NoMetadata);
            }
            (stream, theirs.peer_id, theirs.supports_fast())
        }
        Origin::Incoming(mut stream, peer_id, fast) => {
            stream.writer.write_all(&ours.to_bytes()).await?;
            (stream, peer_id, fast)
        }
        // Both sides greet at once, whoever offered the connection.
        #[cfg(feature = "webrtc")]
        Origin::Linked(mut stream, _) => {
            stream.writer.write_all(&ours.to_bytes()).await?;
            let mut bytes = [0u8; HANDSHAKE_LEN];
            timeout(CONNECT_TIMEOUT, stream.reader.read_exact(&mut bytes)).await.map_err(|_| PeerError::Timeout)??;
            let theirs = Handshake::from_bytes(&bytes)?;
            if theirs.info_hash != info_hash {
                return Err(PeerError::InfoHashMismatch);
            }
            if theirs.peer_id == ours.peer_id {
                return Err(PeerError::SelfConnection);
            }
            if !theirs.supports_extensions() {
                return Err(PeerError::NoMetadata);
            }
            (stream, theirs.peer_id, theirs.supports_fast())
        }
    };
    let mut frame = Vec::new();
    // With the fast extension the first message says what we have.
    if fast {
        Message::HaveNone.encode(&mut frame);
    }
    ext::handshake(None, session.public_port(), false, false, !session.anonymous).encode(&mut frame);
    link.writer.write_all(&frame).await?;
    let (reader, writer) = (&mut link.reader, &mut link.writer);
    let mut heard: Vec<Message> = Vec::new();
    // The connection is kept unless the peer said more than is kept.
    let keep =
        |link: Box<Link>, heard: Vec<Message>| (heard.len() <= MAX_HEARD).then(|| Box::new(Kept { addr, link, peer_id, fast, outgoing, heard, slot: None }));

    // With the metadata there, only the piece hashes are still wanted.
    if let Some(info) = verified.info.get() {
        let piece_layers = piece_layers(reader, writer, info, &verified.layers, &mut heard).await?;
        return Ok(Fetched { info: info.clone(), piece_layers: Some(piece_layers), listens: None, kept: keep(link, heard) });
    }

    let mut their_id = 0u8;
    let mut listens = None;
    let mut info: Vec<u8> = Vec::new();
    let mut received: Vec<bool> = Vec::new();
    let mut next_request = 0;
    loop {
        let message = timeout(MESSAGE_TIMEOUT, wire::read_message(reader, MAX_MESSAGE)).await.map_err(|_| PeerError::Timeout)??;
        let (id, payload) = match message {
            Message::Extended { id, payload } => (id, payload),
            Message::KeepAlive => continue,
            // Which pieces it has, and the like: for the download.
            other => {
                if heard.len() <= MAX_HEARD {
                    heard.push(other);
                }
                continue;
            }
        };
        match id {
            0 if received.is_empty() => {
                // The download reads the peer's handshake as well.
                heard.push(Message::Extended { id: 0, payload: payload.clone() });
                let theirs = ext::parse_handshake(&payload).ok_or(PeerError::NoMetadata)?;
                their_id = theirs.ut_metadata.ok_or(PeerError::NoMetadata)?;
                listens = theirs.listen_port;
                let size = theirs.metadata_size.filter(|n| (1..=MAX_METADATA_SIZE).contains(n));
                info = vec![0; size.ok_or(PeerError::NoMetadata)?];
                received = vec![false; info.len().div_ceil(METADATA_PIECE)];
            }
            ext::UT_METADATA if !received.is_empty() => match ext::parse_metadata(&payload) {
                Some(MetadataMessage::Data { piece, data }) => {
                    let start = piece.saturating_mul(METADATA_PIECE);
                    let expected = info.len().saturating_sub(start).min(METADATA_PIECE);
                    if piece >= received.len() || data.len() != expected {
                        return Err(PeerError::NoMetadata);
                    }
                    info[start..start + expected].copy_from_slice(data);
                    received[piece] = true;
                    if received.iter().all(|done| *done) {
                        let genuine = hashes.sha1().is_none_or(|older| <[u8; 20]>::from(Sha1::digest(&info)) == older)
                            && hashes.sha256().is_none_or(|whole| <[u8; 32]>::from(Sha256::digest(&info)) == whole);
                        if !genuine {
                            return Err(PeerError::NoMetadata);
                        }
                        let piece_layers = match v2 {
                            Some(_) => {
                                let _ = verified.info.set(info.clone());
                                Some(piece_layers(reader, writer, &info, &verified.layers, &mut heard).await?)
                            }
                            None => None,
                        };
                        return Ok(Fetched { info, piece_layers, listens, kept: keep(link, heard) });
                    }
                }
                Some(MetadataMessage::Reject(_)) => return Err(PeerError::NoMetadata),
                _ => continue,
            },
            // Of other extensions, such as peers it knows: for the download.
            _ => {
                if heard.len() <= MAX_HEARD {
                    heard.push(Message::Extended { id, payload });
                }
                continue;
            }
        }
        // Keep a few requests outstanding.
        let outstanding = (0..next_request).filter(|piece| !received[*piece]).count();
        let mut frame = Vec::new();
        for _ in outstanding..WINDOW {
            if next_request < received.len() {
                ext::metadata_request(their_id, next_request).encode(&mut frame);
                next_request += 1;
            }
        }
        writer.write_all(&frame).await?;
    }
}
