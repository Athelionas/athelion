//! Port mapping with NAT-PMP (RFC 6886): asks the router of the local
//! network to pass a port on its public address on to this host, for TCP
//! (peers) and UDP (the DHT), and keeps the mapping alive.
//!
//! The router is the default gateway, read from the routing table. Its
//! answers are taken from that address only. A router that does not
//! answer is asked the UPnP way instead (see `upnp`).

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::timeout;
use tracing::{debug, info, warn};

use crate::upnp;

/// Where routers listen for NAT-PMP.
const PORT: u16 = 5351;
/// How long a mapping is asked for; it is renewed at half that time.
const LIFETIME: u32 = 3600;
/// The first wait for an answer; it doubles with each further attempt.
const FIRST_TIMEOUT: Duration = Duration::from_millis(250);
const ATTEMPTS: u32 = 5;
/// How long to wait before trying again when no mapping could be made.
const RETRY: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocol {
    Udp = 1,
    Tcp = 2,
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("the router did not answer")]
    Timeout,
    #[error("the router refused with code {0}")]
    Refused(u16),
    #[error("no default gateway was found")]
    NoGateway,
    #[error("the router answered neither NAT-PMP nor UPnP ({0})")]
    Neither(String),
}

/// Keeps `port` mapped for as long as the task runs, and notes the public
/// port in `mapped` (zero while there is no mapping). `gateway` names the
/// router; without it the default gateway is looked up.
pub(crate) async fn keep_mapped(port: u16, gateway: Option<SocketAddr>, mapped: Arc<AtomicU16>) {
    let mut complained = false;
    // Withdraws the mapping when this task ends, which is when the session does.
    let mut made: Option<Mapping> = None;
    let mut made_upnp: Option<upnp::Mapped> = None;
    loop {
        let mut outcome = map_both(port, gateway).await;
        // A router that does not speak NAT-PMP is asked the UPnP way,
        // unless the router to ask was named, which is NAT-PMP's alone.
        if outcome.is_err() && gateway.is_none() {
            match upnp::map_both(port, upnp::SEARCH, default_gateway()).await {
                Ok(mapping) => {
                    // The one in force is replaced, not withdrawn.
                    if let Some(before) = made_upnp.replace(mapping) {
                        std::mem::forget(before);
                    }
                    if mapped.swap(port, Ordering::Relaxed) != port {
                        info!(port, "the router maps the port to this host (UPnP)");
                    }
                    complained = false;
                    tokio::time::sleep(Duration::from_secs(u64::from(upnp::LIFETIME) / 2)).await;
                    continue;
                }
                Err(error) => {
                    debug!(%error, "no port mapping by UPnP either");
                    if let Some(mapping) = made_upnp.take() {
                        std::mem::forget(mapping);
                    }
                    if let Err(Error::Timeout | Error::NoGateway) = &outcome {
                        outcome = Err(Error::Neither(error.to_string()));
                    }
                }
            }
        }
        let wait = match outcome {
            Ok((router, public, lifetime)) => {
                made = Some(Mapping { router, port });
                if mapped.swap(public, Ordering::Relaxed) != public {
                    info!(port, public, "the router maps a public port to this host");
                }
                complained = false;
                Duration::from_secs(u64::from(lifetime.clamp(120, LIFETIME)) / 2)
            }
            Err(error) => {
                // What may still be in force lapses by itself.
                if let Some(mapping) = made.take() {
                    std::mem::forget(mapping);
                }
                mapped.store(0, Ordering::Relaxed);
                if !complained {
                    warn!(%error, "no port mapping; the port must be forwarded by hand to be reachable");
                    complained = true;
                } else {
                    debug!(%error, "still no port mapping");
                }
                RETRY
            }
        };
        tokio::time::sleep(wait).await;
    }
}

/// A mapping a router granted. Dropping it asks the router to end the
/// mapping at once instead of when its lifetime is over: one datagram per
/// protocol, sent without waiting for an answer, as the program is on its
/// way out.
struct Mapping {
    router: SocketAddr,
    port: u16,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        let Ok(socket) = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else { return };
        for protocol in [Protocol::Tcp, Protocol::Udp] {
            // No public port and no lifetime: the mapping of this port is deleted.
            let mut request = [0u8; 12];
            request[1] = protocol as u8;
            request[4..6].copy_from_slice(&self.port.to_be_bytes());
            let _ = socket.send_to(&request, self.router);
        }
    }
}

/// Maps the port for TCP and UDP. Returns the router asked, the public
/// port and the lifetime granted, the shorter of the two.
async fn map_both(port: u16, gateway: Option<SocketAddr>) -> Result<(SocketAddr, u16, u32), Error> {
    let gateway = match gateway {
        Some(gateway) => gateway,
        None => SocketAddr::new(default_gateway().ok_or(Error::NoGateway)?.into(), PORT),
    };
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    // Only what comes from the router is read.
    socket.connect(gateway).await?;
    let (public, tcp_lifetime) = map(&socket, Protocol::Tcp, port, port).await?;
    // The same public port for the DHT, which is announced with it.
    let (public_udp, udp_lifetime) = map(&socket, Protocol::Udp, port, public).await?;
    if public_udp != public {
        debug!(public, public_udp, "the router maps different public ports for TCP and UDP");
    }
    Ok((gateway, public, tcp_lifetime.min(udp_lifetime)))
}

async fn map(socket: &UdpSocket, protocol: Protocol, port: u16, wanted: u16) -> Result<(u16, u32), Error> {
    let mut request = [0u8; 12];
    request[1] = protocol as u8;
    request[4..6].copy_from_slice(&port.to_be_bytes());
    request[6..8].copy_from_slice(&wanted.to_be_bytes());
    request[8..12].copy_from_slice(&LIFETIME.to_be_bytes());
    let mut wait = FIRST_TIMEOUT;
    for _ in 0..ATTEMPTS {
        socket.send(&request).await?;
        let mut answer = [0u8; 64];
        let answered = async {
            loop {
                let n = socket.recv(&mut answer).await?;
                if let Some(result) = parse(&answer[..n], protocol, port) {
                    return Ok::<_, Error>(result);
                }
            }
        };
        match timeout(wait, answered).await {
            Ok(result) => return result?,
            Err(_) => wait *= 2,
        }
    }
    Err(Error::Timeout)
}

/// Reads the answer to a mapping request for `port`; `None` if it is not
/// one. The outer result says whether the router agreed.
fn parse(answer: &[u8], protocol: Protocol, port: u16) -> Option<Result<(u16, u32), Error>> {
    let u16_at = |at: usize| u16::from_be_bytes([answer[at], answer[at + 1]]);
    if answer.len() < 4 || answer[0] != 0 || answer[1] != 128 + protocol as u8 {
        return None;
    }
    match u16_at(2) {
        0 if answer.len() >= 16 && u16_at(8) == port => {
            let lifetime = u32::from_be_bytes([answer[12], answer[13], answer[14], answer[15]]);
            (u16_at(10) != 0 && lifetime != 0).then_some(Ok((u16_at(10), lifetime)))
        }
        0 => None,
        code => Some(Err(Error::Refused(code))),
    }
}

/// The IPv4 default gateway, from the kernel's routing table.
fn default_gateway() -> Option<Ipv4Addr> {
    parse_routes(&std::fs::read_to_string("/proc/net/route").ok()?)
}

fn parse_routes(table: &str) -> Option<Ipv4Addr> {
    const UP_GATEWAY: u32 = 0x1 | 0x2;
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [_, destination, gateway, flags, ..] = fields[..] else { return None };
        let flags = u32::from_str_radix(flags, 16).ok()?;
        if destination != "00000000" || flags & UP_GATEWAY != UP_GATEWAY {
            return None;
        }
        // The table holds addresses in the byte order of the network, read as a native number.
        Some(Ipv4Addr::from(u32::from_str_radix(gateway, 16).ok()?.to_ne_bytes()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_default_gateway_in_a_routing_table() {
        let table = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                     eth0\t0000FEA9\t00000000\t0001\t0\t0\t1000\t0000FFFF\t0\t0\t0\n\
                     eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
                     eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n";
        if cfg!(target_endian = "little") {
            assert_eq!(parse_routes(table), Some(Ipv4Addr::new(192, 168, 1, 1)));
        }
        assert_eq!(parse_routes("Iface\tDestination\tGateway\tFlags\n"), None);
        assert_eq!(parse_routes("garbage"), None);
    }

    #[test]
    fn reads_answers_and_ignores_what_is_not_one() {
        let mut answer = [0u8; 16];
        answer[1] = 130;
        answer[8..10].copy_from_slice(&6881u16.to_be_bytes());
        answer[10..12].copy_from_slice(&40000u16.to_be_bytes());
        answer[12..16].copy_from_slice(&1800u32.to_be_bytes());
        assert!(matches!(parse(&answer, Protocol::Tcp, 6881), Some(Ok((40000, 1800)))));
        assert!(parse(&answer, Protocol::Udp, 6881).is_none(), "the answer to another request");
        assert!(parse(&answer, Protocol::Tcp, 6882).is_none(), "the answer for another port");
        assert!(parse(&answer[..12], Protocol::Tcp, 6881).is_none());
        answer[3] = 2;
        assert!(matches!(parse(&answer, Protocol::Tcp, 6881), Some(Err(Error::Refused(2)))));
        answer[0] = 1;
        assert!(parse(&answer, Protocol::Tcp, 6881).is_none(), "another protocol version");
    }

    /// A router that maps what it is asked for, to the public port given.
    async fn router(public: u16, refuse_udp: bool) -> (SocketAddr, tokio::task::JoinHandle<()>, Arc<std::sync::Mutex<Vec<(u8, u16)>>>) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let withdrawn = Arc::new(std::sync::Mutex::new(Vec::new()));
        let noted = withdrawn.clone();
        let task = tokio::spawn(async move {
            let mut request = [0u8; 64];
            loop {
                let (n, from) = socket.recv_from(&mut request).await.unwrap();
                assert_eq!(n, 12);
                // A request without a lifetime ends a mapping.
                if request[8..12] == [0; 4] {
                    assert_eq!(request[6..8], [0; 2]);
                    noted.lock().unwrap().push((request[1], u16::from_be_bytes([request[4], request[5]])));
                    continue;
                }
                assert_eq!(u32::from_be_bytes(request[8..12].try_into().unwrap()), LIFETIME);
                let mut answer = [0u8; 16];
                answer[1] = 128 + request[1];
                answer[8..10].copy_from_slice(&request[4..6]);
                answer[10..12].copy_from_slice(&public.to_be_bytes());
                answer[12..16].copy_from_slice(&600u32.to_be_bytes());
                if refuse_udp && request[1] == Protocol::Udp as u8 {
                    answer[3] = 3;
                }
                socket.send_to(&answer, from).await.unwrap();
            }
        });
        (addr, task, withdrawn)
    }

    #[tokio::test]
    async fn maps_a_port_through_a_router_and_reports_refusals() {
        let (gateway, serving, withdrawn) = router(40123, false).await;
        assert!(matches!(map_both(6881, Some(gateway)).await, Ok((_, 40123, 600))));
        let mapped = Arc::new(AtomicU16::new(0));
        let keeping = tokio::spawn(keep_mapped(6881, Some(gateway), mapped.clone()));
        for _ in 0..200 {
            if mapped.load(Ordering::Relaxed) != 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(mapped.load(Ordering::Relaxed), 40123);
        // Ending the task, as a session does when it closes, withdraws the mapping.
        assert!(withdrawn.lock().unwrap().is_empty());
        keeping.abort();
        for _ in 0..200 {
            if withdrawn.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*withdrawn.lock().unwrap(), [(Protocol::Tcp as u8, 6881), (Protocol::Udp as u8, 6881)]);
        serving.abort();

        let (gateway, serving, _) = router(40123, true).await;
        assert!(matches!(map_both(6881, Some(gateway)).await, Err(Error::Refused(3))));
        serving.abort();
    }
}
