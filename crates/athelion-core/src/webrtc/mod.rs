//! Peers over WebRTC data channels, which is how browsers and the
//! clients that speak WebTorrent take part in a swarm.
//!
//! Such a connection runs over the session's UDP port, beside uTP and the
//! DHT: this module tells its datagrams from theirs and passes each to
//! the connection it belongs to. The connections themselves are in
//! `connection`. Peers are introduced by WebSocket trackers (see
//! `torrent::webtorrent`), never by address.

mod connection;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use crate::tracker::is_public;

/// Addresses that datagrams are passed on from, for all connections together.
const MAX_ROUTES: usize = 4096;
/// Datagrams that wait for a connection to take them; more are lost, as on a network.
const QUEUE: usize = 256;

/// Where the datagrams of one connection go.
type Route = mpsc::Sender<(Vec<u8>, SocketAddr)>;

/// The WebRTC side of a session's UDP sockets.
pub(crate) struct Endpoint {
    v4: Option<Arc<UdpSocket>>,
    v6: Option<Arc<UdpSocket>>,
    /// What the sockets are bound to.
    bound4: Option<SocketAddr>,
    bound6: Option<SocketAddr>,
    /// Whether peers at addresses that are not public are spoken to.
    allow_private: bool,
    /// Says which addresses get no answer at all, once the session has set it.
    pub(crate) refused: OnceLock<Box<dyn Fn(IpAddr) -> bool + Send + Sync>>,
    /// Says where this host is reached from outside, if that is known
    /// and is not one of its own addresses: behind a router that passes
    /// the port on.
    pub(crate) public: OnceLock<Box<dyn Fn() -> Option<SocketAddr> + Send + Sync>>,
    routes: Mutex<Routes>,
    /// The peers a connection is made or in the making with, by torrent
    /// and by the name the peer goes by at the trackers, with how far
    /// the connection is (a `Stage`).
    met: Mutex<HashMap<Pair, Arc<AtomicU8>>>,
}

#[derive(Default)]
struct Routes {
    /// By the name a connection gave itself, which a peer's connectivity
    /// checks carry.
    by_name: HashMap<String, Route>,
    /// By the address a peer was heard from or said it has.
    by_addr: HashMap<SocketAddr, Route>,
}

/// A torrent and a peer of it, by the name it goes by at the trackers.
type Pair = ([u8; 20], [u8; 20]);

/// A connection with a peer of a torrent, made or in the making: while
/// this lives, the session takes no second one from that peer.
pub(crate) struct Meeting {
    endpoint: Arc<Endpoint>,
    key: Pair,
    stage: Arc<AtomicU8>,
}

/// How far a connection with a peer is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Stage {
    /// The peer's offer was answered.
    Answered = 0,
    /// The peer answered an offer of ours.
    Offered = 1,
    Open = 2,
}

impl Meeting {
    pub(crate) fn opened(&self) {
        self.stage.store(Stage::Open as u8, Ordering::Relaxed);
    }
}

impl Drop for Meeting {
    fn drop(&mut self) {
        self.endpoint.met.lock().expect("met lock").remove(&self.key);
    }
}

/// The meeting a connection stands for, once it is known whom it is with.
pub(crate) type Held = Arc<Mutex<Option<Meeting>>>;

/// Takes a connection out of the tables when it ends.
struct Registration {
    endpoint: Arc<Endpoint>,
    name: String,
    route: Route,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut routes = self.endpoint.routes.lock().expect("webrtc routes lock");
        routes.by_name.remove(&self.name);
        routes.by_addr.retain(|_, route| !route.same_channel(&self.route));
    }
}

/// Whether a datagram is WebRTC's: a STUN message or a DTLS record. No
/// DHT message begins like either, and a uTP packet does only by a
/// coincidence of four bytes of its clock with STUN's fixed ones and of
/// its connection number with the length; such a packet is lost once and
/// sent again.
pub(crate) fn claims(datagram: &[u8]) -> bool {
    match datagram {
        [0..=3, _, high, low, 0x21, 0x12, 0xa4, 0x42, ..] => datagram.len() == 20 + usize::from(u16::from_be_bytes([*high, *low])),
        [20..=25, 0xfe, 0xfd | 0xff, ..] => true,
        _ => false,
    }
}

/// The name of the connection a STUN request is for: its `USERNAME`
/// begins with the name of the side it is sent to.
fn named(datagram: &[u8]) -> Option<&str> {
    const BINDING_REQUEST: [u8; 2] = [0x00, 0x01];
    const USERNAME: u16 = 0x0006;
    if datagram.get(..2)? != BINDING_REQUEST {
        return None;
    }
    let mut rest = datagram.get(20..)?;
    while let [kind_high, kind_low, length_high, length_low, tail @ ..] = rest {
        let length = usize::from(u16::from_be_bytes([*length_high, *length_low]));
        let value = tail.get(..length)?;
        if u16::from_be_bytes([*kind_high, *kind_low]) == USERNAME {
            return std::str::from_utf8(value).ok()?.split(':').next();
        }
        rest = tail.get(length.next_multiple_of(4)..)?;
    }
    None
}

/// The address this host sends from to reach the wider network, as far
/// as the routing table says. Nothing is sent to find out.
fn outward(v6: bool) -> Option<IpAddr> {
    let (from, towards): (SocketAddr, SocketAddr) = match v6 {
        false => ((Ipv4Addr::UNSPECIFIED, 0).into(), (Ipv4Addr::new(192, 0, 2, 1), 9).into()),
        true => ((Ipv6Addr::UNSPECIFIED, 0).into(), (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 9).into()),
    };
    let probe = std::net::UdpSocket::bind(from).ok()?;
    probe.connect(towards).ok()?;
    Some(probe.local_addr().ok()?.ip()).filter(|ip| !ip.is_unspecified())
}

impl Endpoint {
    /// The WebRTC side of these sockets, of which there is at least one.
    pub(crate) fn new(v4: Option<Arc<UdpSocket>>, v6: Option<Arc<UdpSocket>>, allow_private: bool) -> Arc<Self> {
        let bound = |socket: &Option<Arc<UdpSocket>>| socket.as_ref()?.local_addr().ok();
        let (bound4, bound6) = (bound(&v4), bound(&v6));
        Arc::new(Endpoint {
            v4,
            v6,
            bound4,
            bound6,
            allow_private,
            refused: OnceLock::new(),
            public: OnceLock::new(),
            routes: Mutex::default(),
            met: Mutex::default(),
        })
    }

    /// The addresses peers are told to reach this host at for now, one
    /// of each kind. A socket bound to every address is reached at the
    /// one the system would send from, which changes with the network.
    fn locals(&self) -> [Option<SocketAddr>; 2] {
        [self.bound4, self.bound6].map(|bound| {
            let bound = bound?;
            let ip = if bound.ip().is_unspecified() { outward(bound.is_ipv6())? } else { bound.ip() };
            Some(SocketAddr::new(ip, bound.port()))
        })
    }

    /// How far a connection with this peer for this torrent is, if
    /// there is one.
    pub(crate) fn met(&self, torrent: [u8; 20], peer: [u8; 20]) -> Option<Stage> {
        let stage = self.met.lock().expect("met lock").get(&(torrent, peer))?.load(Ordering::Relaxed);
        Some(match stage {
            0 => Stage::Answered,
            1 => Stage::Offered,
            _ => Stage::Open,
        })
    }

    /// Notes that a connection with this peer is in the making, by its
    /// offer or by ours, unless there is one already. What is returned
    /// stands for it until dropped.
    pub(crate) fn meet(self: &Arc<Self>, torrent: [u8; 20], peer: [u8; 20], stage: Stage) -> Option<Meeting> {
        let mut met = self.met.lock().expect("met lock");
        if met.contains_key(&(torrent, peer)) {
            return None;
        }
        let stage = Arc::new(AtomicU8::new(stage as u8));
        met.insert((torrent, peer), stage.clone());
        Some(Meeting { endpoint: self.clone(), key: (torrent, peer), stage })
    }

    /// Whether a peer at this address is spoken to at all.
    fn may_contact(&self, addr: &SocketAddr) -> bool {
        (self.allow_private || is_public(addr.ip())) && addr.port() != 0 && !self.refused.get().is_some_and(|refused| refused(addr.ip()))
    }

    /// Takes a datagram that [`claims`] said is WebRTC's.
    pub(crate) fn deliver(&self, datagram: &[u8], from: SocketAddr) {
        let from = SocketAddr::new(from.ip().to_canonical(), from.port());
        let route = {
            let mut routes = self.routes.lock().expect("webrtc routes lock");
            match named(datagram) {
                // A check says which connection it is for, from whatever
                // address it comes: that of a peer behind a router is
                // learned this way.
                Some(name) => {
                    let Some(route) = routes.by_name.get(name).cloned() else { return };
                    if !self.may_contact(&from) {
                        return;
                    }
                    // The first to be heard from an address keeps it: what
                    // follows from there carries no name.
                    if routes.by_addr.len() < MAX_ROUTES {
                        routes.by_addr.entry(from).or_insert_with(|| route.clone());
                    }
                    route
                }
                None => match routes.by_addr.get(&from) {
                    Some(route) => route.clone(),
                    None => return,
                },
            }
        };
        // A connection that cannot keep up loses the datagram, as a network would.
        let _ = route.try_send((datagram.to_vec(), from));
    }

    /// Reads a socket that nothing else reads: without the DHT and uTP,
    /// the port is WebRTC's alone.
    pub(crate) fn serve(self: &Arc<Self>, socket: Arc<UdpSocket>) -> tokio::task::JoinHandle<()> {
        let endpoint = self.clone();
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 2048];
            loop {
                match socket.recv_from(&mut buffer).await {
                    Ok((length, from)) if claims(&buffer[..length]) => endpoint.deliver(&buffer[..length], from),
                    Ok(_) => {}
                    Err(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A STUN request as a browser sends it, with these attributes.
    fn request(attributes: &[(u16, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (kind, value) in attributes {
            body.extend_from_slice(&kind.to_be_bytes());
            body.extend_from_slice(&(value.len() as u16).to_be_bytes());
            body.extend_from_slice(value);
            body.resize(body.len().next_multiple_of(4), 0);
        }
        let mut message = vec![0x00, 0x01];
        message.extend_from_slice(&(body.len() as u16).to_be_bytes());
        message.extend_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
        message.extend_from_slice(&[7; 12]);
        message.extend_from_slice(&body);
        message
    }

    #[test]
    fn tells_its_datagrams_from_those_of_utp_and_the_dht() {
        assert!(claims(&request(&[(0x0006, b"ours:theirs")])));
        // The records of a DTLS handshake and of its data.
        assert!(claims(&[22, 0xfe, 0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]));
        assert!(claims(&[23, 0xfe, 0xfd, 0, 1, 0, 0, 0, 0, 0, 5, 0, 1, 0]));
        // A DHT query, and uTP packets of every kind: data, end, state, reset, request.
        assert!(!claims(b"d1:ad2:id20:aaaaaaaaaaaaaaaaaaaae1:q4:ping1:t2:aa1:y1:qe"));
        for kind in [0x01u8, 0x11, 0x21, 0x31, 0x41] {
            let mut packet = vec![kind, 0, 0x12, 0x34];
            packet.extend_from_slice(&[9; 16]);
            assert!(!claims(&packet), "{kind:#x}");
        }
        // A STUN header whose length is not that of the datagram is not one.
        let mut cut = request(&[(0x0006, b"ours:theirs")]);
        cut.pop();
        assert!(!claims(&cut));
        assert!(!claims(&[]));
    }

    #[test]
    fn reads_the_name_a_check_is_for() {
        assert_eq!(named(&request(&[(0x0024, &[0; 4]), (0x0006, b"ours:theirs"), (0x0008, &[1; 20])])), Some("ours"));
        assert_eq!(named(&request(&[(0x0024, &[0; 4])])), None);
        // An answer names nothing, and a length past the end is no name.
        let mut answer = request(&[(0x0006, b"ours:theirs")]);
        answer[0] = 0x01;
        assert_eq!(named(&answer), None);
        let mut broken = request(&[(0x0006, b"ours:theirs")]);
        broken[23] = 200;
        assert_eq!(named(&broken), None);
    }

    /// Datagrams go to the connection a check names and then to it from
    /// the same address; nothing goes anywhere from an address the
    /// policy forbids, or without a name that is known.
    #[tokio::test]
    async fn passes_datagrams_to_the_connection_they_name() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let public = Endpoint::new(Some(socket.clone()), None, false);
        let (route, mut taken) = mpsc::channel(QUEUE);
        public.routes.lock().unwrap().by_name.insert("ours".into(), route.clone());
        let check = request(&[(0x0006, b"ours:theirs")]);
        let record = [23, 0xfe, 0xfd, 0, 1];
        let (peer, private): (SocketAddr, SocketAddr) = ("203.0.113.7:4000".parse().unwrap(), "192.168.0.7:4000".parse().unwrap());
        public.deliver(&record, peer);
        assert!(taken.try_recv().is_err(), "a record from an address nothing was heard from");
        public.deliver(&check, private);
        public.deliver(&request(&[(0x0006, b"other:theirs")]), peer);
        assert!(taken.try_recv().is_err());
        public.deliver(&check, peer);
        public.deliver(&record, peer);
        assert_eq!(taken.try_recv().unwrap(), (check.clone(), peer));
        assert_eq!(taken.try_recv().unwrap(), (record.to_vec(), peer));
        // The connection's end takes its entries with it.
        drop(Registration { endpoint: public.clone(), name: "ours".into(), route });
        public.deliver(&check, peer);
        public.deliver(&record, peer);
        assert!(taken.try_recv().is_err());
        assert!(public.routes.lock().unwrap().by_addr.is_empty());
    }

    /// A peer of a torrent is met once at a time: again when the first
    /// meeting is over, and the same peer for another torrent besides.
    #[tokio::test]
    async fn meets_a_peer_of_a_torrent_once_at_a_time() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let endpoint = Endpoint::new(Some(socket), None, true);
        let (torrent, peer) = ([1; 20], [2; 20]);
        assert_eq!(endpoint.met(torrent, peer), None);
        let meeting = endpoint.meet(torrent, peer, Stage::Answered).unwrap();
        assert_eq!(endpoint.met(torrent, peer), Some(Stage::Answered));
        assert!(endpoint.meet(torrent, peer, Stage::Offered).is_none());
        let other = endpoint.meet([3; 20], peer, Stage::Offered).unwrap();
        assert_eq!(endpoint.met([3; 20], peer), Some(Stage::Offered));
        meeting.opened();
        assert_eq!(endpoint.met(torrent, peer), Some(Stage::Open));
        drop((meeting, other));
        assert_eq!(endpoint.met(torrent, peer), None);
        assert!(endpoint.meet(torrent, peer, Stage::Offered).is_some());
    }
}
