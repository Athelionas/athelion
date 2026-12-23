//! Mainline DHT (BEP 5): finding peers without a tracker.
//!
//! Every packet is untrusted. Nodes enter the routing table only after they
//! answered one of our own queries, announcements are accepted only with a
//! token we issued to the same address, and replies are rate-limited so the
//! node is of little use for traffic amplification.
//!
//! IPv4 and IPv6 form two separate networks (BEP 32); a node here belongs
//! to the one its socket is bound in, and a session may run one of each.
//!
//! Node ids are tied to addresses as far as BEP 42 allows: a node whose id
//! follows from its address is preferred in the routing table, since such
//! ids cannot be chosen freely to surround a torrent. Our own id is made
//! to follow from our public address once enough nodes agree on it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use sha1::{Digest, Sha1};
use tokio::net::UdpSocket;
use tokio::sync::{Semaphore, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;
use tracing::{debug, info};

use crate::bencode::{self, Dict, Item, Value};
use crate::tracker::is_public;
use crate::utp::Utp;

type Id = [u8; 20];

/// Nodes per routing-table bucket, and the size of a lookup's result set.
const K: usize = 8;
/// Queries sent in parallel during a lookup.
const ALPHA: usize = 8;
const MAX_LOOKUP_ROUNDS: usize = 16;
const SHORTLIST: usize = 64;
const RPC_TIMEOUT: Duration = Duration::from_millis(1500);
/// Nodes we have not heard from before, such as the busy public bootstrap
/// nodes, get more time and, if none answers, further attempts.
const FIRST_CONTACT_TIMEOUT: Duration = Duration::from_secs(4);
const FIRST_CONTACT_ATTEMPTS: usize = 3;
/// Nodes handed out by [`Dht::nodes`] for use at the next start.
const MAX_SAVED_NODES: usize = 64;
/// Failed queries after which a node leaves the routing table.
const MAX_FAILURES: u8 = 3;
/// Lookups running at once, across all torrents.
const MAX_LOOKUPS: usize = 16;
const MAX_PEERS_PER_LOOKUP: usize = 200;
/// Replies sent per second to queries from other nodes.
const REPLIES_PER_SECOND: u32 = 100;
/// Replies sent to one address per second, so that a single source cannot
/// use up the whole budget or be flooded through us.
const REPLIES_PER_ADDRESS: u32 = 10;
const MAX_STORED_TORRENTS: usize = 2000;
const MAX_STORED_PEERS: usize = 100;
const PEER_LIFETIME: Duration = Duration::from_secs(30 * 60);
const SECRET_LIFETIME: Duration = Duration::from_secs(5 * 60);
const REFRESH_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// How many of the latest statements about our address are kept, one per
/// node, and how many of them must name the same address for it to count.
const ADDRESS_VOTES: usize = 16;
const ADDRESS_QUORUM: usize = 10;

/// Where the DHT finds its first nodes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Config {
    /// Nodes used to join the network, as `host:port`. They are contacted
    /// only when none of the `nodes` below answers, and learn our IP
    /// address.
    pub bootstrap: Vec<String>,
    /// Nodes known from an earlier run; see `Session::dht_nodes`.
    pub nodes: Vec<SocketAddr>,
}

impl Config {
    /// A configuration that joins the network through `bootstrap`, given
    /// as `host:port`, and through the `nodes` of an earlier run.
    pub fn new(bootstrap: Vec<String>, nodes: Vec<SocketAddr>) -> Self {
        Config { bootstrap, nodes }
    }

    /// A configuration that joins through the hosts commonly used for
    /// it. They are run by third parties, who learn the address of every
    /// host that asks them, so that they are used only where a program
    /// says so by calling this.
    pub fn public_bootstrap() -> Self {
        let nodes = ["router.bittorrent.com:6881", "dht.transmissionbt.com:6881", "dht.libtorrent.org:25401"];
        Config { bootstrap: nodes.map(str::to_owned).to_vec(), nodes: Vec::new() }
    }
}

struct Entry {
    id: Id,
    addr: SocketAddr,
    failures: u8,
    /// Whether the id follows from the address (BEP 42).
    secure: bool,
}

/// CRC-32C (Castagnoli), bit by bit; it runs only when a node is met.
fn crc32c(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0x82F6_3B78 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// The value the first 21 bits of a node id must come from, given the
/// node's address and the last byte of its id (BEP 42).
fn id_seed(ip: IpAddr, last: u8) -> u32 {
    let r = last & 7;
    match ip {
        IpAddr::V4(ip) => {
            let mut bytes = ip.octets();
            for (byte, mask) in bytes.iter_mut().zip([0x03, 0x0f, 0x3f, 0xff]) {
                *byte &= mask;
            }
            bytes[0] |= r << 5;
            crc32c(&bytes)
        }
        IpAddr::V6(ip) => {
            let mut bytes: [u8; 8] = ip.octets()[..8].try_into().expect("8 bytes");
            for (byte, mask) in bytes.iter_mut().zip([0x01, 0x03, 0x07, 0x0f, 0x1f, 0x3f, 0x7f, 0xff]) {
                *byte &= mask;
            }
            bytes[0] |= r << 5;
            crc32c(&bytes)
        }
    }
}

/// Whether a node id follows from the node's address. Addresses that are
/// not public are exempt, as the rule cannot hold on a local network.
fn is_secure(id: &Id, ip: IpAddr) -> bool {
    if !is_public(ip) {
        return true;
    }
    let seed = id_seed(ip, id[19]).to_be_bytes();
    id[0] == seed[0] && id[1] == seed[1] && id[2] & 0xf8 == seed[2] & 0xf8
}

/// A random node id that follows from the address given.
fn secure_id(ip: IpAddr) -> Id {
    let mut id: Id = rand::random();
    let seed = id_seed(ip, id[19]).to_be_bytes();
    (id[0], id[1]) = (seed[0], seed[1]);
    id[2] = (seed[2] & 0xf8) | (id[2] & 0x07);
    id
}

/// A routing table with one bucket per shared-prefix length.
struct Table {
    own: Id,
    buckets: Vec<Vec<Entry>>,
}

fn distance(a: &Id, b: &Id) -> Id {
    std::array::from_fn(|i| a[i] ^ b[i])
}

impl Table {
    fn new(own: Id) -> Self {
        Table { own, buckets: (0..160).map(|_| Vec::new()).collect() }
    }

    fn bucket(&self, id: &Id) -> Option<usize> {
        let d = distance(&self.own, id);
        let zeros: u32 = d
            .iter()
            .map(|b| b.leading_zeros())
            .scan(true, |go, z| {
                go.then(|| {
                    *go = z == 8;
                    z
                })
            })
            .sum();
        (zeros < 160).then_some(zeros as usize)
    }

    /// Records a node that answered a query.
    fn seen(&mut self, id: Id, addr: SocketAddr) {
        let Some(index) = self.bucket(&id) else { return };
        let bucket = &mut self.buckets[index];
        if let Some(entry) = bucket.iter_mut().find(|e| e.id == id) {
            // An id keeps its first address; another address claiming it is ignored.
            if entry.addr == addr {
                entry.failures = 0;
            }
        } else if bucket.iter().any(|e| e.addr.ip() == addr.ip()) {
            // One address may not fill a bucket with many ids.
        } else if bucket.len() < K {
            bucket.push(Entry { id, addr, failures: 0, secure: is_secure(&id, addr.ip()) });
        } else if let Some(stale) = bucket.iter_mut().find(|e| e.failures > 0) {
            *stale = Entry { id, addr, failures: 0, secure: is_secure(&id, addr.ip()) };
        } else if is_secure(&id, addr.ip())
            && let Some(free) = bucket.iter_mut().find(|e| !e.secure)
        {
            // An id that follows from its address displaces one that was
            // chosen freely, which is what an attacker's would be.
            *free = Entry { id, addr, failures: 0, secure: true };
        }
    }

    /// The same nodes, placed anew around another id of our own.
    fn moved_to(self, own: Id) -> Table {
        let mut table = Table::new(own);
        for entry in self.buckets.into_iter().flatten() {
            if let Some(index) = table.bucket(&entry.id)
                && table.buckets[index].len() < K
            {
                table.buckets[index].push(entry);
            }
        }
        table
    }

    fn failed(&mut self, addr: SocketAddr) {
        for bucket in &mut self.buckets {
            if let Some(at) = bucket.iter().position(|e| e.addr == addr) {
                bucket[at].failures += 1;
                if bucket[at].failures >= MAX_FAILURES {
                    bucket.swap_remove(at);
                }
                return;
            }
        }
    }

    fn closest(&self, target: &Id, count: usize) -> Vec<(Id, SocketAddr)> {
        let mut all: Vec<(Id, SocketAddr)> = self.buckets.iter().flatten().map(|e| (e.id, e.addr)).collect();
        all.sort_unstable_by_key(|(id, _)| distance(id, target));
        all.truncate(count);
        all
    }

    fn len(&self) -> usize {
        self.buckets.iter().map(Vec::len).sum()
    }
}

/// What a node answered.
#[derive(Debug, Default)]
struct Reply {
    /// Our address as the node saw it, if it said.
    seen_as: Option<IpAddr>,
    id: Id,
    nodes: Vec<(Id, SocketAddr)>,
    peers: Vec<SocketAddr>,
    token: Option<Vec<u8>>,
}

struct Pending {
    addr: SocketAddr,
    reply: oneshot::Sender<Reply>,
}

struct Secrets {
    current: [u8; 16],
    previous: [u8; 16],
    rotated: Instant,
}

struct Budget {
    second: Instant,
    used: u32,
    by_address: HashMap<IpAddr, u32>,
}

/// What other nodes say our address is.
#[derive(Default)]
struct External {
    /// The latest statements: who said it, and which address.
    votes: VecDeque<(IpAddr, IpAddr)>,
    /// The address our id follows from, once one was agreed on.
    adopted: Option<IpAddr>,
}

pub(crate) struct Dht {
    socket: Arc<UdpSocket>,
    /// Takes the datagrams on this socket that are not the DHT's.
    utp: Option<Arc<Utp>>,
    /// Takes those of WebRTC peers where uTP is not spoken, once the session has set it.
    #[cfg(feature = "webrtc")]
    pub(crate) webrtc: OnceLock<Arc<crate::webrtc::Endpoint>>,
    /// Whether this node is part of the IPv6 network.
    v6: bool,
    /// The node of the other network on this host, if there is one: its
    /// nodes are handed out to those that ask for them (`want`, BEP 32).
    sibling: OnceLock<Weak<Dht>>,
    id: Mutex<Id>,
    external: Mutex<External>,
    allow_private: bool,
    bootstrap: Vec<String>,
    saved: Vec<SocketAddr>,
    table: Mutex<Table>,
    pending: Mutex<HashMap<u16, Pending>>,
    next_transaction: AtomicU16,
    /// Peers other nodes announced to us.
    store: Mutex<HashMap<Id, Vec<(SocketAddr, Instant)>>>,
    secrets: Mutex<Secrets>,
    budget: Mutex<Budget>,
    lookups: Semaphore,
}

/// Binds a UDP socket for one of the two networks.
pub(crate) fn bind(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let socket = socket2::Socket::new(socket2::Domain::for_address(addr), socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    if addr.is_ipv6() {
        // The IPv4 network has its own node and socket.
        socket.set_only_v6(true)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    UdpSocket::from_std(socket.into())
}

impl Dht {
    /// Binds the UDP socket and starts the node. The returned tasks run
    /// until aborted.
    #[cfg(test)]
    pub(crate) async fn start(addr: SocketAddr, config: Config, allow_private: bool) -> std::io::Result<(Arc<Self>, Vec<JoinHandle<()>>)> {
        Self::start_on(Arc::new(bind(addr)?), config, allow_private, None)
    }

    /// Starts the node on a socket from [`bind`], which it may share
    /// with uTP: what is not a DHT packet is passed on to `utp`.
    pub(crate) fn start_on(
        socket: Arc<UdpSocket>,
        config: Config,
        allow_private: bool,
        utp: Option<Arc<Utp>>,
    ) -> std::io::Result<(Arc<Self>, Vec<JoinHandle<()>>)> {
        let v6 = socket.local_addr()?.is_ipv6();
        // Nodes of the other network are of no use to this one.
        let saved = config.nodes.into_iter().filter(|node| node.is_ipv6() == v6).take(MAX_SAVED_NODES).collect();
        let dht = Arc::new(Dht {
            socket,
            utp,
            #[cfg(feature = "webrtc")]
            webrtc: OnceLock::new(),
            v6,
            sibling: OnceLock::new(),
            id: Mutex::new(rand::random()),
            external: Mutex::new(External::default()),
            allow_private,
            bootstrap: config.bootstrap,
            saved,
            table: Mutex::new(Table::new([0; 20])),
            pending: Mutex::new(HashMap::new()),
            next_transaction: AtomicU16::new(rand::random()),
            store: Mutex::new(HashMap::new()),
            secrets: Mutex::new(Secrets { current: rand::random(), previous: rand::random(), rotated: Instant::now() }),
            budget: Mutex::new(Budget { second: Instant::now(), used: 0, by_address: HashMap::new() }),
            lookups: Semaphore::new(MAX_LOOKUPS),
        });
        dht.table.lock().expect("table lock").own = dht.id();
        let tasks = vec![tokio::spawn(dht.clone().receive()), tokio::spawn(dht.clone().maintain())];
        Ok((dht, tasks))
    }

    /// Makes the nodes of the two networks known to each other.
    pub(crate) fn pair(one: &Arc<Dht>, other: &Arc<Dht>) {
        let _ = one.sibling.set(Arc::downgrade(other));
        let _ = other.sibling.set(Arc::downgrade(one));
    }

    fn id(&self) -> Id {
        *self.id.lock().expect("id lock")
    }

    /// This host's public address, as far as other nodes agree on it.
    #[cfg_attr(not(feature = "webrtc"), allow(dead_code))]
    pub(crate) fn external_address(&self) -> Option<IpAddr> {
        self.external.lock().expect("external lock").adopted
    }

    /// Notes what a node said our address is. Once most of the latest
    /// statements, from different nodes, name the same public address, our
    /// id is replaced by one that follows from it, so that nodes which
    /// prefer such ids keep us in their tables.
    fn note_address(&self, voter: IpAddr, claimed: IpAddr) {
        if !is_public(claimed) {
            return;
        }
        let mut external = self.external.lock().expect("external lock");
        external.votes.retain(|(known, _)| *known != voter);
        external.votes.push_back((voter, claimed));
        if external.votes.len() > ADDRESS_VOTES {
            external.votes.pop_front();
        }
        let agreeing = external.votes.iter().filter(|(_, address)| *address == claimed).count();
        if agreeing < ADDRESS_QUORUM || external.adopted == Some(claimed) {
            return;
        }
        external.adopted = Some(claimed);
        let id = secure_id(claimed);
        *self.id.lock().expect("id lock") = id;
        let mut table = self.table.lock().expect("table lock");
        *table = std::mem::replace(&mut *table, Table::new(id)).moved_to(id);
        debug!("the DHT node id now follows from this host's public address");
    }

    /// How many nodes in the routing table answered when last asked.
    pub(crate) fn responsive(&self) -> usize {
        self.table.lock().expect("table lock").buckets.iter().flatten().filter(|e| e.failures == 0).count()
    }

    /// Responsive nodes from the routing table, to start from next time.
    pub(crate) fn nodes(&self) -> Vec<SocketAddr> {
        let table = self.table.lock().expect("table lock");
        let mut nodes: Vec<SocketAddr> = table.buckets.iter().flatten().filter(|e| e.failures == 0).map(|e| e.addr).collect();
        nodes.truncate(MAX_SAVED_NODES);
        nodes
    }

    fn may_contact(&self, addr: &SocketAddr) -> bool {
        addr.is_ipv6() == self.v6 && addr.ip().to_canonical().is_ipv6() == self.v6 && addr.port() != 0 && (self.allow_private || is_public(addr.ip()))
    }

    /// Finds peers for a torrent and, given our listening port, announces
    /// us to the nodes closest to it. Peers are also passed to `found` as
    /// they turn up, well before the lookup ends.
    pub(crate) async fn get_peers(self: &Arc<Self>, info_hash: Id, announce: Option<u16>, found: impl Fn(Vec<SocketAddr>) + Send + Sync) -> Vec<SocketAddr> {
        let Ok(_permit) = self.lookups.acquire().await else { return Vec::new() };
        let (peers, closest) = self.lookup(info_hash, Some(&found)).await;
        if let Some(port) = announce {
            let mut announces = JoinSet::new();
            for (addr, token) in closest.into_iter().filter_map(|(addr, token)| Some((addr, token?))).take(K) {
                let dht = self.clone();
                announces.spawn(async move {
                    let args = vec![("info_hash", Item::bytes(info_hash)), ("port", Item::Int(port.into())), ("token", Item::Bytes(token))];
                    dht.query(addr, "announce_peer", args, RPC_TIMEOUT).await;
                });
            }
            while announces.join_next().await.is_some() {}
        }
        peers
    }

    /// An iterative lookup towards `target`. Returns the peers found (for
    /// `get_peers`) and the closest nodes that answered, with their tokens.
    async fn lookup(
        self: &Arc<Self>,
        target: Id,
        found: Option<&(dyn Fn(Vec<SocketAddr>) + Send + Sync)>,
    ) -> (Vec<SocketAddr>, Vec<(SocketAddr, Option<Vec<u8>>)>) {
        let get_peers = found.is_some();
        #[derive(PartialEq)]
        enum Stage {
            New,
            Answered(Option<Vec<u8>>),
        }
        struct Candidate {
            /// Unknown for bootstrap nodes, which sort last.
            id: Option<Id>,
            addr: SocketAddr,
            stage: Stage,
        }
        let rank = |c: &Candidate| c.id.map_or([0xff; 20], |id| distance(&id, &target));

        let mut shortlist: Vec<Candidate> = self
            .table
            .lock()
            .expect("table lock")
            .closest(&target, K * 2)
            .into_iter()
            .map(|(id, addr)| Candidate { id: Some(id), addr, stage: Stage::New })
            .collect();
        if shortlist.len() < K {
            for addr in self.saved.iter().filter(|addr| self.may_contact(addr)) {
                if !shortlist.iter().any(|c| c.addr == *addr) {
                    shortlist.push(Candidate { id: None, addr: *addr, stage: Stage::New });
                }
            }
        }
        let mut bootstrap_attempts = 0;
        let mut asked: HashSet<SocketAddr> = HashSet::new();
        let mut peers: Vec<SocketAddr> = Vec::new();
        let (start, mut answered) = (shortlist.len(), 0);

        for _ in 0..MAX_LOOKUP_ROUNDS {
            shortlist.sort_by_key(rank);
            shortlist.truncate(SHORTLIST);
            // Stop once the closest nodes have all answered.
            let mut next: Vec<(SocketAddr, bool)> =
                shortlist.iter().take(K).filter(|c| c.stage == Stage::New).take(ALPHA).map(|c| (c.addr, c.id.is_none())).collect();
            if next.is_empty() {
                // Nobody has answered at all: fall back on the bootstrap nodes.
                if answered > 0 || bootstrap_attempts == FIRST_CONTACT_ATTEMPTS {
                    break;
                }
                bootstrap_attempts += 1;
                for addr in self.bootstrap_addresses().await {
                    shortlist.push(Candidate { id: None, addr, stage: Stage::New });
                    next.push((addr, true));
                }
            }
            let mut round = JoinSet::new();
            let mut fresh = Vec::new();
            for (addr, first_contact) in next {
                asked.insert(addr);
                let dht = self.clone();
                round.spawn(async move {
                    let (name, key) = if get_peers { ("get_peers", "info_hash") } else { ("find_node", "target") };
                    let patience = if first_contact { FIRST_CONTACT_TIMEOUT } else { RPC_TIMEOUT };
                    (addr, dht.query(addr, name, vec![(key, Item::bytes(target))], patience).await)
                });
            }
            while let Some(Ok((addr, reply))) = round.join_next().await {
                let Some(reply) = reply else {
                    shortlist.retain(|c| c.addr != addr);
                    continue;
                };
                answered += 1;
                if let Some(candidate) = shortlist.iter_mut().find(|c| c.addr == addr) {
                    candidate.id = Some(reply.id);
                    candidate.stage = Stage::Answered(reply.token);
                }
                for peer in reply.peers {
                    if peers.len() < MAX_PEERS_PER_LOOKUP && self.may_contact(&peer) && !peers.contains(&peer) {
                        peers.push(peer);
                        fresh.push(peer);
                    }
                }
                for (id, node) in reply.nodes {
                    if self.may_contact(&node) && !asked.contains(&node) && !shortlist.iter().any(|c| c.addr == node) {
                        shortlist.push(Candidate { id: Some(id), addr: node, stage: Stage::New });
                    }
                }
            }
            if let (Some(found), false) = (found, fresh.is_empty()) {
                found(fresh);
            }
        }
        debug!(start, asked = asked.len(), answered, peers = peers.len(), "DHT lookup ended");
        shortlist.sort_by_key(rank);
        let closest = shortlist
            .into_iter()
            .filter_map(|c| match c.stage {
                Stage::Answered(token) => Some((c.addr, token)),
                Stage::New => None,
            })
            .take(K)
            .collect();
        (peers, closest)
    }

    async fn bootstrap_addresses(&self) -> Vec<SocketAddr> {
        let mut addrs = Vec::new();
        for host in &self.bootstrap {
            match tokio::net::lookup_host(host.as_str()).await {
                Ok(found) => addrs.extend(found.filter(|addr| self.may_contact(addr)).take(2)),
                Err(error) => debug!(host, %error, "resolving a DHT bootstrap node failed"),
            }
        }
        addrs
    }

    /// Sends a query and waits for the matching reply.
    async fn query(&self, addr: SocketAddr, name: &str, mut args: Vec<(&str, Item)>, patience: Duration) -> Option<Reply> {
        let transaction = self.next_transaction.fetch_add(1, Ordering::Relaxed);
        args.push(("id", Item::bytes(self.id())));
        let packet =
            Item::dict([("a", Item::dict(args)), ("q", Item::bytes(name)), ("t", Item::bytes(transaction.to_be_bytes())), ("y", Item::bytes("q"))]).encode();
        let (reply, receiver) = oneshot::channel();
        self.pending.lock().expect("pending lock").insert(transaction, Pending { addr, reply });
        let answered = match self.socket.send_to(&packet, addr).await {
            Ok(_) => timeout(patience, receiver).await.ok().and_then(Result::ok),
            Err(_) => None,
        };
        self.pending.lock().expect("pending lock").remove(&transaction);
        if let Some(claimed) = answered.as_ref().and_then(|reply| reply.seen_as) {
            self.note_address(addr.ip(), claimed);
        }
        let mut table = self.table.lock().expect("table lock");
        match &answered {
            Some(reply) => table.seen(reply.id, addr),
            None => table.failed(addr),
        }
        answered
    }

    async fn receive(self: Arc<Self>) {
        // With uTP on the socket, what waits there is read together.
        let offload = self.utp.as_ref().and_then(|utp| utp.offload_of(&self.socket));
        let mut batch = crate::utp::Batch::new(self.utp.is_some());
        loop {
            if crate::utp::read(&self.socket, offload.as_deref(), &mut batch).await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            for (datagram, from) in batch.datagrams() {
                self.take(datagram, from).await;
            }
        }
    }

    /// Takes a datagram read from the socket.
    async fn take(&self, datagram: &[u8], from: SocketAddr) {
        // Every DHT packet is a dictionary; no uTP packet looks like one.
        if datagram.first() != Some(&b'd') {
            match &self.utp {
                Some(utp) => utp.deliver(datagram, from),
                #[cfg(feature = "webrtc")]
                None => {
                    if let Some(webrtc) = self.webrtc.get().filter(|_| crate::webrtc::claims(datagram)) {
                        webrtc.deliver(datagram, from);
                    }
                }
                #[cfg(not(feature = "webrtc"))]
                None => {}
            }
            return;
        }
        if !self.may_contact(&from) {
            return;
        }
        let Ok(packet) = bencode::decode(datagram) else { return };
        let Some(packet) = packet.as_dict() else { return };
        let Some(transaction) = packet.get("t").and_then(Value::as_bytes) else { return };
        match packet.get("y").and_then(Value::as_bytes) {
            Some(b"r") => {
                let Some(mut reply) = packet.get("r").and_then(Value::as_dict).and_then(|body| parse_reply(body, self.v6)) else { return };
                reply.seen_as = packet.get("ip").and_then(Value::as_bytes).and_then(parse_address);
                let Ok(transaction) = <[u8; 2]>::try_from(transaction).map(u16::from_be_bytes) else { return };
                let mut pending = self.pending.lock().expect("pending lock");
                // The reply must come from the address that was asked.
                if pending.get(&transaction).is_some_and(|p| p.addr == from)
                    && let Some(waiting) = pending.remove(&transaction)
                {
                    let _ = waiting.reply.send(reply);
                }
            }
            Some(b"q") => {
                if let Some(answer) = self.answer(packet, from)
                    && self.within_budget(from.ip())
                {
                    // The asker is told its address as seen from here (BEP 42).
                    let reply = Item::dict([
                        ("ip", Item::Bytes(compact_peer(&from))),
                        ("r", Item::dict(answer)),
                        ("t", Item::bytes(transaction)),
                        ("y", Item::bytes("r")),
                    ]);
                    let _ = self.socket.send_to(&reply.encode(), from).await;
                }
            }
            _ => {}
        }
    }

    fn within_budget(&self, from: IpAddr) -> bool {
        let mut budget = self.budget.lock().expect("budget lock");
        if budget.second.elapsed() >= Duration::from_secs(1) {
            budget.second = Instant::now();
            budget.used = 0;
            budget.by_address.clear();
        }
        if budget.used >= REPLIES_PER_SECOND {
            return false;
        }
        let sent = budget.by_address.entry(from).or_default();
        if *sent >= REPLIES_PER_ADDRESS {
            return false;
        }
        *sent += 1;
        budget.used += 1;
        true
    }

    /// Builds the reply to a query from another node, if it deserves one.
    fn answer(&self, packet: &Dict<'_>, from: SocketAddr) -> Option<Vec<(&'static str, Item)>> {
        let args = packet.get("a")?.as_dict()?;
        let hash = |key: &str| args.get(key)?.as_bytes().and_then(|b| Id::try_from(b).ok());
        hash("id")?;
        // The nodes of the IPv6 network go by another name (BEP 32). A
        // query may say which of the two it wants; otherwise it gets
        // those of the network it came over.
        let asked = |kind: &[u8]| args.get("want").and_then(Value::as_list).is_some_and(|want| want.iter().any(|item| item.as_bytes() == Some(kind)));
        let (want4, want6) = match (asked(b"n4"), asked(b"n6")) {
            (false, false) => (!self.v6, self.v6),
            wanted => wanted,
        };
        let sibling = self.sibling.get().and_then(Weak::upgrade);
        let nodes = |reply: &mut Vec<(&'static str, Item)>, target: &Id| {
            for (v6, key, wanted) in [(false, "nodes", want4), (true, "nodes6", want6)] {
                let node = if v6 == self.v6 { Some(self) } else { sibling.as_deref() };
                if let Some(node) = node.filter(|_| wanted) {
                    let closest = node.table.lock().expect("table lock").closest(target, K);
                    reply.push((key, Item::Bytes(closest.iter().flat_map(|(id, addr)| compact_node(id, addr)).collect())));
                }
            }
        };
        let mut reply = vec![("id", Item::bytes(self.id()))];
        match packet.get("q")?.as_bytes()? {
            b"ping" => {}
            b"find_node" => nodes(&mut reply, &hash("target")?),
            b"get_peers" => {
                let info_hash = hash("info_hash")?;
                let store = self.store.lock().expect("store lock");
                let peers: Vec<Item> = store
                    .get(&info_hash)
                    .into_iter()
                    .flatten()
                    .filter(|(_, at)| at.elapsed() < PEER_LIFETIME)
                    .take(50)
                    .map(|(addr, _)| Item::Bytes(compact_peer(addr)))
                    .collect();
                if !peers.is_empty() {
                    reply.push(("values", Item::List(peers)));
                }
                drop(store);
                nodes(&mut reply, &info_hash);
                reply.push(("token", Item::bytes(self.token(from.ip(), false))));
            }
            b"announce_peer" => {
                let info_hash = hash("info_hash")?;
                let token = args.get("token")?.as_bytes()?;
                if token != self.token(from.ip(), false) && token != self.token(from.ip(), true) {
                    return None;
                }
                let implied = args.get("implied_port").and_then(Value::as_int).is_some_and(|n| n != 0);
                let port = if implied { from.port() } else { u16::try_from(args.get("port")?.as_int()?).ok()? };
                let peer = SocketAddr::new(from.ip(), port);
                let mut store = self.store.lock().expect("store lock");
                if port != 0 && (store.len() < MAX_STORED_TORRENTS || store.contains_key(&info_hash)) {
                    let peers = store.entry(info_hash).or_default();
                    peers.retain(|(addr, at)| *addr != peer && at.elapsed() < PEER_LIFETIME);
                    if peers.len() < MAX_STORED_PEERS {
                        peers.push((peer, Instant::now()));
                    }
                }
            }
            _ => return None,
        }
        Some(reply)
    }

    /// The token an address must present to announce: a keyed hash of the
    /// address, so that only the owner of an address can announce it.
    fn token(&self, ip: IpAddr, previous: bool) -> [u8; 8] {
        let secrets = self.secrets.lock().expect("secrets lock");
        let mut hasher = Sha1::new();
        hasher.update(if previous { secrets.previous } else { secrets.current });
        match ip {
            IpAddr::V4(ip) => hasher.update(ip.octets()),
            IpAddr::V6(ip) => hasher.update(ip.octets()),
        }
        hasher.finalize()[..8].try_into().expect("8 bytes")
    }

    /// Joins the network, then keeps the routing table and secrets fresh.
    async fn maintain(self: Arc<Self>) {
        let mut refreshed: Option<Instant> = None;
        loop {
            let nodes = self.table.lock().expect("table lock").len();
            if nodes < K || refreshed.is_none_or(|at| at.elapsed() >= REFRESH_INTERVAL) {
                // Looking up our own id fills the buckets near us; a random
                // id then spreads the table over the rest of the space.
                self.lookup(self.id(), None).await;
                self.lookup(rand::random(), None).await;
                let now = self.table.lock().expect("table lock").len();
                if refreshed.is_none() && now > 0 {
                    info!(nodes = now, network = if self.v6 { "IPv6" } else { "IPv4" }, "joined the DHT");
                }
                if now > 0 {
                    refreshed = Some(Instant::now());
                }
            }
            {
                let mut secrets = self.secrets.lock().expect("secrets lock");
                if secrets.rotated.elapsed() >= SECRET_LIFETIME {
                    *secrets = Secrets { current: rand::random(), previous: secrets.current, rotated: Instant::now() };
                }
            }
            {
                let mut store = self.store.lock().expect("store lock");
                store.retain(|_, peers| {
                    peers.retain(|(_, at)| at.elapsed() < PEER_LIFETIME);
                    !peers.is_empty()
                });
            }
            tokio::time::sleep(Duration::from_secs(if refreshed.is_some() { 60 } else { 15 })).await;
        }
    }
}

/// An address and port as the protocol writes them: 6 bytes for IPv4, 18
/// for IPv6.
fn compact_peer(addr: &SocketAddr) -> Vec<u8> {
    let port = addr.port().to_be_bytes();
    match addr.ip() {
        IpAddr::V4(ip) => [&ip.octets()[..], &port].concat(),
        IpAddr::V6(ip) => [&ip.octets()[..], &port].concat(),
    }
}

fn compact_node(id: &Id, addr: &SocketAddr) -> Vec<u8> {
    [&id[..], &compact_peer(addr)].concat()
}

fn parse_peer(bytes: &[u8]) -> Option<SocketAddr> {
    let (ip, port) = bytes.split_at_checked(bytes.len().checked_sub(2)?)?;
    let ip: IpAddr = match ip.len() {
        4 => <[u8; 4]>::try_from(ip).ok()?.into(),
        16 => <[u8; 16]>::try_from(ip).ok()?.into(),
        _ => return None,
    };
    Some(SocketAddr::new(ip, u16::from_be_bytes([port[0], port[1]]))).filter(|addr| addr.port() != 0)
}

/// An address as nodes state it: four or sixteen bytes, with or without a
/// port after them.
fn parse_address(bytes: &[u8]) -> Option<IpAddr> {
    match bytes.len() {
        4 | 6 => Some(Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]).into()),
        16 | 18 => Some(std::net::Ipv6Addr::from(<[u8; 16]>::try_from(&bytes[..16]).ok()?).into()),
        _ => None,
    }
}

/// Reads a reply as a node of the IPv4 or the IPv6 network; nodes and
/// peers of the other kind are left out.
fn parse_reply(body: &Dict<'_>, v6: bool) -> Option<Reply> {
    let id = Id::try_from(body.get("id")?.as_bytes()?).ok()?;
    let (key, size) = if v6 { ("nodes6", 38) } else { ("nodes", 26) };
    let nodes = body.get(key).and_then(Value::as_bytes).unwrap_or_default();
    let nodes = nodes.chunks_exact(size).filter_map(|node| Some((Id::try_from(&node[..20]).ok()?, parse_peer(&node[20..])?))).collect();
    let peers = body.get("values").and_then(Value::as_list).unwrap_or_default();
    let peers = peers.iter().filter_map(|peer| parse_peer(peer.as_bytes()?)).filter(|peer| peer.is_ipv6() == v6).collect();
    let token = body.get("token").and_then(Value::as_bytes).filter(|t| t.len() <= 64).map(<[u8]>::to_vec);
    Some(Reply { seen_as: None, id, nodes, peers, token })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(first: u8, last: u8) -> Id {
        let mut id = [0; 20];
        (id[0], id[19]) = (first, last);
        id
    }

    fn addr(host: u8) -> SocketAddr {
        SocketAddr::new(Ipv4Addr::new(192, 0, 2, host).into(), 6881)
    }

    fn addr6(host: u16) -> SocketAddr {
        SocketAddr::new(std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, host).into(), 6881)
    }

    #[test]
    fn table_places_and_ranks_nodes() {
        let mut table = Table::new(id(0, 0));
        assert_eq!(table.bucket(&id(0x80, 0)), Some(0));
        assert_eq!(table.bucket(&id(0x01, 0)), Some(7));
        assert_eq!(table.bucket(&id(0, 1)), Some(159));
        assert_eq!(table.bucket(&id(0, 0)), None, "our own id");

        table.seen(id(0x80, 1), addr(1));
        table.seen(id(0x01, 1), addr(2));
        table.seen(id(0, 1), addr(3));
        table.seen(id(0, 0), addr(4));
        assert_eq!(table.len(), 3);
        let closest: Vec<SocketAddr> = table.closest(&id(0, 0), 2).into_iter().map(|(_, a)| a).collect();
        assert_eq!(closest, [addr(3), addr(2)]);
    }

    /// The examples of BEP 42: an address, the last byte of an id, and the
    /// start of the id that follows.
    const BEP_42: [([u8; 4], u8, [u8; 3]); 5] = [
        ([124, 31, 75, 21], 1, [0x5f, 0xbf, 0xbf]),
        ([21, 75, 31, 124], 86, [0x5a, 0x3c, 0xe9]),
        ([65, 23, 51, 170], 22, [0xa5, 0xd4, 0x32]),
        ([84, 124, 73, 14], 65, [0x1b, 0x03, 0x21]),
        ([43, 213, 53, 83], 90, [0xe5, 0x6f, 0x6c]),
    ];

    #[test]
    fn node_ids_follow_from_addresses() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        for (ip, last, start) in BEP_42 {
            let ip = IpAddr::from(ip);
            let mut id = [0x11; 20];
            (id[0], id[1], id[2], id[19]) = (start[0], start[1], start[2], last);
            assert!(is_secure(&id, ip), "{ip}");
            // Only the first 21 bits are fixed.
            id[2] ^= 0x07;
            assert!(is_secure(&id, ip), "{ip}");
            id[2] ^= 0x08;
            assert!(!is_secure(&id, ip), "{ip}");
            assert!(is_secure(&secure_id(ip), ip), "{ip}");
        }
        // An id made for one address does not fit another.
        let (first, second) = (IpAddr::from(BEP_42[0].0), IpAddr::from(BEP_42[1].0));
        assert!((0..8).any(|_| !is_secure(&secure_id(first), second)));
        // Local addresses are exempt, and IPv6 has its own rule.
        assert!(is_secure(&[7; 20], "192.168.1.10".parse().unwrap()));
        let v6: IpAddr = "2a01:db8:1:2:3:4:5:6".parse().unwrap();
        assert!(is_secure(&secure_id(v6), v6));
        assert_eq!(parse_address(&[192, 0, 2, 7, 0x1a, 0xe1]), Some("192.0.2.7".parse().unwrap()));
        assert_eq!(parse_address(&[1, 2, 3]), None);
    }

    #[test]
    fn table_prefers_ids_that_follow_from_addresses() {
        let mut table = Table::new(id(0, 0));
        // A bucket full of freely chosen ids.
        for n in 1..=8 {
            table.seen(id(0x80, n), addr(n));
        }
        assert_eq!(table.len(), K);
        // An id that follows from its address, landing in the same bucket, takes a place.
        let honest = addr(100);
        let honest_id = std::iter::repeat_with(|| secure_id(honest.ip())).find(|id| id[0] & 0x80 != 0).unwrap();
        table.seen(honest_id, honest);
        assert_eq!(table.len(), K);
        assert_eq!(table.closest(&honest_id, 1), [(honest_id, honest)]);
        // Another freely chosen id does not.
        table.seen(id(0x80, 60), addr(60));
        assert!(table.closest(&id(0x80, 60), 1)[0].1 != addr(60));
        // Moving to another id of our own keeps the nodes.
        let moved = table.moved_to(id(0xff, 0xff));
        assert!(moved.len() >= 1 && moved.len() <= K);
        assert_eq!(moved.closest(&honest_id, 1), [(honest_id, honest)]);
    }

    #[tokio::test]
    async fn own_id_follows_the_address_most_nodes_report() {
        let (dht, tasks) = Dht::start("127.0.0.1:0".parse().unwrap(), Config { bootstrap: Vec::new(), nodes: Vec::new() }, true).await.unwrap();
        let public = IpAddr::from(BEP_42[0].0);
        let other = IpAddr::from(BEP_42[1].0);
        let first = dht.id();
        // A node repeating itself counts once, and a minority changes nothing.
        for _ in 0..ADDRESS_VOTES {
            dht.note_address(addr(1).ip(), other);
        }
        for n in 2..ADDRESS_QUORUM as u8 {
            dht.note_address(addr(n).ip(), public);
        }
        // Addresses that are not public are not taken at all.
        for n in 100..130 {
            dht.note_address(addr(n).ip(), "10.0.0.1".parse().unwrap());
        }
        assert_eq!(dht.id(), first);
        // With enough nodes agreeing, the id is replaced by one that fits.
        for n in 2..=ADDRESS_QUORUM as u8 + 1 {
            dht.note_address(addr(n).ip(), public);
        }
        let adopted = dht.id();
        assert!(adopted != first && is_secure(&adopted, public));
        assert_eq!(dht.table.lock().unwrap().own, adopted);
        // Hearing the same again changes nothing.
        dht.note_address(addr(200).ip(), public);
        assert_eq!(dht.id(), adopted);
        tasks.into_iter().for_each(|task| task.abort());
    }

    #[test]
    fn table_resists_takeover_and_drops_dead_nodes() {
        let mut table = Table::new(id(0, 0));
        // A full bucket keeps its responsive nodes.
        for n in 1..=9 {
            table.seen(id(0x80, n), addr(n));
        }
        assert_eq!(table.len(), K);
        // One address cannot claim several ids, nor steal an existing id.
        table.seen(id(0x40, 1), addr(50));
        table.seen(id(0x40, 2), addr(50));
        table.seen(id(0x40, 1), addr(51));
        assert_eq!(table.closest(&id(0x40, 1), 1), [(id(0x40, 1), addr(50))]);
        assert_eq!(table.len(), K + 1);
        // A failing node makes room, and leaves after repeated failures.
        table.failed(addr(1));
        table.seen(id(0x80, 9), addr(9));
        assert!(table.closest(&id(0x80, 9), 1)[0].1 == addr(9));
        for _ in 0..MAX_FAILURES {
            table.failed(addr(50));
        }
        assert_eq!(table.len(), K);
    }

    #[tokio::test]
    async fn hands_out_the_nodes_of_the_network_asked_for() {
        let start = |local: &str| Dht::start(local.parse().unwrap(), Config { bootstrap: Vec::new(), nodes: Vec::new() }, true);
        let (four, _four) = start("127.0.0.1:0").await.unwrap();
        let Ok((six, _six)) = start("[::1]:0").await else {
            eprintln!("skipped: this host has no IPv6 loopback");
            return;
        };
        four.table.lock().unwrap().seen(id(7, 7), addr(9));
        six.table.lock().unwrap().seen(id(8, 8), addr6(9));
        let query = |want: Option<&[&str]>| {
            let mut args = vec![("id", Item::bytes(id(1, 1))), ("target", Item::bytes(id(7, 0)))];
            if let Some(want) = want {
                args.push(("want", Item::List(want.iter().map(Item::bytes).collect())));
            }
            Item::dict([("a", Item::dict(args)), ("q", Item::bytes("find_node"))]).encode()
        };
        let keys = |node: &Dht, want: Option<&[&str]>| {
            let packet = query(want);
            let packet = bencode::decode(&packet).unwrap();
            let reply = node.answer(packet.as_dict().unwrap(), addr(3)).unwrap();
            reply.iter().map(|(key, _)| *key).filter(|key| key.starts_with("nodes")).collect::<Vec<_>>()
        };
        // Alone, a node has only its own to give.
        assert_eq!(keys(&four, Some(&["n4", "n6"])), ["nodes"]);
        Dht::pair(&four, &six);
        // Unasked, those of the network the query came over; asked, either or both.
        assert_eq!((keys(&four, None), keys(&six, None)), (vec!["nodes"], vec!["nodes6"]));
        assert_eq!((keys(&four, Some(&["n6"])), keys(&six, Some(&["n4"]))), (vec!["nodes6"], vec!["nodes"]));
        assert_eq!(keys(&four, Some(&["n4", "n6"])), ["nodes", "nodes6"]);
        assert_eq!(keys(&six, Some(&["n9"])), ["nodes6"]);
        // And they are the other node's own.
        let packet = query(Some(&["n6"]));
        let packet = bencode::decode(&packet).unwrap();
        let reply = Item::dict(four.answer(packet.as_dict().unwrap(), addr(3)).unwrap()).encode();
        let reply = bencode::decode(&reply).unwrap();
        assert_eq!(parse_reply(reply.as_dict().unwrap(), true).unwrap().nodes, [(id(8, 8), addr6(9))]);
    }

    #[test]
    fn replies_parse_and_ignore_junk() {
        let node = compact_node(&id(7, 7), &addr(9));
        let body = Item::dict([
            ("id", Item::bytes(id(1, 1))),
            ("nodes", Item::Bytes([node.clone(), vec![1, 2, 3]].concat())),
            ("token", Item::bytes("tok")),
            ("values", Item::List(vec![Item::Bytes(compact_peer(&addr(5))), Item::bytes("short"), Item::Bytes(compact_peer(&addr6(5)))])),
            ("nodes6", Item::Bytes([compact_node(&id(8, 8), &addr6(9)), vec![1, 2, 3]].concat())),
        ])
        .encode();
        let value = bencode::decode(&body).unwrap();
        // Each network reads its own nodes and peers out of the same reply.
        let reply = parse_reply(value.as_dict().unwrap(), true).unwrap();
        assert_eq!((reply.nodes, reply.peers), (vec![(id(8, 8), addr6(9))], vec![addr6(5)]));
        let reply = parse_reply(value.as_dict().unwrap(), false).unwrap();
        assert_eq!(reply.id, id(1, 1));
        assert_eq!(reply.nodes, [(id(7, 7), addr(9))]);
        assert_eq!(reply.peers, [addr(5)]);
        assert_eq!(reply.token.as_deref(), Some(&b"tok"[..]));

        let value = bencode::decode(b"d2:id3:abce").unwrap();
        assert!(parse_reply(value.as_dict().unwrap(), false).is_none());
    }

    #[tokio::test]
    async fn nodes_find_each_other_and_announced_peers() {
        find_each_other("127.0.0.1:0".parse().unwrap()).await;
    }

    /// The same over IPv6, where nodes and peers are written differently.
    #[tokio::test]
    async fn nodes_find_each_other_over_ipv6() {
        let local: SocketAddr = "[::1]:0".parse().unwrap();
        if std::net::UdpSocket::bind(local).is_err() {
            eprintln!("skipped: this host has no IPv6 loopback");
            return;
        }
        find_each_other(local).await;
        // A node of one network has no use for the other's nodes.
        let nodes = vec![addr(1), addr6(1)];
        let (dht, tasks) = Dht::start(local, Config { bootstrap: Vec::new(), nodes }, true).await.unwrap();
        assert_eq!(dht.saved, [addr6(1)]);
        assert!(dht.may_contact(&addr6(2)) && !dht.may_contact(&addr(2)));
        tasks.into_iter().for_each(|task| task.abort());
    }

    async fn find_each_other(local: SocketAddr) {
        let start = |bootstrap: Vec<String>| Dht::start(local, Config { bootstrap, nodes: Vec::new() }, true);
        let (router, _r) = start(Vec::new()).await.unwrap();
        let router_addr = router.socket.local_addr().unwrap().to_string();
        let (a, _a) = start(vec![router_addr.clone()]).await.unwrap();
        let (b, _b) = start(vec![router_addr]).await.unwrap();

        let info_hash = id(0xaa, 0xbb);
        assert!(a.get_peers(info_hash, Some(4242), |_| {}).await.is_empty());
        let early = Mutex::new(Vec::new());
        let found = b.get_peers(info_hash, None, |peers| early.lock().unwrap().extend(peers)).await;
        assert_eq!(*early.lock().unwrap(), found);
        let expected = SocketAddr::new(local.ip(), 4242);
        assert_eq!(found, [expected]);
        assert!(b.table.lock().unwrap().len() >= 1);

        // A node restarted with only saved nodes finds the peer without
        // any bootstrap node.
        let saved = b.nodes();
        assert_eq!(saved, [router.socket.local_addr().unwrap()]);
        let (c, _c) = Dht::start(local, Config { bootstrap: Vec::new(), nodes: saved }, true).await.unwrap();
        assert_eq!(c.get_peers(info_hash, None, |_| {}).await, [expected]);

        // An announcement with a forged token is ignored.
        let args = vec![("info_hash", Item::bytes(id(1, 2))), ("port", Item::Int(1)), ("token", Item::bytes("forged"))];
        let router_addr = router.socket.local_addr().unwrap();
        assert!(b.query(router_addr, "announce_peer", args, Duration::from_millis(300)).await.is_none());
        assert!(!router.store.lock().unwrap().contains_key(&id(1, 2)));
    }
}
