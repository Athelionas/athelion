//! A session owns the listening socket and the identity shared by all
//! torrents, and routes incoming peer connections to the right torrent.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{debug, warn};

use crate::InfoHash;
use crate::dht::{self, Dht};
pub use crate::limiter::RateGroup;
use crate::limiter::RateLimiter;
use crate::lsd::Lsd;
use crate::magnet::Magnet;
use crate::metainfo::Metainfo;
pub use crate::mse::Encryption;
use crate::mse::{self, Transport};
use crate::natpmp;
use crate::torrent::{Error, Event, Options, Source, Torrent};
use crate::tracker;
use crate::utp::{self, Utp};
use crate::wire::{HANDSHAKE_LEN, Handshake};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Incoming connections that have not completed their handshake yet. Beyond
/// this, new connections are closed immediately.
const MAX_PENDING_HANDSHAKES: usize = 64;
/// Corrupt pieces a peer may send before it is banned. One is forgiven,
/// as it can be an accident.
const BAN_STRIKES: u32 = 2;
const BAN_DURATION: Duration = Duration::from_secs(60 * 60);
/// Addresses remembered for strikes and bans.
const MAX_OFFENDERS: usize = 4096;
/// Address ranges that can be banned at once.
const MAX_RANGES: usize = 4096;

/// Dropping the session stops accepting connections; torrents keep running
/// until they are dropped or stopped themselves.
pub struct Session {
    inner: Arc<Inner>,
    tasks: Vec<JoinHandle<()>>,
    /// The task that keeps the port mapped, until the mapping is ended.
    mapping: std::sync::Mutex<Option<JoinHandle<()>>>,
}

/// Peer connections allowed by default, for all torrents together.
pub const DEFAULT_MAX_CONNECTIONS: usize = 500;

/// How uTP, the transport over UDP that yields to other traffic, is used.
/// It runs on the UDP port with the same number as the TCP port.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum UtpMode {
    /// Not spoken at all.
    Off,
    /// Peers may connect with it, and it is tried where TCP fails or is
    /// slow to answer.
    #[default]
    Fallback,
    /// As above, but it is tried before TCP.
    First,
}

/// What a session is started with. Most of it can be changed later through the methods of [`Session`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Settings {
    /// Which addresses may be contacted. It applies to trackers and to
    /// peers learned from trackers, other peers and the DHT.
    pub policy: tracker::Policy,
    /// Joins the DHT if set. Private torrents never use it.
    pub dht: Option<dht::Config>,
    /// Finds peers on the local network by multicast (BEP 14). Every host
    /// there can then see which torrents this one takes part in. Private
    /// torrents never use it.
    pub local_discovery: bool,
    /// The network interfaces local discovery announces and listens on, by
    /// name. Empty leaves it to the system, which takes the interface of
    /// the default route: on a host with several, such as a router, that
    /// is rarely the local network.
    pub local_discovery_interfaces: Vec<String>,
    /// Asks the router for a public port that leads to this host
    /// (NAT-PMP, and UPnP where that gets no answer), and keeps asking. See [`PortMapping`].
    pub port_mapping: Option<PortMapping>,
    /// Limits in bytes per second for all torrents together; zero means
    /// unlimited. See [`Session::set_rate_limits`].
    pub limit_down: u64,
    /// The upload limit; see `limit_down`.
    pub limit_up: u64,
    /// Limits in bytes per second for each single peer, whatever the
    /// torrent; zero means unlimited. See [`Session::set_peer_rate_limits`].
    pub peer_limit_down: u64,
    /// The upload limit for a single peer; see `peer_limit_down`.
    pub peer_limit_up: u64,
    /// Whether peer connections are obfuscated; see [`Encryption`].
    pub encryption: Encryption,
    /// Whether uTP (BEP 29) is spoken beside TCP; see [`UtpMode`].
    pub utp: UtpMode,
    /// Whether peers are met over WebRTC data channels as well, which is
    /// how browsers and other WebTorrent clients take part in a swarm.
    /// Such peers are introduced by the WebSocket trackers (`ws` and
    /// `wss` addresses) of a torrent, to which this host's address is
    /// then told as it is to other trackers; without them nothing
    /// changes. The connections use the UDP port with the same number as
    /// the TCP port. It needs the crate's `webrtc` feature.
    pub webrtc: bool,
    /// What is done about trackers that keep failing. Within its tier a
    /// tracker that failed is tried last in any case. By default one
    /// that fails three times in a row is moved to the end of the next
    /// tier, is then asked again after five minutes, ten, twenty and so
    /// on up to an hour, and goes back to its tier once it has answered
    /// three times in a row; a torrent reports the moves through
    /// [`Torrent::take_tracker_moves`](crate::torrent::Torrent::take_tracker_moves).
    pub failing_trackers: tracker::Failing,
    /// Peer connections for all torrents together, counting those still
    /// being set up. Each torrent has its own, smaller limit as well.
    pub max_connections: usize,
    /// Does not tell peers and trackers which client this is: the peer
    /// id carries no client prefix and the extension handshake no name.
    /// A tracker that admits only clients it knows refuses it then.
    pub anonymous: bool,
    /// Sets the room for a torrent's wanted files apart on the disk when
    /// it starts, where the file system can (as `fallocate` does),
    /// instead of leaving the files sparse.
    pub reserve_space: bool,
    /// A second address to listen on, with the same port: an IPv6 one
    /// beside an IPv4 address given to [`Session::bind`], or the other
    /// way round. For a host that is to be reached at one address of
    /// each kind and at no other. Connections to peers are still opened
    /// from whatever address the system picks.
    pub also_listen: Option<IpAddr>,
    /// Addresses banned without end; see [`Session::ban`].
    pub banned: Vec<IpAddr>,
    /// Address ranges banned without end; see [`Session::ban_range`].
    pub banned_ranges: Vec<Network>,
}

/// How a port mapping is asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PortMapping {
    /// The router's NAT-PMP address; the default gateway if not given.
    /// With an address given, UPnP is not tried.
    pub gateway: Option<SocketAddr>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            policy: tracker::Policy::default(),
            dht: None,
            local_discovery: false,
            local_discovery_interfaces: Vec::new(),
            port_mapping: None,
            limit_down: 0,
            limit_up: 0,
            peer_limit_down: 0,
            peer_limit_up: 0,
            encryption: Encryption::default(),
            utp: UtpMode::default(),
            webrtc: false,
            failing_trackers: tracker::Failing::default(),
            max_connections: DEFAULT_MAX_CONNECTIONS,
            also_listen: None,
            reserve_space: false,
            anonymous: false,
            banned: Vec::new(),
            banned_ranges: Vec::new(),
        }
    }
}

pub(crate) struct Inner {
    pub(crate) peer_id: [u8; 20],
    /// The port peers can reach us on, as reported to trackers.
    pub(crate) port: u16,
    pub(crate) trackers: tracker::Client,
    pub(crate) policy: tracker::Policy,
    pub(crate) dht: Option<Arc<Dht>>,
    /// The node in the IPv6 DHT, when listening on an IPv6 address.
    pub(crate) dht6: Option<Arc<Dht>>,
    pub(crate) utp: Option<Arc<Utp>>,
    /// Connections to WebRTC peers, where the settings ask for them.
    #[cfg(feature = "webrtc")]
    pub(crate) webrtc: Option<Arc<crate::webrtc::Endpoint>>,
    pub(crate) lsd: Option<Arc<Lsd>>,
    /// The public port a router maps to ours; zero if there is none.
    mapped_port: Arc<AtomicU16>,
    reached: Reached,
    pub(crate) reserve_space: bool,
    pub(crate) anonymous: bool,
    pub(crate) failing_trackers: tracker::Failing,
    /// Limits on payload data received from and sent to peers.
    pub(crate) down: RateLimiter,
    pub(crate) up: RateLimiter,
    /// The limits each peer connection has for itself, `(down, up)`.
    pub(crate) per_peer: (AtomicU64, AtomicU64),
    /// The obfuscation of peer connections, as a number (see
    /// [`Inner::encryption`]): it can change while the session runs.
    encryption: std::sync::atomic::AtomicU8,
    /// One permit per peer connection, across all torrents.
    slots: Arc<Semaphore>,
    /// Permits that are to go since the limit was lowered, and are held
    /// by connections for now.
    owed: Mutex<usize>,
    /// How many of those torrents have been told to close, and have not
    /// been seen to end yet.
    closing: std::sync::atomic::AtomicUsize,
    /// Turns for checking a torrent's data in full: a few at a time.
    pub(crate) checks: Arc<Semaphore>,
    max_connections: std::sync::atomic::AtomicUsize,
    /// When a torrent with less than its share of the connections last
    /// found none free.
    starved: Mutex<Option<Instant>>,
    /// Addresses that sent data failing its hash check.
    offenders: Mutex<HashMap<IpAddr, Offender>>,
    /// Address ranges banned on request.
    ranges: Mutex<Vec<Network>>,
    torrents: Mutex<HashMap<[u8; 20], mpsc::Sender<Event>>>,
}

#[derive(Default)]
struct Offender {
    strikes: u32,
    banned_until: Option<Instant>,
    /// Banned on request, until the ban is lifted.
    permanent: bool,
}

impl Offender {
    fn banned(&self, now: Instant) -> bool {
        self.permanent || self.banned_until.is_some_and(|until| until > now)
    }
}

/// A range of addresses in CIDR notation, such as `192.0.2.0/24`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Network {
    /// The first address of the range.
    address: IpAddr,
    prefix: u8,
}

impl Network {
    /// The range of all addresses that share the first `prefix` bits of
    /// `address`. `None` if the prefix is longer than the address, or so
    /// short (under 8 bits for IPv4, 16 for IPv6) that it is surely a slip.
    pub fn new(address: IpAddr, prefix: u8) -> Option<Self> {
        let network = match address.to_canonical() {
            IpAddr::V4(ip) if (8..=32).contains(&prefix) => IpAddr::V4((u32::from(ip) & (u32::MAX << (32 - u32::from(prefix)))).into()),
            IpAddr::V6(ip) if (16..=128).contains(&prefix) => IpAddr::V6((u128::from(ip) & (u128::MAX << (128 - u32::from(prefix)))).into()),
            _ => return None,
        };
        Some(Network { address: network, prefix })
    }

    /// The range that holds one address only.
    pub fn single(address: IpAddr) -> Self {
        let address = address.to_canonical();
        Network { address, prefix: if address.is_ipv4() { 32 } else { 128 } }
    }

    /// Whether `ip` lies in the range.
    pub fn contains(&self, ip: IpAddr) -> bool {
        Network::new(ip, self.prefix).is_some_and(|network| network.address == self.address)
    }
}

impl std::fmt::Display for Network {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

/// A text that is not a range of addresses such as `192.0.2.0/24`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not a range of addresses such as 192.0.2.0/24 or 2001:db8::/32")]
pub struct InvalidNetwork;

impl std::str::FromStr for Network {
    type Err = InvalidNetwork;

    fn from_str(text: &str) -> Result<Self, InvalidNetwork> {
        let (address, prefix) = text.split_once('/').ok_or(InvalidNetwork)?;
        let (address, prefix) = (address.parse().map_err(|_| InvalidNetwork)?, prefix.parse().map_err(|_| InvalidNetwork)?);
        Network::new(address, prefix).ok_or(InvalidNetwork)
    }
}

/// A banned address.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Ban {
    /// The address banned.
    pub address: IpAddr,
    /// How long a ban for corrupt data still lasts; `None` for a ban made
    /// on request, which lasts until it is lifted.
    pub remaining: Option<Duration>,
}

/// The least a torrent's share of the connections can be.
const MIN_SHARE: usize = 2;
/// How many torrents have their data checked in full at the same time.
const CHECKS_AT_ONCE: usize = 2;

/// How long a torrent that found no connection free counts as waiting.
const STARVED_FOR: Duration = Duration::from_secs(30);

impl Inner {
    /// How many connections a torrent may hold while another goes
    /// without: an equal part of the session's limit.
    pub(crate) fn share(&self) -> usize {
        let torrents = self.torrents.lock().expect("registry lock").len().max(1);
        (self.max_connections.load(Ordering::Relaxed) / torrents).max(MIN_SHARE)
    }

    /// How peer connections are obfuscated at present.
    pub(crate) fn encryption(&self) -> Encryption {
        match self.encryption.load(Ordering::Relaxed) {
            0 => Encryption::Allow,
            1 => Encryption::Prefer,
            3 => Encryption::Handshake,
            _ => Encryption::Require,
        }
    }

    /// The permit for one more peer connection, if the limit leaves one.
    pub(crate) fn slot(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.settle();
        self.slots.clone().try_acquire_owned().ok()
    }

    /// Takes away permits that a lowered limit left to take and that
    /// connections have given back since.
    fn settle(&self) {
        let mut owed = self.owed.lock().expect("permit lock");
        if *owed > 0 {
            *owed -= self.slots.forget_permits(*owed);
        }
    }

    /// How many of its connections, `most` at the highest, a torrent is to
    /// close because there are more than a lowered limit allows. What one
    /// torrent is told to close no other is told as well.
    pub(crate) fn excess(&self, most: usize) -> usize {
        let mut owed = self.owed.lock().expect("permit lock");
        if *owed > 0 {
            *owed -= self.slots.forget_permits(*owed);
        }
        let closing = self.closing.load(Ordering::Relaxed).min(*owed);
        let take = (*owed - closing).min(most);
        self.closing.store(closing + take, Ordering::Relaxed);
        take
    }

    /// Changes the limit on peer connections for all torrents together.
    /// Of the connections there are beyond a lower limit, the torrents
    /// close as many when they next look, within ten seconds; none is
    /// made until there are fewer than the limit.
    fn set_max_connections(&self, limit: usize) {
        let limit = limit.clamp(1, Semaphore::MAX_PERMITS);
        let mut owed = self.owed.lock().expect("permit lock");
        let before = self.max_connections.swap(limit, Ordering::Relaxed);
        if limit >= before {
            // What was still to be taken away is kept after all.
            let more = limit - before;
            let kept = more.min(*owed);
            *owed -= kept;
            self.slots.add_permits(more - kept);
        } else {
            *owed += before - limit;
            *owed -= self.slots.forget_permits(*owed);
        }
    }

    /// A torrent with less than its share found no connection free.
    pub(crate) fn note_starved(&self) {
        *self.starved.lock().expect("starved lock") = Some(Instant::now());
    }

    /// Whether every connection is taken and a torrent with less than its
    /// share asked for one of late: those with more then give some up.
    pub(crate) fn contended(&self) -> bool {
        self.settle();
        self.slots.available_permits() == 0 && self.starved.lock().expect("starved lock").is_some_and(|at| at.elapsed() < STARVED_FOR)
    }

    /// The DHT nodes this session runs: one per network joined.
    pub(crate) fn dhts(&self) -> impl Iterator<Item = Arc<Dht>> + use<> {
        self.dht.clone().into_iter().chain(self.dht6.clone())
    }

    /// The port others are told to connect to: the one a router maps to
    /// ours, if there is such a mapping, or our own.
    pub(crate) fn public_port(&self) -> u16 {
        match self.mapped_port.load(Ordering::Relaxed) {
            0 => self.port,
            mapped => mapped,
        }
    }

    /// Whether the policy allows connecting to a peer address that came
    /// from an untrusted source.
    pub(crate) fn may_connect(&self, addr: &SocketAddr) -> bool {
        addr.port() != 0 && (self.policy.allow_private_addresses || tracker::is_public(addr.ip())) && !self.is_banned(&addr.ip())
    }

    pub(crate) fn is_banned(&self, ip: &IpAddr) -> bool {
        let ip = ip.to_canonical();
        let offenders = self.offenders.lock().expect("offender lock");
        offenders.get(&ip).is_some_and(|offender| offender.banned(Instant::now()))
            || self.ranges.lock().expect("range lock").iter().any(|range| range.contains(ip))
    }

    /// Records that `ip` sent data that failed its hash check. Returns
    /// whether the address is banned as a result.
    pub(crate) fn strike(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        let mut offenders = self.offenders.lock().expect("offender lock");
        let now = Instant::now();
        if offenders.len() >= MAX_OFFENDERS && !offenders.contains_key(&ip) {
            // Make room by forgetting those not currently banned.
            offenders.retain(|_, offender| offender.banned(now));
            if offenders.len() >= MAX_OFFENDERS {
                return false;
            }
        }
        let offender = offenders.entry(ip).or_default();
        offender.strikes += 1;
        if offender.strikes < BAN_STRIKES {
            return false;
        }
        offender.strikes = 0;
        offender.banned_until = Some(now + BAN_DURATION);
        true
    }

    /// Forgets a torrent, under every info-hash it is known by.
    pub(crate) fn unregister(&self, info_hash: &[u8; 20]) {
        let mut torrents = self.torrents.lock().expect("registry lock");
        if let Some(gone) = torrents.remove(info_hash) {
            torrents.retain(|_, events| !events.same_channel(&gone));
        }
    }

    /// Makes a torrent known by a second info-hash as well, for peers
    /// that connect with it. False if another torrent has that one.
    pub(crate) fn also_known_as(&self, other: [u8; 20], events: &mpsc::Sender<Event>) -> bool {
        let mut torrents = self.torrents.lock().expect("registry lock");
        match torrents.get(&other) {
            Some(taken) => taken.same_channel(events),
            None => {
                torrents.insert(other, events.clone());
                true
            }
        }
    }
}

/// Tells a torrent of something it must not miss: at once if it has
/// room for it, and as soon as it has otherwise.
fn tell(events: &mpsc::Sender<Event>, event: Event) {
    if let Err(mpsc::error::TrySendError::Full(event)) = events.try_send(event) {
        let events = events.clone();
        tokio::spawn(async move {
            let _ = events.send(event).await;
        });
    }
}

/// The version of the crate as the four characters of a peer id: major,
/// minor and patch, one character each, and a zero.
fn version_digits() -> [u8; 4] {
    let digit = |text: &str| b"0123456789abcdefghijklmnopqrstuvwxyz"[text.parse::<usize>().unwrap_or(0).min(35)];
    [digit(env!("CARGO_PKG_VERSION_MAJOR")), digit(env!("CARGO_PKG_VERSION_MINOR")), digit(env!("CARGO_PKG_VERSION_PATCH")), b'0']
}

// The handles are shared between tasks and threads by the programs
// that use the crate: that they can be is part of the interface.
const _: () = {
    const fn shared<T: Send + Sync>() {}
    shared::<Session>();
    shared::<Torrent>();
    shared::<Settings>();
    shared::<crate::torrent::Options>();
};

impl Session {
    /// Starts listening for peers on `addr`. Port 0 picks a free port.
    pub async fn bind(addr: SocketAddr, settings: Settings) -> std::io::Result<Self> {
        if settings.also_listen.is_some_and(|second| second.is_ipv4() == addr.is_ipv4()) {
            let reason = "the second listening address must be an IPv6 one beside an IPv4 one, or the other way round";
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, reason));
        }
        // With two addresses each socket takes its own kind alone.
        let listener = listen(addr, settings.also_listen.is_some())?;
        let port = listener.local_addr()?.port();
        let second = settings.also_listen.map(|ip| listen(SocketAddr::new(ip, port), true)).transpose()?;
        let policy = settings.policy;
        // The DHT and uTP share the UDP port with the same number. The
        // IPv4 network is always used; the IPv6 one when listening on an
        // IPv6 address, which `[::]` is.
        let v4 = match (addr.ip(), settings.also_listen) {
            (IpAddr::V4(ip), _) | (_, Some(IpAddr::V4(ip))) => ip,
            _ => Ipv4Addr::UNSPECIFIED,
        };
        let v6 = [Some(addr.ip()), settings.also_listen].into_iter().flatten().find(IpAddr::is_ipv6);
        let use_utp = settings.utp != UtpMode::Off;
        let use_webrtc = settings.webrtc && cfg!(feature = "webrtc");
        if settings.webrtc && !use_webrtc {
            warn!("WebRTC peers are asked for, but this build is without them");
        }
        let (udp4, udp6) = match (&settings.dht, use_utp || use_webrtc) {
            (None, false) => (None, None),
            (Some(_), _) => {
                let udp6 = v6.map(|ip| dht::bind(SocketAddr::new(ip, port))).transpose()?.map(Arc::new);
                (Some(Arc::new(dht::bind((v4, port).into())?)), udp6)
            }
            // uTP and WebRTC are extras: without the port the session still works.
            (None, true) => {
                let bind = |addr: SocketAddr| match dht::bind(addr) {
                    Ok(socket) => Some(Arc::new(socket)),
                    Err(error) => {
                        warn!(%error, %addr, "the UDP port is not available: no uTP and no WebRTC peers there");
                        None
                    }
                };
                (bind((v4, port).into()), v6.and_then(|ip| bind(SocketAddr::new(ip, port))))
            }
        };
        let (utp, utp_incoming) = match use_utp && (udp4.is_some() || udp6.is_some()) {
            true => {
                let (utp, incoming) = Utp::new(udp4.clone(), udp6.clone(), settings.utp == UtpMode::First);
                (Some(utp), Some(incoming))
            }
            false => (None, None),
        };
        #[cfg(feature = "webrtc")]
        let webrtc = (use_webrtc && (udp4.is_some() || udp6.is_some())).then(|| {
            let endpoint = crate::webrtc::Endpoint::new(udp4.clone(), udp6.clone(), policy.allow_private_addresses);
            if let Some(utp) = &utp {
                let _ = utp.webrtc.set(endpoint.clone());
            }
            endpoint
        });
        #[cfg(feature = "webrtc")]
        let alone = match (&webrtc, &settings.dht, &utp) {
            // Nothing else reads the sockets then.
            (Some(endpoint), None, None) => udp4.iter().chain(&udp6).map(|socket| endpoint.serve(socket.clone())).collect(),
            _ => Vec::new(),
        };
        let (dht, dht6, mut tasks) = match (settings.dht, &utp) {
            (Some(config), _) => {
                let allow = policy.allow_private_addresses;
                let (dht, mut tasks) = Dht::start_on(udp4.expect("bound above"), config.clone(), allow, utp.clone())?;
                let dht6 = match udp6 {
                    Some(socket) => {
                        let (dht6, more) = Dht::start_on(socket, config, allow, utp.clone())?;
                        Dht::pair(&dht, &dht6);
                        tasks.extend(more);
                        Some(dht6)
                    }
                    None => None,
                };
                (Some(dht), dht6, tasks)
            }
            (None, Some(utp)) => (None, None, udp4.into_iter().chain(udp6).map(|socket| utp.serve(socket)).collect()),
            (None, None) => (None, None, Vec::new()),
        };
        #[cfg(feature = "webrtc")]
        if let Some(endpoint) = &webrtc {
            for dht in dht.iter().chain(&dht6) {
                let _ = dht.webrtc.set(endpoint.clone());
            }
            tasks.extend(alone);
        }
        // Local discovery is an extra: without it the session still works.
        let lsd = match settings.local_discovery {
            true => match Lsd::start(port, &settings.local_discovery_interfaces).await {
                Ok((lsd, task)) => {
                    tasks.push(task);
                    Some(lsd)
                }
                Err(error) => {
                    warn!(%error, "local peer discovery is not available");
                    None
                }
            },
            false => None,
        };
        let mapped_port = Arc::new(AtomicU16::new(0));
        let mapping = settings.port_mapping.map(|mapping| tokio::spawn(natpmp::keep_mapped(port, mapping.gateway, mapped_port.clone())));
        let mut peer_id = *b"-AT0000-000000000000";
        peer_id[3..7].copy_from_slice(&version_digits());
        for byte in &mut peer_id[if settings.anonymous { 0 } else { 8 }..] {
            *byte = b"0123456789abcdefghijklmnopqrstuvwxyz"[rand::random_range(0..36)];
        }
        let trackers = tracker::Client::new(policy).map_err(std::io::Error::other)?;
        let inner = Arc::new(Inner {
            peer_id,
            port,
            trackers,
            policy,
            dht,
            dht6,
            utp,
            #[cfg(feature = "webrtc")]
            webrtc,
            lsd,
            mapped_port,
            reached: Reached::default(),
            reserve_space: settings.reserve_space,
            anonymous: settings.anonymous,
            failing_trackers: settings.failing_trackers,
            down: RateLimiter::new(settings.limit_down),
            up: RateLimiter::new(settings.limit_up),
            per_peer: (AtomicU64::new(settings.peer_limit_down), AtomicU64::new(settings.peer_limit_up)),
            encryption: (settings.encryption as u8).into(),
            slots: Arc::new(Semaphore::new(settings.max_connections.clamp(1, Semaphore::MAX_PERMITS))),
            owed: Mutex::new(0),
            closing: std::sync::atomic::AtomicUsize::new(0),
            checks: Arc::new(Semaphore::new(CHECKS_AT_ONCE)),
            max_connections: settings.max_connections.clamp(1, Semaphore::MAX_PERMITS).into(),
            starved: Mutex::new(None),
            offenders: Mutex::new(
                settings.banned.iter().take(MAX_OFFENDERS).map(|ip| (ip.to_canonical(), Offender { permanent: true, ..Offender::default() })).collect(),
            ),
            ranges: Mutex::new(settings.banned_ranges.iter().copied().take(MAX_RANGES).collect()),
            torrents: Mutex::new(HashMap::new()),
        });
        if let Some(utp) = &inner.utp {
            // Banned addresses get no answer over uTP either.
            let session = Arc::downgrade(&inner);
            let _ = utp.refused.set(Box::new(move |ip| session.upgrade().is_none_or(|session| session.is_banned(&ip))));
        }
        #[cfg(feature = "webrtc")]
        if let Some(webrtc) = &inner.webrtc {
            let session = Arc::downgrade(&inner);
            let _ = webrtc.refused.set(Box::new(move |ip| session.upgrade().is_none_or(|session| session.is_banned(&ip))));
            // Behind a router, peers reach this host where the DHT's
            // nodes see it, at the port that is passed on.
            let session = Arc::downgrade(&inner);
            let outside = move || {
                let session = session.upgrade()?;
                let address = session.dht.as_ref()?.external_address()?;
                Some(SocketAddr::new(address, session.public_port()))
            };
            let _ = webrtc.public.set(Box::new(outside));
        }
        for listener in std::iter::once(listener).chain(second) {
            tasks.push(tokio::spawn(accept_loop(listener, inner.clone())));
        }
        if let Some(incoming) = utp_incoming {
            tasks.push(tokio::spawn(accept_utp(incoming, inner.clone())));
        }
        Ok(Session { inner, tasks, mapping: std::sync::Mutex::new(mapping) })
    }

    /// The TCP port the session listens on; the one picked, if it was bound to port 0.
    pub fn port(&self) -> u16 {
        self.inner.port
    }

    /// The public port a router maps to this session's, if a mapping was
    /// asked for and made.
    pub fn mapped_port(&self) -> Option<u16> {
        Some(self.inner.mapped_port.load(Ordering::Relaxed)).filter(|port| *port != 0)
    }

    /// Gives the port mapping up and returns once the router has been
    /// told. A session that is dropped does the same, but only when the
    /// runtime gets to it: a program about to end, or to replace itself,
    /// calls this first, or the port stays open at the router until the
    /// mapping lapses.
    pub async fn end_port_mapping(&self) {
        let task = self.mapping.lock().expect("mapping lock").take();
        if let Some(task) = task {
            task.abort();
            // (Over once the task is gone, and with it the mapping it held.)
            let _ = task.await;
            self.inner.mapped_port.store(0, Ordering::Relaxed);
        }
    }

    /// When a peer at a public address last opened a TCP connection to
    /// this session for a torrent it has, over IPv4 and over IPv6: proof
    /// that the port can be reached from outside in that way, which
    /// needs no service to try it. `None` says only that nobody has yet.
    pub fn reached_from_outside(&self) -> (Option<SystemTime>, Option<SystemTime>) {
        let at = |family: usize| {
            Some(self.inner.reached.0[family].load(Ordering::Relaxed)).filter(|secs| *secs != 0).map(|secs| UNIX_EPOCH + Duration::from_secs(secs))
        };
        (at(0), at(1))
    }

    /// Whether peers are also looked for on the local network.
    pub fn local_discovery(&self) -> bool {
        self.inner.lsd.is_some()
    }

    /// Changes the limits on payload data for all torrents together, in
    /// bytes per second; zero means unlimited.
    pub fn set_rate_limits(&self, down: u64, up: u64) {
        self.inner.down.set(down);
        self.inner.up.set(up);
    }

    /// The current limits as `(down, up)`.
    pub fn rate_limits(&self) -> (u64, u64) {
        (self.inner.down.rate(), self.inner.up.rate())
    }

    /// Changes the limits on payload data that hold for each peer by
    /// itself, in bytes per second; zero means unlimited. They apply to
    /// the connections there are as well as to new ones, and not to web
    /// seeds.
    pub fn set_peer_rate_limits(&self, down: u64, up: u64) {
        self.inner.per_peer.0.store(down, Ordering::Relaxed);
        self.inner.per_peer.1.store(up, Ordering::Relaxed);
    }

    /// Changes how peer connections are obfuscated, for the connections
    /// made and accepted from now on; those there are stay as they are.
    pub fn set_encryption(&self, encryption: Encryption) {
        self.inner.encryption.store(encryption as u8, Ordering::Relaxed);
    }

    /// How peer connections are obfuscated at present.
    pub fn encryption(&self) -> Encryption {
        self.inner.encryption()
    }

    /// Changes the limit on peer connections for all torrents together.
    /// Connections beyond a lower limit are closed within ten seconds,
    /// those first from which nothing is awaited and nothing came for
    /// longest.
    pub fn set_max_connections(&self, limit: usize) {
        self.inner.set_max_connections(limit);
    }

    /// The limit on peer connections for all torrents together.
    pub fn max_connections(&self) -> usize {
        self.inner.max_connections.load(Ordering::Relaxed)
    }

    /// Changes whether outgoing connections try uTP before TCP. Says
    /// whether that could be done: not where the session runs without uTP,
    /// which is decided when it starts.
    pub fn set_utp_first(&self, first: bool) -> bool {
        match &self.inner.utp {
            Some(utp) => {
                utp.first.store(first, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    /// The current limits for a single peer as `(down, up)`.
    pub fn peer_rate_limits(&self) -> (u64, u64) {
        (self.inner.per_peer.0.load(Ordering::Relaxed), self.inner.per_peer.1.load(Ordering::Relaxed))
    }

    /// The addresses banned at present: for an hour after sending corrupt
    /// data, or on request until the ban is lifted.
    pub fn bans(&self) -> Vec<Ban> {
        let now = Instant::now();
        let offenders = self.inner.offenders.lock().expect("offender lock");
        let banned = offenders.iter().filter(|(_, offender)| offender.banned(now));
        let mut bans: Vec<Ban> = banned
            .map(|(ip, offender)| Ban {
                address: *ip,
                remaining: match offender.permanent {
                    true => None,
                    false => offender.banned_until.map(|until| until.saturating_duration_since(now)),
                },
            })
            .collect();
        bans.sort_by_key(|ban| ban.address);
        bans
    }

    /// Bans an address until [`Session::unban`], dropping its connections
    /// in every torrent. Returns `false` if no more bans can be kept.
    pub fn ban(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        {
            let mut offenders = self.inner.offenders.lock().expect("offender lock");
            let now = Instant::now();
            if offenders.len() >= MAX_OFFENDERS && !offenders.contains_key(&ip) {
                offenders.retain(|_, offender| offender.banned(now));
                if offenders.len() >= MAX_OFFENDERS {
                    return false;
                }
            }
            offenders.entry(ip).or_default().permanent = true;
        }
        for events in self.inner.torrents.lock().expect("registry lock").values() {
            tell(events, Event::Banned(Network::single(ip)));
        }
        true
    }

    /// The address ranges banned at present.
    pub fn banned_ranges(&self) -> Vec<Network> {
        let mut ranges = self.inner.ranges.lock().expect("range lock").clone();
        ranges.sort();
        ranges
    }

    /// Bans a range of addresses until [`Session::unban_range`], dropping
    /// its connections in every torrent. Returns `false` if no more ranges
    /// can be kept.
    pub fn ban_range(&self, range: Network) -> bool {
        {
            let mut ranges = self.inner.ranges.lock().expect("range lock");
            if !ranges.contains(&range) {
                if ranges.len() >= MAX_RANGES {
                    return false;
                }
                ranges.push(range);
            }
        }
        for events in self.inner.torrents.lock().expect("registry lock").values() {
            tell(events, Event::Banned(range));
        }
        true
    }

    /// Lifts the ban of a range. Returns whether it was banned. Addresses
    /// in it that are banned on their own stay banned.
    pub fn unban_range(&self, range: Network) -> bool {
        let mut ranges = self.inner.ranges.lock().expect("range lock");
        let before = ranges.len();
        ranges.retain(|banned| *banned != range);
        ranges.len() != before
    }

    /// Lifts a ban of either kind. Returns whether the address was banned.
    pub fn unban(&self, ip: IpAddr) -> bool {
        let mut offenders = self.inner.offenders.lock().expect("offender lock");
        let ip = ip.to_canonical();
        let banned = offenders.get(&ip).is_some_and(|offender| offender.banned(Instant::now()));
        offenders.remove(&ip);
        banned
    }

    /// The number of DHT nodes known to answer, or `None` without the DHT.
    pub fn dht_node_count(&self) -> Option<usize> {
        self.inner.dht.as_ref().map(|dht| dht.responsive() + self.inner.dht6.as_ref().map_or(0, |dht| dht.responsive()))
    }

    /// Responsive DHT nodes, to pass as [`dht::Config::nodes`] at the next
    /// start so that the bootstrap nodes are not needed again.
    pub fn dht_nodes(&self) -> Vec<SocketAddr> {
        self.inner.dhts().flat_map(|dht| dht.nodes()).collect()
    }

    /// Adds a torrent and starts it. Must be called within a Tokio runtime.
    pub fn add(&self, meta: Metainfo, options: Options) -> Result<Torrent, Error> {
        let also = meta.hashes.swarms().find(|hash| *hash != meta.info_hash);
        self.start(meta.info_hash, also, Source::Metainfo(Box::new(meta)), options)
    }

    /// Adds a torrent by magnet link. Its metadata is fetched from peers
    /// first; see [`Torrent::torrent_file`].
    pub fn add_magnet(&self, magnet: Magnet, options: Options) -> Result<Torrent, Error> {
        self.start(magnet.info_hash, None, Source::Magnet(Box::new(magnet)), options)
    }

    /// `also` is the torrent's second swarm, taken at once unless another
    /// torrent has it; that of a magnet link is known with its metadata.
    fn start(&self, info_hash: InfoHash, also: Option<InfoHash>, source: Source, options: Options) -> Result<Torrent, Error> {
        let (events, inbox) = mpsc::channel(1024);
        {
            let mut torrents = self.inner.torrents.lock().expect("registry lock");
            if torrents.contains_key(&info_hash) {
                return Err(Error::Duplicate);
            }
            torrents.insert(info_hash, events.clone());
            if let Some(also) = also {
                torrents.entry(also).or_insert_with(|| events.clone());
            }
        }
        Ok(Torrent::spawn(info_hash, source, options, self.inner.clone(), events, inbox))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.tasks.iter().for_each(JoinHandle::abort);
        if let Some(task) = self.mapping.lock().expect("mapping lock").as_ref() {
            task.abort();
        }
        if let Some(utp) = &self.inner.utp {
            utp.close();
        }
    }
}

/// Listens for peers at `addr`. An IPv6 address that stands for every
/// address (`[::]`) takes IPv4 peers as well, whatever the system's
/// default is, unless it is to be `only_v6`.
fn listen(addr: SocketAddr, only_v6: bool) -> std::io::Result<TcpListener> {
    let socket = socket2::Socket::new(socket2::Domain::for_address(addr), socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
    if addr.is_ipv6() {
        socket.set_only_v6(only_v6)?;
    }
    // As the standard library does: a restart need not wait for old
    // connections to time out.
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    TcpListener::from_std(socket.into())
}

async fn accept_loop(listener: TcpListener, inner: Arc<Inner>) {
    let pending = Arc::new(Semaphore::new(MAX_PENDING_HANDSHAKES));
    loop {
        let (stream, addr) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                // Typically file-descriptor exhaustion; back off briefly.
                warn!(%error, "accepting a peer connection failed");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        // An IPv4 peer on an IPv6 socket is known by its IPv4 address.
        let addr = SocketAddr::new(addr.ip().to_canonical(), addr.port());
        let Ok(permit) = pending.clone().try_acquire_owned() else {
            debug!(%addr, "too many pending handshakes; closing connection");
            continue;
        };
        let inner = inner.clone();
        tokio::spawn(async move {
            route_incoming(stream, addr, &inner).await;
            drop(permit);
        });
    }
}

/// When a peer on the Internet last connected to us, in Unix seconds,
/// over IPv4 and over IPv6; zero for never.
#[derive(Default)]
struct Reached([AtomicU64; 2]);

impl Reached {
    /// Takes note of a connection a peer opened for a torrent we have.
    /// Only TCP from a public address counts: a uTP connection may have
    /// been let in by what we sent first, and an address of the local
    /// network says nothing of the way in from outside.
    fn note(&self, ip: IpAddr, utp: bool) {
        if !utp && tracker::is_public(ip) {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
            self.0[usize::from(ip.to_canonical().is_ipv6())].store(now, Ordering::Relaxed);
        }
    }
}

/// Takes the connections peers open over uTP.
async fn accept_utp(mut incoming: mpsc::Receiver<(utp::Stream, SocketAddr)>, inner: Arc<Inner>) {
    let pending = Arc::new(Semaphore::new(MAX_PENDING_HANDSHAKES));
    while let Some((stream, addr)) = incoming.recv().await {
        let addr = SocketAddr::new(addr.ip().to_canonical(), addr.port());
        let Ok(permit) = pending.clone().try_acquire_owned() else {
            debug!(%addr, "too many pending handshakes; closing connection");
            continue;
        };
        let inner = inner.clone();
        tokio::spawn(async move {
            route_incoming(Transport::Utp(stream), addr, &inner).await;
            drop(permit);
        });
    }
}

/// Reads the peer's handshake and hands the connection to the torrent it
/// names. Anything unexpected simply closes the connection.
async fn route_incoming(stream: impl Into<Transport>, addr: SocketAddr, inner: &Inner) {
    if inner.is_banned(&addr.ip()) {
        return;
    }
    let Some(slot) = inner.slot() else {
        // Which torrent the peer wants is not known yet; one that is only
        // connected to, as when seeding, claims its part this way.
        inner.note_starved();
        debug!(%addr, "connection limit reached; closing connection");
        return;
    };
    let served = || inner.torrents.lock().expect("registry lock").keys().copied().collect();
    let Ok(Ok((mut link, negotiated))) = timeout(HANDSHAKE_TIMEOUT, mse::accept(stream, inner.encryption(), served)).await else {
        return;
    };
    let mut bytes = [0u8; HANDSHAKE_LEN];
    let Ok(Ok(_)) = timeout(HANDSHAKE_TIMEOUT, link.reader.read_exact(&mut bytes)).await else {
        return;
    };
    let Ok(handshake) = Handshake::from_bytes(&bytes) else {
        return;
    };
    // An encrypted connection was set up for one torrent and stays with it.
    if negotiated.is_some_and(|info_hash| info_hash != handshake.info_hash) {
        return;
    }
    let torrent = inner.torrents.lock().expect("registry lock").get(&handshake.info_hash).cloned();
    if let Some(events) = torrent {
        inner.reached.note(addr.ip(), link.utp);
        let extended = handshake.supports_extensions();
        let fast = handshake.supports_fast();
        let incoming = Event::Incoming { addr, link: Box::new(link), info_hash: handshake.info_hash, peer_id: handshake.peer_id, extended, fast, slot };
        let _ = events.send(incoming).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The limit on connections changes while the session runs: raised,
    /// more are let in at once; lowered, those there are stay and none is
    /// made until there are fewer than the limit.
    #[tokio::test]
    async fn changes_the_connection_limit_while_it_runs() {
        let settings = Settings { max_connections: 3, dht: None, ..Settings::default() };
        let session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
        let inner = &session.inner;
        let mut held: Vec<_> = (0..3).map(|_| inner.slot().expect("a connection within the limit")).collect();
        assert!(inner.slot().is_none());
        session.set_max_connections(5);
        assert_eq!((session.max_connections(), inner.share()), (5, MIN_SHARE.max(5)));
        held.extend((0..2).map(|_| inner.slot().expect("room since the limit was raised")));
        assert!(inner.slot().is_none());

        // Five are held and two allowed: three have to end before one is made.
        session.set_max_connections(2);
        for left in [4, 3, 2] {
            held.pop();
            assert!(inner.slot().is_none(), "with {left} left");
        }
        held.pop();
        held.push(inner.slot().expect("one below the limit"));
        assert!(inner.slot().is_none());

        // Lowered and raised again before any ended: only the difference is owed.
        session.set_max_connections(4);
        held.extend((0..2).map(|_| inner.slot().unwrap()));
        session.set_max_connections(1);
        session.set_max_connections(3);
        held.pop();
        assert!(inner.slot().is_none(), "three are held and three allowed");
        held.pop();
        assert!(inner.slot().is_some());
        // Zero is no limit to set: one connection is the least.
        session.set_max_connections(0);
        assert_eq!(session.max_connections(), 1);
    }

    #[tokio::test]
    async fn changes_how_connections_are_made_while_it_runs() {
        let session = Session::bind("127.0.0.1:0".parse().unwrap(), Settings { dht: None, ..Settings::default() }).await.unwrap();
        assert_eq!(session.encryption(), Encryption::Prefer);
        for mode in [Encryption::Require, Encryption::Allow, Encryption::Handshake, Encryption::Prefer] {
            session.set_encryption(mode);
            assert_eq!((session.encryption(), session.inner.encryption()), (mode, mode));
        }
        // uTP first or second can be chosen where the session speaks uTP.
        let utp = session.inner.utp.as_ref().expect("uTP by default");
        assert!(!utp.first.load(Ordering::Relaxed));
        assert!(session.set_utp_first(true) && utp.first.load(Ordering::Relaxed));
        let without = Settings { utp: UtpMode::Off, dht: None, ..Settings::default() };
        let without = Session::bind("127.0.0.1:0".parse().unwrap(), without).await.unwrap();
        assert!(!without.set_utp_first(true), "uTP itself is not started while the session runs");
    }

    #[tokio::test]
    async fn keeps_its_name_to_itself_when_told_to() {
        let named = Session::bind("127.0.0.1:0".parse().unwrap(), Settings::default()).await.unwrap();
        assert!(named.inner.peer_id.starts_with(b"-AT"));
        let settings = Settings { anonymous: true, ..Settings::default() };
        let quiet = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
        assert!(quiet.inner.peer_id.iter().all(u8::is_ascii_alphanumeric));
        assert!(quiet.inner.anonymous);
    }

    #[test]
    fn only_tcp_from_a_public_address_shows_that_we_are_reached() {
        let reached = Reached::default();
        let seen = |reached: &Reached| (reached.0[0].load(Ordering::Relaxed) != 0, reached.0[1].load(Ordering::Relaxed) != 0);
        reached.note("192.168.1.20".parse().unwrap(), false);
        reached.note("127.0.0.1".parse().unwrap(), false);
        reached.note("80.4.4.200".parse().unwrap(), true);
        reached.note("fd00::1".parse().unwrap(), false);
        assert_eq!(seen(&reached), (false, false));
        reached.note("::ffff:80.4.4.200".parse().unwrap(), false);
        assert_eq!(seen(&reached), (true, false));
        reached.note("2a00:1450:4001::1".parse().unwrap(), false);
        assert_eq!(seen(&reached), (true, true));
    }

    #[test]
    fn networks_parse_mask_and_match() {
        let range: Network = "192.0.2.77/24".parse().unwrap();
        assert_eq!(range.to_string(), "192.0.2.0/24");
        assert!(range.contains("192.0.2.255".parse().unwrap()));
        assert!(range.contains("::ffff:192.0.2.1".parse().unwrap()), "an IPv4 address written as IPv6");
        assert!(!range.contains("192.0.3.0".parse().unwrap()));
        assert!(!range.contains("2001:db8::1".parse().unwrap()));

        let range: Network = "2001:db8:1:2::9/64".parse().unwrap();
        assert_eq!(range.to_string(), "2001:db8:1:2::/64");
        assert!(range.contains("2001:db8:1:2:ffff::1".parse().unwrap()));
        assert!(!range.contains("2001:db8:1:3::1".parse().unwrap()));
        assert!(!range.contains("192.0.2.1".parse().unwrap()));

        let single = Network::single("198.51.100.7".parse().unwrap());
        assert_eq!(single.to_string(), "198.51.100.7/32");
        assert!(single.contains("198.51.100.7".parse().unwrap()) && !single.contains("198.51.100.8".parse().unwrap()));

        for bad in ["192.0.2.0", "192.0.2.0/33", "0.0.0.0/0", "10.0.0.0/7", "2001:db8::/15", "2001:db8::/129", "x/24", "192.0.2.0/"] {
            assert!(bad.parse::<Network>().is_err(), "{bad}");
        }
    }
}
