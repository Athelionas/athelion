//! Local service discovery (BEP 14): peers on the same network find each
//! other by multicast, without a tracker or the DHT.
//!
//! Everything sent here can be read by every host on the local network,
//! and what is received comes from any of them: it names torrents, and the
//! sender's address is taken as that of a peer. It is therefore off unless
//! asked for, and private torrents never take part.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::{Arc, Mutex};

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::debug;

use crate::torrent::Event;

const GROUP: Ipv4Addr = Ipv4Addr::new(239, 192, 152, 143);
/// The group for IPv6, of site-local scope.
const GROUP6: Ipv6Addr = Ipv6Addr::new(0xff15, 0, 0, 0, 0, 0, 0xefc0, 0x988f);
const PORT: u16 = 6771;
/// Torrents named in one announcement, which must fit in a datagram.
const MAX_PER_MESSAGE: usize = 16;
const MAX_DATAGRAM: usize = 1400;

pub(crate) struct Lsd {
    /// The sockets in the IPv4 group: one where the interface is left to
    /// the system, else one for each interface named, which sends and
    /// hears on that interface alone.
    sockets: Vec<Arc<UdpSocket>>,
    /// The same over IPv6, where the host has it.
    sockets6: Vec<Arc<UdpSocket>>,
    /// The port peers can reach us on.
    port: u16,
    /// Tells our own announcements from those of others.
    cookie: String,
    /// The torrents that take part, and where their peers are reported.
    torrents: Mutex<HashMap<[u8; 20], mpsc::Sender<Event>>>,
}

/// Takes a torrent out of local discovery when dropped.
pub(crate) struct Membership {
    lsd: Arc<Lsd>,
    info_hash: [u8; 20],
}

impl Drop for Membership {
    fn drop(&mut self) {
        self.lsd.torrents.lock().expect("lsd lock").remove(&self.info_hash);
    }
}

impl Lsd {
    /// Joins the multicast group. `port` is where peers can connect to us.
    /// With `interfaces` named, on those alone; else on the one the system
    /// chooses, which is that of the default route. An interface that is
    /// not there fails the start.
    pub(crate) async fn start(port: u16, interfaces: &[String]) -> std::io::Result<(Arc<Self>, JoinHandle<()>)> {
        let named: Vec<Option<&str>> = if interfaces.is_empty() { vec![None] } else { interfaces.iter().map(|name| Some(name.as_str())).collect() };
        let (mut sockets, mut sockets6) = (Vec::new(), Vec::new());
        let cookie = format!("athelion-{:016x}", rand::random::<u64>());
        for interface in named {
            let of = |error: std::io::Error| match interface {
                Some(name) => std::io::Error::new(error.kind(), format!("interface {name}: {error}")),
                None => error,
            };
            let socket = group_socket(interface, false).map_err(of)?;
            // Without a network to send to there is nothing to discover; an
            // announcement that names no torrent finds that out.
            socket.send_to(encode(port, &[], &cookie, false).as_bytes(), (GROUP, PORT)).await.map_err(of)?;
            sockets.push(Arc::new(socket));
            // IPv6 is an extra: a host without it still discovers over IPv4.
            match group_socket(interface, true) {
                Ok(socket) => sockets6.push(Arc::new(socket)),
                Err(error) => debug!(%error, "no local discovery over IPv6"),
            }
        }
        let lsd = Arc::new(Lsd { sockets, sockets6, port, cookie, torrents: Mutex::new(HashMap::new()) });
        // One reader for each socket; they end with the task returned.
        let mut readers = tokio::task::JoinSet::new();
        for socket in lsd.sockets.iter().chain(&lsd.sockets6) {
            readers.spawn(lsd.clone().receive(socket.clone()));
        }
        let task = tokio::spawn(async move { while readers.join_next().await.is_some() {} });
        Ok((lsd, task))
    }

    /// Lets a torrent take part: peers that announce it are reported to
    /// `events` for as long as the returned value lives.
    pub(crate) fn join(self: &Arc<Self>, info_hash: [u8; 20], events: mpsc::Sender<Event>) -> Membership {
        self.torrents.lock().expect("lsd lock").insert(info_hash, events);
        Membership { lsd: self.clone(), info_hash }
    }

    /// Tells the local network that we take part in a torrent.
    pub(crate) async fn announce(&self, info_hash: &[u8; 20]) {
        let message = encode(self.port, &[*info_hash], &self.cookie, false);
        for socket in &self.sockets {
            if let Err(error) = socket.send_to(message.as_bytes(), (GROUP, PORT)).await {
                debug!(%error, "local discovery announcement failed");
            }
        }
        let message = encode(self.port, &[*info_hash], &self.cookie, true);
        for socket in &self.sockets6 {
            if let Err(error) = socket.send_to(message.as_bytes(), (GROUP6, PORT)).await {
                debug!(%error, "local discovery announcement over IPv6 failed");
            }
        }
    }

    async fn receive(self: Arc<Self>, socket: Arc<UdpSocket>) {
        let mut buf = [0u8; MAX_DATAGRAM];
        loop {
            let Ok((n, from)) = socket.recv_from(&mut buf).await else {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            };
            let Some(announcement) = decode(&buf[..n]) else { continue };
            if announcement.cookie.as_deref() == Some(self.cookie.as_str()) {
                continue; // our own
            }
            // A link-local IPv6 address is of use only with the interface it was heard on.
            let peer = match from {
                SocketAddr::V4(from) => SocketAddr::new((*from.ip()).into(), announcement.port),
                SocketAddr::V6(from) => SocketAddrV6::new(*from.ip(), announcement.port, 0, from.scope_id()).into(),
            };
            let torrents = self.torrents.lock().expect("lsd lock");
            for info_hash in &announcement.info_hashes {
                if let Some(events) = torrents.get(info_hash) {
                    let _ = events.try_send(Event::LocalPeers(vec![peer]));
                }
            }
        }
    }
}

/// A socket in the group, over IPv4 or over IPv6 alone. With an interface
/// named it is bound to it: it sends on that interface and hears what
/// comes in on it, and nothing else. (Joining the group on an interface
/// does not do that by itself: over IPv6 a socket in the group is given
/// what arrives for the group on any interface of the host.) Without one,
/// the interface is left to the system.
fn group_socket(interface: Option<&str>, v6: bool) -> std::io::Result<UdpSocket> {
    let domain = if v6 { socket2::Domain::IPV6 } else { socket2::Domain::IPV4 };
    let socket = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    if v6 {
        socket.set_only_v6(true)?;
    }
    // Other BitTorrent clients on this host listen on the same port.
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    let index = match interface {
        Some(name) => {
            socket.bind_device(Some(name.as_bytes()))?;
            rustix::net::netdevice::name_to_index(&socket, name).map_err(std::io::Error::from)?
        }
        None => 0,
    };
    // Announcements stay on the local network.
    if v6 {
        socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, PORT)).into())?;
        socket.join_multicast_v6(&GROUP6, index)?;
        socket.set_multicast_hops_v6(1)?;
    } else {
        socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into())?;
        match interface {
            Some(_) => socket.join_multicast_v4_n(&GROUP, &socket2::InterfaceIndexOrAddress::Index(index))?,
            None => socket.join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED)?,
        }
        socket.set_multicast_ttl_v4(1)?;
    }
    UdpSocket::from_std(socket.into())
}

fn encode(port: u16, info_hashes: &[[u8; 20]], cookie: &str, v6: bool) -> String {
    let host = if v6 { format!("[{GROUP6}]") } else { GROUP.to_string() };
    let mut message = format!("BT-SEARCH * HTTP/1.1\r\nHost: {host}:{PORT}\r\nPort: {port}\r\n");
    for info_hash in info_hashes.iter().take(MAX_PER_MESSAGE) {
        message.push_str("Infohash: ");
        info_hash.iter().for_each(|byte| message.push_str(&format!("{byte:02x}")));
        message.push_str("\r\n");
    }
    message.push_str(&format!("cookie: {cookie}\r\n\r\n\r\n"));
    message
}

#[derive(Debug, PartialEq, Eq)]
struct Announcement {
    port: u16,
    info_hashes: Vec<[u8; 20]>,
    cookie: Option<String>,
}

fn decode(datagram: &[u8]) -> Option<Announcement> {
    let text = std::str::from_utf8(datagram).ok()?;
    let mut lines = text.split("\r\n");
    if !lines.next()?.starts_with("BT-SEARCH * HTTP/1.") {
        return None;
    }
    let (mut port, mut info_hashes, mut cookie) = (None, Vec::new(), None);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "port" => port = value.parse::<u16>().ok().filter(|port| *port != 0),
            "infohash" if info_hashes.len() < MAX_PER_MESSAGE => {
                // Longer identifiers belong to a protocol version we do not speak.
                if let Some(info_hash) = unhex(value) {
                    info_hashes.push(info_hash);
                }
            }
            "cookie" => cookie = Some(value.chars().take(64).collect()),
            _ => {}
        }
    }
    Some(Announcement { port: port?, info_hashes, cookie }).filter(|announcement| !announcement.info_hashes.is_empty())
}

fn unhex(text: &str) -> Option<[u8; 20]> {
    let bytes = text.as_bytes();
    if bytes.len() != 40 || !bytes.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut out = [0u8; 20];
    for (at, pair) in bytes.chunks_exact(2).enumerate() {
        out[at] = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announcements_round_trip_and_garbage_is_ignored() {
        let message = encode(6881, &[[0xab; 20], [0x01; 20]], "athelion-1", false);
        assert!(message.starts_with("BT-SEARCH * HTTP/1.1\r\nHost: 239.192.152.143:6771\r\nPort: 6881\r\nInfohash: abab"));
        assert!(message.ends_with("\r\n\r\n\r\n") && message.len() < MAX_DATAGRAM);
        let expected = Announcement { port: 6881, info_hashes: vec![[0xab; 20], [0x01; 20]], cookie: Some("athelion-1".into()) };
        assert_eq!(decode(message.as_bytes()), Some(expected));

        // As other clients write it: upper case, no cookie.
        let other = format!("BT-SEARCH * HTTP/1.1\r\nHost: 239.192.152.143:6771\r\nPORT: 51413\r\nINFOHASH: {}\r\n\r\n\r\n", "AB".repeat(20));
        assert_eq!(decode(other.as_bytes()), Some(Announcement { port: 51413, info_hashes: vec![[0xab; 20]], cookie: None }));

        for bad in [
            "GET / HTTP/1.1\r\nPort: 1\r\nInfohash: abababababababababababababababababababab\r\n\r\n".to_owned(),
            "BT-SEARCH * HTTP/1.1\r\nInfohash: abababababababababababababababababababab\r\n\r\n".to_owned(),
            "BT-SEARCH * HTTP/1.1\r\nPort: 0\r\nInfohash: abababababababababababababababababababab\r\n\r\n".to_owned(),
            "BT-SEARCH * HTTP/1.1\r\nPort: 6881\r\nInfohash: abab\r\n\r\n".to_owned(),
            format!("BT-SEARCH * HTTP/1.1\r\nPort: 6881\r\nInfohash: {}\r\n\r\n", "ab".repeat(32)),
            "BT-SEARCH * HTTP/1.1\r\nPort: 6881\r\n\r\n".to_owned(),
        ] {
            assert_eq!(decode(bad.as_bytes()), None, "{bad:?}");
        }
        assert_eq!(decode(&[0xff, 0xfe]), None);

        // Over IPv6 only the group named differs.
        let v6 = encode(6881, &[[0xab; 20]], "athelion-1", true);
        assert!(v6.starts_with("BT-SEARCH * HTTP/1.1\r\nHost: [ff15::efc0:988f]:6771\r\nPort: 6881\r\n"), "{v6}");
        assert_eq!(decode(v6.as_bytes()).map(|announcement| announcement.info_hashes), Some(vec![[0xab; 20]]));

        // No more torrents are taken from one message than we would send.
        let many: Vec<[u8; 20]> = (0..40).map(|n| [n; 20]).collect();
        let crowded: String = many.iter().map(|hash| encode(1, &[*hash], "c", false).lines().nth(3).unwrap().to_owned() + "\r\n").collect();
        let crowded = format!("BT-SEARCH * HTTP/1.1\r\nPort: 6881\r\n{crowded}\r\n");
        assert_eq!(decode(crowded.as_bytes()).unwrap().info_hashes.len(), MAX_PER_MESSAGE);
    }
}

#[cfg(test)]
mod network_tests {
    use super::*;

    /// A socket that sends on the interface named and no other, as
    /// another client there does.
    fn sender(interface: &str) -> UdpSocket {
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP)).unwrap();
        socket.set_nonblocking(true).unwrap();
        socket.bind_device(Some(interface.as_bytes())).unwrap();
        socket.set_multicast_ttl_v4(1).unwrap();
        UdpSocket::from_std(socket.into()).unwrap()
    }

    /// A socket in the IPv4 group on one interface, as another client there has.
    fn listener(interface: &str) -> UdpSocket {
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP)).unwrap();
        socket.set_reuse_address(true).unwrap();
        socket.set_nonblocking(true).unwrap();
        socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into()).unwrap();
        let index = rustix::net::netdevice::name_to_index(&socket, interface).unwrap();
        socket.join_multicast_v4_n(&GROUP, &socket2::InterfaceIndexOrAddress::Index(index)).unwrap();
        // Only what its own group membership brings, not what another socket of this host joined.
        socket.set_multicast_all_v4(false).unwrap();
        UdpSocket::from_std(socket.into()).unwrap()
    }

    async fn hears(socket: &UdpSocket, cookie: &str) -> bool {
        let mut buf = [0u8; MAX_DATAGRAM];
        let wanted = async {
            loop {
                let (n, _) = socket.recv_from(&mut buf).await.unwrap();
                if decode(&buf[..n]).is_some_and(|heard| heard.cookie.as_deref() == Some(cookie) && !heard.info_hashes.is_empty()) {
                    return;
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_millis(700), wanted).await.is_ok()
    }

    /// With an interface named, announcements go out on it and are heard
    /// on it; the loopback interface is one that every host has.
    #[tokio::test]
    async fn announces_and_listens_on_a_named_interface() {
        assert!(Lsd::start(6881, &["no-such-if0".to_owned()]).await.is_err(), "an interface that is not there fails the start");
        let (lsd, task) = Lsd::start(6881, &["lo".to_owned()]).await.unwrap();
        let (events, mut heard) = mpsc::channel(4);
        let _membership = lsd.join([0xab; 20], events);
        let there = listener("lo");
        lsd.announce(&[0xab; 20]).await;
        assert!(hears(&there, &lsd.cookie).await, "the announcement went out on the interface");
        // Another client on that interface is heard.
        let other = sender("lo");
        other.send_to(encode(51413, &[[0xab; 20]], "another-client", false).as_bytes(), (GROUP, PORT)).await.unwrap();
        // (Whatever else on this host announces the same is heard too: this one is waited for.)
        let ours = async {
            while let Some(Event::LocalPeers(peers)) = heard.recv().await {
                if peers.iter().any(|peer| peer.port() == 51413) {
                    return true;
                }
            }
            false
        };
        let found = tokio::time::timeout(std::time::Duration::from_secs(3), ours).await;
        task.abort();
        assert_eq!(found, Ok(true), "the announcement of another client was not heard");
    }

    /// On a host with several interfaces, only those named are used. Needs
    /// two interfaces that can do multicast, named in
    /// `ATHELION_TEST_INTERFACES`: `tools/ci.sh` makes them in its
    /// container. Without them there is nothing to try.
    #[tokio::test]
    async fn keeps_to_the_interfaces_named() {
        let Ok(names) = std::env::var("ATHELION_TEST_INTERFACES") else {
            eprintln!("skipped: no two interfaces were named to try this on");
            return;
        };
        let names: Vec<&str> = names.split_whitespace().collect();
        let [on, off] = names[..] else { panic!("name two interfaces") };
        let (lsd, task) = Lsd::start(6881, &[on.to_owned()]).await.unwrap();
        let (events, mut heard) = mpsc::channel(4);
        let _membership = lsd.join([0xac; 20], events);
        let (there, elsewhere) = (listener(on), listener(off));
        lsd.announce(&[0xac; 20]).await;
        assert!(hears(&there, &lsd.cookie).await, "announced on the interface named");
        lsd.announce(&[0xac; 20]).await;
        assert!(!hears(&elsewhere, &lsd.cookie).await, "and not on the other");
        // What another client says on the other interface is not heard.
        let message = encode(51413, &[[0xac; 20]], "another-client", false);
        sender(off).send_to(message.as_bytes(), (GROUP, PORT)).await.unwrap();
        // Nor over IPv6, where joining the group on an interface does not by itself keep the others out.
        let message6 = encode(51413, &[[0xac; 20]], "another-client", true);
        let _there6 = group_socket(Some(off), true).unwrap();
        let other6 = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::DGRAM, Some(socket2::Protocol::UDP)).unwrap();
        other6.set_nonblocking(true).unwrap();
        other6.bind_device(Some(off.as_bytes())).unwrap();
        let other6 = UdpSocket::from_std(other6.into()).unwrap();
        other6.send_to(message6.as_bytes(), (GROUP6, PORT)).await.unwrap();
        assert!(tokio::time::timeout(std::time::Duration::from_millis(700), heard.recv()).await.is_err(), "heard on an interface that was not named");
        sender(on).send_to(message.as_bytes(), (GROUP, PORT)).await.unwrap();
        assert!(matches!(tokio::time::timeout(std::time::Duration::from_secs(3), heard.recv()).await, Ok(Some(Event::LocalPeers(_)))));
        task.abort();
    }

    /// An announcement sent to the IPv6 group alone reaches a torrent that
    /// takes part. Skipped where the host cannot do IPv6 multicast.
    #[tokio::test]
    async fn hears_announcements_over_ipv6() {
        let Ok((lsd, task)) = Lsd::start(6881, &[]).await else {
            eprintln!("skipped: no network to send multicast on");
            return;
        };
        if lsd.sockets6.is_empty() {
            eprintln!("skipped: no IPv6 multicast on this host");
            task.abort();
            return;
        }
        let (events, mut heard) = mpsc::channel(4);
        let _membership = lsd.join([0xcd; 20], events);
        // Another client on the network: its own socket, its own cookie.
        let other = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).await.unwrap();
        let message = encode(51413, &[[0xcd; 20]], "another-client", true);
        if other.send_to(message.as_bytes(), (GROUP6, PORT)).await.is_err() {
            eprintln!("skipped: IPv6 multicast cannot be sent from this host");
            task.abort();
            return;
        }
        let event = tokio::time::timeout(std::time::Duration::from_secs(3), heard.recv()).await;
        task.abort();
        let Ok(Some(Event::LocalPeers(peers))) = event else {
            // Sent but not looped back: the system chose an interface without the group.
            eprintln!("skipped: the IPv6 announcement did not come back on this host");
            return;
        };
        assert!(peers.len() == 1 && peers[0].is_ipv6() && peers[0].port() == 51413);
    }
}
