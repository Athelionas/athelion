//! uTP (BEP 29): a reliable, ordered byte stream over UDP with a congestion
//! control that yields to other traffic (LEDBAT).
//!
//! All connections share the UDP sockets of the session, which are the
//! ones the DHT uses; a uTP packet never starts with the `d` every DHT
//! packet starts with. Each connection is one task, and the rest of the
//! program sees it as a stream of bytes.
//!
//! Every packet is untrusted and its sender's address may be forged. A
//! connection request is answered with one packet of the same size, the
//! connections accepted are limited in total and per address, and one is
//! handed on only after data arrived on it, which a forged request cannot
//! bring about.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::debug;

const HEADER: usize = 20;
/// Payload of a packet. With the headers it stays below the smallest
/// packet size an IPv6 path must carry, so that nothing is fragmented.
const MSS: usize = 1200;

const ST_DATA: u8 = 0;
const ST_FIN: u8 = 1;
const ST_STATE: u8 = 2;
const ST_RESET: u8 = 3;
const ST_SYN: u8 = 4;
/// The extension that names packets received out of order.
const EXT_SACK: u8 = 1;
/// An extension of this client's own that carries nothing: clients skip
/// the extensions they do not know, so it makes a packet as large as
/// wanted to find out whether the path carries that size.
const EXT_PADDING: u8 = 3;
/// The largest datagram a path with the usual 1500 bytes carries: after
/// the IP and UDP headers, over IPv4 and over IPv6.
const TOP_DATAGRAM_V4: usize = 1500 - 20 - 8;
const TOP_DATAGRAM_V6: usize = 1500 - 40 - 8;
/// The search for the largest datagram ends when it is known this closely.
const DATAGRAM_SEARCH_STEP: usize = 16;
/// After that long it is looked again whether the path carries more.
const DATAGRAM_SEARCH_REST: Duration = Duration::from_secs(30 * 60);

/// The queueing delay the congestion control aims for, in microseconds.
const TARGET_DELAY: f64 = 100_000.0;
/// The most the window grows per round trip, in bytes.
const MAX_INCREASE: f64 = 3000.0;
const MIN_WINDOW: f64 = (2 * MSS) as f64;
const MAX_WINDOW: f64 = (4 << 20) as f64;
/// Bytes received and not yet taken by the reader, at most.
const RECEIVE_BUFFER: usize = 1 << 20;
/// How many packets that wait already are answered with one acknowledgement.
const ACK_TOGETHER: usize = 8;
/// Packets kept that arrived before the ones preceding them.
const MAX_OUT_OF_ORDER: usize = 1024;
/// Packets sent and not yet acknowledged, at most.
const MAX_UNACKED: usize = 4096;

const MIN_TIMEOUT: Duration = Duration::from_millis(500);
/// The least time of silence before the oldest packet is sent again as a probe.
const MIN_PROBE_WAIT: Duration = Duration::from_millis(10);
const FIRST_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_BACKOFF: u32 = 16;
/// Times a packet is sent before the connection is given up.
const MAX_TRANSMISSIONS: u32 = 6;
/// Connection requests sent before giving up.
const SYN_ATTEMPTS: u32 = 3;
/// How long an accepted connection may stay without data.
const ACCEPT_PATIENCE: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: usize = 400;
const MAX_PER_ADDRESS: usize = 8;

/// A stream of bytes over uTP, as the rest of the program sees it.
pub(crate) type Stream = DuplexStream;

fn now_micros() -> u32 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u32
}

/// Whether sequence number `a` is `b` or comes before it. Numbers wrap.
fn not_after(a: u16, b: u16) -> bool {
    (b.wrapping_sub(a) as i16) >= 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    kind: u8,
    connection: u16,
    timestamp: u32,
    /// How long the last packet from the other side took to arrive, as
    /// far as clocks that are not synchronised can tell.
    delay: u32,
    window: u32,
    seq: u16,
    ack: u16,
}

#[derive(Debug, PartialEq, Eq)]
struct Packet {
    header: Header,
    /// One bit for each packet after `ack + 1`: whether it has arrived.
    sack: Option<Vec<u8>>,
    payload: Vec<u8>,
}

/// The packet as it is sent. With `fill`, padding makes the datagram
/// that many bytes long, where it would be shorter by two or more.
fn encode(header: &Header, sack: Option<[u8; 4]>, payload: &[u8], fill: Option<usize>) -> Vec<u8> {
    let plain = HEADER + if sack.is_some() { 6 } else { 0 } + payload.len();
    // Padding goes in stretches of at most 255 bytes, each behind two
    // bytes of its own; a single byte cannot be filled.
    let mut stretches = Vec::new();
    let mut missing = fill.map_or(0, |size| size.saturating_sub(plain));
    while missing >= 2 {
        let mut length = (missing - 2).min(255);
        if missing - 2 - length == 1 {
            length -= 1;
        }
        stretches.push(length);
        missing -= 2 + length;
    }
    let mut kinds: Vec<u8> = sack.iter().map(|_| EXT_SACK).chain(stretches.iter().map(|_| EXT_PADDING)).collect();
    kinds.push(0);
    let mut packet = Vec::with_capacity(fill.unwrap_or(plain).max(plain));
    packet.push(header.kind << 4 | 1);
    packet.push(kinds[0]);
    packet.extend(header.connection.to_be_bytes());
    packet.extend(header.timestamp.to_be_bytes());
    packet.extend(header.delay.to_be_bytes());
    packet.extend(header.window.to_be_bytes());
    packet.extend(header.seq.to_be_bytes());
    packet.extend(header.ack.to_be_bytes());
    let mut next = kinds[1..].iter().copied();
    if let Some(bits) = sack {
        packet.extend([next.next().unwrap_or(0), 4]);
        packet.extend(bits);
    }
    for length in stretches {
        packet.extend([next.next().unwrap_or(0), length as u8]);
        packet.resize(packet.len() + length, 0);
    }
    packet.extend(payload);
    packet
}

/// Has the socket send its datagrams whole or not at all (`on`), or as
/// the system does otherwise. `false` where that cannot be asked for.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn whole_datagrams(socket: &UdpSocket, on: bool) -> bool {
    use rustix::net::sockopt::{Ipv4PathMtuDiscovery as V4, Ipv6PathMtuDiscovery as V6, set_ip_mtu_discover, set_ipv6_mtu_discover};
    // A socket for both families takes both; one for IPv4 only the first.
    let v4 = set_ip_mtu_discover(socket, if on { V4::PROBE } else { V4::WANT }).is_ok();
    let v6 = set_ipv6_mtu_discover(socket, if on { V6::PROBE } else { V6::WANT }).is_ok();
    v4 || v6
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn whole_datagrams(_: &UdpSocket, _: bool) -> bool {
    false
}

/// For the measurement among the tests alone: what is switched off there.
fn switched_off(what: &str) -> bool {
    cfg!(test) && std::env::var("ATHELION_BENCH_WITHOUT").is_ok_and(|without| without.split(',').any(|one| one == what))
}

fn sent_together() -> usize {
    if cfg!(test) {
        std::env::var("ATHELION_BENCH_TOGETHER").ok().and_then(|count| count.parse().ok()).unwrap_or(SENT_TOGETHER).min(SENT_TOGETHER)
    } else {
        SENT_TOGETHER
    }
}

fn offload_wanted() -> bool {
    !switched_off("offload")
}

fn send_together_wanted() -> bool {
    !switched_off("send")
}

fn decode(data: &[u8]) -> Option<Packet> {
    if data.len() < HEADER || data[0] & 0x0f != 1 || data[0] >> 4 > ST_SYN {
        return None;
    }
    let u16_at = |at: usize| u16::from_be_bytes([data[at], data[at + 1]]);
    let u32_at = |at: usize| u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
    let header =
        Header { kind: data[0] >> 4, connection: u16_at(2), timestamp: u32_at(4), delay: u32_at(8), window: u32_at(12), seq: u16_at(16), ack: u16_at(18) };
    // Extensions form a chain; each names the kind of the next.
    let (mut extension, mut at, mut sack) = (data[1], HEADER, None);
    while extension != 0 {
        let (next, length) = (*data.get(at)?, usize::from(*data.get(at + 1)?));
        let body = data.get(at + 2..at + 2 + length)?;
        if extension == EXT_SACK {
            sack = Some(body.to_vec());
        }
        (extension, at) = (next, at + 2 + length);
    }
    Some(Packet { header, sack, payload: data[at..].to_vec() })
}

type Key = (SocketAddr, u16);

/// What the system does for a socket beyond one datagram a call: several
/// read at once, those of one sender handed over as one stretch, and a
/// stretch of equal datagrams sent as one.
type Offload = quinn_udp::UdpSocketState;

/// The most packets sent as one stretch. Measured between two hosts,
/// the processor time of sending falls to a third by eight and little
/// further by sixteen, and what goes out at once is a burst for the
/// queues on the way.
const SENT_TOGETHER: usize = 8;
/// How many stretches are read from a socket at once.
const READ_TOGETHER: usize = 8;

/// Datagrams read from a socket together.
pub(crate) struct Batch {
    buffers: Vec<Vec<u8>>,
    meta: Vec<quinn_udp::RecvMeta>,
    filled: usize,
}

impl Batch {
    /// Room for what [`Utp::read`] reads from a socket of a session with
    /// uTP (`utp`), or for one datagram of the DHT.
    pub(crate) fn new(utp: bool) -> Self {
        let (count, size) = if utp { (READ_TOGETHER, 1 << 16) } else { (1, 2048) };
        Batch { buffers: vec![vec![0u8; size]; count], meta: vec![quinn_udp::RecvMeta::default(); count], filled: 0 }
    }

    /// The datagrams last read, each with its sender.
    pub(crate) fn datagrams(&self) -> impl Iterator<Item = (&[u8], SocketAddr)> {
        (self.buffers.iter().zip(&self.meta).take(self.filled))
            .flat_map(|(buffer, meta)| buffer[..meta.len].chunks(meta.stride.max(1)).map(|datagram| (datagram, meta.addr)))
    }
}

/// Reads what waits at a socket into `batch`: with `offload` as much as
/// the system gives at once, else one datagram.
pub(crate) async fn read(socket: &UdpSocket, offload: Option<&Offload>, batch: &mut Batch) -> io::Result<()> {
    let Batch { buffers, meta, filled } = batch;
    let Some(offload) = offload else {
        let (len, from) = socket.recv_from(&mut buffers[0]).await?;
        meta[0].addr = from;
        (meta[0].len, meta[0].stride, *filled) = (len, len, 1);
        return Ok(());
    };
    *filled = socket
        .async_io(tokio::io::Interest::READABLE, || {
            let mut slices: Vec<io::IoSliceMut<'_>> = buffers.iter_mut().map(|buffer| io::IoSliceMut::new(buffer)).collect();
            offload.recv(socket.into(), &mut slices, meta)
        })
        .await?;
    Ok(())
}

/// The uTP side of a session's UDP sockets.
pub(crate) struct Utp {
    v4: Option<Arc<UdpSocket>>,
    v6: Option<Arc<UdpSocket>>,
    /// What the system offers to pass datagrams in batches, for each socket.
    offload4: Option<Arc<Offload>>,
    offload6: Option<Arc<Offload>>,
    /// Whether connections are tried over uTP before TCP.
    pub(crate) first: std::sync::atomic::AtomicBool,
    /// Says which addresses get no answer at all, once the session has set it.
    pub(crate) refused: OnceLock<Box<dyn Fn(IpAddr) -> bool + Send + Sync>>,
    /// Where the datagrams of WebRTC peers go, which come to the same sockets.
    #[cfg(feature = "webrtc")]
    pub(crate) webrtc: OnceLock<Arc<crate::webrtc::Endpoint>>,
    /// Connections by the peer's address and the identifier it sends to.
    connections: Mutex<HashMap<Key, mpsc::Sender<Packet>>>,
    accepted: mpsc::Sender<(Stream, SocketAddr)>,
}

/// Takes a connection out of the table when its task ends.
struct Registration {
    utp: Arc<Utp>,
    key: Key,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.utp.connections.lock().expect("utp lock").remove(&self.key);
    }
}

impl Utp {
    /// Sets uTP up on the sockets given, one per address family at most.
    /// Connections peers open arrive on the receiver returned.
    pub(crate) fn new(v4: Option<Arc<UdpSocket>>, v6: Option<Arc<UdpSocket>>, first: bool) -> (Arc<Self>, mpsc::Receiver<(Stream, SocketAddr)>) {
        let (accepted, incoming) = mpsc::channel(64);
        // Asked of the system once for each socket; where it cannot be
        // had, datagrams go one by one as before. (It also asks for
        // whole datagrams always, which is for the size search alone.)
        let offload = |socket: &Option<Arc<UdpSocket>>| {
            let socket = socket.as_ref().filter(|_| offload_wanted())?;
            let offload = Offload::new(socket.as_ref().into()).ok()?;
            whole_datagrams(socket, false);
            Some(Arc::new(offload))
        };
        let (offload4, offload6) = (offload(&v4), offload(&v6));
        (
            Arc::new(Utp {
                v4,
                v6,
                offload4,
                offload6,
                first: first.into(),
                refused: OnceLock::new(),
                #[cfg(feature = "webrtc")]
                webrtc: OnceLock::new(),
                connections: Mutex::new(HashMap::new()),
                accepted,
            }),
            incoming,
        )
    }

    /// Reads a socket that nothing else reads. Where the DHT reads it,
    /// the DHT passes on what is not its own through [`Utp::deliver`].
    pub(crate) fn serve(self: &Arc<Self>, socket: Arc<UdpSocket>) -> JoinHandle<()> {
        let utp = self.clone();
        tokio::spawn(async move {
            let offload = utp.offload_of(&socket);
            let mut batch = Batch::new(true);
            loop {
                match read(&socket, offload.as_deref(), &mut batch).await {
                    Ok(()) => batch.datagrams().for_each(|(datagram, from)| utp.deliver(datagram, from)),
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        })
    }

    /// What the system offers for one of this session's sockets. Whoever
    /// reads the socket reads it with this ([`read`]): datagrams of one
    /// sender arrive as one stretch otherwise.
    pub(crate) fn offload_of(&self, socket: &Arc<UdpSocket>) -> Option<Arc<Offload>> {
        let of = |ours: &Option<Arc<UdpSocket>>, offload: &Option<Arc<Offload>>| ours.as_ref().filter(|ours| Arc::ptr_eq(ours, socket)).and(offload.clone());
        of(&self.v4, &self.offload4).or_else(|| of(&self.v6, &self.offload6))
    }

    /// Ends every connection. Each tells its peer and gives up its
    /// hold on the sockets.
    pub(crate) fn close(&self) {
        self.connections.lock().expect("utp lock").clear();
    }

    fn socket_for(&self, addr: &SocketAddr) -> Option<Arc<UdpSocket>> {
        if addr.is_ipv4() { self.v4.clone() } else { self.v6.clone() }
    }

    fn connection(&self, socket: Arc<UdpSocket>, peer: SocketAddr, send_id: u16) -> Connection {
        let offload = self.offload_of(&socket).filter(|_| send_together_wanted());
        let mut connection = Connection::new(socket, peer, send_id);
        connection.offload = offload;
        connection
    }

    /// Takes a datagram received on one of the sockets.
    pub(crate) fn deliver(self: &Arc<Self>, data: &[u8], from: SocketAddr) {
        #[cfg(feature = "webrtc")]
        if let Some(webrtc) = self.webrtc.get().filter(|_| crate::webrtc::claims(data)) {
            return webrtc.deliver(data, from);
        }
        let Some(packet) = decode(data) else { return };
        let mut connections = self.connections.lock().expect("utp lock");
        if let Some(connection) = connections.get(&(from, packet.header.connection)) {
            // A connection that cannot keep up loses the packet, as a network would.
            let _ = connection.try_send(packet);
            return;
        }
        if packet.header.kind != ST_SYN {
            return;
        }
        // The peer sends to the identifier after the one in its request.
        let key = (from, packet.header.connection.wrapping_add(1));
        if let Some(connection) = connections.get(&key) {
            let _ = connection.try_send(packet); // the request again: our answer was lost
            return;
        }
        if self.refused.get().is_some_and(|refused| refused(from.ip())) {
            return;
        }
        let from_address = connections.keys().filter(|(addr, _)| addr.ip() == from.ip()).count();
        let Some(socket) = self.socket_for(&from) else { return };
        if connections.len() >= MAX_CONNECTIONS || from_address >= MAX_PER_ADDRESS {
            return;
        }
        let (sender, packets) = mpsc::channel(256);
        connections.insert(key, sender);
        drop(connections);
        let registration = Registration { utp: self.clone(), key };
        let mut connection = self.connection(socket, from, packet.header.connection);
        connection.ack = packet.header.seq;
        connection.seq = rand::random();
        let accepted = self.accepted.clone();
        tokio::spawn(async move {
            let _registration = registration;
            connection.accept(packets, accepted).await;
        });
    }

    /// Sends a peer a few packets that mean nothing to it. A router
    /// between us and the peer then lets through what the peer sends
    /// from that address, which is the point of a rendezvous (BEP 55).
    pub(crate) fn open_path(&self, addr: SocketAddr) {
        let Some(socket) = self.socket_for(&addr) else { return };
        tokio::spawn(async move {
            // An acknowledgement on a connection that does not exist.
            let header = Header { kind: ST_STATE, connection: rand::random(), timestamp: now_micros(), delay: 0, window: 0, seq: 0, ack: 0 };
            for pause in [0, 500, 1500] {
                tokio::time::sleep(Duration::from_millis(pause)).await;
                let _ = socket.send_to(&encode(&header, None, &[], None), addr).await;
            }
        });
    }

    /// Opens a connection to a peer.
    pub(crate) async fn connect(self: &Arc<Self>, addr: SocketAddr) -> io::Result<Stream> {
        let socket = self.socket_for(&addr).ok_or(io::ErrorKind::AddrNotAvailable)?;
        let (sender, packets) = mpsc::channel(256);
        // The peer answers to the identifier named in the request and
        // is sent to at the one after it.
        let receive_id = {
            let mut connections = self.connections.lock().expect("utp lock");
            if connections.len() >= MAX_CONNECTIONS {
                return Err(io::Error::other("too many uTP connections"));
            }
            let mut id: u16 = rand::random();
            while connections.contains_key(&(addr, id)) {
                id = id.wrapping_add(1);
            }
            connections.insert((addr, id), sender);
            id
        };
        let registration = Registration { utp: self.clone(), key: (addr, receive_id) };
        let mut connection = self.connection(socket, addr, receive_id.wrapping_add(1));
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let (connected, outcome) = oneshot::channel();
        tokio::spawn(async move {
            let _registration = registration;
            connection.initiate(receive_id, packets, ours, connected).await;
        });
        match outcome.await {
            Ok(Ok(())) => Ok(theirs),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(io::ErrorKind::ConnectionAborted.into()),
        }
    }
}

/// A packet sent and not yet acknowledged.
struct Sent {
    seq: u16,
    kind: u8,
    payload: Vec<u8>,
    sent_at: Instant,
    transmissions: u32,
    /// Counted in the bytes under way.
    in_flight: bool,
    /// To be sent again when the window allows.
    resend: bool,
    /// Known to be lost: sent again at once, whatever the window, which
    /// still counts packets that went the same way.
    urgent: bool,
    /// Named as received, though one before it is not yet.
    acked: bool,
    /// Was under way when a packet before it was found lost or timed out.
    waited: bool,
}

/// The search for the largest datagram the path to a peer carries, by
/// sending now and then one data packet padded to a size not yet known
/// to pass. Lost, it is sent again without the padding like any other
/// packet, so nothing depends on the larger size having passed.
#[derive(Debug)]
struct DatagramSearch {
    /// The largest size known to pass.
    floor: usize,
    /// The largest size that may pass.
    ceiling: usize,
    /// The packet that tries a size, by its number, and that size.
    trying: Option<(u16, usize)>,
    /// Whether the size of an ordinary network was tried: most paths
    /// carry it, so it comes first; then the middle of what is left.
    tried_top: bool,
    /// The search is over until then.
    rest_until: Option<Instant>,
}

impl DatagramSearch {
    fn new(peer: &SocketAddr) -> Self {
        let top = if peer.ip().to_canonical().is_ipv4() { TOP_DATAGRAM_V4 } else { TOP_DATAGRAM_V6 };
        DatagramSearch { floor: HEADER + MSS, ceiling: top, trying: None, tried_top: false, rest_until: None }
    }

    /// The size to try next, if one is to be tried now.
    fn next(&mut self, peer: &SocketAddr) -> Option<usize> {
        if self.trying.is_some() {
            return None;
        }
        if let Some(until) = self.rest_until {
            if Instant::now() < until {
                return None;
            }
            // The path may have changed for the better; for the worse
            // shows as loss, which the padding never causes.
            *self = DatagramSearch { floor: self.floor, ..DatagramSearch::new(peer) };
        }
        if self.ceiling < self.floor + DATAGRAM_SEARCH_STEP {
            self.rest_until = Some(Instant::now() + DATAGRAM_SEARCH_REST);
            return None;
        }
        Some(if self.tried_top { (self.floor + self.ceiling).div_ceil(2) } else { self.ceiling })
    }

    /// The packet that tried `size` arrived, or did not.
    fn settle(&mut self, size: usize, passed: bool) {
        self.trying = None;
        self.tried_top = true;
        match passed {
            true => self.floor = self.floor.max(size),
            false => self.ceiling = self.ceiling.min(size - 1),
        }
    }
}

struct Connection {
    socket: Arc<UdpSocket>,
    /// Set where packets can be sent several at once.
    offload: Option<Arc<Offload>>,
    peer: SocketAddr,
    /// The identifier the peer listens for.
    send_id: u16,
    /// The number of the next packet to send.
    seq: u16,
    /// The number of the last packet received in order.
    ack: u16,
    /// The delay measured on the last packet received, told back to the peer.
    reply_delay: u32,
    unacked: VecDeque<Sent>,
    flight: usize,
    window: f64,
    threshold: f64,
    slow_start: bool,
    peer_window: usize,
    /// The least delay seen in this minute and the one before: what the
    /// path takes when nothing queues.
    base_delays: [Option<u32>; 2],
    base_rotated: Instant,
    round_trip: Option<Duration>,
    deviation: Duration,
    backoff: u32,
    last_decay: Instant,
    duplicate_acks: u32,
    /// When the latest-sent packet known to have arrived was sent.
    delivered: Option<Instant>,
    /// When the peer was last heard from.
    heard: Instant,
    /// When the window last kept data from being sent.
    window_full: Option<Instant>,
    /// Counted for the log only.
    waited_for_data: Duration,
    waited_for_window: Duration,
    probes: u32,
    first_seq: u16,
    logged: Instant,
    /// The oldest packet was sent again to make a silent peer speak, and
    /// it has not spoken since.
    probed: bool,
    out_of_order: BTreeMap<u16, Vec<u8>>,
    /// Received in order and not yet taken by the reader.
    inbox: Vec<u8>,
    inbox_taken: usize,
    /// The number of the peer's last packet, once it said it is done.
    peer_end: Option<u16>,
    peer_done: bool,
    /// We have nothing more to send and said so.
    done: bool,
    /// The receive window was told as (nearly) closed.
    told_closed: bool,
    /// The most bytes of data one packet carries to this peer.
    mss: usize,
    sizes: DatagramSearch,
}

enum Step {
    Packet(Option<Packet>),
    FromReader(io::Result<usize>),
    ToReader(io::Result<usize>),
    Timeout,
}

impl Connection {
    fn new(socket: Arc<UdpSocket>, peer: SocketAddr, send_id: u16) -> Self {
        Connection {
            socket,
            offload: None,
            send_id,
            seq: 1,
            ack: 0,
            reply_delay: 0,
            unacked: VecDeque::new(),
            flight: 0,
            window: (3 * MSS) as f64,
            threshold: MAX_WINDOW,
            slow_start: true,
            peer_window: MSS,
            base_delays: [None, None],
            base_rotated: Instant::now(),
            round_trip: None,
            deviation: Duration::ZERO,
            backoff: 1,
            last_decay: Instant::now(),
            duplicate_acks: 0,
            delivered: None,
            heard: Instant::now(),
            window_full: None,
            waited_for_data: Duration::ZERO,
            waited_for_window: Duration::ZERO,
            probes: 0,
            first_seq: 0,
            logged: Instant::now(),
            probed: false,
            out_of_order: BTreeMap::new(),
            inbox: Vec::new(),
            inbox_taken: 0,
            peer_end: None,
            peer_done: false,
            done: false,
            told_closed: false,
            mss: MSS,
            sizes: DatagramSearch::new(&peer),
            peer,
        }
    }

    fn receive_window(&self) -> usize {
        let held: usize = self.out_of_order.values().map(Vec::len).sum();
        RECEIVE_BUFFER.saturating_sub(self.inbox.len() - self.inbox_taken + held)
    }

    fn header(&mut self, kind: u8, connection: u16, seq: u16) -> Header {
        let window = self.receive_window();
        self.told_closed = window < MSS;
        Header { kind, connection, timestamp: now_micros(), delay: self.reply_delay, window: window as u32, seq, ack: self.ack }
    }

    async fn send(&mut self, kind: u8, connection: u16, seq: u16, payload: &[u8]) {
        self.send_filled(kind, connection, seq, payload, None).await;
    }

    /// Sends a packet; with `fill`, padded to that size and whole or not
    /// at all. Returns whether it was handed to the network.
    async fn send_filled(&mut self, kind: u8, connection: u16, seq: u16, payload: &[u8], fill: Option<usize>) -> bool {
        let header = self.header(kind, connection, seq);
        // Packets held out of order are named, so that the peer sends
        // again only what is missing.
        let sack = (kind == ST_STATE && !self.out_of_order.is_empty()).then(|| {
            let mut bits = [0u8; 4];
            for seq in self.out_of_order.keys() {
                let offset = usize::from(seq.wrapping_sub(self.ack).wrapping_sub(2));
                if offset < 32 {
                    bits[offset / 8] |= 1 << (offset % 8);
                }
            }
            bits
        });
        // A datagram that cannot be sent is a datagram lost.
        match fill {
            Some(size) if whole_datagrams(&self.socket, true) => {
                let sent = self.socket.send_to(&encode(&header, sack, payload, Some(size)), self.peer).await;
                whole_datagrams(&self.socket, false);
                sent.is_ok()
            }
            Some(_) => false,
            None => self.socket.send_to(&encode(&header, sack, payload, None), self.peer).await.is_ok(),
        }
    }

    async fn acknowledge(&mut self) {
        self.send(ST_STATE, self.send_id, self.seq, &[]).await;
    }

    async fn transmit(&mut self, index: usize) {
        let packet = &mut self.unacked[index];
        packet.transmissions += 1;
        packet.sent_at = Instant::now();
        packet.resend = false;
        packet.urgent = false;
        if !packet.in_flight {
            packet.in_flight = true;
            self.flight += packet.payload.len().max(1);
        }
        let (kind, seq, first, payload) = (packet.kind, packet.seq, packet.transmissions == 1, std::mem::take(&mut packet.payload));
        match self.sizes.trying {
            // The packet that tries a size goes out padded once. Where
            // not even this host sends that size, it goes out plain.
            Some((trying, size)) if trying == seq && first => {
                if !self.send_filled(kind, self.send_id, seq, &payload, Some(size)).await {
                    self.sizes.settle(size, false);
                    self.send(kind, self.send_id, seq, &payload).await;
                }
            }
            // Sent again, it is taken as lost for its size.
            Some((trying, size)) if trying == seq => {
                self.sizes.settle(size, false);
                self.send(kind, self.send_id, seq, &payload).await;
            }
            _ => {
                self.send(kind, self.send_id, seq, &payload).await;
            }
        }
        self.unacked[index].payload = payload;
    }

    /// Queues a packet with the next number and sends it.
    async fn push(&mut self, kind: u8, payload: Vec<u8>) {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        // A full packet of a transfer under way may try a larger size.
        if kind == ST_DATA && payload.len() == self.mss {
            self.sizes.trying = self.sizes.next(&self.peer).map(|size| (seq, size)).or(self.sizes.trying);
        }
        self.unacked.push_back(Sent {
            seq,
            kind,
            payload,
            sent_at: Instant::now(),
            transmissions: 0,
            in_flight: false,
            resend: false,
            urgent: false,
            acked: false,
            waited: false,
        });
        self.transmit(self.unacked.len() - 1).await;
    }

    /// Queues what was read for the peer, a packet for each stretch of
    /// the packet size, and sends them: together where the system takes
    /// equal datagrams as one, which is one call and one way through the
    /// network stack for all of them.
    async fn push_data(&mut self, data: &[u8]) {
        let together = self.offload.as_ref().map_or(1, |offload| offload.max_gso_segments().min(sent_together()));
        if together < 2 || data.len() <= self.mss {
            return self.push(ST_DATA, data.to_vec()).await;
        }
        // Packets at the end of what is unconfirmed that are not sent yet.
        let mut held = 0;
        for payload in data.chunks(self.mss) {
            let seq = self.seq;
            self.seq = self.seq.wrapping_add(1);
            if payload.len() == self.mss {
                self.sizes.trying = self.sizes.next(&self.peer).map(|size| (seq, size)).or(self.sizes.trying);
            }
            let now = Instant::now();
            self.unacked.push_back(Sent {
                seq,
                kind: ST_DATA,
                payload: payload.to_vec(),
                sent_at: now,
                transmissions: 0,
                in_flight: false,
                resend: false,
                urgent: false,
                acked: false,
                waited: false,
            });
            // A packet that tries a size goes by itself, padded.
            if self.sizes.trying.is_some_and(|(trying, _)| trying == seq) {
                self.send_together(held, 1).await;
                self.transmit(self.unacked.len() - 1).await;
                held = 0;
                continue;
            }
            held += 1;
            if held == together {
                self.send_together(held, 0).await;
                held = 0;
            }
        }
        self.send_together(held, 0).await;
    }

    /// Sends for the first time the `count` packets that end `after`
    /// packets before the end of what is unconfirmed.
    async fn send_together(&mut self, count: usize, after: usize) {
        let first = self.unacked.len() - after - count;
        let offload = match (&self.offload, count) {
            (_, 0) => return,
            (Some(offload), 2..) => offload.clone(),
            _ => {
                for index in first..first + count {
                    self.transmit(index).await;
                }
                return;
            }
        };
        let mut datagrams = Vec::with_capacity(count * (HEADER + self.mss));
        for index in first..first + count {
            let seq = self.unacked[index].seq;
            let header = self.header(ST_DATA, self.send_id, seq);
            let packet = &mut self.unacked[index];
            (packet.transmissions, packet.sent_at, packet.in_flight) = (1, Instant::now(), true);
            self.flight += packet.payload.len().max(1);
            datagrams.extend(encode(&header, None, &packet.payload, None));
        }
        let transmit = quinn_udp::Transmit { destination: self.peer, ecn: None, contents: &datagrams, segment_size: Some(HEADER + self.mss), src_ip: None };
        // Datagrams that cannot be sent are datagrams lost.
        let socket = &self.socket;
        let _ = socket.async_io(tokio::io::Interest::WRITABLE, || offload.send(socket.as_ref().into(), &transmit)).await;
    }

    /// Sends again what was marked for it, as far as the window allows.
    async fn resend(&mut self) {
        for index in 0..self.unacked.len() {
            let packet = &self.unacked[index];
            if !packet.resend || packet.acked {
                continue;
            }
            if !packet.urgent && self.flight > 0 && (self.flight + packet.payload.len()) as f64 > self.window {
                // Those known to be lost further on still go out.
                continue;
            }
            self.transmit(index).await;
        }
    }

    fn timeout(&self) -> Duration {
        let estimate = self.round_trip.map_or(FIRST_TIMEOUT, |round_trip| (round_trip + 4 * self.deviation).max(MIN_TIMEOUT));
        estimate * self.backoff
    }

    /// When the oldest packet under way is taken for lost.
    fn deadline(&self) -> Option<Instant> {
        let waiting = self.unacked.iter().find(|packet| packet.in_flight || packet.resend)?;
        Some(waiting.sent_at + self.timeout())
    }

    /// When to send the oldest packet again, once, because the peer has
    /// said nothing for a few round trips while packets are under way.
    /// A peer that acknowledges in batches says nothing of packets that
    /// follow a gap until it hears more, and the last packets of a
    /// transfer have none after them to give the gap away: without this
    /// both cases wait for the full timeout.
    fn probe_at(&self) -> Option<Instant> {
        if self.probed {
            return None;
        }
        let round_trip = self.round_trip?;
        let oldest = self.unacked.iter().find(|sent| !sent.acked)?;
        Some(oldest.sent_at.max(self.heard) + (round_trip * 2).max(MIN_PROBE_WAIT))
    }

    fn may_send(&self) -> bool {
        let limit = self.window.min(self.peer_window.max(self.mss) as f64);
        !self.done
            && self.unacked.len() < MAX_UNACKED
            && !self.unacked.iter().any(|packet| packet.resend)
            && (self.flight == 0 || (self.flight + self.mss) as f64 <= limit)
    }

    /// Halves the window after a loss, once per round trip at most.
    fn decay(&mut self) {
        if self.last_decay.elapsed() >= self.round_trip.unwrap_or(FIRST_TIMEOUT).max(Duration::from_millis(100)) {
            debug!(window = self.window, flight = self.flight, round_trip = ?self.round_trip, "uTP loss: the window is halved");
            self.window = (self.window / 2.0).max(MIN_WINDOW);
            self.threshold = self.window;
            self.slow_start = false;
            self.last_decay = Instant::now();
        }
    }

    /// How much longer than the quickest packet of late this one took.
    fn queueing_delay(&mut self, sample: u32) -> f64 {
        if self.base_rotated.elapsed() >= Duration::from_secs(60) {
            self.base_delays = [None, self.base_delays[0]];
            self.base_rotated = Instant::now();
        }
        // The clocks of the two sides are unrelated, so the samples are
        // only comparable to each other, and they wrap.
        let less = |a: u32, b: u32| (a.wrapping_sub(b) as i32) < 0;
        if self.base_delays[0].is_none_or(|base| less(sample, base)) {
            self.base_delays[0] = Some(sample);
        }
        let base = match self.base_delays {
            [Some(now), Some(before)] if less(before, now) => before,
            [Some(now), _] => now,
            _ => sample,
        };
        f64::from(sample.wrapping_sub(base).min(10_000_000))
    }

    /// Takes what a packet acknowledges. Returns `false` if it says
    /// nothing new and names nothing as lost.
    fn on_ack(&mut self, packet: &Packet) {
        let header = &packet.header;
        // An acknowledgement of something never sent is not one.
        if !not_after(header.ack, self.seq.wrapping_sub(1)) {
            return;
        }
        self.peer_window = header.window as usize;
        let flight_before = self.flight;
        let (mut acked_bytes, mut sample) = (0usize, None);
        while self.unacked.front().is_some_and(|sent| not_after(sent.seq, header.ack)) {
            let sent = self.unacked.pop_front().expect("checked");
            if let Some((trying, size)) = self.sizes.trying
                && trying == sent.seq
            {
                // Sent once and arrived: the path carries that size.
                self.sizes.settle(size, sent.transmissions == 1);
                self.mss = self.sizes.floor - HEADER;
            }
            self.delivered = Some(self.delivered.map_or(sent.sent_at, |at| at.max(sent.sent_at)));
            let size = sent.payload.len().max(1);
            if sent.in_flight {
                self.flight -= size;
            }
            if !sent.acked {
                acked_bytes += size;
            }
            // Only a packet sent once and acknowledged straight away tells
            // how long the round trip is: one that waited behind a gap, or
            // through a timeout, tells how long that lasted.
            if sent.transmissions == 1 && !sent.acked && !sent.waited {
                sample = Some(sent.sent_at.elapsed());
            }
        }
        // Packets the peer holds beyond a gap.
        if let Some(bits) = &packet.sack {
            for offset in 0..bits.len() * 8 {
                if bits[offset / 8] & (1 << (offset % 8)) == 0 {
                    continue;
                }
                // The first bit stands for the packet after the missing one,
                // counted from the number this packet acknowledges. That
                // need not be where our list begins: an acknowledgement
                // may arrive after a later one.
                let Some(oldest) = self.unacked.front().map(|sent| sent.seq) else { break };
                let seq = header.ack.wrapping_add(2).wrapping_add(offset as u16);
                let Some(sent) = self.unacked.get_mut(usize::from(seq.wrapping_sub(oldest))) else { continue };
                if !sent.acked {
                    self.delivered = Some(self.delivered.map_or(sent.sent_at, |at| at.max(sent.sent_at)));
                    sent.acked = true;
                    sent.resend = false;
                    sent.urgent = false;
                    let size = sent.payload.len().max(1);
                    acked_bytes += size;
                    if sent.in_flight {
                        sent.in_flight = false;
                        self.flight -= size;
                    }
                }
            }
        }
        let mut lost = false;
        // The peer lacks the packet after the one it acknowledges, and of
        // the 32 that follow it names those it holds. One of these is
        // lost, not late, if three sent after it have arrived, or if it
        // was sent a good while before a packet that has arrived, which
        // is how the next stretch of a long gap is found once the first
        // has been sent again. What is lost goes out again at once.
        let margin = self.round_trip.map_or(Duration::from_millis(10), |round_trip| round_trip / 4).min(Duration::from_millis(100));
        let current = self.unacked.front().is_some_and(|sent| sent.seq == header.ack.wrapping_add(1));
        if let (true, Some(delivered)) = (current, self.delivered) {
            // The peer says how far its naming reaches; without any, 32 packets.
            let named_to = packet.sack.as_ref().map_or(32, |bits| bits.len() * 8);
            let horizon = self.unacked.len().min(1 + named_to);
            let mut held_after = self.unacked.iter().take(horizon).filter(|sent| sent.acked).count();
            for sent in self.unacked.iter_mut().take(horizon) {
                if sent.acked {
                    held_after -= 1;
                    continue;
                }
                let overtaken = sent.transmissions == 1 && held_after >= 3;
                if sent.resend || !(overtaken || sent.sent_at + margin < delivered) {
                    continue;
                }
                sent.resend = true;
                sent.urgent = true;
                if sent.in_flight {
                    sent.in_flight = false;
                    self.flight -= sent.payload.len().max(1);
                }
                lost = true;
            }
        }
        // The same acknowledgement three times says the same of the first, without naming packets.
        if current && acked_bytes == 0 && header.kind == ST_STATE && packet.sack.is_none() {
            self.duplicate_acks += 1;
            if self.duplicate_acks == 3
                && let Some(sent) = self.unacked.front_mut().filter(|sent| !sent.resend)
            {
                sent.resend = true;
                sent.urgent = true;
                if sent.in_flight {
                    sent.in_flight = false;
                    self.flight -= sent.payload.len().max(1);
                }
                lost = true;
            }
        }
        if lost {
            self.unacked.iter_mut().for_each(|sent| sent.waited = true);
            self.decay();
        }
        if acked_bytes == 0 {
            return;
        }
        self.duplicate_acks = 0;
        self.backoff = 1;
        if let Some(sample) = sample {
            match self.round_trip {
                None => (self.round_trip, self.deviation) = (Some(sample), sample / 2),
                Some(round_trip) => {
                    let difference = round_trip.abs_diff(sample);
                    self.deviation = (self.deviation * 3 + difference) / 4;
                    self.round_trip = Some((round_trip * 7 + sample) / 8);
                }
            }
        }
        // LEDBAT: the window grows while packets take little longer than
        // the quickest did, and shrinks when they queue up somewhere.
        let delay = self.queueing_delay(header.delay);
        // The window grows only while it is what holds the sender back.
        // Acknowledgements come in clusters, and from the second on the
        // window has room that there was no time yet to fill: what counts
        // is whether it was full within the last round trip or so.
        let lately = self.round_trip.map_or(FIRST_TIMEOUT, |round_trip| round_trip * 2).max(Duration::from_millis(20));
        let limited = (flight_before + 2 * self.mss) as f64 >= self.window || self.window_full.is_some_and(|at| at.elapsed() <= lately);
        if self.slow_start {
            if limited {
                self.window += acked_bytes as f64;
            }
            if delay > 0.9 * TARGET_DELAY || self.window >= self.threshold {
                self.slow_start = false;
            }
        } else {
            let off_target = ((TARGET_DELAY - delay) / TARGET_DELAY).clamp(-1.0, 1.0);
            let share = (acked_bytes as f64 / self.window).min(1.0);
            let change = MAX_INCREASE * off_target * share;
            if change < 0.0 || limited {
                self.window += change;
            }
        }
        self.window = self.window.clamp(MIN_WINDOW, MAX_WINDOW);
        tracing::trace!(
            window = self.window,
            delay,
            slow_start = self.slow_start,
            limited,
            acked_bytes,
            flight = self.flight,
            peer_window = self.peer_window,
            "uTP ack"
        );
    }

    /// Takes the data of a packet. Returns whether an acknowledgement is due.
    fn on_data(&mut self, packet: Packet) -> bool {
        let header = packet.header;
        if header.kind != ST_DATA && header.kind != ST_FIN {
            return false;
        }
        if header.kind == ST_FIN {
            self.peer_end = Some(header.seq);
        }
        let next = self.ack.wrapping_add(1);
        if header.seq == next {
            if packet.payload.len() > self.receive_window() {
                return true; // no room: it will be sent again
            }
            self.inbox.extend(packet.payload);
            self.ack = header.seq;
            while let Some(payload) = self.out_of_order.remove(&self.ack.wrapping_add(1)) {
                self.inbox.extend(payload);
                self.ack = self.ack.wrapping_add(1);
            }
        } else if !not_after(header.seq, self.ack) {
            let ahead = usize::from(header.seq.wrapping_sub(next));
            if ahead < MAX_OUT_OF_ORDER && self.out_of_order.len() < MAX_OUT_OF_ORDER && packet.payload.len() <= self.receive_window() {
                self.out_of_order.entry(header.seq).or_insert(packet.payload);
            }
        }
        if self.peer_end == Some(self.ack) {
            self.peer_done = true;
        }
        true
    }

    /// The initiating side: asks for the connection, then runs it.
    async fn initiate(&mut self, receive_id: u16, mut packets: mpsc::Receiver<Packet>, local: Stream, connected: oneshot::Sender<io::Result<()>>) {
        let mut wait = FIRST_TIMEOUT;
        for _ in 0..SYN_ATTEMPTS {
            self.send(ST_SYN, receive_id, 1, &[]).await;
            let answered = tokio::time::timeout(wait, async {
                loop {
                    match packets.recv().await {
                        Some(packet) if packet.header.kind == ST_STATE => return Some(packet),
                        Some(packet) if packet.header.kind == ST_RESET => return None,
                        Some(_) => {}
                        None => return None,
                    }
                }
            })
            .await;
            match answered {
                Ok(Some(answer)) => {
                    // Its first packet of data carries the number it answered with.
                    self.ack = answer.header.seq.wrapping_sub(1);
                    self.seq = 2;
                    self.peer_window = answer.header.window as usize;
                    self.reply_delay = now_micros().wrapping_sub(answer.header.timestamp);
                    if connected.send(Ok(())).is_err() {
                        return;
                    }
                    return self.run(packets, local).await;
                }
                Ok(None) => {
                    let _ = connected.send(Err(io::ErrorKind::ConnectionRefused.into()));
                    return;
                }
                Err(_) => wait *= 2,
            }
        }
        let _ = connected.send(Err(io::ErrorKind::TimedOut.into()));
    }

    /// The accepting side: answers, and once data follows hands the
    /// connection on and runs it.
    async fn accept(&mut self, mut packets: mpsc::Receiver<Packet>, accepted: mpsc::Sender<(Stream, SocketAddr)>) {
        self.acknowledge().await;
        let patience = tokio::time::sleep(ACCEPT_PATIENCE);
        tokio::pin!(patience);
        let first = loop {
            tokio::select! {
                _ = &mut patience => return,
                packet = packets.recv() => match packet {
                    Some(packet) if packet.header.kind == ST_SYN => self.acknowledge().await,
                    Some(packet) if packet.header.kind == ST_DATA => break packet,
                    Some(packet) if packet.header.kind == ST_STATE => {}
                    _ => return,
                },
            }
        };
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        if accepted.try_send((theirs, self.peer)).is_err() {
            return self.send(ST_RESET, self.send_id, self.seq, &[]).await;
        }
        self.handle(first, &mut packets).await;
        self.run(packets, ours).await;
    }

    /// Handles one packet of an open connection. Returns `false` if the
    /// peer ended the connection abruptly.
    async fn handle(&mut self, packet: Packet, packets: &mut mpsc::Receiver<Packet>) -> bool {
        if packet.header.kind == ST_RESET {
            return false;
        }
        if packet.header.kind == ST_SYN {
            return true;
        }
        self.reply_delay = now_micros().wrapping_sub(packet.header.timestamp);
        self.heard = Instant::now();
        self.probed = false;
        tracing::trace!(kind = packet.header.kind, ack = packet.header.ack, seq = packet.header.seq, sack = ?packet.sack, front = ?self.unacked.front().map(|sent| sent.seq), unacked = self.unacked.len(), flight = self.flight, "uTP in");
        self.on_ack(&packet);
        let mut owed = self.on_data(packet);
        // Packets that arrived together are answered together: one
        // acknowledgement says all that several would, and every one
        // sent is a system call here and a packet to handle there.
        for _ in 1..ACK_TOGETHER {
            let Ok(next) = packets.try_recv() else { break };
            if next.header.kind == ST_RESET {
                return false;
            }
            if next.header.kind == ST_SYN {
                continue;
            }
            self.reply_delay = now_micros().wrapping_sub(next.header.timestamp);
            self.on_ack(&next);
            owed |= self.on_data(next);
        }
        if owed {
            self.acknowledge().await;
        }
        self.resend().await;
        true
    }

    async fn run(&mut self, mut packets: mpsc::Receiver<Packet>, local: Stream) {
        self.first_seq = self.seq;
        let (mut from_reader, mut to_reader) = tokio::io::split(local);
        let mut buf = vec![0u8; (TOP_DATAGRAM_V4 - HEADER) * SENT_TOGETHER];
        let mut reader_gone = false;
        let clean = loop {
            if self.done && self.unacked.is_empty() {
                break true;
            }
            // The peer said it is done and the reader has it all: the reader is told.
            if self.peer_done && self.inbox_taken == self.inbox.len() && !reader_gone {
                let _ = to_reader.shutdown().await;
                reader_gone = true;
            }
            let pending = &self.inbox[self.inbox_taken..];
            let (could_send, waiting_since) = (self.may_send(), Instant::now());
            let mss = self.mss;
            // As many packets are read for as the window has room for,
            // where they can go out together.
            let room = (self.window.min(self.peer_window as f64) - self.flight as f64) / mss as f64;
            let read = mss * if self.offload.is_some() { (room as usize).clamp(1, sent_together()) } else { 1 };
            if !self.done && (self.flight + mss) as f64 > self.window {
                self.window_full = Some(waiting_since);
            }
            let (timeout_at, probe_at) = (self.deadline(), self.probe_at());
            let probe_first = probe_at.is_some_and(|probe| timeout_at.is_none_or(|timeout| probe < timeout));
            let deadline = if probe_first { probe_at } else { timeout_at };
            let step = tokio::select! {
                packet = packets.recv() => Step::Packet(packet),
                read = from_reader.read(&mut buf[..read]), if self.may_send() => Step::FromReader(read),
                written = to_reader.write(pending), if !pending.is_empty() && !reader_gone => Step::ToReader(written),
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now).into()), if deadline.is_some() => Step::Timeout,
            };
            // For the record of where the time went: with room in the
            // window there was nothing to send, or there was no room.
            if !self.unacked.is_empty() || !could_send {
                let waited = waiting_since.elapsed();
                if could_send { self.waited_for_data += waited } else { self.waited_for_window += waited }
            }
            if self.heard.duration_since(self.logged) >= Duration::from_secs(5) {
                self.logged = self.heard;
                debug!(sent = self.seq.wrapping_sub(self.first_seq), packet = self.mss, for_data = ?self.waited_for_data, for_window = ?self.waited_for_window, probes = self.probes, window = self.window, "a uTP connection so far");
            }
            match step {
                Step::Packet(Some(packet)) => {
                    if !self.handle(packet, &mut packets).await {
                        break true; // the peer is gone; there is no one to tell
                    }
                }
                Step::Packet(None) => break false,
                // Nothing more to send: said with a packet of its own, which is acknowledged like data.
                Step::FromReader(Ok(0)) | Step::FromReader(Err(_)) => {
                    self.done = true;
                    self.push(ST_FIN, Vec::new()).await;
                }
                Step::FromReader(Ok(n)) => self.push_data(&buf[..n]).await,
                Step::ToReader(Ok(n)) if n > 0 => {
                    self.inbox_taken += n;
                    if self.inbox_taken == self.inbox.len() {
                        self.inbox.clear();
                        self.inbox_taken = 0;
                    } else if self.inbox_taken > RECEIVE_BUFFER / 2 {
                        self.inbox.drain(..self.inbox_taken);
                        self.inbox_taken = 0;
                    }
                    // The peer stopped at a closed window and must hear that it opened.
                    if self.told_closed && self.receive_window() >= MSS {
                        self.acknowledge().await;
                    }
                }
                // The reader went away without reading everything.
                Step::ToReader(_) => break false,
                Step::Timeout if probe_first => {
                    self.probed = true;
                    self.probes += 1;
                    self.unacked.iter_mut().for_each(|sent| sent.waited = true);
                    if let Some(oldest) = self.unacked.iter().position(|sent| !sent.acked) {
                        self.transmit(oldest).await;
                    }
                }
                Step::Timeout => {
                    if self.unacked.front().is_some_and(|sent| sent.transmissions >= MAX_TRANSMISSIONS) {
                        debug!("a uTP connection timed out");
                        break false;
                    }
                    debug!(window = self.window, flight = self.flight, unacked = self.unacked.len(), backoff = self.backoff, timeout = ?self.timeout(), "a uTP timeout");
                    // Everything under way is taken for lost, and the window starts anew.
                    // What the peer named as held is no longer relied on
                    // either: it names it again if it still holds it.
                    for sent in self.unacked.iter_mut() {
                        sent.in_flight = false;
                        sent.acked = false;
                        sent.resend = true;
                        sent.urgent = false;
                        sent.waited = true;
                    }
                    self.flight = 0;
                    self.threshold = (self.window / 2.0).max(MIN_WINDOW);
                    self.window = MIN_WINDOW;
                    self.slow_start = true;
                    self.backoff = (self.backoff * 2).min(MAX_BACKOFF);
                    self.resend().await;
                }
            }
        };
        debug!(sent = self.seq.wrapping_sub(self.first_seq), packet = self.mss, for_data = ?self.waited_for_data, for_window = ?self.waited_for_window, probes = self.probes, "a uTP connection ended; time it waited with packets under way");
        if !clean {
            self.send(ST_RESET, self.send_id, self.seq, &[]).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_round_trip_and_junk_is_refused() {
        let header = Header { kind: ST_DATA, connection: 0x1234, timestamp: 7, delay: 9, window: 1 << 20, seq: 65535, ack: 3 };
        let plain = encode(&header, None, b"payload", None);
        assert_eq!(plain.len(), HEADER + 7);
        assert_eq!(plain[0], 0x01);
        assert_eq!(decode(&plain), Some(Packet { header, sack: None, payload: b"payload".to_vec() }));
        let state = Header { kind: ST_STATE, ..header };
        let with_sack = encode(&state, Some([0b101, 0, 0, 0x80]), &[], None);
        assert_eq!((with_sack[0], with_sack[1]), (0x21, EXT_SACK));
        assert_eq!(decode(&with_sack), Some(Packet { header: state, sack: Some(vec![0b101, 0, 0, 0x80]), payload: Vec::new() }));

        // An extension we do not know is passed over.
        let mut unknown = plain[..HEADER].to_vec();
        unknown[1] = 7;
        unknown.extend([0, 2, 0xaa, 0xbb]);
        unknown.extend(b"data");
        assert_eq!(decode(&unknown).map(|packet| packet.payload), Some(b"data".to_vec()));

        let mut cut = plain[..HEADER].to_vec();
        cut[1] = EXT_SACK;
        cut.extend([0, 9, 1]);
        for bad in [&plain[..HEADER - 1], &[0x02; HEADER][..], &[0x51; HEADER][..], b"d1:ad2:id20:", &cut[..]] {
            assert_eq!(decode(bad), None, "{bad:?}");
        }
        assert!(not_after(5, 5) && not_after(65535, 2) && !not_after(2, 65535) && not_after(10, 500));
    }

    /// Two endpoints and, between them, a network that loses, repeats and
    /// reorders datagrams. Returns the two sides and the relay's address
    /// as each side sees the other.
    async fn pair(loss: f64) -> (Arc<Utp>, Arc<Utp>, mpsc::Receiver<(Stream, SocketAddr)>, SocketAddr, Vec<JoinHandle<()>>) {
        let bind = || async { Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()) };
        let (socket_a, socket_b, relay) = (bind().await, bind().await, bind().await);
        let (addr_a, addr_b, relay_addr) = (socket_a.local_addr().unwrap(), socket_b.local_addr().unwrap(), relay.local_addr().unwrap());
        let (a, _unused) = Utp::new(Some(socket_a.clone()), None, false);
        let (b, incoming) = Utp::new(Some(socket_b.clone()), None, false);
        let mut tasks = vec![a.serve(socket_a), b.serve(socket_b)];
        tasks.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let mut held: Option<(Vec<u8>, SocketAddr)> = None;
            loop {
                let (n, from) = relay.recv_from(&mut buf).await.unwrap();
                let to = if from == addr_a { addr_b } else { addr_a };
                let chance: f64 = rand::random();
                if chance < loss {
                    continue;
                }
                if chance < loss * 2.0 {
                    // Held back until the next datagram has passed.
                    if let Some((late, to)) = held.replace((buf[..n].to_vec(), to)) {
                        relay.send_to(&late, to).await.unwrap();
                    }
                    continue;
                }
                relay.send_to(&buf[..n], to).await.unwrap();
                if chance > 1.0 - loss {
                    relay.send_to(&buf[..n], to).await.unwrap();
                }
                if let Some((late, to)) = held.take() {
                    relay.send_to(&late, to).await.unwrap();
                }
            }
        }));
        (a, b, incoming, relay_addr, tasks)
    }

    fn pattern(len: usize, salt: u8) -> Vec<u8> {
        (0..len).map(|at| (at as u32).wrapping_mul(2_654_435_761).to_be_bytes()[0] ^ salt).collect()
    }

    /// Sends `size` bytes each way at once and checks that both arrive whole.
    async fn exchange(loss: f64, size: usize) {
        let (a, _b, mut incoming, relay, tasks) = pair(loss).await;
        let (to_b, to_a) = (pattern(size, 1), pattern(size, 2));
        let accepting = tokio::spawn({
            let (expected, answer) = (to_b.clone(), to_a.clone());
            async move {
                let (mut stream, _) = incoming.recv().await.unwrap();
                let (mut reader, mut writer) = tokio::io::split(&mut stream);
                let mut received = vec![0u8; expected.len()];
                let (read, written) = tokio::join!(reader.read_exact(&mut received), writer.write_all(&answer));
                read.unwrap();
                written.unwrap();
                assert!(received == expected, "the accepting side read other bytes than were sent");
                // Nothing follows: the stream ends when the other side is done.
                assert_eq!(reader.read(&mut [0u8; 16]).await.unwrap(), 0);
            }
        });
        // A request to connect is sent three times and then given up,
        // which on this path happens about once in several hundred
        // attempts. What is tested here is what follows, so it is asked
        // again; a request that failed was never handed to the other side.
        let mut stream = loop {
            match a.connect(relay).await {
                Ok(stream) => break stream,
                Err(error) if error.kind() == io::ErrorKind::TimedOut && loss > 0.0 => continue,
                Err(error) => panic!("could not connect: {error}"),
            }
        };
        {
            let (mut reader, mut writer) = tokio::io::split(&mut stream);
            let mut received = vec![0u8; size];
            let (read, written) = tokio::join!(reader.read_exact(&mut received), writer.write_all(&to_b));
            read.unwrap();
            written.unwrap();
            assert!(received == to_a, "the connecting side read other bytes than were sent");
        }
        drop(stream);
        tokio::time::timeout(Duration::from_secs(60), accepting).await.expect("the transfer did not end").unwrap();
        tasks.into_iter().for_each(|task| task.abort());
    }

    /// Not a test: how fast one connection carries bytes one way between
    /// two sockets of this host, and what processor time both ends take
    /// for it together. `cargo test --release -p athelion-core --lib
    /// utp::tests::measures -- --ignored --nocapture`, with the size in
    /// MiB in `ATHELION_BENCH_MIB`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "a measurement, run by hand"]
    async fn measures_a_transfer_one_way() {
        fn ticks() -> (u64, u64) {
            let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
            let fields: Vec<&str> = stat.rsplit(')').next().unwrap_or("").split_whitespace().collect();
            let field = |at: usize| fields.get(at).and_then(|field| field.parse().ok()).unwrap_or(0);
            (field(11), field(12))
        }
        let size = std::env::var("ATHELION_BENCH_MIB").ok().and_then(|size| size.parse().ok()).unwrap_or(256usize) << 20;
        let bind = || async { Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()) };
        let (socket_a, socket_b) = (bind().await, bind().await);
        let addr_b = socket_b.local_addr().unwrap();
        let (a, _unused) = Utp::new(Some(socket_a.clone()), None, false);
        let (b, mut incoming) = Utp::new(Some(socket_b.clone()), None, false);
        let tasks = [a.serve(socket_a), b.serve(socket_b)];
        let receiving = tokio::spawn(async move {
            let (mut stream, _) = incoming.recv().await.unwrap();
            let (mut buf, mut total) = (vec![0u8; 1 << 16], 0usize);
            loop {
                match stream.read(&mut buf).await.unwrap() {
                    0 => break total,
                    n => total += n,
                }
            }
        });
        let mut stream = a.connect(addr_b).await.unwrap();
        let chunk = pattern(1 << 16, 3);
        let (before, started) = (ticks(), Instant::now());
        for _ in 0..size / chunk.len() {
            stream.write_all(&chunk).await.unwrap();
        }
        stream.shutdown().await.unwrap();
        assert_eq!(receiving.await.unwrap(), size);
        let (after, took) = (ticks(), started.elapsed().as_secs_f64());
        let mib = (size >> 20) as f64;
        let (user, system) = ((after.0 - before.0) as f64 / 100.0, (after.1 - before.1) as f64 / 100.0);
        println!(
            "{mib} MiB in {took:.2} s: {:.0} MiB/s; user {user:.2} s, system {system:.2} s; {:.1} ms of processor time a MiB",
            mib / took,
            (user + system) * 1000.0 / mib
        );
        tasks.into_iter().for_each(|task| task.abort());
    }

    /// Not a test either: the same between two hosts, each running this
    /// with its part. One waits (`ATHELION_BENCH_LISTEN=<address:port>`),
    /// the other connects (`ATHELION_BENCH_PEER=<address:port>`) and
    /// sends, or with `ATHELION_BENCH_TAKE` set has the one waiting send.
    /// Each prints its own rate and processor time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "a measurement, run by hand"]
    async fn measures_a_transfer_between_hosts() {
        fn ticks() -> u64 {
            let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
            let fields: Vec<&str> = stat.rsplit(')').next().unwrap_or("").split_whitespace().collect();
            (11..=12).map(|at| fields.get(at).and_then(|field| field.parse::<u64>().ok()).unwrap_or(0)).sum()
        }
        async fn send(stream: &mut Stream, size: usize) {
            let chunk = pattern(1 << 16, 3);
            for _ in 0..size / chunk.len() {
                stream.write_all(&chunk).await.unwrap();
            }
            stream.shutdown().await.unwrap();
            // Until the other end has said that it has everything.
            let _ = stream.read(&mut [0u8; 1]).await;
        }
        async fn take(stream: &mut Stream, size: usize) {
            let (mut buf, mut total) = (vec![0u8; 1 << 16], 0usize);
            while total < size {
                match stream.read(&mut buf).await.unwrap() {
                    0 => break,
                    n => total += n,
                }
            }
            assert_eq!(total, size);
            let _ = stream.shutdown().await;
        }
        let size = std::env::var("ATHELION_BENCH_MIB").ok().and_then(|size| size.parse().ok()).unwrap_or(256usize) << 20;
        let (listen, peer) = (std::env::var("ATHELION_BENCH_LISTEN").ok(), std::env::var("ATHELION_BENCH_PEER").ok());
        let local: SocketAddr = listen.as_deref().unwrap_or("0.0.0.0:0").parse().unwrap();
        let socket = Arc::new(UdpSocket::bind(local).await.unwrap());
        let (v4, v6) = if local.is_ipv4() { (Some(socket.clone()), None) } else { (None, Some(socket.clone())) };
        let (utp, mut incoming) = Utp::new(v4, v6, false);
        let serving = utp.serve(socket);
        // Where a firewall lets in only what answers: the one waiting
        // sends first (`ATHELION_BENCH_OPEN=<address:port>` of the other).
        if let Ok(other) = std::env::var("ATHELION_BENCH_OPEN") {
            utp.open_path(other.parse().unwrap());
        }
        let (mut stream, sends, size) = match peer {
            Some(peer) => {
                let mut stream = utp.connect(peer.parse().unwrap()).await.unwrap();
                let takes = std::env::var("ATHELION_BENCH_TAKE").is_ok();
                stream.write_all(&[u8::from(takes)]).await.unwrap();
                stream.write_all(&(size as u64).to_be_bytes()).await.unwrap();
                (stream, !takes, size)
            }
            None => {
                let (mut stream, _) = incoming.recv().await.unwrap();
                let mut said = [0u8; 9];
                stream.read_exact(&mut said).await.unwrap();
                (stream, said[0] == 1, u64::from_be_bytes(said[1..].try_into().unwrap()) as usize)
            }
        };
        let (before, started) = (ticks(), Instant::now());
        match sends {
            true => send(&mut stream, size).await,
            false => take(&mut stream, size).await,
        }
        let (took, used) = (started.elapsed().as_secs_f64(), (ticks() - before) as f64 / 100.0);
        let mib = (size >> 20) as f64;
        println!(
            "{} {mib} MiB in {took:.2} s: {:.1} MiB/s; {used:.2} s of processor time, {:.1} ms a MiB",
            if sends { "sent" } else { "took" },
            mib / took,
            used * 1000.0 / mib
        );
        serving.abort();
    }

    /// An acknowledgement that arrives after a later one names packets
    /// by its own number. Taken by position in what is still unconfirmed,
    /// it would mark as arrived a packet the peer never saw, which would
    /// then never be sent again.
    #[tokio::test]
    async fn reads_a_late_acknowledgement_by_its_own_number() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut connection = Connection::new(socket, peer.local_addr().unwrap(), 7);
        connection.window = MAX_WINDOW;
        for _ in 0..6 {
            connection.push(ST_DATA, vec![0u8; 100]).await;
        }
        let first = connection.unacked[0].seq;
        let state = |ack: u16, sack: Option<Vec<u8>>| Packet {
            header: Header { kind: ST_STATE, connection: 7, timestamp: 0, delay: 0, window: 1 << 20, seq: 1, ack },
            sack,
            payload: Vec::new(),
        };
        let held = |connection: &Connection| connection.unacked.iter().filter(|sent| sent.acked).map(|sent| sent.seq.wrapping_sub(first)).collect::<Vec<_>>();
        // The first three have arrived.
        connection.on_ack(&state(first.wrapping_add(2), None));
        assert_eq!(connection.unacked.len(), 3);
        // Then one from before: the first had arrived, the third was held.
        connection.on_ack(&state(first, Some(vec![1, 0, 0, 0])));
        assert_eq!(held(&connection), [0u16; 0], "nothing still unconfirmed was named");
        // One that is current names the sixth, and a late one the fifth.
        connection.on_ack(&state(first.wrapping_add(2), Some(vec![2, 0, 0, 0])));
        assert_eq!(held(&connection), [5]);
        connection.on_ack(&state(first.wrapping_add(1), Some(vec![2, 0, 0, 0])));
        assert_eq!(held(&connection), [4, 5]);
        // The fourth is the one still to come: under way, or about to be sent again.
        assert!(!connection.unacked[0].acked && connection.deadline().is_some());
    }

    /// A connection with `count` packets of data sent, and a maker of
    /// the peer's acknowledgements.
    async fn sending(count: usize) -> (Connection, u16, impl Fn(u16, Option<Vec<u8>>) -> Packet) {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut connection = Connection::new(socket, peer.local_addr().unwrap(), 7);
        connection.window = MAX_WINDOW;
        for _ in 0..count {
            connection.push(ST_DATA, vec![0u8; 100]).await;
        }
        let first = connection.unacked.front().map_or(connection.seq, |sent| sent.seq);
        let state = |ack: u16, sack: Option<Vec<u8>>| Packet {
            header: Header { kind: ST_STATE, connection: 7, timestamp: 0, delay: 0, window: 1 << 20, seq: 1, ack },
            sack,
            payload: Vec::new(),
        };
        (connection, first, state)
    }

    #[test]
    fn pads_a_packet_to_any_size_it_is_asked_for() {
        let header = Header { kind: ST_DATA, connection: 1, timestamp: 2, delay: 3, window: 4, seq: 5, ack: 6 };
        let payload = vec![7u8; 1200];
        for size in (HEADER + 1200..=TOP_DATAGRAM_V4).chain([2000, 3000]) {
            for sack in [None, Some([1, 2, 3, 4])] {
                let packet = encode(&header, sack, &payload, Some(size));
                let plain = HEADER + 1200 + if sack.is_some() { 6 } else { 0 };
                // A single byte cannot be filled, and nothing is cut off.
                let expected = if size < plain + 2 { plain } else { size };
                assert_eq!(packet.len(), expected, "asked for {size}");
                let read = decode(&packet).unwrap();
                assert_eq!((read.header, read.sack, read.payload.len()), (header, sack.map(|bits| bits.to_vec()), 1200));
            }
        }
    }

    #[tokio::test]
    async fn finds_the_largest_packet_by_padded_ones_and_loses_nothing_when_one_is_lost() {
        let (mut connection, _, state) = sending(0).await;
        let full = |connection: &Connection| vec![0u8; connection.mss];
        // The first full packet tries the size of an ordinary network.
        connection.push(ST_DATA, full(&connection)).await;
        let first = connection.unacked[0].seq;
        assert_eq!(connection.sizes.trying, Some((first, TOP_DATAGRAM_V4)));
        // Others meanwhile go out as they are.
        connection.push(ST_DATA, full(&connection)).await;
        assert_eq!(connection.sizes.trying, Some((first, TOP_DATAGRAM_V4)));
        // It arrives: packets carry that much from now on, and the search rests.
        connection.on_ack(&state(first.wrapping_add(1), None));
        assert_eq!((connection.mss, connection.sizes.trying), (TOP_DATAGRAM_V4 - HEADER, None));
        connection.push(ST_DATA, full(&connection)).await;
        assert!(connection.sizes.trying.is_none() && connection.sizes.rest_until.is_some());

        // On a path that carries less, the padded packet is lost and
        // sent again as it is; the next try is half-way.
        let (mut connection, _, state) = sending(0).await;
        connection.push(ST_DATA, full(&connection)).await;
        let first = connection.unacked[0].seq;
        connection.unacked[0].resend = true;
        connection.unacked[0].urgent = true;
        connection.resend().await;
        assert_eq!((connection.sizes.trying, connection.sizes.ceiling), (None, TOP_DATAGRAM_V4 - 1));
        // Its acknowledgement now says nothing about the size.
        connection.on_ack(&state(first, None));
        assert_eq!(connection.mss, MSS);
        connection.push(ST_DATA, full(&connection)).await;
        let half = (HEADER + MSS + TOP_DATAGRAM_V4 - 1).div_ceil(2);
        assert_eq!(connection.sizes.trying, Some((first.wrapping_add(1), half)));
        connection.on_ack(&state(first.wrapping_add(1), None));
        assert_eq!(connection.mss, half - HEADER);
        // The search narrows until it is close enough, then rests.
        for _ in 0..12 {
            connection.push(ST_DATA, full(&connection)).await;
            let last = connection.unacked.back().unwrap().seq;
            if connection.sizes.trying.is_some() {
                connection.unacked.back_mut().unwrap().resend = true;
                connection.resend().await;
            }
            connection.on_ack(&state(last, None));
        }
        assert!(connection.sizes.rest_until.is_some() && connection.sizes.ceiling - connection.sizes.floor < DATAGRAM_SEARCH_STEP);
        assert_eq!(connection.mss, half - HEADER, "every larger size was lost");
    }

    fn marked(connection: &Connection, first: u16) -> Vec<u16> {
        connection.unacked.iter().filter(|sent| sent.resend && sent.urgent).map(|sent| sent.seq.wrapping_sub(first)).collect()
    }

    /// A packet is taken for lost when three sent after it have arrived,
    /// however little time has passed, and sent again whatever the window.
    #[tokio::test]
    async fn sends_again_what_three_later_packets_overtook() {
        let (mut connection, first, state) = sending(40).await;
        // The first arrived; of the rest the peer holds the fourth and fifth.
        connection.on_ack(&state(first, Some(vec![0b0000_0110, 0, 0, 0])));
        assert_eq!(marked(&connection, first), [0u16; 0], "two are not enough");
        // Then the sixth too: the second and third are lost, not the seventh, which nothing overtook.
        connection.on_ack(&state(first, Some(vec![0b0000_1110, 0, 0, 0])));
        assert_eq!(marked(&connection, first), [1, 2]);
        connection.window = MIN_WINDOW;
        let before = (connection.unacked[0].transmissions, connection.unacked[1].transmissions, connection.unacked[5].transmissions);
        connection.resend().await;
        let after = (connection.unacked[0].transmissions, connection.unacked[1].transmissions, connection.unacked[5].transmissions);
        assert_eq!((before, after), ((1, 1, 1), (2, 2, 1)), "sent again though the window is full");
        assert!(connection.window < MAX_WINDOW, "and the window is cut");
    }

    /// When a packet sent again has arrived, those from before it that
    /// the peer still lacks are lost as well: the next stretch of a long
    /// gap is mended on each acknowledgement, as far as the peer can name.
    #[tokio::test]
    async fn mends_a_long_gap_stretch_by_stretch() {
        let (mut connection, first, state) = sending(80).await;
        connection.round_trip = Some(Duration::from_millis(4));
        tokio::time::sleep(Duration::from_millis(5)).await;
        // The oldest is sent again and arrives; nothing else has.
        connection.transmit(0).await;
        connection.on_ack(&state(first, None));
        assert_eq!(marked(&connection, first), (1..=33).collect::<Vec<u16>>(), "the one missing and the 32 the peer could have named");
        // A peer that names more is believed further.
        let (mut connection, first, state) = sending(80).await;
        connection.round_trip = Some(Duration::from_millis(4));
        tokio::time::sleep(Duration::from_millis(5)).await;
        connection.transmit(0).await;
        connection.on_ack(&state(first, Some(vec![0; 8])));
        assert_eq!(marked(&connection, first).len(), 65);
        // What was only just sent is not judged.
        let (mut connection, first, state) = sending(80).await;
        connection.round_trip = Some(Duration::from_millis(400));
        connection.transmit(0).await;
        connection.on_ack(&state(first, None));
        assert_eq!(marked(&connection, first), [0u16; 0]);
    }

    /// A peer that falls silent with packets under way is sent the oldest
    /// again after a few round trips, once, well before the timeout.
    #[tokio::test]
    async fn probes_a_silent_peer_before_the_timeout() {
        let (mut connection, first, state) = sending(10).await;
        assert!(connection.probe_at().is_none(), "not before the round trip is known");
        connection.on_ack(&state(first, None));
        connection.round_trip = Some(Duration::from_millis(1));
        let (probe, timeout) = (connection.probe_at().unwrap(), connection.deadline().unwrap());
        assert!(probe + Duration::from_millis(400) < timeout, "long before the timeout");
        assert!(probe >= connection.heard + MIN_PROBE_WAIT);
        connection.probed = true;
        assert!(connection.probe_at().is_none(), "once per silence");
        // Stalls do not pass for round trips.
        connection.unacked.iter_mut().for_each(|sent| sent.waited = true);
        tokio::time::sleep(Duration::from_millis(30)).await;
        connection.on_ack(&state(first.wrapping_add(5), None));
        assert_eq!(connection.round_trip, Some(Duration::from_millis(1)));
    }

    /// The window grows while it is what holds the sender back, also on
    /// the later acknowledgements of a cluster, when it has room again
    /// that there was no time to fill.
    #[tokio::test]
    async fn grows_the_window_through_a_cluster_of_acknowledgements() {
        let grown = async |full_lately: bool| {
            let (mut connection, first, state) = sending(20).await;
            connection.slow_start = false;
            connection.window = 8000.0;
            connection.round_trip = Some(Duration::from_millis(40));
            connection.window_full = full_lately.then(Instant::now);
            // Far less under way than the window holds, as after the first of a cluster.
            connection.on_ack(&state(first.wrapping_add(3), None));
            connection.window > 8000.0
        };
        assert!(grown(true).await);
        assert!(!grown(false).await, "not when the window was never the limit");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn carries_bytes_both_ways() {
        tokio::time::timeout(Duration::from_secs(60), exchange(0.0, 3_000_000)).await.expect("timed out");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn survives_loss_repetition_and_reordering() {
        tokio::time::timeout(Duration::from_secs(120), exchange(0.03, 400_000)).await.expect("timed out");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refuses_what_it_cannot_reach_and_forged_requests() {
        // No one answers: the attempt ends by itself.
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (utp, mut incoming) = Utp::new(Some(socket.clone()), None, false);
        let serving = utp.serve(socket.clone());
        let started = Instant::now();
        let refused = utp.connect(silent.local_addr().unwrap()).await;
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
        // (Forgotten when its task has ended, a moment after the outcome is known.)
        for _ in 0..500 {
            if utp.connections.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(utp.connections.lock().unwrap().is_empty(), "the attempt is forgotten");
        // No socket of that family.
        assert!(utp.connect("[::1]:9".parse().unwrap()).await.is_err());

        // A request is answered with one packet of the same size, and is
        // not handed on while no data follows. More than a few from one
        // address are ignored.
        let ours = socket.local_addr().unwrap();
        for id in 0..20u16 {
            let request = Header { kind: ST_SYN, connection: id * 2, timestamp: 0, delay: 0, window: 1 << 20, seq: 1, ack: 0 };
            silent.send_to(&encode(&request, None, &[], None), ours).await.unwrap();
        }
        let mut answers = 0;
        let mut buf = [0u8; 64];
        while let Ok(Ok(n)) = tokio::time::timeout(Duration::from_millis(300), silent.recv(&mut buf)).await {
            // The requests of the attempt above are still waiting here.
            if buf[0] == ST_SYN << 4 | 1 {
                continue;
            }
            assert_eq!((n, buf[0]), (HEADER, ST_STATE << 4 | 1));
            answers += 1;
        }
        assert_eq!(answers, MAX_PER_ADDRESS);
        assert_eq!(utp.connections.lock().unwrap().len(), MAX_PER_ADDRESS);
        assert!(incoming.try_recv().is_err());

        // An address the session turns away gets no answer at all.
        utp.close();
        assert!(utp.refused.set(Box::new(|ip| ip.is_loopback())).is_ok());
        let request = Header { kind: ST_SYN, connection: 99, timestamp: 0, delay: 0, window: 1 << 20, seq: 1, ack: 0 };
        silent.send_to(&encode(&request, None, &[], None), ours).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(300), silent.recv(&mut buf)).await.is_err());
        assert!(utp.connections.lock().unwrap().is_empty());
        serving.abort();
    }
}
