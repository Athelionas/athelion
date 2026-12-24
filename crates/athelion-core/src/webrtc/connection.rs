//! One WebRTC connection to a peer and its data channel, which carries
//! the peer protocol as a stream of bytes.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Buf, BytesMut};
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtc::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
use rtc::peer_connection::message::{RTCMessage, TaggedRTCMessage};
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::state::RTCPeerConnectionState;
use rtc::peer_connection::transport::{CandidateConfig, CandidateHostConfig, RTCIceCandidate};
use rtc::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtc::sansio::Protocol;
use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use super::{Endpoint, Held, QUEUE, Registration, Route};
use crate::tracker::is_public;

/// Connections that are being set up or are open, for the session.
const MAX_CONNECTIONS: usize = 1024;
/// The longest description of a connection that is read.
const MAX_DESCRIPTION: usize = 16 * 1024;
/// Addresses of a peer that are tried.
const MAX_CANDIDATES: usize = 8;
/// How long an offer waits for its answer: until the tracker is told of new ones.
const OFFER_LIFETIME: Duration = Duration::from_secs(150);
/// How long a connection may take from the answer until its channel is open.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// The most that is sent as one message: what every implementation takes.
const MESSAGE: usize = 16 * 1024;
/// Bytes handed to the channel and not yet sent, above which no more are taken.
const OUTSTANDING: usize = 512 * 1024;
/// Bytes received and not yet read by the torrent, above which the
/// peer's datagrams are left to wait and, beyond a few, are lost: it
/// then sends more slowly, and what it sent is not kept without end.
const INBOX: usize = 1024 * 1024;
/// The room between the channel and the peer's task.
const PIPE: usize = 64 * 1024;
/// The priority of an address that a router passes on, as the rules of
/// connectivity checks work it out; it serves as the address's tag too.
const REFLEXIVE: u32 = (100 << 24) | (65535 << 8) | 255;
/// The label of the channel; peers do not look at it.
const LABEL: &str = "webtorrent";

/// Where an open connection is handed over: the peer's address and the
/// stream to it.
type Opened = oneshot::Sender<(SocketAddr, DuplexStream)>;

fn failed(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

fn letters(count: usize) -> String {
    (0..count).map(|_| char::from(b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"[rand::random_range(0..62)])).collect()
}

/// The address a line of a description names as a candidate, if the line
/// is one: `None` inside for a name or a transport that is not used.
fn candidate(line: &str) -> Option<Option<SocketAddr>> {
    let mut parts = line.strip_prefix("a=candidate:")?.split_ascii_whitespace();
    let (transport, address, port) = (parts.nth(2), parts.nth(1), parts.next());
    let over_udp = transport.is_some_and(|transport| transport.eq_ignore_ascii_case("udp"));
    let ip = address.and_then(|address| address.parse::<IpAddr>().ok()).filter(|_| over_udp);
    Some(ip.zip(port.and_then(|port| port.parse().ok())).map(|(ip, port)| SocketAddr::new(ip.to_canonical(), port)))
}

impl Endpoint {
    /// A connection in the making, with the name its datagrams are known by.
    fn peer_connection(&self) -> io::Result<(RTCPeerConnection, String)> {
        let name = letters(12);
        let settings = SettingEngineBuilder::new().with_ice_credentials(name.clone(), letters(32)).build();
        let connection = RTCPeerConnectionBuilder::new()
            .with_configuration(RTCConfigurationBuilder::new().build())
            .with_setting_engine(settings)
            .build(Instant::now())
            .map_err(failed)?;
        Ok((connection, name))
    }

    /// Says where this host is reached, once the connection has its own
    /// description. Returns those addresses, one of each kind.
    fn add_addresses(&self, connection: &mut RTCPeerConnection) -> io::Result<[Option<SocketAddr>; 2]> {
        let locals = self.locals();
        for local in locals.into_iter().flatten() {
            let base = CandidateConfig { network: "udp".to_owned(), address: local.ip().to_string(), port: local.port(), component: 1, ..Default::default() };
            let host = CandidateHostConfig { base_config: base, ..Default::default() }.new_candidate_host().map_err(failed)?;
            connection.add_local_candidate(RTCIceCandidate::from(&host).to_json().map_err(failed)?).map_err(failed)?;
        }
        Ok(locals)
    }

    /// The connection's description as peers get it: an address of this
    /// host that is not public is of no use to them and is not told, and
    /// the one a router passes on to this host is.
    fn described(&self, connection: &RTCPeerConnection, locals: [Option<SocketAddr>; 2]) -> io::Result<String> {
        let description = connection.local_description().ok_or_else(|| failed("no description"))?.sdp;
        let told = |line: &&str| self.allow_private || candidate(line).is_none_or(|addr| addr.is_some_and(|addr| is_public(addr.ip())));
        let mut lines: Vec<&str> = description.split_inclusive('\n').filter(told).collect();
        let outside = self.public.get().and_then(|public| public()).filter(|public| is_public(public.ip()) && Some(*public) != locals[0]);
        let passed_on =
            outside.map(|public| format!("a=candidate:{REFLEXIVE} 1 udp {REFLEXIVE} {} {} typ srflx raddr 0.0.0.0 rport 0\r\n", public.ip(), public.port()));
        if let Some(line) = &passed_on {
            // With the other addresses, or where they would be.
            let at = lines.iter().position(|line| line.starts_with("a=candidate:") || line.starts_with("a=end-of-candidates"));
            lines.insert(at.unwrap_or(lines.len()), line);
        }
        Ok(lines.concat())
    }

    /// A peer's description with the addresses that may be contacted, and those.
    fn admitted(&self, description: &str) -> io::Result<(String, Vec<SocketAddr>)> {
        if description.len() > MAX_DESCRIPTION {
            return Err(failed("the description is too long"));
        }
        let (mut kept, mut addrs) = (String::with_capacity(description.len()), Vec::new());
        for line in description.split_inclusive('\n') {
            match candidate(line) {
                None => kept.push_str(line),
                // An address by name, as browsers give for their own
                // network, is not looked up; the peer is heard from then.
                Some(None) => {}
                Some(Some(addr)) => {
                    if addrs.len() < MAX_CANDIDATES && self.may_contact(&addr) {
                        addrs.push(addr);
                        kept.push_str(line);
                    }
                }
            }
        }
        Ok((kept, addrs))
    }

    /// Has the datagrams that carry `name` passed to `route`.
    fn register(self: &Arc<Self>, name: String, route: Route) -> io::Result<Registration> {
        let mut routes = self.routes.lock().expect("webrtc routes lock");
        if routes.by_name.len() >= MAX_CONNECTIONS {
            return Err(failed("too many connections"));
        }
        routes.by_name.insert(name.clone(), route.clone());
        Ok(Registration { endpoint: self.clone(), name, route })
    }

    /// Has the datagrams from these addresses passed on as well: what a
    /// peer answers from an address it named carries no name.
    fn expect_from(&self, registration: &Registration, addrs: &[SocketAddr]) {
        let mut routes = self.routes.lock().expect("webrtc routes lock");
        for addr in addrs {
            if routes.by_addr.len() < super::MAX_ROUTES {
                routes.by_addr.entry(*addr).or_insert_with(|| registration.route.clone());
            }
        }
    }

    async fn send(&self, to: SocketAddr, datagram: &[u8]) {
        if let Some(socket) = if to.is_ipv4() { &self.v4 } else { &self.v6 } {
            let _ = socket.send_to(datagram, to).await;
        }
    }

    /// Offers a connection. Returns the offer for a peer, and where its
    /// answer is to go; without one in time the offer is forgotten, as
    /// it is when that is dropped.
    pub(crate) fn offer(self: &Arc<Self>, opened: Opened, held: Held) -> io::Result<(String, oneshot::Sender<String>)> {
        let (mut connection, name) = self.peer_connection()?;
        connection.create_data_channel(LABEL, None).map_err(failed)?;
        let offer = connection.create_offer(None).map_err(failed)?;
        connection.set_local_description(Instant::now(), offer).map_err(failed)?;
        let locals = self.add_addresses(&mut connection)?;
        let description = self.described(&connection, locals)?;
        let (route, datagrams) = mpsc::channel(QUEUE);
        let registration = self.register(name, route)?;
        let (answer, answered) = oneshot::channel::<String>();
        let endpoint = self.clone();
        tokio::spawn(async move {
            let Ok(Ok(answer)) = timeout(OFFER_LIFETIME, answered).await else { return };
            let Ok((answer, addrs)) = endpoint.admitted(&answer) else { return };
            let Ok(answer) = RTCSessionDescription::answer(answer) else { return };
            endpoint.expect_from(&registration, &addrs);
            if connection.set_remote_description(Instant::now(), answer).is_ok() {
                run(connection, &endpoint, locals, datagrams, opened, held).await;
            }
            drop(registration);
        });
        Ok((description, answer))
    }

    /// Takes up the connection a peer offers. Returns the answer for it.
    pub(crate) fn answer(self: &Arc<Self>, offer: &str, opened: Opened, held: Held) -> io::Result<String> {
        let (offer, addrs) = self.admitted(offer)?;
        let (mut connection, name) = self.peer_connection()?;
        connection.set_remote_description(Instant::now(), RTCSessionDescription::offer(offer).map_err(failed)?).map_err(failed)?;
        let answer = connection.create_answer(None).map_err(failed)?;
        connection.set_local_description(Instant::now(), answer).map_err(failed)?;
        let locals = self.add_addresses(&mut connection)?;
        let description = self.described(&connection, locals)?;
        let (route, datagrams) = mpsc::channel(QUEUE);
        let registration = self.register(name, route)?;
        self.expect_from(&registration, &addrs);
        let endpoint = self.clone();
        tokio::spawn(async move {
            run(connection, &endpoint, locals, datagrams, opened, held).await;
            drop(registration);
        });
        Ok(description)
    }
}

/// Runs a connection that has both descriptions until it ends: passes
/// datagrams in and out, and once the channel is open, bytes between it
/// and the stream handed over through `opened`.
async fn run(
    mut connection: RTCPeerConnection,
    endpoint: &Endpoint,
    locals: [Option<SocketAddr>; 2],
    mut datagrams: mpsc::Receiver<(Vec<u8>, SocketAddr)>,
    opened: Opened,
    held: Held,
) {
    let started = Instant::now();
    let mut opened = Some(opened);
    let mut channel = None;
    let (mut from_torrent, mut to_torrent) = (None, None);
    // Where the secured part of the connection is sent to: the peer's address.
    let mut remote = None;
    let mut inbox = BytesMut::new();
    let mut chunk = vec![0u8; MESSAGE];
    'connection: loop {
        while let Some(out) = connection.poll_write() {
            if matches!(out.message.first(), Some(20..=25)) {
                remote = Some(out.transport.peer_addr);
            }
            endpoint.send(out.transport.peer_addr, &out.message).await;
        }
        while let Some(event) = connection.poll_event() {
            match event {
                RTCPeerConnectionEvent::OnConnectionStateChangeEvent(RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed) => break 'connection,
                RTCPeerConnectionEvent::OnDataChannel(RTCDataChannelEvent::OnOpen(id)) if channel.is_none() => {
                    let (ours, theirs) = tokio::io::duplex(PIPE);
                    if let Some(meeting) = held.lock().expect("meeting lock").as_ref() {
                        meeting.opened();
                    }
                    let handed = remote.zip(opened.take()).is_some_and(|(remote, opened)| opened.send((remote, theirs)).is_ok());
                    if !handed {
                        break 'connection;
                    }
                    let (reading, writing) = tokio::io::split(ours);
                    (channel, from_torrent, to_torrent) = (Some(id), Some(reading), Some(writing));
                }
                RTCPeerConnectionEvent::OnDataChannel(RTCDataChannelEvent::OnClose(id) | RTCDataChannelEvent::OnError(id)) if channel == Some(id) => {
                    break 'connection;
                }
                _ => {}
            }
        }
        while let Some(TaggedRTCMessage { message, .. }) = connection.poll_read() {
            if let RTCMessage::DataChannelMessage(id, message) = message
                && channel == Some(id)
            {
                inbox.extend_from_slice(&message.data);
            }
        }
        if channel.is_none() && started.elapsed() > CONNECT_TIMEOUT {
            break;
        }
        let room = channel.is_some_and(|id| connection.data_channel(id).is_some_and(|channel| channel.outstanding_bytes() < OUTSTANDING));
        let due = connection.poll_timeout().map_or(Duration::from_secs(1), |at| at.saturating_duration_since(Instant::now()));
        if due.is_zero() {
            let _ = connection.handle_timeout(Instant::now());
            continue;
        }
        tokio::select! {
            _ = tokio::time::sleep(due.min(Duration::from_secs(1))) => {
                let _ = connection.handle_timeout(Instant::now());
            }
            datagram = datagrams.recv(), if inbox.len() < INBOX => {
                let Some((datagram, from)) = datagram else { break };
                let Some(local_addr) = locals[usize::from(from.is_ipv6())] else { continue };
                let transport = TransportContext { local_addr, peer_addr: from, ecn: None, transport_protocol: TransportProtocol::UDP };
                let _ = connection.handle_read(TaggedBytesMut { now: Instant::now(), transport, message: BytesMut::from(&datagram[..]) });
            }
            read = async { from_torrent.as_mut().expect("checked").read(&mut chunk).await }, if room && from_torrent.is_some() => {
                let sent = match (read, channel.and_then(|id| connection.data_channel(id))) {
                    (Ok(length @ 1..), Some(mut channel)) => channel.send(Instant::now(), BytesMut::from(&chunk[..length])).is_ok(),
                    _ => false,
                };
                if !sent {
                    break;
                }
            }
            written = async { to_torrent.as_mut().expect("checked").write(&inbox).await }, if !inbox.is_empty() && to_torrent.is_some() => {
                match written {
                    Ok(length @ 1..) => inbox.advance(length),
                    _ => break,
                }
            }
        }
    }
    // The peer is told, as far as that takes no waiting.
    let _ = connection.close();
    for _ in 0..16 {
        let Some(out) = connection.poll_write() else { break };
        endpoint.send(out.transport.peer_addr, &out.message).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UdpSocket;

    async fn endpoint(allow_private: bool) -> Arc<Endpoint> {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let endpoint = Endpoint::new(Some(socket.clone()), None, allow_private);
        endpoint.serve(socket);
        endpoint
    }

    /// Two endpoints on this host open a connection by offer and answer,
    /// and bytes pass both ways in order.
    #[tokio::test(flavor = "multi_thread")]
    async fn carries_a_stream_between_two_endpoints() {
        let (offering, answering) = (endpoint(true).await, endpoint(true).await);
        let ((opened, first), (taken, second)) = (oneshot::channel(), oneshot::channel());
        let (offer, answer) = offering.offer(opened, Held::default()).unwrap();
        assert!(offer.contains("a=candidate:"), "{offer}");
        answer.send(answering.answer(&offer, taken, Held::default()).unwrap()).unwrap();
        let (to_answering, mut ours) = timeout(Duration::from_secs(20), first).await.unwrap().unwrap();
        let (to_offering, mut theirs) = timeout(Duration::from_secs(20), second).await.unwrap().unwrap();
        assert_eq!(Some(to_answering), answering.locals()[0]);
        assert_eq!(Some(to_offering), offering.locals()[0]);

        let sent: Vec<u8> = (0..3_000_000u32).map(|at| (at % 251) as u8).collect();
        let expected = sent.clone();
        let writing = tokio::spawn(async move {
            ours.write_all(&sent).await.unwrap();
            let mut reply = [0u8; 5];
            ours.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"taken");
            ours
        });
        let mut received = vec![0u8; expected.len()];
        timeout(Duration::from_secs(60), theirs.read_exact(&mut received)).await.unwrap().unwrap();
        assert!(received == expected);
        theirs.write_all(b"taken").await.unwrap();
        let ours = timeout(Duration::from_secs(20), writing).await.unwrap().unwrap();

        // One side's end is the other's, and both leave the tables.
        drop(ours);
        let mut rest = Vec::new();
        timeout(Duration::from_secs(20), theirs.read_to_end(&mut rest)).await.unwrap().unwrap();
        assert!(rest.is_empty());
        for _ in 0..200 {
            if offering.routes.lock().unwrap().by_name.is_empty() && answering.routes.lock().unwrap().by_name.is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the connections stayed registered");
    }

    /// What one side does not read is not taken from the other without
    /// end: the sender comes to a stop, and when reading goes on,
    /// everything arrives in order, although datagrams were lost.
    #[tokio::test(flavor = "multi_thread")]
    async fn holds_back_a_peer_whose_data_is_not_read() {
        const SIZE: usize = 8 << 20;
        let (offering, answering) = (endpoint(true).await, endpoint(true).await);
        let ((opened, first), (taken, second)) = (oneshot::channel(), oneshot::channel());
        let (offer, answer) = offering.offer(opened, Held::default()).unwrap();
        answer.send(answering.answer(&offer, taken, Held::default()).unwrap()).unwrap();
        let (_, mut ours) = timeout(Duration::from_secs(20), first).await.unwrap().unwrap();
        let (_, mut theirs) = timeout(Duration::from_secs(20), second).await.unwrap().unwrap();
        let written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = written.clone();
        let writing = tokio::spawn(async move {
            let block: Vec<u8> = (0..MESSAGE).map(|at| (at % 251) as u8).collect();
            for _ in 0..SIZE / MESSAGE {
                ours.write_all(&block).await.unwrap();
                count.fetch_add(MESSAGE, std::sync::atomic::Ordering::Relaxed);
            }
            ours
        });
        // Nothing is read: the sender gets as far as the room on the way.
        let mut stopped_at = 0;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let now = written.load(std::sync::atomic::Ordering::Relaxed);
            if now == stopped_at && now > 0 {
                break;
            }
            stopped_at = now;
        }
        assert!(stopped_at < INBOX + OUTSTANDING + 2 * 1024 * 1024, "{stopped_at} bytes were taken unread");
        let mut received = vec![0u8; SIZE];
        timeout(Duration::from_secs(120), theirs.read_exact(&mut received)).await.unwrap().unwrap();
        assert!(received.chunks(MESSAGE).all(|block| block.iter().enumerate().all(|(at, byte)| *byte == (at % 251) as u8)));
        timeout(Duration::from_secs(20), writing).await.unwrap().unwrap();
    }

    /// How fast a data channel carries a stream on this host, and at what
    /// cost; run by hand: `cargo test --release -p athelion-core --lib
    /// measures_a_stream -- --ignored --nocapture`, the size in
    /// `ATHELION_BENCH_MIB`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "a measurement, run by hand"]
    async fn measures_a_stream_over_a_data_channel() {
        let size = std::env::var("ATHELION_BENCH_MIB").ok().and_then(|size| size.parse().ok()).unwrap_or(64usize) << 20;
        let (offering, answering) = (endpoint(true).await, endpoint(true).await);
        let ((opened, first), (taken, second)) = (oneshot::channel(), oneshot::channel());
        let (offer, answer) = offering.offer(opened, Held::default()).unwrap();
        answer.send(answering.answer(&offer, taken, Held::default()).unwrap()).unwrap();
        let (_, mut ours) = first.await.unwrap();
        let (_, mut theirs) = second.await.unwrap();
        let spent = || {
            let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
            let fields: Vec<u64> = stat.rsplit(") ").next().unwrap().split(' ').skip(11).take(2).map(|field| field.parse().unwrap()).collect();
            (fields[0] + fields[1]) as f64 / 100.0
        };
        let (before, started) = (spent(), Instant::now());
        let writing = tokio::spawn(async move {
            let block = vec![7u8; 16 * 1024];
            for _ in 0..size / block.len() {
                ours.write_all(&block).await.unwrap();
            }
            ours
        });
        let mut block = vec![0u8; 64 * 1024];
        let mut received = 0;
        while received < size {
            received += theirs.read(&mut block).await.unwrap();
        }
        let (took, mib) = (started.elapsed().as_secs_f64(), size as f64 / 1048576.0);
        println!("{mib} MiB in {took:.2} s: {:.1} MiB/s, {:.1} ms of processor time a MiB for both ends", mib / took, (spent() - before) * 1000.0 / mib);
        drop(writing);
    }

    /// Under the default policy this host's address on a private network
    /// is not told, addresses that are not public are not contacted, and
    /// names are not looked up.
    #[tokio::test]
    async fn keeps_to_public_addresses_unless_allowed() {
        let public = endpoint(false).await;
        let (opened, _first) = oneshot::channel();
        let (offer, _answer) = public.offer(opened, Held::default()).unwrap();
        assert!(!offer.contains("a=candidate:"), "{offer}");
        assert!(offer.contains("a=ice-ufrag:"));

        // Where a router passes the port on, the address outside is told
        // in the place of this host's own; one that is not public is not.
        let _ = public.public.set(Box::new(|| Some("203.0.113.4:6881".parse().unwrap())));
        let (opened, _second) = oneshot::channel();
        let (offer, _answer) = public.offer(opened, Held::default()).unwrap();
        let told: Vec<&str> = offer.lines().filter(|line| line.starts_with("a=candidate:")).collect();
        assert_eq!(told, ["a=candidate:1694498815 1 udp 1694498815 203.0.113.4 6881 typ srflx raddr 0.0.0.0 rport 0"]);
        assert!(RTCSessionDescription::offer(offer).is_ok());
        let inside = endpoint(false).await;
        let _ = inside.public.set(Box::new(|| Some("10.0.0.4:6881".parse().unwrap())));
        let (opened, _third) = oneshot::channel();
        assert!(!inside.offer(opened, Held::default()).unwrap().0.contains("a=candidate:"));

        let lines = [
            "v=0\r\n",
            "a=candidate:1 1 udp 2130706431 192.168.0.9 5000 typ host\r\n",
            "a=candidate:2 1 UDP 1694498815 203.0.113.9 5001 typ srflx raddr 0.0.0.0 rport 0\r\n",
            "a=candidate:3 1 udp 2130706431 0a1b2c3d-0000-4000-8000-000000000000.local 5002 typ host\r\n",
            "a=candidate:4 1 tcp 1518280447 203.0.113.9 9 typ host tcptype active\r\n",
            "a=candidate:5 1 udp 2130706431 2001:db8::9 5003 typ host\r\n",
            "a=candidate:6 1 udp 2130706431 203.0.113.9 0 typ host\r\n",
            "a=end-of-candidates\r\n",
        ];
        let (kept, addrs) = public.admitted(&lines.concat()).unwrap();
        assert_eq!(addrs, ["203.0.113.9:5001".parse().unwrap(), "[2001:db8::9]:5003".parse::<SocketAddr>().unwrap()]);
        assert_eq!(kept, [lines[0], lines[2], lines[5], lines[7]].concat());
        let (_, addrs) = endpoint(true).await.admitted(&lines.concat()).unwrap();
        assert_eq!(addrs.len(), 3);
        assert!(public.admitted(&"a".repeat(MAX_DESCRIPTION + 1)).is_err());
        let many: String = (0..20).map(|at| format!("a=candidate:{at} 1 udp 1 203.0.113.9 {} typ host\r\n", 6000 + at)).collect();
        assert_eq!(public.admitted(&many).unwrap().1.len(), MAX_CANDIDATES);
    }
}
