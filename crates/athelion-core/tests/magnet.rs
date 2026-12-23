//! End-to-end tests for magnet links: metadata exchange, peer exchange and
//! the DHT, between Athelion sessions and against a hand-written peer.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use athelion_core::bencode;
use athelion_core::dht;
use athelion_core::magnet::Magnet;
use athelion_core::metainfo::Metainfo;
use athelion_core::session::{Session, Settings};
use athelion_core::torrent::{Options, State, Torrent};
use athelion_core::tracker::Policy;
use athelion_core::wire::{self, HANDSHAKE_LEN, Handshake, Message, RESERVED_METADATA};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const TOTAL: usize = 300_000;

/// A single-file torrent. A small piece length makes the metadata span
/// several 16 KiB metadata pieces.
fn build_torrent(data: &[u8], piece_length: usize) -> Vec<u8> {
    let pieces: Vec<u8> = data.chunks(piece_length).flat_map(Sha1::digest).collect();
    let mut out = format!("d4:infod6:lengthi{}e4:name8:data.bin12:piece lengthi{piece_length}e6:pieces{}:", data.len(), pieces.len()).into_bytes();
    out.extend(pieces);
    out.extend(b"ee");
    out
}

fn payload() -> Arc<Vec<u8>> {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let next = |_| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed as u8
    };
    Arc::new((0..TOTAL).map(next).collect())
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

async fn session(dht_bootstrap: Option<Vec<String>>) -> Session {
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it.dht = dht_bootstrap.map(|bootstrap| {
            let mut it = dht::Config::default();
            it.bootstrap = bootstrap;
            it.nodes = Vec::new();
            it
        });
        it
    };
    Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap()
}

fn options(dir: &Path) -> Options {
    {
        let mut it = Options::new(dir.to_path_buf());
        it.peers = Vec::new();
        it.resume = None;
        it
    }
}

async fn complete(torrent: &mut Torrent) {
    tokio::time::timeout(Duration::from_secs(30), torrent.wait_complete()).await.expect("download timed out").expect("download failed");
    assert_eq!(torrent.progress().borrow().state, State::Seeding);
}

/// A seeding session with the data already on disk.
async fn seed(name: &str, data: &[u8], meta: &Metainfo, dht_bootstrap: Option<Vec<String>>) -> (Session, Torrent, PathBuf) {
    let dir = temp_dir(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("data.bin"), data).unwrap();
    let session = session(dht_bootstrap).await;
    let mut torrent = session.add(meta.clone(), options(&dir)).unwrap();
    complete(&mut torrent).await;
    (session, torrent, dir)
}

fn local(port: u16) -> SocketAddr {
    ([127, 0, 0, 1], port).into()
}

fn magnet(meta: &Metainfo) -> Magnet {
    let hex: String = meta.info_hash.iter().map(|b| format!("{b:02x}")).collect();
    Magnet::parse(&format!("magnet:?xt=urn:btih:{hex}&dn=ignored")).unwrap()
}

/// The connection a magnet link's metadata came over carries the
/// download as well: the peer is not dialled a second time.
#[tokio::test(flavor = "multi_thread")]
async fn goes_on_with_the_connection_the_metadata_came_over() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, 32 * 1024)).unwrap();
    let (seed_session, seed, seed_dir) = seed("magnet-kept-seed", &data, &meta, None).await;
    // The seed is reached through a relay that counts the connections.
    let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let through = relay.local_addr().unwrap();
    let target = local(seed_session.port());
    let dialled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = dialled.clone();
    tokio::spawn(async move {
        while let Ok((mut inward, _)) = relay.accept().await {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::spawn(async move {
                if let Ok(mut outward) = TcpStream::connect(target).await {
                    let _ = tokio::io::copy_bidirectional(&mut inward, &mut outward).await;
                }
            });
        }
    });

    let leech_session = session(None).await;
    let leech_dir = temp_dir("magnet-kept-leech");
    let how = {
        let mut it = options(&leech_dir);
        it.peers = vec![through];
        it
    };
    let mut leech = leech_session.add_magnet(magnet(&meta), how).unwrap();
    complete(&mut leech).await;
    assert_eq!(std::fs::read(leech_dir.join("data.bin")).unwrap(), *data);
    assert_eq!(dialled.load(std::sync::atomic::Ordering::SeqCst), 1, "one connection for the metadata and the data");
    drop(seed);

    for dir in [seed_dir, leech_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn magnet_finds_its_peers_through_the_dht() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, 32 * 1024)).unwrap();

    // A node that only routes, as the public bootstrap nodes do.
    let router = session(Some(Vec::new())).await;
    let bootstrap = vec![local(router.port()).to_string()];
    let (_seed_session, _seed, seed_dir) = seed("magnet-dht-seed", &data, &meta, Some(bootstrap.clone())).await;
    // Give the seed a moment to announce itself to the router.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let leech_session = session(Some(bootstrap)).await;
    let leech_dir = temp_dir("magnet-dht-leech");
    let mut leech = leech_session.add_magnet(magnet(&meta), options(&leech_dir)).unwrap();
    assert_eq!(leech.progress().borrow().state, State::Metadata);
    assert!(leech.torrent_file().is_none());
    complete(&mut leech).await;

    assert_eq!(std::fs::read(leech_dir.join("data.bin")).unwrap(), *data);
    let file = leech.torrent_file().expect("the torrent file after the metadata arrived");
    assert_eq!(Metainfo::from_bytes(&file).unwrap().info_hash, meta.info_hash);
    assert_eq!(leech.progress().borrow().bytes_total, TOTAL as u64);

    for dir in [seed_dir, leech_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

async fn handshake(stream: &mut TcpStream, info_hash: [u8; 20], peer_id: [u8; 20], read_first: bool) {
    let ours = Handshake { reserved: RESERVED_METADATA, info_hash, peer_id }.to_bytes();
    let mut theirs = [0u8; HANDSHAKE_LEN];
    if read_first {
        stream.read_exact(&mut theirs).await.unwrap();
        stream.write_all(&ours).await.unwrap();
    } else {
        stream.write_all(&ours).await.unwrap();
        stream.read_exact(&mut theirs).await.unwrap();
    }
    assert!(Handshake::from_bytes(&theirs).unwrap().supports_extensions());
}

async fn send(stream: &mut TcpStream, id: u8, payload: Vec<u8>) -> std::io::Result<()> {
    let mut frame = Vec::new();
    Message::Extended { id, payload }.encode(&mut frame);
    stream.write_all(&frame).await
}

/// A peer with no data that serves the metadata and, through peer
/// exchange, points at `known_peer`.
async fn spawn_metadata_peer(info: Arc<[u8]>, info_hash: [u8; 20], known_peer: SocketAddr) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let info = info.clone();
            tokio::spawn(async move {
                handshake(&mut stream, info_hash, *b"-XX0001-metadatapeer", true).await;
                let hello = format!("d1:md11:ut_metadatai3e6:ut_pexi4ee13:metadata_sizei{}ee", info.len());
                send(&mut stream, 0, hello.into_bytes()).await?;
                let SocketAddr::V4(known) = known_peer else { unreachable!() };
                let compact = [&known.ip().octets()[..], &known.port().to_be_bytes()].concat();
                send(&mut stream, 2, [b"d5:added6:", &compact[..], b"e"].concat()).await?;
                loop {
                    let Ok(message) = wire::read_message(&mut stream, 1 << 20).await else { return Ok(()) };
                    // Requests arrive under the id this peer announced.
                    let Message::Extended { id: 3, payload } = message else { continue };
                    let request = bencode::decode(&payload).unwrap();
                    let piece = request.as_dict().unwrap().get("piece").unwrap().as_int().unwrap() as usize;
                    let chunk = &info[piece * 16384..info.len().min((piece + 1) * 16384)];
                    let head = format!("d8:msg_typei1e5:piecei{piece}e10:total_sizei{}ee", info.len());
                    send(&mut stream, 1, [head.as_bytes(), chunk].concat()).await?;
                }
                #[allow(unreachable_code)]
                std::io::Result::Ok(())
            });
        }
    });
    addr
}

/// Serves one body to whoever asks, over HTTP.
async fn spawn_file_server(body: Vec<u8>) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let body = body.clone();
            tokio::spawn(async move {
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request).await;
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            });
        }
    });
    addr
}

/// A link that names where its torrent file is gets its metadata from
/// there, with no peer at all; what is served must be that torrent.
#[tokio::test(flavor = "multi_thread")]
async fn takes_the_torrent_file_a_link_names() {
    let data = payload();
    let file = build_torrent(&data, 32 * 1024);
    let meta = Metainfo::from_bytes(&file).unwrap();
    let hex: String = meta.info_hash.iter().map(|b| format!("{b:02x}")).collect();
    let server = spawn_file_server(file.clone()).await;
    let link = Magnet::parse(&format!("magnet:?xt=urn:btih:{hex}&xs=http%3A%2F%2F{server}%2Fmock.torrent&xs=ftp%3A%2F%2Fexample.invalid%2Fx")).unwrap();
    assert_eq!(link.sources, [format!("http://{server}/mock.torrent")]);

    let session = session(None).await;
    let dir = temp_dir("magnet-source");
    let torrent = session.add_magnet(link, options(&dir)).unwrap();
    for _ in 0..500 {
        if torrent.torrent_file().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(Metainfo::from_bytes(&torrent.torrent_file().expect("the metadata")).unwrap().info_hash, meta.info_hash);

    // Another torrent's file is not taken for it.
    let other = Metainfo::from_bytes(&build_torrent(&data[..1000], 256)).unwrap();
    let hex: String = other.info_hash.iter().map(|b| format!("{b:02x}")).collect();
    let link = Magnet::parse(&format!("magnet:?xt=urn:btih:{hex}&xs=http%3A%2F%2F{server}%2Fmock.torrent")).unwrap();
    let waiting = session.add_magnet(link, options(&temp_dir("magnet-source-other"))).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(waiting.progress().borrow().state, State::Metadata);
    assert!(waiting.torrent_file().is_none());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn magnet_fetches_metadata_then_follows_peer_exchange() {
    let data = payload();
    // 1172 pieces: the metadata is larger than one 16 KiB metadata piece.
    let meta = Metainfo::from_bytes(&build_torrent(&data, 256)).unwrap();
    assert!(meta.info.len() > 16384);
    let (seed_session, seed_torrent, seed_dir) = seed("magnet-pex-seed", &data, &meta, None).await;
    let helper = spawn_metadata_peer(meta.info.clone(), meta.info_hash, local(seed_session.port())).await;

    // The link names only the helper, which has no data at all.
    let leech_session = session(None).await;
    let leech_dir = temp_dir("magnet-pex-leech");
    let mut link = magnet(&meta);
    link.peers = vec![helper];
    let mut leech = leech_session.add_magnet(link, options(&leech_dir)).unwrap();
    complete(&mut leech).await;
    assert_eq!(std::fs::read(leech_dir.join("data.bin")).unwrap(), *data);
    // The seed counts a block once it is sent, which may be a moment
    // after the downloader has checked the piece.
    let uploaded = seed_torrent.progress();
    for _ in 0..500 {
        if uploaded.borrow().uploaded >= TOTAL as u64 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(uploaded.borrow().uploaded, TOTAL as u64);

    // A wrong metadata hash is never accepted: the same helper serving a
    // different torrent's metadata leaves the magnet waiting.
    let other = Metainfo::from_bytes(&build_torrent(&data[..1000], 256)).unwrap();
    let liar = spawn_metadata_peer(meta.info.clone(), other.info_hash, local(1)).await;
    let mut link = magnet(&other);
    link.peers = vec![liar];
    let waiting = leech_session.add_magnet(link, options(&temp_dir("magnet-pex-liar"))).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(waiting.progress().borrow().state, State::Metadata);
    assert!(waiting.torrent_file().is_none());

    for dir in [seed_dir, leech_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tells_peers_about_each_other() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, 32 * 1024)).unwrap();
    let (seed_session, seed_torrent, seed_dir) = seed("pex-send-seed", &data, &meta, None).await;

    let connect = async |peer_id: &[u8; 20], listen_port: u16| {
        let mut stream = TcpStream::connect(local(seed_session.port())).await.unwrap();
        handshake(&mut stream, meta.info_hash, *peer_id, false).await;
        let hello = format!("d1:md6:ut_pexi9ee1:pi{listen_port}e1:v11:Test Cliente");
        send(&mut stream, 0, hello.into_bytes()).await.unwrap();
        stream
    };
    let _first = connect(b"-XX0001-first0000000", 1111).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut second = connect(b"-XX0001-second000000", 2222).await;

    let added = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Message::Extended { id: 9, payload } = wire::read_message(&mut second, 1 << 20).await.unwrap() {
                let message = bencode::decode(&payload).unwrap();
                return message.as_dict().unwrap().get("added").unwrap().as_bytes().unwrap().to_vec();
            }
        }
    })
    .await
    .expect("no peer exchange message");
    assert_eq!(added, [127, 0, 0, 1, (1111u16 >> 8) as u8, (1111u16 & 0xff) as u8]);

    // Both connections show in the peer list, with the name they gave.
    let peers = seed_torrent.peers().await;
    assert_eq!(peers.len(), 2);
    assert!(peers.iter().all(|p| p.client == "Test Client" && !p.outgoing && p.pieces == 0 && p.choking_them));

    std::fs::remove_dir_all(seed_dir).unwrap();
}
