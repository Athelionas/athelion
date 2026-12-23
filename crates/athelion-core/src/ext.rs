//! Extension protocol messages (BEP 10): the extension handshake, metadata
//! exchange (BEP 9), peer exchange (BEP 11) and hole punching (BEP 55).

use std::net::{IpAddr, SocketAddr};

use crate::bencode::{self, Item, Value};
use crate::tracker::{compact_v4, compact_v6};
use crate::wire::Message;

/// The ids under which we accept extension messages.
pub(crate) const UT_METADATA: u8 = 1;
pub(crate) const UT_PEX: u8 = 2;
pub(crate) const UT_HOLEPUNCH: u8 = 3;

pub(crate) const METADATA_PIECE: usize = 16 * 1024;
/// Largest `info` dictionary accepted from peers.
pub(crate) const MAX_METADATA_SIZE: usize = 16 * 1024 * 1024;
/// Addresses taken from, or put into, one peer exchange message.
pub(crate) const PEX_MAX_ADDRESSES: usize = 50;
/// Flags describing a peer in a peer exchange message (BEP 11).
pub(crate) const PEX_ENCRYPTION: u8 = 0x01;
pub(crate) const PEX_SEED: u8 = 0x02;
/// The peer speaks uTP.
pub(crate) const PEX_UTP: u8 = 0x04;
/// The peer can be reached through a rendezvous (BEP 55).
pub(crate) const PEX_HOLEPUNCH: u8 = 0x08;
/// The peer accepted a connection, so its address is known to work.
pub(crate) const PEX_REACHABLE: u8 = 0x10;

/// What a peer told us in its extension handshake.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PeerExtensions {
    /// The ids the peer wants its messages sent under.
    pub ut_metadata: Option<u8>,
    pub ut_pex: Option<u8>,
    pub ut_holepunch: Option<u8>,
    pub metadata_size: Option<usize>,
    pub listen_port: Option<u16>,
    /// How many requests the peer keeps waiting for us at most.
    pub reqq: Option<usize>,
    /// The client's name and version, as it describes itself.
    pub client: Option<String>,
}

pub(crate) fn handshake(metadata_size: Option<usize>, listen_port: u16, pex: bool, holepunch: bool, named: bool) -> Message {
    // In the order a dictionary keeps its keys.
    let mut supported = Vec::new();
    if holepunch {
        supported.push(("ut_holepunch", Item::Int(UT_HOLEPUNCH.into())));
    }
    supported.push(("ut_metadata", Item::Int(UT_METADATA.into())));
    if pex {
        supported.push(("ut_pex", Item::Int(UT_PEX.into())));
    }
    let mut entries = vec![("m", Item::dict(supported)), ("p", Item::Int(listen_port.into())), ("reqq", Item::Int(250))];
    if named {
        entries.push(("v", Item::bytes(concat!("Athelion ", env!("CARGO_PKG_VERSION")))));
    }
    if let Some(size) = metadata_size {
        entries.push(("metadata_size", Item::Int(size as i64)));
    }
    Message::Extended { id: 0, payload: Item::dict(entries).encode() }
}

pub(crate) fn parse_handshake(payload: &[u8]) -> Option<PeerExtensions> {
    let value = bencode::decode(payload).ok()?;
    let dict = value.as_dict()?;
    let id = |name: &str| {
        let id = dict.get("m")?.as_dict()?.get(name)?.as_int()?;
        u8::try_from(id).ok().filter(|id| *id != 0)
    };
    Some(PeerExtensions {
        ut_metadata: id("ut_metadata"),
        ut_pex: id("ut_pex"),
        ut_holepunch: id("ut_holepunch"),
        metadata_size: dict.get("metadata_size").and_then(Value::as_int).and_then(|n| usize::try_from(n).ok()),
        listen_port: dict.get("p").and_then(Value::as_int).and_then(|p| u16::try_from(p).ok()).filter(|p| *p != 0),
        reqq: dict.get("reqq").and_then(Value::as_int).and_then(|n| usize::try_from(n).ok()).filter(|n| *n != 0),
        // Untrusted text that ends up in the UI: keep it short and printable.
        client: dict
            .get("v")
            .and_then(Value::as_str)
            .map(|v| v.chars().filter(|c| !c.is_control()).take(48).collect::<String>().trim().to_owned())
            .filter(|v| !v.is_empty()),
    })
}

/// Why a peer could not arrange a rendezvous (BEP 55).
pub(crate) const HOLEPUNCH_NOT_CONNECTED: u32 = 2;
pub(crate) const HOLEPUNCH_NO_SUPPORT: u32 = 3;
pub(crate) const HOLEPUNCH_NO_SELF: u32 = 4;

/// A hole punching message (BEP 55). Two peers that cannot reach each
/// other ask one both are connected to; it tells each to connect to the
/// other at the same moment, which opens a way through their routers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holepunch {
    /// Asks the receiver to bring the sender and the peer named together.
    Rendezvous(SocketAddr),
    /// Tells the receiver to connect to the peer named, now.
    Connect(SocketAddr),
    /// The rendezvous asked for with the peer named cannot be arranged.
    Error(SocketAddr, u32),
}

pub(crate) fn holepunch_message(id: u8, message: Holepunch) -> Message {
    let (kind, addr, code) = match message {
        Holepunch::Rendezvous(addr) => (0, addr, 0),
        Holepunch::Connect(addr) => (1, addr, 0),
        Holepunch::Error(addr, code) => (2, addr, code),
    };
    let mut payload = vec![kind];
    match addr.ip() {
        IpAddr::V4(ip) => {
            payload.push(0);
            payload.extend(ip.octets());
        }
        IpAddr::V6(ip) => {
            payload.push(1);
            payload.extend(ip.octets());
        }
    }
    payload.extend(addr.port().to_be_bytes());
    payload.extend(code.to_be_bytes());
    Message::Extended { id, payload }
}

/// Reads a hole punching message. The error code that ends it is left
/// out by other clients where there is no error (libtorrent does), so a
/// message that ends with the port is taken too, unless it is an error.
pub(crate) fn parse_holepunch(payload: &[u8]) -> Option<Holepunch> {
    let (&kind, &family) = (payload.first()?, payload.get(1)?);
    let (ip, rest): (IpAddr, &[u8]) = match family {
        0 => (<[u8; 4]>::try_from(payload.get(2..6)?).ok()?.into(), &payload[6..]),
        1 => (<[u8; 16]>::try_from(payload.get(2..18)?).ok()?.into(), &payload[18..]),
        _ => return None,
    };
    let port = u16::from_be_bytes(rest.get(..2)?.try_into().ok()?);
    let code = match rest.len() {
        2 => None,
        _ => Some(u32::from_be_bytes(rest.get(2..6)?.try_into().ok()?)),
    };
    let addr = SocketAddr::new(ip.to_canonical(), port);
    match kind {
        0 => Some(Holepunch::Rendezvous(addr)),
        1 => Some(Holepunch::Connect(addr)),
        2 => Some(Holepunch::Error(addr, code?)),
        _ => None,
    }
}

/// A metadata message received from a peer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MetadataMessage<'a> {
    Request(usize),
    Data { piece: usize, data: &'a [u8] },
    Reject(usize),
}

pub(crate) fn parse_metadata(payload: &[u8]) -> Option<MetadataMessage<'_>> {
    let (value, data) = bencode::decode_prefix(payload).ok()?;
    let dict = value.as_dict()?;
    let piece = usize::try_from(dict.get("piece")?.as_int()?).ok()?;
    match dict.get("msg_type")?.as_int()? {
        0 => Some(MetadataMessage::Request(piece)),
        1 => Some(MetadataMessage::Data { piece, data }),
        2 => Some(MetadataMessage::Reject(piece)),
        _ => None,
    }
}

pub(crate) fn metadata_request(their_id: u8, piece: usize) -> Message {
    let payload = Item::dict([("msg_type", Item::Int(0)), ("piece", Item::Int(piece as i64))]).encode();
    Message::Extended { id: their_id, payload }
}

/// Answers a metadata request with the piece, or a rejection if it is out
/// of range.
pub(crate) fn metadata_reply(their_id: u8, info: &[u8], piece: usize) -> Message {
    let start = piece.saturating_mul(METADATA_PIECE);
    let payload = if start < info.len() {
        let end = info.len().min(start + METADATA_PIECE);
        let mut payload = Item::dict([("msg_type", Item::Int(1)), ("piece", Item::Int(piece as i64)), ("total_size", Item::Int(info.len() as i64))]).encode();
        payload.extend_from_slice(&info[start..end]);
        payload
    } else {
        Item::dict([("msg_type", Item::Int(2)), ("piece", Item::Int(piece.min(i64::MAX as usize) as i64))]).encode()
    };
    Message::Extended { id: their_id, payload }
}

fn compact(addrs: &[SocketAddr]) -> (Vec<u8>, Vec<u8>) {
    let (mut v4, mut v6) = (Vec::new(), Vec::new());
    for addr in addrs {
        match addr.ip().to_canonical() {
            IpAddr::V4(ip) => {
                v4.extend_from_slice(&ip.octets());
                v4.extend_from_slice(&addr.port().to_be_bytes());
            }
            IpAddr::V6(ip) => {
                v6.extend_from_slice(&ip.octets());
                v6.extend_from_slice(&addr.port().to_be_bytes());
            }
        }
    }
    (v4, v6)
}

pub(crate) fn pex_message(their_id: u8, added: &[(SocketAddr, u8)], dropped: &[SocketAddr]) -> Message {
    let is_v4 = |addr: &SocketAddr| addr.ip().to_canonical().is_ipv4();
    let addresses: Vec<SocketAddr> = added.iter().map(|(addr, _)| *addr).collect();
    let (added4, added6) = compact(&addresses);
    let (dropped4, dropped6) = compact(dropped);
    let flags = |v4: bool| Item::Bytes(added.iter().filter(|(addr, _)| is_v4(addr) == v4).map(|(_, f)| *f).collect());
    let payload = Item::dict([
        ("added.f", flags(true)),
        ("added6.f", flags(false)),
        ("added", Item::Bytes(added4)),
        ("added6", Item::Bytes(added6)),
        ("dropped", Item::Bytes(dropped4)),
        ("dropped6", Item::Bytes(dropped6)),
    ])
    .encode();
    Message::Extended { id: their_id, payload }
}

/// The addresses a peer exchange message adds, each with the flags the
/// sender gave it (zero if it gave none). Malformed messages yield
/// nothing.
pub(crate) fn parse_pex(payload: &[u8]) -> Vec<(SocketAddr, u8)> {
    let Ok(value) = bencode::decode(payload) else { return Vec::new() };
    let Some(dict) = value.as_dict() else { return Vec::new() };
    let field = |name: &str| dict.get(name).and_then(Value::as_bytes).unwrap_or_default();
    // A flag belongs to the address at the same place in its list.
    let flagged = |found: Vec<SocketAddr>, flags: &[u8]| -> Vec<(SocketAddr, u8)> {
        found.into_iter().enumerate().map(|(at, addr)| (addr, flags.get(at).copied().unwrap_or(0))).collect()
    };
    let mut addrs = Vec::new();
    if let Ok(v4) = compact_v4(field("added")) {
        addrs.extend(flagged(v4.collect(), field("added.f")));
    }
    if let Ok(v6) = compact_v6(field("added6")) {
        addrs.extend(flagged(v6.collect(), field("added6.f")));
    }
    addrs.retain(|(addr, _)| addr.port() != 0);
    addrs.truncate(PEX_MAX_ADDRESSES);
    addrs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(message: Message) -> (u8, Vec<u8>) {
        match message {
            Message::Extended { id, payload } => (id, payload),
            other => panic!("not an extension message: {other:?}"),
        }
    }

    #[test]
    fn holepunch_messages_round_trip() {
        let v4: SocketAddr = "192.0.2.7:6881".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::7]:51413".parse().unwrap();
        for message in [Holepunch::Rendezvous(v4), Holepunch::Connect(v6), Holepunch::Error(v4, HOLEPUNCH_NO_SUPPORT)] {
            let (id, bytes) = payload(holepunch_message(9, message));
            assert_eq!(id, 9);
            assert_eq!(parse_holepunch(&bytes), Some(message));
        }
        let (_, bytes) = payload(holepunch_message(9, Holepunch::Connect(v4)));
        assert_eq!(bytes, [1, 0, 192, 0, 2, 7, 0x1a, 0xe1, 0, 0, 0, 0]);
        for bad in [&bytes[..11], &bytes[..7], &[3, 0, 192, 0, 2, 7, 0x1a, 0xe1, 0, 0, 0, 0][..], &[1, 2, 192, 0, 2, 7, 0x1a, 0xe1, 0, 0, 0, 0][..], &[][..]] {
            assert_eq!(parse_holepunch(bad), None, "{bad:?}");
        }
        // As libtorrent writes them: without the code where there is no error.
        assert_eq!(parse_holepunch(&bytes[..8]), Some(Holepunch::Connect(v4)));
        assert_eq!(parse_holepunch(&[0, 0, 192, 0, 2, 7, 0x1a, 0xe1]), Some(Holepunch::Rendezvous(v4)));
        let (_, long) = payload(holepunch_message(9, Holepunch::Rendezvous(v6)));
        assert_eq!(parse_holepunch(&long[..20]), Some(Holepunch::Rendezvous(v6)));
        // An error says which.
        assert_eq!(parse_holepunch(&[2, 0, 192, 0, 2, 7, 0x1a, 0xe1]), None);
    }

    #[test]
    fn handshake_round_trips() {
        let (id, bytes) = payload(handshake(Some(31_337), 6881, true, true, true));
        assert_eq!(id, 0);
        let parsed = parse_handshake(&bytes).unwrap();
        assert_eq!(parsed.ut_holepunch, Some(UT_HOLEPUNCH));
        assert_eq!(parsed.ut_metadata, Some(UT_METADATA));
        assert_eq!(parsed.ut_pex, Some(UT_PEX));
        assert_eq!(parsed.metadata_size, Some(31_337));
        assert_eq!(parsed.listen_port, Some(6881));
        assert!(parsed.client.unwrap().starts_with("Athelion "));
        let odd = parse_handshake(b"d1:v9:a\x00b\x1b[1m ce").unwrap();
        assert_eq!(odd.client.as_deref(), Some("ab[1m c"));

        let (_, bytes) = payload(handshake(None, 6881, false, false, false));
        let parsed = parse_handshake(&bytes).unwrap();
        assert_eq!(parsed.client, None, "the client is not named when it is not to be");
        assert_eq!(parsed.ut_holepunch, None);
        assert_eq!((parsed.ut_pex, parsed.metadata_size), (None, None));
        // An id of zero means the peer has switched the extension off.
        assert_eq!(parse_handshake(b"d1:md11:ut_metadatai0eee").unwrap().ut_metadata, None);
    }

    #[test]
    fn metadata_pieces_round_trip() {
        let info: Vec<u8> = (0..METADATA_PIECE + 100).map(|i| i as u8).collect();
        let (id, bytes) = payload(metadata_reply(7, &info, 1));
        assert_eq!(id, 7);
        assert_eq!(parse_metadata(&bytes), Some(MetadataMessage::Data { piece: 1, data: &info[METADATA_PIECE..] }));
        let (_, bytes) = payload(metadata_reply(7, &info, 2));
        assert_eq!(parse_metadata(&bytes), Some(MetadataMessage::Reject(2)));
        let (_, bytes) = payload(metadata_request(7, 3));
        assert_eq!(parse_metadata(&bytes), Some(MetadataMessage::Request(3)));
        assert_eq!(parse_metadata(b"d8:msg_typei9e5:piecei0ee"), None);
    }

    #[test]
    fn peer_exchange_round_trips() {
        let added: Vec<SocketAddr> = vec!["192.0.2.1:6881".parse().unwrap(), "[2001:db8::1]:51413".parse().unwrap(), "192.0.2.2:6881".parse().unwrap()];
        let flagged: Vec<(SocketAddr, u8)> = added.iter().copied().zip([PEX_SEED, PEX_ENCRYPTION, PEX_REACHABLE]).collect();
        let (_, bytes) = payload(pex_message(2, &flagged, &["192.0.2.9:1".parse().unwrap()]));
        assert_eq!(parse_pex(&bytes), [(added[0], PEX_SEED), (added[2], PEX_REACHABLE), (added[1], PEX_ENCRYPTION)]);
        // Flags may be missing or fewer than the addresses.
        let bare = parse_pex(b"d5:added12:\xc0\x00\x02\x01\x1a\xe1\xc0\x00\x02\x02\x1a\xe17:added.f1:\x02e");
        assert_eq!(bare, [(added[0], PEX_SEED), (added[2], 0)]);
        // Flags stay aligned with their addresses in each family.
        let message = bencode::decode(&bytes).unwrap();
        let field = |name: &str| message.as_dict().unwrap().get(name).and_then(Value::as_bytes).unwrap().to_vec();
        assert_eq!(field("added.f"), [PEX_SEED, PEX_REACHABLE]);
        assert_eq!(field("added6.f"), [PEX_ENCRYPTION]);
        assert!(parse_pex(b"d5:added5:abcdee").is_empty());
        assert!(parse_pex(b"garbage").is_empty());
    }
}
