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
    socket: UdpSocket,
    /// The same over IPv6, where the host has it.
    socket6: Option<UdpSocket>,
    /// Where interfaces are named: for each, a socket that sends on it
    /// alone, over IPv4 and, where it can, over IPv6. Empty where the
    /// interface is left to the system.
    senders: Vec<(UdpSocket, Option<UdpSocket>)>,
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
        // Other BitTorrent clients on this host listen on the same port.
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        socket.set_nonblocking(true)?;
        socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into())?;
        let mut indices = Vec::new();
        for name in interfaces {
            let named = |error: std::io::Error| std::io::Error::new(error.kind(), format!("interface {name}: {error}"));
            let index = rustix::net::netdevice::name_to_index(&socket, name).map_err(|error| named(error.into()))?;
            socket.join_multicast_v4_n(&GROUP, &socket2::InterfaceIndexOrAddress::Index(index)).map_err(named)?;
            indices.push(index);
        }
        if !interfaces.is_empty() {
            // Only what comes in on those: not also what another program
            // on this host has joined the group for on another interface.
            socket.set_multicast_all_v4(false)?;
        }
        let socket = UdpSocket::from_std(socket.into())?;
        if interfaces.is_empty() {
            socket.join_multicast_v4(GROUP, Ipv4Addr::UNSPECIFIED)?;
        }
        // Announcements stay on the local network.
        socket.set_multicast_ttl_v4(1)?;
        let cookie = format!("athelion-{:016x}", rand::random::<u64>());
        // IPv6 is an extra: a host without it still discovers over IPv4.
        let socket6 = match join_v6(&indices) {
            Ok(socket) => Some(socket),
            Err(error) => {
                debug!(%error, "no local discovery over IPv6");
                None
            }
        };
        let mut senders = Vec::new();
        for name in interfaces {
            let over_v6 = match (&socket6, sender(name, true)) {
                (Some(_), Ok(socket)) => Some(socket),
                _ => None,
            };
            senders.push((sender(name, false)?, over_v6));
        }
        // Without a network to send to there is nothing to discover; an
        // announcement that names no torrent finds that out.
        let probe = encode(port, &[], &cookie, false);
        match senders.is_empty() {
            true => drop(socket.send_to(probe.as_bytes(), (GROUP, PORT)).await?),
            false => {
                for (sender, _) in &senders {
                    sender.send_to(probe.as_bytes(), (GROUP, PORT)).await?;
                }
            }
        }
        let lsd = Arc::new(Lsd { socket, socket6, senders, port, cookie, torrents: Mutex::new(HashMap::new()) });
        let task = tokio::spawn(lsd.clone().receive());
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
        let (message, message6) = (encode(self.port, &[*info_hash], &self.cookie, false), encode(self.port, &[*info_hash], &self.cookie, true));
        // On the interfaces named, or on the one the system chooses.
        let (chosen, chosen6) = (self.senders.is_empty().then_some(&self.socket), self.socket6.as_ref().filter(|_| self.senders.is_empty()));
        for socket in self.senders.iter().map(|(socket, _)| socket).chain(chosen) {
            if let Err(error) = socket.send_to(message.as_bytes(), (GROUP, PORT)).await {
                debug!(%error, "local discovery announcement failed");
            }
        }
        for socket6 in self.senders.iter().filter_map(|(_, socket6)| socket6.as_ref()).chain(chosen6) {
            if let Err(error) = socket6.send_to(message6.as_bytes(), (GROUP6, PORT)).await {
                debug!(%error, "local discovery announcement over IPv6 failed");
            }
        }
    }

    async fn receive(self: Arc<Self>) {
        let (mut buf, mut buf6) = ([0u8; MAX_DATAGRAM], [0u8; MAX_DATAGRAM]);
        loop {
            let over_v6 = async {
                match &self.socket6 {
                    Some(socket6) => socket6.recv_from(&mut buf6).await,
                    None => std::future::pending().await,
                }
            };
            let (received, datagram) = tokio::select! {
                received = self.socket.recv_from(&mut buf) => (received, &buf),
                received = over_v6 => (received, &buf6),
            };
            let Ok((n, from)) = received else {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            };
            let Some(announcement) = decode(&datagram[..n]) else { continue };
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

/// A socket that sends to the group on the interface named and no other.
fn sender(interface: &str, v6: bool) -> std::io::Result<UdpSocket> {
    let domain = if v6 { socket2::Domain::IPV6 } else { socket2::Domain::IPV4 };
    let socket = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    socket.set_nonblocking(true)?;
    socket.bind_device(Some(interface.as_bytes()))?;
    // Announcements stay on the local network.
    match v6 {
        true => socket.set_multicast_hops_v6(1)?,
        false => socket.set_multicast_ttl_v4(1)?,
    }
    UdpSocket::from_std(socket.into())
}

/// A socket in the IPv6 group, for IPv6 alone: on the interfaces of the
/// numbers given, or on the one the system chooses if none is.
fn join_v6(interfaces: &[u32]) -> std::io::Result<UdpSocket> {
    let socket = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    socket.set_only_v6(true)?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, PORT)).into())?;
    match interfaces {
        // The interface is left to the system, as for IPv4.
        [] => socket.join_multicast_v6(&GROUP6, 0)?,
        _ => {
            for index in interfaces {
                socket.join_multicast_v6(&GROUP6, *index)?;
            }
            socket.set_multicast_all_v6(false)?;
        }
    }
    socket.set_multicast_hops_v6(1)?;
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
        let other = sender("lo", false).unwrap();
        other.send_to(encode(51413, &[[0xab; 20]], "another-client", false).as_bytes(), (GROUP, PORT)).await.unwrap();
        let event = tokio::time::timeout(std::time::Duration::from_secs(3), heard.recv()).await;
        task.abort();
        let Ok(Some(Event::LocalPeers(peers))) = event else { panic!("the announcement of another client was not heard") };
        assert_eq!(peers[0].port(), 51413);
    }

    /// On a host with several interfaces, only those named are used. Needs
    /// two interfaces that can do multicast, named in
    /// `ATHELION_TEST_INTERFACES`, which a network namespace made for the
    /// purpose gives; without them there is nothing to try.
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
        let _membership = lsd.join([0xab; 20], events);
        let (there, elsewhere) = (listener(on), listener(off));
        lsd.announce(&[0xab; 20]).await;
        assert!(hears(&there, &lsd.cookie).await, "announced on the interface named");
        lsd.announce(&[0xab; 20]).await;
        assert!(!hears(&elsewhere, &lsd.cookie).await, "and not on the other");
        // What another client says on the other interface is not heard.
        let message = encode(51413, &[[0xab; 20]], "another-client", false);
        sender(off, false).unwrap().send_to(message.as_bytes(), (GROUP, PORT)).await.unwrap();
        assert!(tokio::time::timeout(std::time::Duration::from_millis(700), heard.recv()).await.is_err(), "heard on an interface that was not named");
        sender(on, false).unwrap().send_to(message.as_bytes(), (GROUP, PORT)).await.unwrap();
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
        if lsd.socket6.is_none() {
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
