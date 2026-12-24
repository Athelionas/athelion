//! End-to-end tests against an in-process seeder and HTTP tracker, and
//! between two Athelion sessions.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use athelion_core::metainfo::Metainfo;
use athelion_core::session::Encryption;
use athelion_core::session::Session;
use athelion_core::session::{Settings, UtpMode};
use athelion_core::torrent::{Options, Priority, State, Torrent, TrackerInfo, TrackerMove, TrackerState};
use athelion_core::tracker::Policy;
use athelion_core::wire::{self, Block, HANDSHAKE_LEN, Handshake, Message};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PIECE_LENGTH: usize = 32 * 1024;
const FIRST_FILE: usize = 100_000;
const TOTAL: usize = 300_000;

fn bstr(s: &[u8]) -> Vec<u8> {
    [format!("{}:", s.len()).as_bytes(), s].concat()
}

/// A three-file torrent (one of them empty) whose data spans file and piece
/// boundaries and ends in a short piece.
fn build_torrent(data: &[u8], tracker: Option<&str>) -> Vec<u8> {
    let pieces: Vec<u8> = data.chunks(PIECE_LENGTH).flat_map(Sha1::digest).collect();
    let file = |len: usize, name: &str| format!("d6:lengthi{len}e4:pathl{}:{name}ee", name.len());
    let announce = tracker.map(|t| format!("8:announce{}:{t}", t.len())).unwrap_or_default();
    let mut out = format!("d{announce}4:infod5:filesl").into_bytes();
    out.extend(file(FIRST_FILE, "a.bin").bytes());
    out.extend(file(0, "empty").bytes());
    out.extend(file(TOTAL - FIRST_FILE, "b.bin").bytes());
    out.extend(format!("e4:name4:pack12:piece lengthi{PIECE_LENGTH}e6:pieces").bytes());
    out.extend(bstr(&pieces));
    out.extend(b"ee");
    out
}

/// Serves `data` to every connecting peer. While `corrupt` is set, the next
/// block sent is damaged, which must make the piece fail its hash check.
async fn spawn_seeder(data: Arc<Vec<u8>>, info_hash: [u8; 20], corrupt: Arc<AtomicBool>) -> SocketAddr {
    spawn_seeder_at("127.0.0.1:0", data, info_hash, corrupt, false).await
}

/// As `spawn_seeder`, on a chosen address; with `always`, every block is damaged.
async fn spawn_seeder_at(bind: &str, data: Arc<Vec<u8>>, info_hash: [u8; 20], corrupt: Arc<AtomicBool>, always: bool) -> SocketAddr {
    let listener = TcpListener::bind(bind).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let (data, corrupt) = (data.clone(), corrupt.clone());
            // The downloader hangs up once it is complete; that error is expected.
            tokio::spawn(async move { serve(stream, data, info_hash, corrupt, always).await });
        }
    });
    addr
}

async fn serve(mut stream: TcpStream, data: Arc<Vec<u8>>, info_hash: [u8; 20], corrupt: Arc<AtomicBool>, always: bool) -> Result<(), wire::Error> {
    let mut bytes = [0u8; HANDSHAKE_LEN];
    stream.read_exact(&mut bytes).await?;
    assert_eq!(Handshake::from_bytes(&bytes)?.info_hash, info_hash);
    // Two connections with the same peer id would count as one peer.
    let peer_id = if always { *b"-XX0000-badseeder000" } else { *b"-XX0000-testseeder00" };
    let ours = Handshake { reserved: [0; 8], info_hash, peer_id };
    stream.write_all(&ours.to_bytes()).await?;

    let piece_count = data.len().div_ceil(PIECE_LENGTH);
    assert_eq!(piece_count, 10);
    wire::write_message(&mut stream, &Message::Bitfield(vec![0xff, 0xc0])).await?;
    wire::write_message(&mut stream, &Message::Unchoke).await?;
    loop {
        if let Message::Request(block) = wire::read_message(&mut stream, 1 << 17).await? {
            let start = block.index as usize * PIECE_LENGTH + block.begin as usize;
            let mut chunk = data[start..start + block.length as usize].to_vec();
            if corrupt.swap(false, Ordering::SeqCst) || always {
                chunk[0] ^= 0xff;
            }
            let reply = Message::Piece { index: block.index, begin: block.begin, data: chunk };
            wire::write_message(&mut stream, &reply).await?;
        }
    }
}

/// A minimal HTTP tracker that always returns `peer` in compact form and
/// records the `event` of every announce.
async fn spawn_tracker(peer: SocketAddr, announces: Arc<Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/announce", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            // A request given up half-way, as at a stop, is not answered.
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                match stream.read_u8().await {
                    Ok(byte) => request.push(byte),
                    Err(_) => break,
                }
            }
            if !request.ends_with(b"\r\n\r\n") {
                continue;
            }
            let request = String::from_utf8(request).unwrap();
            // Asked for the size of the swarm: answer for the torrent named.
            if let Some(rest) = request.strip_prefix("GET /scrape?info_hash=") {
                let encoded = rest.split([' ', '&']).next().unwrap().as_bytes();
                let (mut hash, mut at) = (Vec::new(), 0);
                while at < encoded.len() {
                    if encoded[at] == b'%' {
                        hash.push(u8::from_str_radix(std::str::from_utf8(&encoded[at + 1..at + 3]).unwrap(), 16).unwrap());
                        at += 3;
                    } else {
                        hash.push(encoded[at]);
                        at += 1;
                    }
                }
                assert_eq!(hash.len(), 20);
                let mut body = b"d5:filesd20:".to_vec();
                body.extend(hash);
                body.extend(b"d8:completei3e10:downloadedi41e10:incompletei2eeee");
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                // A client that stops may hang up before the answer; a tracker lives on.
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
                continue;
            }
            assert!(request.starts_with("GET /announce?info_hash="), "{request}");
            for expected in ["&peer_id=-AT", "&port=", "&compact=1", "&uploaded=", "&left=", "&supportcrypto=1"] {
                assert!(request.contains(expected), "missing {expected} in {request}");
            }
            let event = request.split_once("&event=").map_or("none", |(_, rest)| rest.split([' ', '&']).next().unwrap());
            announces.lock().unwrap().push(event.to_owned());

            let SocketAddr::V4(v4) = peer else { panic!("test peer is IPv4") };
            let mut body = b"d8:intervali1800e5:peers6:".to_vec();
            body.extend(v4.ip().octets());
            body.extend(v4.port().to_be_bytes());
            body.push(b'e');
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body).await;
        }
    });
    url
}

fn start(session: &Session, meta: &Metainfo, dir: &Path, peers: Vec<SocketAddr>) -> Torrent {
    resume(session, meta, dir, peers, None)
}

fn resume(session: &Session, meta: &Metainfo, dir: &Path, peers: Vec<SocketAddr>, resume: Option<Vec<u8>>) -> Torrent {
    session
        .add(meta.clone(), {
            let mut it = Options::new(dir.to_path_buf());
            it.peers = peers;
            it.resume = resume;
            it
        })
        .unwrap()
}

async fn complete(torrent: &mut Torrent) {
    tokio::time::timeout(Duration::from_secs(30), torrent.wait_complete()).await.expect("download timed out").expect("download failed");
    assert_eq!(torrent.progress().borrow().state, State::Seeding);
}

async fn eventually(what: &str, condition: impl Fn() -> bool) {
    for _ in 0..500 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting until {what}");
}

fn payload() -> Arc<Vec<u8>> {
    // Deterministic pseudo-random data.
    let mut seed = 0x2545_f491_4f6c_dd1du64;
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

async fn local_session() -> Session {
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap()
}

/// In a tier, the tracker that answers is listed first and those that
/// failed last, wherever the torrent names them.
#[tokio::test(flavor = "multi_thread")]
async fn asks_a_tracker_that_was_moved_whether_it_works_again() {
    use athelion_core::tracker::{Failing, Moves};
    let data = payload();
    let open = build_torrent(&data, None);
    // The same as a private torrent: the flag is the last key of the info.
    let private = [&open[..open.len() - 2], b"7:privatei1eee"].concat();
    let (open, private) = (Metainfo::from_bytes(&open).unwrap(), Metainfo::from_bytes(&private).unwrap());
    assert!(private.private && !open.private);
    let seeder = spawn_seeder(data.clone(), open.info_hash, Arc::new(AtomicBool::new(false))).await;
    let heard_stays: Arc<Mutex<Vec<String>>> = Arc::default();
    let heard_moved: Arc<Mutex<Vec<String>>> = Arc::default();
    let (stays, moved) = (spawn_tracker(seeder, heard_stays.clone()).await, spawn_tracker(seeder, heard_moved.clone()).await);
    let cases = [
        (Moves::Promote, &open, false, true),
        (Moves::Demote, &open, false, false),
        (Moves::Off, &open, false, false),
        // Two trackers of a tier hear of a private torrent only if allowed.
        (Moves::Promote, &private, false, false),
        (Moves::Promote, &private, true, true),
    ];
    for (case, (moves, meta, private_too, asked)) in cases.into_iter().enumerate() {
        let mut settings = Settings::default();
        settings.policy = Policy::default().with_private_addresses(true);
        settings.failing_trackers = Failing::default();
        settings.failing_trackers.moves = moves;
        settings.failing_trackers.probe_first = Duration::from_millis(300);
        settings.failing_trackers.probe_private = private_too;
        let session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
        let dir = temp_dir(&format!("asks_a_tracker_that_was_moved_{case}"));
        let mut options = Options::new(dir.clone());
        options.trackers = Some(vec![vec![stays.clone(), moved.clone()]]);
        options.tracker_home = Some(vec![vec![moved.clone()], vec![stays.clone()]]);
        options.demoted_trackers = vec![moved.clone()];
        let torrent = session.add(meta.clone(), options).unwrap();
        // A tier's trackers are tried in an order of chance: the one that
        // was moved may be the one the tier announces to, and the other
        // is then not asked at all.
        let working =
            |listed: &[TrackerInfo]| -> Vec<String> { listed.iter().filter(|info| info.state == TrackerState::Working).map(|info| info.url.clone()).collect() };
        let mut listed = torrent.trackers().await;
        for _ in 0..300 {
            if working(&listed).contains(&moved) || (!asked && !working(&listed).is_empty()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            listed = torrent.trackers().await;
        }
        if asked {
            assert!(working(&listed).contains(&moved), "case {case}: {listed:?}");
        } else {
            // Time for a question that must not come.
            tokio::time::sleep(Duration::from_millis(900)).await;
            listed = torrent.trackers().await;
            assert_eq!(working(&listed).len(), 1, "case {case}: {listed:?}");
        }
        assert_eq!(listed.iter().map(|info| info.tier).collect::<Vec<_>>(), [0, 0], "case {case}: {listed:?}");
        assert!(torrent.take_tracker_moves().is_empty());
        torrent.stop().await;
        // Whoever heard of the torrent hears of its end: also the one
        // asked beside the tracker the tier announces to. Where none is
        // asked so, only one of the two heard anything.
        let (heard_stays, heard_moved) = (std::mem::take(&mut *heard_stays.lock().unwrap()), std::mem::take(&mut *heard_moved.lock().unwrap()));
        for heard in [&heard_stays, &heard_moved] {
            assert!(heard.is_empty() || heard.last().is_some_and(|event| event == "stopped"), "case {case}: {heard_stays:?} {heard_moved:?}");
        }
        assert_eq!(heard_stays.is_empty() || heard_moved.is_empty(), !asked || heard_stays.is_empty(), "case {case}: {heard_stays:?} {heard_moved:?}");
        assert!(!asked || !heard_moved.is_empty(), "case {case}: {heard_stays:?} {heard_moved:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn lists_the_trackers_of_a_tier_that_failed_last() {
    let data = payload();
    let info_hash = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap().info_hash;
    let seeder = spawn_seeder(data.clone(), info_hash, Arc::new(AtomicBool::new(false))).await;
    let tracker = spawn_tracker(seeder, Arc::default()).await;
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let session = local_session().await;
    let dir = temp_dir("lists_the_trackers_of_a_tier_that_failed_last");
    let torrent = start(&session, &meta, &dir, Vec::new());
    let dead = |port: u16| format!("http://127.0.0.1:{port}/announce");
    torrent.set_trackers(vec![vec![dead(1), tracker.clone(), dead(2)], vec![dead(3)]]);
    let mut listed = torrent.trackers().await;
    for _ in 0..1000 {
        let settled = |tier: usize| listed.iter().any(|info| info.tier == tier && matches!(info.state, TrackerState::Working | TrackerState::Failed));
        if listed.len() == 4 && listed.iter().any(|info| info.state == TrackerState::Working) && settled(1) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        listed = torrent.trackers().await;
    }
    assert_eq!(listed.iter().map(|info| info.tier).collect::<Vec<_>>(), [0, 0, 0, 1], "{listed:?}");
    assert_eq!((listed[0].url.as_str(), listed[0].state), (tracker.as_str(), TrackerState::Working), "{listed:?}");
    // The others of its tier failed before it answered, or were not tried.
    let rank = |state: TrackerState| u8::from(state == TrackerState::Failed);
    assert!(rank(listed[1].state) <= rank(listed[2].state), "{listed:?}");
    assert_eq!((listed[3].url.as_str(), listed[3].state), (dead(3).as_str(), TrackerState::Failed), "{listed:?}");
    // A tracker that keeps failing leaves its tier for the next, at its
    // end, and the tier it leaves empty is gone. Said here by hand, as
    // the torrent says it of one after three failures in a row.
    assert!(torrent.take_tracker_moves().is_empty());
    torrent.demote_tracker(&dead(1));
    torrent.demote_tracker(&dead(3)); // of the last tier: stays
    torrent.demote_tracker(&tracker);
    torrent.demote_tracker(&dead(2));
    let mut listed = torrent.trackers().await;
    for _ in 0..1000 {
        // The others of the tier may never be tried: one answers.
        if listed.iter().all(|info| info.tier == 0) && listed.iter().any(|info| info.state == TrackerState::Working) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        listed = torrent.trackers().await;
    }
    let demoted = |url: &str| TrackerMove::Demoted(url.to_owned());
    assert_eq!(torrent.take_tracker_moves(), [demoted(&dead(1)), demoted(&tracker), demoted(&dead(2))]);
    assert!(torrent.take_tracker_moves().is_empty());
    assert_eq!(listed.iter().map(|info| info.tier).collect::<Vec<_>>(), [0, 0, 0, 0], "{listed:?}");
    assert_eq!((listed[0].url.as_str(), listed[0].state), (tracker.as_str(), TrackerState::Working), "{listed:?}");

    // One that works again goes back to the tier it came from: said by
    // hand here as well. That tier is gone, all three having left it,
    // and is there again for the first that returns; the next joins it.
    let tiers_of = |listed: &[TrackerInfo]| -> Vec<Vec<String>> {
        let mut tiers = vec![Vec::new(); listed.iter().map(|info| info.tier + 1).max().unwrap_or(0)];
        listed.iter().for_each(|info| tiers[info.tier].push(info.url.clone()));
        tiers.iter_mut().for_each(|tier| tier.sort());
        tiers
    };
    let sorted = |mut urls: Vec<String>| {
        urls.sort();
        urls
    };
    torrent.promote_tracker(&tracker);
    torrent.promote_tracker(&dead(3)); // never moved: nothing happens
    let mut listed = torrent.trackers().await;
    for _ in 0..1000 {
        if listed.iter().any(|info| info.tier == 1) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        listed = torrent.trackers().await;
    }
    assert_eq!(tiers_of(&listed), [vec![tracker.clone()], sorted(vec![dead(1), dead(2), dead(3)])], "{listed:?}");
    torrent.promote_tracker(&dead(2));
    for _ in 0..1000 {
        if listed.iter().filter(|info| info.tier == 0).count() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        listed = torrent.trackers().await;
    }
    assert_eq!(tiers_of(&listed), [sorted(vec![tracker.clone(), dead(2)]), sorted(vec![dead(1), dead(3)])], "{listed:?}");
    let promoted = |url: &str| TrackerMove::Promoted(url.to_owned());
    assert_eq!(torrent.take_tracker_moves(), [promoted(&tracker), promoted(&dead(2))]);
    // Tiers set by hand are where every tracker belongs from then on.
    torrent.set_trackers(vec![vec![dead(1)], vec![tracker.clone()]]);
    torrent.promote_tracker(&dead(1));
    let mut listed = torrent.trackers().await;
    for _ in 0..1000 {
        if listed.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        listed = torrent.trackers().await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let listed = torrent.trackers().await;
    assert_eq!(tiers_of(&listed), [vec![dead(1)], vec![tracker.clone()]], "{listed:?}");
    assert!(torrent.take_tracker_moves().is_empty());
    torrent.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_from_a_tracker_swarm_and_resumes() {
    let data = payload();
    let info_hash = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap().info_hash;
    let corrupt = Arc::new(AtomicBool::new(true));
    let announces = Arc::new(Mutex::new(Vec::new()));
    let seeder = spawn_seeder(data.clone(), info_hash, corrupt.clone()).await;
    let tracker = spawn_tracker(seeder, announces.clone()).await;
    let meta = Metainfo::from_bytes(&build_torrent(&data, Some(&tracker))).unwrap();
    assert_eq!(meta.info_hash, info_hash, "the info-hash does not depend on the announce URL");

    let session = local_session().await;
    let dir = temp_dir("downloads_from_a_tracker_swarm_and_resumes");
    let read = |name: &str| std::fs::read(dir.join("pack").join(name)).unwrap();
    let events = || announces.lock().unwrap().clone();

    // Fresh download; the first block arrives corrupted and must be re-fetched.
    let mut torrent = start(&session, &meta, &dir, Vec::new());
    let again = {
        let mut it = Options::new(dir.clone());
        it.peers = Vec::new();
        it.resume = None;
        it
    };
    assert!(session.add(meta.clone(), again).is_err(), "duplicate");
    complete(&mut torrent).await;
    assert!(!corrupt.load(Ordering::SeqCst), "the corrupted block was served");
    assert_eq!(read("a.bin"), data[..FIRST_FILE]);
    assert_eq!(read("empty"), b"");
    assert_eq!(read("b.bin"), data[FIRST_FILE..]);

    // The tracker hears about every lifecycle step.
    eventually("completion is announced", || events().len() == 2).await;

    // The tracker's status is reported, and a tier can be added without
    // disturbing the one that stays.
    let mut listed = torrent.trackers().await;
    // The tracker has the announce a moment before its answer is taken in.
    for _ in 0..500 {
        if listed.first().is_some_and(|first| first.state == TrackerState::Working) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        listed = torrent.trackers().await;
    }
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].url.as_str(), listed[0].tier, listed[0].state), (tracker.as_str(), 0, TrackerState::Working));
    assert_eq!((listed[0].peers, listed[0].error.as_ref()), (Some(1), None));
    assert!(listed[0].last_announce.is_some() && listed[0].next_announce > listed[0].last_announce);
    // The tracker was also asked for the size of the swarm.
    for _ in 0..500 {
        if listed[0].completed.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        listed = torrent.trackers().await;
    }
    assert_eq!((listed[0].seeders, listed[0].leechers, listed[0].completed), (Some(3), Some(2), Some(41)), "{listed:?}");
    let dead = "http://127.0.0.1:1/announce".to_owned();
    torrent.set_trackers(vec![vec![dead.clone()], vec![tracker.clone()]]);
    let mut listed = torrent.trackers().await;
    for _ in 0..500 {
        if listed.first().is_some_and(|first| first.state == TrackerState::Failed) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        listed = torrent.trackers().await;
    }
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert_eq!((listed[0].url.as_str(), listed[0].tier, listed[0].state), (dead.as_str(), 0, TrackerState::Failed));
    assert!(listed[0].error.is_some() && listed[0].peers.is_none());
    assert_eq!((listed[1].url.as_str(), listed[1].tier, listed[1].state), (tracker.as_str(), 1, TrackerState::Working));
    assert_eq!(events().len(), 2, "the tier that stayed was not announced to again");
    // A tracker taken off the list is told that we stopped, once.
    torrent.set_trackers(vec![vec![dead.clone()]]);
    eventually("the removed tracker hears the stop", || events().len() == 3).await;
    torrent.stop().await;
    assert_eq!(events(), ["started", "completed", "stopped"]);

    // Complete data on disk is verified locally and seeded straight away.
    let mut torrent = start(&session, &meta, &dir, Vec::new());
    complete(&mut torrent).await;
    eventually("the restart is announced", || events().len() == 4).await;
    torrent.stop().await;
    assert_eq!(events()[3..], ["started", "stopped"], "no second completion");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn seeds_to_another_session_and_repairs_damage() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let seed_dir = temp_dir("seeds_to_another_session-seed");
    let leech_dir = temp_dir("seeds_to_another_session-leech");
    std::fs::create_dir_all(seed_dir.join("pack")).unwrap();
    std::fs::write(seed_dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(seed_dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();

    let seed_session = local_session().await;
    let mut seed = start(&seed_session, &meta, &seed_dir, Vec::new());
    complete(&mut seed).await;
    let seed_addr: SocketAddr = ([127, 0, 0, 1], seed_session.port()).into();
    let uploaded = seed.progress();

    // The leecher connects to the seed's listener and fetches everything.
    let leech_session = local_session().await;
    let mut leech = start(&leech_session, &meta, &leech_dir, vec![seed_addr]);
    complete(&mut leech).await;
    assert_eq!(std::fs::read(leech_dir.join("pack/a.bin")).unwrap(), data[..FIRST_FILE]);
    assert_eq!(std::fs::read(leech_dir.join("pack/b.bin")).unwrap(), data[FIRST_FILE..]);
    eventually("the seed accounts for its upload", || uploaded.borrow().uploaded == TOTAL as u64).await;
    let unstamped = leech.resume_data().expect("resume data after completion");
    let resume_data = leech.stop().await.expect("final resume data");
    assert!(resume_data.len() > unstamped.len(), "the final resume data records what the files look like");

    // With resume data the hash check is skipped while the files look
    // untouched: same size and same modification time. Damage that keeps
    // both goes unnoticed; that is the fast-resume trade-off.
    let b = leech_dir.join("pack/b.bin");
    let modified = std::fs::metadata(&b).unwrap().modified().unwrap();
    let mut damaged = data[FIRST_FILE..].to_vec();
    damaged[150_000] ^= 1;
    std::fs::write(&b, &damaged).unwrap();
    std::fs::File::options().write(true).open(&b).unwrap().set_modified(modified).unwrap();
    let mut leech = resume(&leech_session, &meta, &leech_dir, vec![seed_addr], Some(resume_data.clone()));
    complete(&mut leech).await;
    assert_eq!(std::fs::read(&b).unwrap(), damaged);
    leech.stop().await;

    // A file that was modified since is checked, and only the damaged
    // piece is fetched again.
    std::fs::write(&b, &damaged).unwrap();
    let mut leech = resume(&leech_session, &meta, &leech_dir, vec![seed_addr], Some(resume_data));
    complete(&mut leech).await;
    assert_eq!(std::fs::read(&b).unwrap(), data[FIRST_FILE..]);
    eventually("only one piece is uploaded again", || uploaded.borrow().uploaded == (TOTAL + PIECE_LENGTH) as u64).await;
    leech.stop().await;

    // Without resume data everything is checked in any case.
    let mut leech = start(&leech_session, &meta, &leech_dir, vec![seed_addr]);
    complete(&mut leech).await;
    assert_eq!(uploaded.borrow().uploaded, (TOTAL + PIECE_LENGTH) as u64);

    for dir in [seed_dir, leech_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// A peer that claims to have everything and unchokes, but never sends a
/// block.
async fn spawn_staller(info_hash: [u8; 20]) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut theirs = [0u8; HANDSHAKE_LEN];
                stream.read_exact(&mut theirs).await?;
                let ours = Handshake { reserved: [0; 8], info_hash, peer_id: *b"-XX0001-stallingpeer" };
                stream.write_all(&ours.to_bytes()).await?;
                let mut frame = Vec::new();
                // Ten pieces: all bits set, spare bits clear.
                Message::Bitfield(vec![0xff, 0xc0]).encode(&mut frame);
                Message::Unchoke.encode(&mut frame);
                stream.write_all(&frame).await?;
                while wire::read_message(&mut stream, 1 << 20).await.is_ok() {}
                std::io::Result::Ok(())
            });
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread")]
async fn finishes_despite_a_peer_that_never_delivers() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    assert_eq!(meta.pieces.len(), 10);
    let seeder = spawn_seeder(data.clone(), meta.info_hash, Arc::new(AtomicBool::new(false))).await;
    let staller = spawn_staller(meta.info_hash).await;

    // Blocks requested from the stalling peer would otherwise wait for the
    // snub timeout, which is longer than this test allows.
    let dir = temp_dir("finishes_despite_a_peer_that_never_delivers");
    let session = local_session().await;
    let mut torrent = start(&session, &meta, &dir, vec![staller, seeder]);
    complete(&mut torrent).await;
    assert_eq!(std::fs::read(dir.join("pack/b.bin")).unwrap(), data[FIRST_FILE..]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_only_the_selected_files() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let seed_dir = temp_dir("downloads_only_the_selected_files-seed");
    let leech_dir = temp_dir("downloads_only_the_selected_files-leech");
    std::fs::create_dir_all(seed_dir.join("pack")).unwrap();
    std::fs::write(seed_dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(seed_dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();
    let seed_session = local_session().await;
    let mut seed = start(&seed_session, &meta, &seed_dir, Vec::new());
    complete(&mut seed).await;
    let seed_addr: SocketAddr = ([127, 0, 0, 1], seed_session.port()).into();

    // Without the third file (`b.bin`) only the pieces of `a.bin` are
    // fetched: four pieces, the last of them shared with `b.bin`.
    let leech_session = local_session().await;
    let options = {
        let mut it = Options::new(leech_dir.clone());
        it.peers = vec![seed_addr];
        it.resume = None;
        it.file_priorities = vec![(2, Priority::Skip)];
        it
    };
    let mut leech = leech_session.add(meta.clone(), options).unwrap();
    complete(&mut leech).await;
    let progress = leech.progress().borrow().clone();
    assert_eq!((progress.pieces_done, progress.pieces_total), (4, 10));
    assert_eq!((progress.bytes_wanted, progress.bytes_left), (4 * PIECE_LENGTH as u64, 0));
    assert_eq!(progress.bytes_done, 4 * PIECE_LENGTH as u64);
    assert_eq!(std::fs::read(leech_dir.join("pack/a.bin")).unwrap(), data[..FIRST_FILE]);
    // The file left out is not in its place: it is kept out of sight,
    // with the end of the piece it shares and nothing else.
    assert!(!leech_dir.join("pack/b.bin").exists());
    let kept = std::fs::read(leech_dir.join("pack/.athelion-skipped/b.bin")).unwrap();
    let shared = 4 * PIECE_LENGTH - FIRST_FILE;
    assert_eq!(kept.len(), TOTAL - FIRST_FILE);
    assert_eq!(kept[..shared], data[FIRST_FILE..4 * PIECE_LENGTH]);
    assert!(kept[shared..].iter().all(|byte| *byte == 0));
    // The seed counts a block once it is sent, which may be a moment
    // after the downloader has checked the piece.
    let uploaded = seed.progress();
    eventually("the seed accounts for its upload", || uploaded.borrow().uploaded >= 4 * PIECE_LENGTH as u64).await;
    assert_eq!(uploaded.borrow().uploaded, 4 * PIECE_LENGTH as u64);

    // Selecting everything resumes the download from the remembered seed.
    leech.set_file_priorities(&[]);
    let mut watching = leech.progress();
    watching.wait_for(|p| p.state == State::Downloading).await.unwrap();
    complete(&mut leech).await;
    assert_eq!(leech.progress().borrow().pieces_done, 10);
    assert_eq!(std::fs::read(leech_dir.join("pack/b.bin")).unwrap(), data[FIRST_FILE..]);
    assert!(!leech_dir.join("pack/.athelion-skipped").exists(), "nothing is kept out of sight any more");

    for dir in [seed_dir, leech_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rate_limits_slow_transfers_down() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let seed_dir = temp_dir("rate_limits-seed");
    std::fs::create_dir_all(seed_dir.join("pack")).unwrap();
    std::fs::write(seed_dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(seed_dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();
    let seed_session = local_session().await;
    let mut seed = start(&seed_session, &meta, &seed_dir, Vec::new());
    complete(&mut seed).await;
    let seed_addr: SocketAddr = ([127, 0, 0, 1], seed_session.port()).into();

    // 300 kB at 100 kB/s, of which the first second's worth passes at once.
    let timed = async |session: &Session, name: &str| {
        let dir = temp_dir(name);
        let started = std::time::Instant::now();
        let mut leech = start(session, &meta, &dir, vec![seed_addr]);
        complete(&mut leech).await;
        std::fs::remove_dir_all(dir).unwrap();
        started.elapsed()
    };
    let unlimited = local_session().await;
    assert!(timed(&unlimited, "rate_limits-free").await < Duration::from_secs(1));

    seed_session.set_rate_limits(0, 100_000);
    assert_eq!(seed_session.rate_limits(), (0, 100_000));
    let elapsed = timed(&unlimited, "rate_limits-up").await;
    assert!(elapsed > Duration::from_millis(1500) && elapsed < Duration::from_secs(8), "upload limit: {elapsed:?}");

    // The same for the limit each peer has for itself, and for the one a
    // group of torrents shares; both can be lifted while a torrent runs.
    seed_session.set_rate_limits(0, 0);
    seed_session.set_peer_rate_limits(0, 100_000);
    assert_eq!(seed_session.peer_rate_limits(), (0, 100_000));
    let elapsed = timed(&unlimited, "rate_limits-peer").await;
    assert!(elapsed > Duration::from_millis(1500) && elapsed < Duration::from_secs(8), "limit per peer: {elapsed:?}");
    seed_session.set_peer_rate_limits(0, 0);
    assert!(timed(&unlimited, "rate_limits-peer-lifted").await < Duration::from_secs(1));

    let group = athelion_core::session::RateGroup::new(100_000, 0);
    let dir = temp_dir("rate_limits-group");
    let started = std::time::Instant::now();
    let options = {
        let mut it = Options::new(dir.clone());
        it.peers = vec![seed_addr];
        it.group = Some(group.clone());
        it
    };
    let mut leech = unlimited.add(meta.clone(), options).unwrap();
    complete(&mut leech).await;
    let elapsed = started.elapsed();
    assert!(elapsed > Duration::from_millis(1500) && elapsed < Duration::from_secs(8), "limit of a group: {elapsed:?}");
    leech.stop().await;
    std::fs::remove_dir_all(&dir).unwrap();
    group.set_limits(20_000, 0);
    assert_eq!(group.limits(), (20_000, 0));
    let started = std::time::Instant::now();
    let options = {
        let mut it = Options::new(dir.clone());
        it.peers = vec![seed_addr];
        it.group = Some(group);
        it
    };
    let mut leech = unlimited.add(meta.clone(), options).unwrap();
    let mut watching = leech.progress();
    watching.wait_for(|p| p.pieces_done >= 1).await.unwrap();
    leech.set_rate_group(None);
    complete(&mut leech).await;
    assert!(started.elapsed() < Duration::from_secs(6), "out of its group a torrent is not held back: {:?}", started.elapsed());
    leech.stop().await;
    std::fs::remove_dir_all(&dir).unwrap();

    seed_session.set_rate_limits(0, 0);
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it.limit_down = 100_000;
        it
    };
    let limited = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
    let elapsed = timed(&limited, "rate_limits-down").await;
    assert!(elapsed > Duration::from_millis(1500) && elapsed < Duration::from_secs(8), "download limit: {elapsed:?}");

    std::fs::remove_dir_all(seed_dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn fetches_high_priority_files_first() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let seed_dir = temp_dir("fetches_high_priority_files_first-seed");
    let leech_dir = temp_dir("fetches_high_priority_files_first-leech");
    std::fs::create_dir_all(seed_dir.join("pack")).unwrap();
    std::fs::write(seed_dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(seed_dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();
    let seed_session = local_session().await;
    let mut seed = start(&seed_session, &meta, &seed_dir, Vec::new());
    complete(&mut seed).await;
    // Slow enough to look at the download while it is under way.
    seed_session.set_rate_limits(0, 60_000);
    let seed_addr: SocketAddr = ([127, 0, 0, 1], seed_session.port()).into();

    // `b.bin` is the third file and occupies pieces 3 to 9; pieces 0 to 2
    // belong to `a.bin` alone and must come last.
    let leech_session = local_session().await;
    let options = {
        let mut it = Options::new(leech_dir.clone());
        it.peers = vec![seed_addr];
        it.file_priorities = vec![(2, Priority::High)];
        it
    };
    let mut leech = leech_session.add(meta.clone(), options).unwrap();
    let mut watching = leech.progress();
    watching.wait_for(|p| p.pieces_done >= 2).await.unwrap();
    let have = athelion_core::resume::pieces(&leech.resume_data().unwrap(), 10).unwrap();
    assert!(have.count_ones() <= 7, "the download was too fast to observe");
    assert!(have.ones().all(|piece| piece >= 3), "low-priority pieces came early: {:?}", have.ones().collect::<Vec<_>>());

    seed_session.set_rate_limits(0, 0);
    complete(&mut leech).await;
    assert_eq!(std::fs::read(leech_dir.join("pack/a.bin")).unwrap(), data[..FIRST_FILE]);
    for dir in [seed_dir, leech_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// The first and the last piece of every file come before the rest when
/// asked for, and a low-priority file after the others.
#[tokio::test(flavor = "multi_thread")]
async fn fetches_the_edges_of_files_first_and_low_priority_files_last() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let seed_dir = temp_dir("fetches_the_edges_of_files_first-seed");
    let leech_dir = temp_dir("fetches_the_edges_of_files_first-leech");
    std::fs::create_dir_all(seed_dir.join("pack")).unwrap();
    std::fs::write(seed_dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(seed_dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();
    let seed_session = local_session().await;
    let mut seed = start(&seed_session, &meta, &seed_dir, Vec::new());
    complete(&mut seed).await;
    seed_session.set_rate_limits(0, 60_000);
    let seed_addr: SocketAddr = ([127, 0, 0, 1], seed_session.port()).into();

    let piece_length = u64::from(meta.piece_length);
    let stored = meta.files.iter().filter(|file| !file.padding && file.length > 0);
    let mut edges: Vec<u32> =
        stored.flat_map(|file| [file.offset / piece_length, (file.offset + file.length - 1) / piece_length]).map(|piece| piece as u32).collect();
    edges.sort_unstable();
    edges.dedup();
    assert_eq!(edges, [0, 3, 9]);

    // `b.bin`, the third file, is to come last: pieces 4 to 8 are its own
    // and no edge of anything. In order, because otherwise the pieces a
    // choking peer allows are taken as they come, ahead of everything.
    let leech_session = local_session().await;
    let options = {
        let mut it = Options::new(leech_dir.clone());
        it.peers = vec![seed_addr];
        it.file_priorities = vec![(2, Priority::Low)];
        it.edges_first = true;
        it.sequential = true;
        it
    };
    let mut leech = leech_session.add(meta.clone(), options).unwrap();
    let mut watching = leech.progress();
    watching.wait_for(|p| p.pieces_done >= 2).await.unwrap();
    let have = athelion_core::resume::pieces(&leech.resume_data().unwrap(), 10).unwrap();
    assert!(have.count_ones() as usize <= edges.len(), "the download was too fast to observe");
    assert!(have.ones().all(|piece| edges.contains(&piece)), "other pieces came before the edges: {:?}", have.ones().collect::<Vec<_>>());
    let after_edges = edges.len() as u32 + 1;
    watching.wait_for(|p| p.pieces_done >= after_edges).await.unwrap();
    let have = athelion_core::resume::pieces(&leech.resume_data().unwrap(), 10).unwrap();
    assert!(have.count_ones() <= 8, "the download was too fast to observe");
    let early: Vec<u32> = have.ones().filter(|piece| !edges.contains(piece)).collect();
    assert!(early.iter().all(|piece| *piece < 3), "pieces of the low-priority file came early: {early:?}");
    assert!(edges.iter().all(|piece| have.get(*piece)), "an edge was left for later: {:?}", have.ones().collect::<Vec<_>>());

    // Turned off while running, and all of it arrives.
    leech.set_edges_first(false);
    seed_session.set_rate_limits(0, 0);
    complete(&mut leech).await;
    assert_eq!(std::fs::read(leech_dir.join("pack/b.bin")).unwrap(), data[FIRST_FILE..]);
    for dir in [seed_dir, leech_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_in_order_within_its_own_limit() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let seed_dir = temp_dir("downloads_in_order_within_its_own_limit-seed");
    let leech_dir = temp_dir("downloads_in_order_within_its_own_limit-leech");
    std::fs::create_dir_all(seed_dir.join("pack")).unwrap();
    std::fs::write(seed_dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(seed_dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();
    let seed_session = local_session().await;
    let mut seed = start(&seed_session, &meta, &seed_dir, Vec::new());
    complete(&mut seed).await;
    let seed_addr: SocketAddr = ([127, 0, 0, 1], seed_session.port()).into();

    // The session is unlimited; only the torrent's own limit slows it down.
    let leech_session = local_session().await;
    let options = {
        let mut it = Options::new(leech_dir.clone());
        it.peers = vec![seed_addr];
        it.sequential = true;
        it.limit_down = 60_000;
        it
    };
    let mut leech = leech_session.add(meta.clone(), options).unwrap();
    let mut watching = leech.progress();
    watching.wait_for(|p| p.pieces_done >= 3).await.unwrap();
    let have = athelion_core::resume::pieces(&leech.resume_data().unwrap(), 10).unwrap();
    let done = have.count_ones();
    assert!(done <= 8, "the torrent's own limit did not slow the download");
    assert!(have.ones().eq(0..done), "pieces came out of order: {:?}", have.ones().collect::<Vec<_>>());
    // What is on its way is known too, and is none of what is there.
    // Between two pieces there may be a moment with none.
    let mut fetching = leech.fetching().await;
    for _ in 0..50 {
        if !fetching.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        fetching = leech.fetching().await;
    }
    assert!(!fetching.is_empty() && fetching.iter().all(|index| *index < 10 && *index >= done.saturating_sub(1)), "{fetching:?} with {done} done");

    leech.set_rate_limits(0, 0);
    complete(&mut leech).await;
    assert_eq!(std::fs::read(leech_dir.join("pack/b.bin")).unwrap(), data[FIRST_FILE..]);
    for dir in [seed_dir, leech_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn bans_the_peer_that_sends_corrupt_data_and_no_other() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let never = || Arc::new(AtomicBool::new(false));
    // The bad peer has an address of its own, as bans are per address.
    let bad = spawn_seeder_at("127.0.0.2:0", data.clone(), meta.info_hash, never(), true).await;
    let good = spawn_seeder(data.clone(), meta.info_hash, never()).await;

    // Alone, the bad peer is banned after its second corrupt piece.
    let session = local_session().await;
    let dir = temp_dir("bans-alone");
    let torrent = start(&session, &meta, &dir, vec![bad]);
    let banned = || session.bans().into_iter().map(|ban| ban.address).collect::<Vec<_>>();
    eventually("the bad peer is banned", || banned() == [bad.ip()]).await;
    assert!(session.bans()[0].remaining.is_some_and(|left| left > Duration::from_secs(3000)));
    assert!(torrent.peers().await.is_empty(), "the banned peer was disconnected");
    assert_eq!(torrent.progress().borrow().pieces_done, 0);
    drop(torrent);

    // Together with a good peer, pieces are mixed from both. The download
    // completes, and the good peer is never blamed for the other's blocks.
    let session = local_session().await;
    let other = temp_dir("bans-mixed");
    let mut torrent = start(&session, &meta, &other, vec![bad, good]);
    complete(&mut torrent).await;
    assert_eq!(std::fs::read(other.join("pack/b.bin")).unwrap(), data[FIRST_FILE..]);
    assert!(!banned().contains(&good.ip()), "{:?}", banned());

    for dir in [dir, other] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// A peer that takes TCP connections only to close them, as a client set
/// to uTP alone may, is reached over uTP all the same, whether or not
/// encryption is insisted on.
#[tokio::test(flavor = "multi_thread")]
async fn reaches_over_utp_a_peer_that_closes_tcp_connections() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let seed_dir = temp_dir("utp-alone-seed");
    let open = || {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    let (seed_session, seed) = seeding_session(&seed_dir, &data, &meta, open()).await;
    let seed_udp: SocketAddr = ([127, 0, 0, 1], seed_session.port()).into();

    // What the downloader is told is the peer: TCP is taken and closed,
    // and datagrams are passed on to the seed and back.
    let (closing, front) = loop {
        let closing = TcpListener::bind("127.0.0.3:0").await.unwrap();
        if let Ok(front) = tokio::net::UdpSocket::bind(closing.local_addr().unwrap()).await {
            break (closing, front);
        }
    };
    let peer = closing.local_addr().unwrap();
    let taken = Arc::new(AtomicU32::new(0));
    let counted = taken.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = closing.accept().await {
            counted.fetch_add(1, Ordering::Relaxed);
            drop(stream);
        }
    });
    tokio::spawn(async move {
        let mut buf = vec![0u8; 2048];
        let mut downloader = None;
        while let Ok((n, from)) = front.recv_from(&mut buf).await {
            let to = if from == seed_udp {
                downloader
            } else {
                downloader = Some(from);
                Some(seed_udp)
            };
            if let Some(to) = to {
                let _ = front.send_to(&buf[..n], to).await;
            }
        }
    });

    let mut dirs = vec![seed_dir];
    for encryption in [Encryption::Prefer, Encryption::Require, Encryption::Allow, Encryption::Handshake] {
        let before = taken.load(Ordering::Relaxed);
        let session = Session::bind("127.0.0.1:0".parse().unwrap(), {
            let mut it = open();
            it.encryption = encryption;
            it
        })
        .await
        .unwrap();
        let dir = temp_dir(&format!("utp-alone-leech-{encryption:?}"));
        let mut leech = start(&session, &meta, &dir, vec![peer]);
        tokio::time::timeout(Duration::from_secs(20), complete(&mut leech)).await.unwrap_or_else(|_| panic!("no download with {encryption:?}"));
        assert_eq!(std::fs::read(dir.join("pack/b.bin")).unwrap(), data[FIRST_FILE..]);
        assert!(taken.load(Ordering::Relaxed) > before, "TCP was tried first");
        dirs.push(dir);
    }
    drop(seed);
    for dir in dirs {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_over_utp_and_falls_back_to_tcp() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let seed_dir = temp_dir("utp-seed");
    std::fs::create_dir_all(seed_dir.join("pack")).unwrap();
    std::fs::write(seed_dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(seed_dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();
    let session_with = async |utp| {
        let settings = {
            let mut it = Settings::default();
            it.policy = Policy::default().with_private_addresses(true);
            it.utp = utp;
            it
        };
        Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap()
    };
    let mut dirs = vec![seed_dir.clone()];
    // The seed either answers uTP or does not speak it at all; the other
    // side tries it first in both cases.
    for (seed_mode, over_utp) in [(UtpMode::Fallback, true), (UtpMode::Off, false)] {
        let seed_session = session_with(seed_mode).await;
        let mut seed = start(&seed_session, &meta, &seed_dir, Vec::new());
        complete(&mut seed).await;
        seed_session.set_rate_limits(0, 60_000);
        let seed_addr: SocketAddr = ([127, 0, 0, 1], seed_session.port()).into();

        let leech_session = session_with(UtpMode::First).await;
        let leech_dir = temp_dir(if over_utp { "utp-leech" } else { "utp-fallback" });
        let mut leech = start(&leech_session, &meta, &leech_dir, vec![seed_addr]);
        let mut watching = leech.progress();
        watching.wait_for(|p| p.pieces_done >= 1).await.unwrap();
        let (ours, theirs) = (leech.peers().await, seed.peers().await);
        assert!(ours.len() == 1 && ours[0].utp == over_utp && ours[0].encrypted && ours[0].outgoing, "{ours:?}");
        assert!(theirs.len() == 1 && theirs[0].utp == over_utp && theirs[0].encrypted && !theirs[0].outgoing, "{theirs:?}");
        seed_session.set_rate_limits(0, 0);
        complete(&mut leech).await;
        assert_eq!(std::fs::read(leech_dir.join("pack/a.bin")).unwrap(), data[..FIRST_FILE]);
        assert_eq!(std::fs::read(leech_dir.join("pack/b.bin")).unwrap(), data[FIRST_FILE..]);
        dirs.push(leech_dir);
    }
    for dir in dirs {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn encrypts_connections_and_can_insist_on_it() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let seed_dir = temp_dir("encrypts-seed");
    std::fs::create_dir_all(seed_dir.join("pack")).unwrap();
    std::fs::write(seed_dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(seed_dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();
    let session_with = async |encryption| {
        let settings = {
            let mut it = Settings::default();
            it.policy = Policy::default().with_private_addresses(true);
            it.encryption = encryption;
            it
        };
        Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap()
    };
    let seed_session = session_with(Encryption::Require).await;
    let mut seed = start(&seed_session, &meta, &seed_dir, Vec::new());
    complete(&mut seed).await;
    // Slow, so that the connection can be looked at while it is in use.
    seed_session.set_rate_limits(0, 60_000);
    let seed_addr: SocketAddr = ([127, 0, 0, 1], seed_session.port()).into();

    // A plain connection is closed without an answer.
    let mut plain = TcpStream::connect(seed_addr).await.unwrap();
    let hello = Handshake { reserved: [0; 8], info_hash: meta.info_hash, peer_id: *b"-XX0000-plainpeer000" };
    plain.write_all(&hello.to_bytes()).await.unwrap();
    let mut answer = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(5), plain.read_to_end(&mut answer)).await;
    assert!(matches!(closed, Ok(Ok(0)) | Ok(Err(_))), "{closed:?}");

    // The mode can change while the session runs: allowed for a moment, a
    // plain connection is answered; required again, it is not.
    let greets = async || {
        let mut plain = TcpStream::connect(seed_addr).await.unwrap();
        plain.write_all(&hello.to_bytes()).await.unwrap();
        let mut answer = [0u8; 68];
        matches!(tokio::time::timeout(Duration::from_secs(5), plain.read_exact(&mut answer)).await, Ok(Ok(_)))
    };
    seed_session.set_encryption(Encryption::Allow);
    assert!(greets().await, "a plain connection is taken once that is allowed");
    seed_session.set_encryption(Encryption::Require);
    assert!(!greets().await, "and refused again once it is not");
    // The peer of that moment is gone before the rest looks at who is connected.
    for _ in 0..100 {
        if seed.peers().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // A session that does not start encrypted connections gets nowhere.
    let allow_session = session_with(Encryption::Allow).await;
    let allow_dir = temp_dir("encrypts-allow");
    let refused = start(&allow_session, &meta, &allow_dir, vec![seed_addr]);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(refused.progress().borrow().pieces_done, 0);
    assert!(seed.peers().await.is_empty());
    drop(refused);

    // By default the connection is encrypted, as seen from both ends.
    let leech_session = local_session().await;
    let leech_dir = temp_dir("encrypts-leech");
    let mut leech = start(&leech_session, &meta, &leech_dir, vec![seed_addr]);
    let mut watching = leech.progress();
    watching.wait_for(|p| p.pieces_done >= 1).await.unwrap();
    let (ours, theirs) = (leech.peers().await, seed.peers().await);
    assert!(ours.len() == 1 && ours[0].encrypted && ours[0].outgoing, "{ours:?}");
    assert!(theirs.len() == 1 && theirs[0].encrypted && !theirs[0].outgoing, "{theirs:?}");
    seed_session.set_rate_limits(0, 0);
    complete(&mut leech).await;
    assert_eq!(std::fs::read(leech_dir.join("pack/a.bin")).unwrap(), data[..FIRST_FILE]);

    for dir in [seed_dir, allow_dir, leech_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// The fast extension (BEP 6), against a hand-written peer in both roles.
#[tokio::test(flavor = "multi_thread")]
async fn speaks_the_fast_extension() {
    const FAST: [u8; 8] = [0, 0, 0, 0, 0, 0, 0, 0x04];
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let info_hash = meta.info_hash;

    // A seeder that has everything, rejects the first requests, later
    // chokes and rejects what is open, and then serves the rest.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seeder_addr = listener.local_addr().unwrap();
    let source = data.clone();
    let seeder = tokio::spawn(async move {
        // The first attempt is encrypted; it is refused and repeated in the clear.
        let mut stream = loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = [0u8; HANDSHAKE_LEN];
            if stream.read_exact(&mut bytes).await.is_ok()
                && let Ok(theirs) = Handshake::from_bytes(&bytes)
            {
                assert!(theirs.supports_fast());
                break stream;
            }
        };
        let ours = Handshake { reserved: FAST, info_hash, peer_id: *b"-XX0000-fastseeder00" };
        stream.write_all(&ours.to_bytes()).await.unwrap();
        // One of the three must come first; the downloader has nothing.
        assert_eq!(wire::read_message(&mut stream, 1 << 17).await.unwrap(), Message::HaveNone);
        wire::write_message(&mut stream, &Message::HaveAll).await.unwrap();
        wire::write_message(&mut stream, &Message::Unchoke).await.unwrap();
        let (mut rejected, mut served, mut choked) = (0, 0, false);
        loop {
            let Ok(message) = wire::read_message(&mut stream, 1 << 17).await else {
                return (rejected, served); // the downloader is done with us
            };
            let Message::Request(block) = message else { continue };
            if rejected < 3 {
                rejected += 1;
                wire::write_message(&mut stream, &Message::Reject(block)).await.unwrap();
                continue;
            }
            if served == 6 && !choked {
                choked = true;
                wire::write_message(&mut stream, &Message::Choke).await.unwrap();
                wire::write_message(&mut stream, &Message::Reject(block)).await.unwrap();
                rejected += 1;
                // Everything asked for before the choke arrived is rejected too.
                while let Ok(message) = tokio::time::timeout(Duration::from_millis(300), wire::read_message(&mut stream, 1 << 17)).await {
                    if let Message::Request(block) = message.unwrap() {
                        wire::write_message(&mut stream, &Message::Reject(block)).await.unwrap();
                        rejected += 1;
                    }
                }
                wire::write_message(&mut stream, &Message::Unchoke).await.unwrap();
                continue;
            }
            let start = block.index as usize * PIECE_LENGTH + block.begin as usize;
            let chunk = source[start..start + block.length as usize].to_vec();
            wire::write_message(&mut stream, &Message::Piece { index: block.index, begin: block.begin, data: chunk }).await.unwrap();
            served += 1;
        }
    });
    let session = local_session().await;
    let dir = temp_dir("fast-leech");
    let mut leech = start(&session, &meta, &dir, vec![seeder_addr]);
    tokio::time::timeout(Duration::from_secs(8), complete(&mut leech)).await.expect("rejections must not stall the download");
    assert_eq!(std::fs::read(dir.join("pack/a.bin")).unwrap(), data[..FIRST_FILE]);
    assert_eq!(std::fs::read(dir.join("pack/b.bin")).unwrap(), data[FIRST_FILE..]);

    // Now as a leecher of that session, which has every piece.
    let seed_addr: SocketAddr = ([127, 0, 0, 1], session.port()).into();
    let mut stream = TcpStream::connect(seed_addr).await.unwrap();
    stream.write_all(&Handshake { reserved: FAST, info_hash, peer_id: *b"-XX0000-fastleech000" }.to_bytes()).await.unwrap();
    let mut theirs = [0u8; HANDSHAKE_LEN];
    stream.read_exact(&mut theirs).await.unwrap();
    assert_eq!(wire::read_message(&mut stream, 1 << 17).await.unwrap(), Message::HaveAll);
    // Ten pieces may be had while choked, which is all there are.
    for _ in 0..10 {
        assert!(matches!(wire::read_message(&mut stream, 1 << 17).await.unwrap(), Message::AllowedFast(_)));
    }
    wire::write_message(&mut stream, &Message::HaveNone).await.unwrap();
    // A request while choked that cannot be served is answered with a
    // rejection, not silence.
    let block = Block { index: 2, begin: 0, length: 16_384 };
    let beyond = Block { index: 2, begin: 0, length: 400_000 };
    wire::write_message(&mut stream, &Message::Request(beyond)).await.unwrap();
    assert_eq!(wire::read_message(&mut stream, 1 << 17).await.unwrap(), Message::Reject(beyond));
    wire::write_message(&mut stream, &Message::Interested).await.unwrap();
    assert_eq!(wire::read_message(&mut stream, 1 << 17).await.unwrap(), Message::Unchoke);
    wire::write_message(&mut stream, &Message::Request(block)).await.unwrap();
    let expected = data[2 * PIECE_LENGTH..2 * PIECE_LENGTH + 16_384].to_vec();
    assert_eq!(wire::read_message(&mut stream, 1 << 17).await.unwrap(), Message::Piece { index: 2, begin: 0, data: expected });
    drop(stream);

    drop(leech);
    let (rejected, served) = tokio::time::timeout(Duration::from_secs(5), seeder).await.unwrap().unwrap();
    assert!(rejected >= 4, "{rejected} rejections");
    assert!(served >= 19, "{served} blocks served"); // ten pieces, nineteen blocks
    std::fs::remove_dir_all(dir).unwrap();
}

/// Connects to a seeding session as a leecher and waits to be unchoked.
async fn leech_from(seed: SocketAddr, info_hash: [u8; 20], peer_id: &[u8; 20]) -> std::io::Result<TcpStream> {
    leech_with(seed, info_hash, peer_id, [0; 8]).await
}

/// As `leech_from`, with the reserved bytes of the handshake chosen.
async fn leech_with(seed: SocketAddr, info_hash: [u8; 20], peer_id: &[u8; 20], reserved: [u8; 8]) -> std::io::Result<TcpStream> {
    let mut stream = TcpStream::connect(seed).await?;
    stream.write_all(&Handshake { reserved, info_hash, peer_id: *peer_id }.to_bytes()).await?;
    let mut theirs = [0u8; HANDSHAKE_LEN];
    stream.read_exact(&mut theirs).await?;
    wire::write_message(&mut stream, &Message::Interested).await.map_err(std::io::Error::other)?;
    loop {
        match wire::read_message(&mut stream, 1 << 17).await {
            Ok(Message::Unchoke) => return Ok(stream),
            Ok(_) => {}
            Err(error) => return Err(std::io::Error::other(error)),
        }
    }
}

/// A session that seeds the test torrent from `dir`.
async fn seeding_session(dir: &Path, data: &[u8], meta: &Metainfo, settings: Settings) -> (Session, Torrent) {
    std::fs::create_dir_all(dir.join("pack")).unwrap();
    std::fs::write(dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();
    let session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
    let mut seed = start(&session, meta, dir, Vec::new());
    complete(&mut seed).await;
    (session, seed)
}

#[tokio::test(flavor = "multi_thread")]
async fn skips_blocks_a_peer_cancelled() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("skips_blocks_a_peer_cancelled");
    // One block a second leaves requests waiting in the queue.
    let block = 16 * 1024;
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it.limit_up = block as u64;
        it
    };
    let (session, _seed) = seeding_session(&dir, &data, &meta, settings).await;
    let seed: SocketAddr = ([127, 0, 0, 1], session.port()).into();

    let mut stream = leech_from(seed, meta.info_hash, b"-XX0002-cancellingpr").await.unwrap();
    let at = |index, begin| wire::Block { index, begin, length: block };
    let mut frame = Vec::new();
    for message in
        [Message::Request(at(0, 0)), Message::Request(at(0, block)), Message::Request(at(1, 0)), Message::Cancel(at(1, 0)), Message::Request(at(1, block))]
    {
        message.encode(&mut frame);
    }
    stream.write_all(&frame).await.unwrap();
    let mut received = Vec::new();
    while received.len() < 3 {
        if let Message::Piece { index, begin, .. } = wire::read_message(&mut stream, 1 << 17).await.unwrap() {
            received.push((index, begin));
        }
    }
    assert_eq!(received, [(0, 0), (0, block), (1, block)], "the cancelled block was not sent");

    std::fs::remove_dir_all(&dir).unwrap();
}

/// A session listening on `[::]` is reached over IPv4 and IPv6 alike.
#[tokio::test(flavor = "multi_thread")]
async fn listens_on_both_address_families() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("listens_on_both_address_families");
    std::fs::create_dir_all(dir.join("pack")).unwrap();
    std::fs::write(dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    let Ok(session) = Session::bind("[::]:0".parse().unwrap(), settings).await else {
        eprintln!("skipped: this host has no IPv6");
        std::fs::remove_dir_all(dir).unwrap();
        return;
    };
    let mut seed = start(&session, &meta, &dir, Vec::new());
    complete(&mut seed).await;

    let over_v4 = leech_from(([127, 0, 0, 1], session.port()).into(), meta.info_hash, b"-XX0005-overipv4peer").await.unwrap();
    let over_v6 = leech_from((std::net::Ipv6Addr::LOCALHOST, session.port()).into(), meta.info_hash, b"-XX0005-overipv6peer").await.unwrap();
    let peers = seed.peers().await;
    let mut addresses: Vec<String> = peers.iter().map(|peer| peer.addr.ip().to_string()).collect();
    addresses.sort();
    assert_eq!(addresses, ["127.0.0.1", "::1"], "an IPv4 peer is shown with its IPv4 address");

    // A peer can be disconnected on request; the other stays.
    let (mut over_v4, over_v6) = (over_v4, over_v6);
    seed.disconnect(peers.iter().find(|peer| peer.addr.is_ipv4()).unwrap().addr);
    let mut rest = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(5), over_v4.read_to_end(&mut rest)).await;
    assert!(matches!(closed, Ok(Ok(_)) | Ok(Err(_))), "the connection was closed: {closed:?}");
    let left = seed.peers().await;
    assert!(left.len() == 1 && left[0].addr.is_ipv6(), "{left:?}");
    // The one sent away is not taken back for a while, under any name.
    let back = leech_from(([127, 0, 0, 1], session.port()).into(), meta.info_hash, b"-XX0005-backsosoon00");
    let back = tokio::time::timeout(Duration::from_secs(5), back).await;
    assert!(matches!(back, Ok(Err(_))), "a peer that was sent away came back");
    assert_eq!(seed.peers().await.len(), 1);
    drop(over_v6);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A torrent that knows of nobody is told of a peer by hand, also one
/// that was sent away a moment ago.
#[tokio::test]
async fn calls_on_a_peer_named_by_hand() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let seed_addr = spawn_seeder(data.clone(), meta.info_hash, Arc::new(AtomicBool::new(false))).await;
    let session = local_session().await;
    let dir = temp_dir("calls_on_a_peer_named_by_hand");
    let mut leech = start(&session, &meta, &dir, Vec::new());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(leech.progress().borrow().pieces_done, 0);
    leech.disconnect(seed_addr);
    leech.add_peers(vec![seed_addr]);
    complete(&mut leech).await;
    std::fs::remove_dir_all(dir).unwrap();
}

/// One address of each kind, and no other: peers come in at both, and a
/// second address of the same kind as the first is refused.
#[tokio::test]
async fn listens_on_one_address_of_each_kind() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let private = || {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    let same_kind = {
        let mut it = private();
        it.also_listen = Some("127.0.0.2".parse().unwrap());
        it
    };
    let refused = Session::bind("127.0.0.1:0".parse().unwrap(), same_kind).await;
    assert!(refused.is_err_and(|error| error.kind() == std::io::ErrorKind::InvalidInput));

    let both = {
        let mut it = private();
        it.also_listen = Some(std::net::Ipv6Addr::LOCALHOST.into());
        it
    };
    let Ok(session) = Session::bind("127.0.0.1:0".parse().unwrap(), both).await else {
        eprintln!("skipped: this host has no IPv6");
        return;
    };
    let dir = temp_dir("listens_on_one_address_of_each_kind");
    std::fs::create_dir_all(dir.join("pack")).unwrap();
    std::fs::write(dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();
    let mut seed = start(&session, &meta, &dir, Vec::new());
    complete(&mut seed).await;
    let _over_v4 = leech_from(([127, 0, 0, 1], session.port()).into(), meta.info_hash, b"-XX0006-overipv4peer").await.unwrap();
    let _over_v6 = leech_from((std::net::Ipv6Addr::LOCALHOST, session.port()).into(), meta.info_hash, b"-XX0006-overipv6peer").await.unwrap();
    let mut addresses: Vec<String> = seed.peers().await.iter().map(|peer| peer.addr.ip().to_string()).collect();
    addresses.sort();
    assert_eq!(addresses, ["127.0.0.1", "::1"]);
    // Another address of the host is not listened on.
    let elsewhere = TcpStream::connect(("127.0.0.3", session.port())).await;
    assert!(elsewhere.is_err(), "only the two addresses named are listened on");
    std::fs::remove_dir_all(dir).unwrap();
}

/// Two sessions on one host find each other by multicast alone, although
/// the addresses involved are not public.
#[tokio::test(flavor = "multi_thread")]
async fn finds_peers_on_the_local_network() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let seed_dir = temp_dir("local-seed");
    let settings = || {
        let mut it = Settings::default();
        it.local_discovery = true;
        it
    };
    std::fs::create_dir_all(seed_dir.join("pack")).unwrap();
    std::fs::write(seed_dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(seed_dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();
    // Reachable on the address the announcements come from.
    let seed_session = Session::bind("0.0.0.0:0".parse().unwrap(), settings()).await.unwrap();
    if !seed_session.local_discovery() {
        eprintln!("skipped: this host has no network to send multicast on");
        std::fs::remove_dir_all(seed_dir).unwrap();
        return;
    }
    let mut seed = start(&seed_session, &meta, &seed_dir, Vec::new());
    complete(&mut seed).await;

    // The seed has announced itself already; it hears the newcomer and
    // connects to it.
    let leech_session = Session::bind("0.0.0.0:0".parse().unwrap(), settings()).await.unwrap();
    let leech_dir = temp_dir("local-leech");
    let mut leech = start(&leech_session, &meta, &leech_dir, Vec::new());
    tokio::time::timeout(Duration::from_secs(15), complete(&mut leech)).await.expect("the peers find each other");
    assert_eq!(std::fs::read(leech_dir.join("pack/b.bin")).unwrap(), data[FIRST_FILE..]);
    // Two seeds have no use for each other.
    for _ in 0..200 {
        if leech.peers().await.is_empty() && seed.peers().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(leech.peers().await.is_empty() && seed.peers().await.is_empty());

    // A magnet link finds its metadata the same way, with no peer,
    // tracker or DHT named.
    let hex: String = meta.info_hash.iter().map(|b| format!("{b:02x}")).collect();
    let link = athelion_core::magnet::Magnet::parse(&format!("magnet:?xt=urn:btih:{hex}")).unwrap();
    let link_session = Session::bind("0.0.0.0:0".parse().unwrap(), settings()).await.unwrap();
    let link_dir = temp_dir("local-link");
    let mut by_link = link_session.add_magnet(link, Options::new(link_dir.clone())).unwrap();
    tokio::time::timeout(Duration::from_secs(15), complete(&mut by_link)).await.expect("the link finds a peer on the local network");
    assert_eq!(std::fs::read(link_dir.join("pack/a.bin")).unwrap(), data[..FIRST_FILE]);
    drop(by_link);
    std::fs::remove_dir_all(link_dir).unwrap();

    // Without it nothing is found.
    let quiet_session = Session::bind("0.0.0.0:0".parse().unwrap(), Settings::default()).await.unwrap();
    let quiet_dir = temp_dir("local-quiet");
    let quiet = start(&quiet_session, &meta, &quiet_dir, Vec::new());
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(quiet.progress().borrow().pieces_done, 0);
    drop(quiet);
    for dir in [seed_dir, leech_dir, quiet_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// Requests still waiting when a peer is choked are void: they are not
/// served later, and with the fast extension each is rejected.
#[tokio::test(flavor = "multi_thread")]
async fn voids_requests_when_it_chokes_a_peer() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("voids_requests_when_it_chokes_a_peer");
    // One block a second leaves requests waiting in the queue.
    let block = 16 * 1024;
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it.limit_up = block as u64;
        it
    };
    let (session, _seed) = seeding_session(&dir, &data, &meta, settings).await;
    let seed: SocketAddr = ([127, 0, 0, 1], session.port()).into();
    let at = |index, begin| wire::Block { index, begin, length: block };
    let early = [at(0, 0), at(0, block), at(1, 0), at(1, block), at(2, 0)];
    let late = at(3, 0);

    for (fast, peer_id) in [(false, b"-XX0004-chokedplain0"), (true, b"-XX0004-chokedfast00")] {
        let reserved = if fast { [0, 0, 0, 0, 0, 0, 0, 0x04] } else { [0; 8] };
        let mut stream = leech_with(seed, meta.info_hash, peer_id, reserved).await.unwrap();
        // Losing interest gets the peer choked while its requests wait.
        let mut frame = Vec::new();
        early.iter().for_each(|block| Message::Request(*block).encode(&mut frame));
        Message::NotInterested.encode(&mut frame);
        stream.write_all(&frame).await.unwrap();
        let (mut served, mut rejected, mut choked) = (Vec::new(), Vec::new(), false);
        let mut asked_again = false;
        loop {
            match wire::read_message(&mut stream, 1 << 17).await.unwrap() {
                Message::Choke => {
                    choked = true;
                    wire::write_message(&mut stream, &Message::Interested).await.unwrap();
                }
                Message::Unchoke if choked && !asked_again => {
                    asked_again = true;
                    wire::write_message(&mut stream, &Message::Request(late)).await.unwrap();
                }
                Message::Piece { index, begin, .. } if (index, begin) == (late.index, late.begin) => break,
                Message::Piece { index, begin, .. } => served.push(at(index, begin)),
                Message::Reject(block) => rejected.push(block),
                _ => {}
            }
        }
        assert!(choked, "a peer that is not interested is choked");
        // At most the block being sent and the one taken up next got out.
        assert!(served.len() <= 2 && served.iter().all(|block| early.contains(block)), "fast={fast}: served {served:?}");
        if fast {
            let mut answered = [served.clone(), rejected.clone()].concat();
            answered.sort_by_key(|block| (block.index, block.begin));
            assert_eq!(answered, early, "every request is answered once: served {served:?}, rejected {rejected:?}");
        } else {
            assert!(rejected.is_empty(), "rejections are for peers that understand them");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A torrent that has everything calls on the peers it hears of, and
/// serves the one that wants it; one that has everything too is let go.
#[tokio::test(flavor = "multi_thread")]
async fn a_seed_calls_on_peers_that_may_want_it() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("a_seed_calls_on_peers_that_may_want_it");
    let info_hash = meta.info_hash;

    // A peer that has nothing and waits to be called.
    let wanting = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wanting_at = wanting.local_addr().unwrap();
    let (got, mut received) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
    tokio::spawn(async move {
        let (mut stream, _) = wanting.accept().await.unwrap();
        let mut theirs = [0u8; HANDSHAKE_LEN];
        stream.read_exact(&mut theirs).await.unwrap();
        stream.write_all(&Handshake { reserved: [0; 8], info_hash, peer_id: *b"-XX0004-wantsitall00" }.to_bytes()).await.unwrap();
        wire::write_message(&mut stream, &Message::Interested).await.unwrap();
        loop {
            match wire::read_message(&mut stream, 1 << 17).await.unwrap() {
                Message::Unchoke => {
                    let first = Message::Request(Block { index: 0, begin: 0, length: 16 * 1024 });
                    wire::write_message(&mut stream, &first).await.unwrap();
                }
                Message::Piece { data, .. } => {
                    got.send(data.to_vec()).await.unwrap();
                    // Stays connected, as a peer that goes on downloading.
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    return;
                }
                _ => {}
            }
        }
    });
    // A peer that has everything, and counts how often it is called.
    let full = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let full_at = full.local_addr().unwrap();
    let calls = Arc::new(AtomicU32::new(0));
    let counted = calls.clone();
    let pieces = meta.pieces.len();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = full.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            let mut theirs = [0u8; HANDSHAKE_LEN];
            if stream.read_exact(&mut theirs).await.is_err() {
                continue;
            }
            let _ = stream.write_all(&Handshake { reserved: [0; 8], info_hash, peer_id: *b"-XX0004-hasitall0000" }.to_bytes()).await;
            let mut bits = vec![0xffu8; pieces.div_ceil(8)];
            if !pieces.is_multiple_of(8) {
                *bits.last_mut().unwrap() = 0xff << (8 - pieces % 8);
            }
            let _ = wire::write_message(&mut stream, &Message::Bitfield(bits)).await;
            // Until the other side hangs up.
            while wire::read_message(&mut stream, 1 << 17).await.is_ok() {}
        }
    });

    std::fs::create_dir_all(dir.join("pack")).unwrap();
    std::fs::write(dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();
    // The stand-ins speak in the clear, so it is not to try otherwise first.
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it.encryption = Encryption::Allow;
        it.utp = UtpMode::Off;
        it
    };
    let session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
    let mut seed = start(&session, &meta, &dir, vec![full_at, wanting_at]);
    complete(&mut seed).await;
    let block = tokio::time::timeout(Duration::from_secs(10), received.recv()).await.expect("the peer that wants it is served").unwrap();
    assert_eq!(block, data[..16 * 1024]);
    eventually("the peer that has everything was called on", || calls.load(Ordering::SeqCst) == 1).await;
    eventually("and let go", || seed.progress().borrow().peers == 1).await;
    // It is not called on over and over; the other stays.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(seed.progress().borrow().peers, 1);
    drop(seed);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The seeds and leechers a tracker counts in its answer to an announce
/// are shown where it answers no scrape.
#[tokio::test(flavor = "multi_thread")]
async fn shows_the_swarm_size_an_announce_reports() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tracker = format!("http://{}/announce", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                match stream.read_u8().await {
                    Ok(byte) => request.push(byte),
                    Err(_) => break,
                }
            }
            let answer: &[u8] = match request.starts_with(b"GET /announce?") {
                true => b"HTTP/1.1 200 OK\r\nContent-Length: 56\r\nConnection: close\r\n\r\nd8:completei9e10:incompletei4e8:intervali1800e5:peers0:e",
                false => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            };
            let _ = stream.write_all(answer).await;
        }
    });
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, Some(&tracker))).unwrap();
    let dir = temp_dir("shows_the_swarm_size_an_announce_reports");
    let session = local_session().await;
    let torrent = start(&session, &meta, &dir, Vec::new());
    let mut listed = torrent.trackers().await;
    for _ in 0..500 {
        if listed.first().is_some_and(|first| first.seeders.is_some()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        listed = torrent.trackers().await;
    }
    assert_eq!((listed[0].state, listed[0].seeders, listed[0].leechers, listed[0].completed), (TrackerState::Working, Some(9), Some(4), None), "{listed:?}");
    // The scrape that was refused does not take them away again.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let listed = torrent.trackers().await;
    assert_eq!((listed[0].seeders, listed[0].leechers), (Some(9), Some(4)), "{listed:?}");
    drop(torrent);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A choking round among more peers than there are upload slots: those
/// that took the most keep their slots, one of the rest is let in on
/// trial, and the others wait.
#[tokio::test(flavor = "multi_thread")]
async fn keeps_its_upload_slots_for_the_peers_that_use_them() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("keeps_its_upload_slots_for_the_peers_that_use_them");
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    let (session, _seed) = seeding_session(&dir, &data, &meta, settings).await;
    let seed: SocketAddr = ([127, 0, 0, 1], session.port()).into();

    // Six interested peers, each from an address of its own. The first
    // three keep asking for blocks; the others ask for nothing.
    let mut peers = Vec::new();
    for number in 0..6u8 {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(([127, 0, 3, 10 + number], 0).into()).unwrap();
        let mut stream = socket.connect(seed).await.unwrap();
        let mut peer_id = *b"-XX0004-chokinground";
        peer_id[19] = b'0' + number;
        stream.write_all(&Handshake { reserved: [0; 8], info_hash: meta.info_hash, peer_id }.to_bytes()).await.unwrap();
        let mut theirs = [0u8; HANDSHAKE_LEN];
        stream.read_exact(&mut theirs).await.unwrap();
        wire::write_message(&mut stream, &Message::Interested).await.unwrap();
        // Whether it is unchoked, and how often it was choked.
        let state = Arc::new((AtomicBool::new(false), std::sync::atomic::AtomicUsize::new(0)));
        let seen = state.clone();
        let busy = number < 3;
        tokio::spawn(async move {
            let ask = Message::Request(wire::Block { index: 0, begin: 0, length: 16 * 1024 });
            while let Ok(message) = wire::read_message(&mut stream, 1 << 17).await {
                match message {
                    Message::Unchoke => seen.0.store(true, Ordering::SeqCst),
                    Message::Choke => {
                        seen.0.store(false, Ordering::SeqCst);
                        seen.1.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                    Message::Piece { .. } => tokio::time::sleep(Duration::from_millis(20)).await,
                    _ => continue,
                }
                if busy && wire::write_message(&mut stream, &ask).await.is_err() {
                    break;
                }
            }
        });
        // One after the other, so that the first are the ones let in.
        if number < 4 {
            eventually("a free slot is given at once", || state.0.load(Ordering::SeqCst)).await;
        }
        peers.push(state);
    }
    let unchoked =
        |peers: &[Arc<(AtomicBool, std::sync::atomic::AtomicUsize)>]| -> Vec<bool> { peers.iter().map(|peer| peer.0.load(Ordering::SeqCst)).collect() };
    // Three slots and one on trial are taken; the last two wait.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(unchoked(&peers), [true, true, true, true, false, false]);

    // Through two rounds, ten seconds apart: the three that download are
    // never choked, and exactly one of the others is unchoked at a time.
    let watched = tokio::time::Instant::now();
    while watched.elapsed() < Duration::from_secs(21) {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let now = unchoked(&peers);
        assert!(now[..3].iter().all(|unchoked| *unchoked), "{now:?}");
        // A choke and the unchoke of the next arrive apart: none or one.
        assert!(now[3..].iter().filter(|unchoked| **unchoked).count() <= 1, "{now:?}");
    }
    let now = unchoked(&peers);
    assert_eq!(now.iter().filter(|unchoked| **unchoked).count(), 4, "{now:?}");
    assert!(peers[..3].iter().all(|peer| peer.1.load(Ordering::SeqCst) == 0), "a peer that downloads keeps its slot");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn limits_connections_across_the_session() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("limits_connections_across_the_session");
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it.max_connections = 1;
        it
    };
    let (session, _seed) = seeding_session(&dir, &data, &meta, settings).await;
    let seed: SocketAddr = ([127, 0, 0, 1], session.port()).into();

    let first = leech_from(seed, meta.info_hash, b"-XX0003-firstleecher").await.unwrap();
    assert!(leech_from(seed, meta.info_hash, b"-XX0003-secondleeche").await.is_err(), "beyond the limit");
    // The slot is free again once the first connection has ended.
    drop(first);
    let mut admitted = false;
    for _ in 0..200 {
        admitted = leech_from(seed, meta.info_hash, b"-XX0003-secondleeche").await.is_ok();
        if admitted {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(admitted, "a connection is accepted after the first one ended");

    std::fs::remove_dir_all(&dir).unwrap();
}

/// When every connection of the session is taken, a torrent that holds
/// more than its share gives some up for one that has none.
#[tokio::test(flavor = "multi_thread")]
async fn shares_connections_between_torrents() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("shares_connections-first");
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it.max_connections = 4;
        it
    };
    let (session, first) = seeding_session(&dir, &data, &meta, settings).await;
    let seed: SocketAddr = ([127, 0, 0, 1], session.port()).into();

    // Four peers of the first torrent take every connection there is.
    let mut leechers = Vec::new();
    for n in 0..4u8 {
        let mut stream = TcpStream::connect(seed).await.unwrap();
        let mut peer_id = *b"-XX0005-sharing00000";
        peer_id[19] = b'0' + n;
        stream.write_all(&Handshake { reserved: [0; 8], info_hash: meta.info_hash, peer_id }.to_bytes()).await.unwrap();
        let mut theirs = [0u8; HANDSHAKE_LEN];
        stream.read_exact(&mut theirs).await.unwrap();
        leechers.push(stream);
    }
    for _ in 0..300 {
        if first.peers().await.len() == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(first.peers().await.len(), 4);

    // A second torrent, whose only seed is in another session.
    let other: Vec<u8> = data.iter().map(|byte| byte ^ 0x5a).collect();
    let other_meta = Metainfo::from_bytes(&build_torrent(&other, None)).unwrap();
    assert_ne!(other_meta.info_hash, meta.info_hash);
    let other_dir = temp_dir("shares_connections-other-seed");
    let open = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    let (other_session, _other_seed) = seeding_session(&other_dir, &other, &other_meta, open).await;
    let second_dir = temp_dir("shares_connections-second");
    let mut second = start(&session, &other_meta, &second_dir, vec![([127, 0, 0, 1], other_session.port()).into()]);
    // The first torrent's share is two of the four; it gives up the rest
    // at its next look, and the second finds a connection at its own.
    tokio::time::timeout(Duration::from_secs(40), complete(&mut second)).await.expect("the second torrent got a connection");
    assert_eq!(std::fs::read(second_dir.join("pack/b.bin")).unwrap(), other[FIRST_FILE..]);
    assert_eq!(first.peers().await.len(), 2, "the first torrent keeps its share");

    drop(leechers);
    for dir in [dir, other_dir, second_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A torrent that is only connected to, as when seeding, gets its share
/// as well: a peer turned away for want of a free connection makes the
/// torrents that hold more than their part give some up.
#[tokio::test(flavor = "multi_thread")]
async fn makes_room_for_peers_of_a_torrent_that_only_seeds() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("makes_room-first");
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it.max_connections = 4;
        it
    };
    let (session, first) = seeding_session(&dir, &data, &meta, settings).await;
    let seed: SocketAddr = ([127, 0, 0, 1], session.port()).into();
    // A second torrent seeded by the same session.
    let other: Vec<u8> = data.iter().map(|byte| byte ^ 0x5a).collect();
    let other_meta = Metainfo::from_bytes(&build_torrent(&other, None)).unwrap();
    let other_dir = temp_dir("makes_room-second");
    std::fs::create_dir_all(other_dir.join("pack")).unwrap();
    std::fs::write(other_dir.join("pack/a.bin"), &other[..FIRST_FILE]).unwrap();
    std::fs::write(other_dir.join("pack/b.bin"), &other[FIRST_FILE..]).unwrap();
    let mut second = start(&session, &other_meta, &other_dir, Vec::new());
    complete(&mut second).await;

    // Four peers of the first torrent take every connection there is.
    let greet = async |info_hash: [u8; 20], n: u8| -> std::io::Result<TcpStream> {
        let mut stream = TcpStream::connect(seed).await?;
        let mut peer_id = *b"-XX0006-making-room0";
        peer_id[19] = b'0' + n;
        stream.write_all(&Handshake { reserved: [0; 8], info_hash, peer_id }.to_bytes()).await?;
        let mut theirs = [0u8; HANDSHAKE_LEN];
        tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut theirs)).await??;
        Ok(stream)
    };
    let mut leechers = Vec::new();
    for n in 0..4u8 {
        leechers.push(greet(meta.info_hash, n).await.unwrap());
    }
    for _ in 0..300 {
        if first.peers().await.len() == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(first.peers().await.len(), 4);

    // A peer of the second is turned away at first, and let in once the
    // first torrent has given up what is beyond its two of the four.
    assert!(greet(other_meta.info_hash, 9).await.is_err(), "every connection is taken");
    let began = std::time::Instant::now();
    let admitted = loop {
        match greet(other_meta.info_hash, 9).await {
            Ok(stream) => break stream,
            Err(_) if began.elapsed() < Duration::from_secs(40) => tokio::time::sleep(Duration::from_millis(500)).await,
            Err(error) => panic!("the peer of the seeding torrent was never let in: {error}"),
        }
    };
    for _ in 0..300 {
        if second.peers().await.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(second.peers().await.len(), 1);
    assert!(first.peers().await.len() <= 2, "the first torrent keeps no more than its share");

    drop((leechers, admitted));
    for dir in [dir, other_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn bans_and_readmits_an_address_on_request() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("bans_and_readmits_an_address_on_request");
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    let (session, _seed) = seeding_session(&dir, &data, &meta, settings).await;
    let seed: SocketAddr = ([127, 0, 0, 1], session.port()).into();

    let mut connected = leech_from(seed, meta.info_hash, b"-XX0004-unwelcomepee").await.unwrap();
    assert!(session.ban(seed.ip()));
    assert_eq!(session.bans().len(), 1);
    assert_eq!(session.bans()[0].remaining, None, "a ban on request has no end");
    // The open connection is closed and new ones are refused.
    let closed = tokio::time::timeout(Duration::from_secs(10), async { while wire::read_message(&mut connected, 1 << 17).await.is_ok() {} });
    closed.await.expect("the banned peer is disconnected");
    assert!(leech_from(seed, meta.info_hash, b"-XX0004-unwelcomepee").await.is_err());

    assert!(session.unban(seed.ip()));
    assert!(!session.unban(seed.ip()), "nothing left to lift");
    assert!(session.bans().is_empty());
    let mut connected = leech_from(seed, meta.info_hash, b"-XX0004-unwelcomepee").await.unwrap();

    // A range does the same for every address in it.
    let range: athelion_core::session::Network = "127.0.0.0/8".parse().unwrap();
    assert!(session.ban_range(range) && session.ban_range(range), "banning twice is harmless");
    assert_eq!(session.banned_ranges(), [range]);
    let closed = tokio::time::timeout(Duration::from_secs(10), async { while wire::read_message(&mut connected, 1 << 17).await.is_ok() {} });
    closed.await.expect("the peer in the banned range is disconnected");
    assert!(leech_from(seed, meta.info_hash, b"-XX0004-unwelcomepee").await.is_err());
    assert!(session.unban_range(range) && !session.unban_range(range));
    assert!(leech_from(seed, meta.info_hash, b"-XX0004-unwelcomepee").await.is_ok());

    std::fs::remove_dir_all(&dir).unwrap();
}

/// A minimal HTTP server for web seeds: serves the test torrent's files
/// below `/pack/`, honouring range requests, and records what was asked.
/// With `damage`, every byte served is wrong.
async fn spawn_web_seed(data: Arc<Vec<u8>>, damage: bool) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (data, log) = (data.clone(), log.clone());
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut byte = [0u8; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    if stream.read_exact(&mut byte).await.is_err() {
                        return;
                    }
                    request.push(byte[0]);
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
                let range = request.lines().find_map(|line| line.to_ascii_lowercase().strip_prefix("range: bytes=").map(str::to_owned));
                let file = match path.as_str() {
                    "/pack/a.bin" => Some(&data[..FIRST_FILE]),
                    "/pack/b.bin" => Some(&data[FIRST_FILE..]),
                    _ => None,
                };
                log.lock().unwrap().push(format!("{path} {}", range.clone().unwrap_or_default()));
                let (Some(file), Some(range)) = (file, range) else {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
                    return;
                };
                let (from, to) = range.trim().split_once('-').unwrap();
                let (from, to): (usize, usize) = (from.parse().unwrap(), to.parse().unwrap());
                let mut body = file[from..=to].to_vec();
                if damage {
                    body.iter_mut().for_each(|byte| *byte = !*byte);
                }
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\ncontent-length: {}\r\ncontent-range: bytes {from}-{to}/{}\r\nconnection: close\r\n\r\n",
                    body.len(),
                    file.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            });
        }
    });
    (base, asked)
}

/// The test torrent with web seeds in its `url-list`.
fn with_web_seeds(data: &[u8], urls: &[&str]) -> Vec<u8> {
    let mut torrent = build_torrent(data, None);
    torrent.pop();
    let list: String = urls.iter().map(|url| format!("{}:{url}", url.len())).collect();
    torrent.extend(format!("8:url-listl{list}ee").bytes());
    torrent
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_from_a_web_seed_and_drops_one_that_lies() {
    let data = payload();
    let (good, asked_good) = spawn_web_seed(data.clone(), false).await;
    let (bad, asked_bad) = spawn_web_seed(data.clone(), true).await;

    // A seed that serves wrong data is used once and then left alone; the
    // torrent completes from the other, without any peer.
    let meta = Metainfo::from_bytes(&with_web_seeds(&data, &[&bad, &good, "ftp://192.0.2.1/x", "http://user@192.0.2.1/"])).unwrap();
    assert_eq!(meta.web_seeds, [bad.clone(), good.clone()], "only plain HTTP addresses are kept");
    let dir = temp_dir("downloads_from_a_web_seed_and_drops_one_that_lies");
    let session = local_session().await;
    let mut torrent = start(&session, &meta, &dir, Vec::new());
    complete(&mut torrent).await;
    assert_eq!(std::fs::read(dir.join("pack/a.bin")).unwrap(), data[..FIRST_FILE]);
    assert_eq!(std::fs::read(dir.join("pack/b.bin")).unwrap(), data[FIRST_FILE..]);
    assert_eq!(torrent.progress().borrow().downloaded as usize, TOTAL + PIECE_LENGTH, "one piece came from the lying seed");
    // What became of each is on record.
    use athelion_core::torrent::WebSeedState;
    // The last piece is put on record a moment after the torrent is complete.
    let mut seeds = torrent.web_seeds().await;
    for _ in 0..500 {
        if seeds[1].pieces as usize == TOTAL.div_ceil(PIECE_LENGTH) && seeds[1].state == WebSeedState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        seeds = torrent.web_seeds().await;
    }
    assert_eq!(seeds.iter().map(|seed| seed.url.as_str()).collect::<Vec<_>>(), [bad.as_str(), good.as_str()]);
    assert_eq!((seeds[0].state, seeds[0].pieces), (WebSeedState::Dropped, 0));
    assert_eq!(seeds[1].error, None, "nothing failed with the sound one");
    assert_eq!((seeds[1].state, seeds[1].pieces as usize), (WebSeedState::Idle, TOTAL.div_ceil(PIECE_LENGTH)), "{seeds:?}");
    // What came from each is counted, also from the one whose piece was wrong.
    assert!(seeds[1].bytes >= TOTAL as u64 && seeds[0].bytes > 0, "{seeds:?}");

    let (log_good, log_bad) = (asked_good, asked_bad);
    let asked_bad = log_bad.lock().unwrap().clone();
    assert_eq!(asked_bad.len(), 1, "{asked_bad:?}");
    let asked_good = log_good.lock().unwrap().clone();
    assert!(asked_good.iter().all(|request| request.starts_with("/pack/a.bin ") || request.starts_with("/pack/b.bin ")), "{asked_good:?}");
    assert!(asked_good.contains(&format!("/pack/a.bin 0-{}", PIECE_LENGTH - 1)), "{asked_good:?}");
    // The empty file is never asked for, and the piece across the two
    // files is put together from both.
    let boundary = FIRST_FILE - FIRST_FILE % PIECE_LENGTH;
    assert!(asked_good.contains(&format!("/pack/a.bin {boundary}-{}", FIRST_FILE - 1)), "{asked_good:?}");
    assert!(asked_good.contains(&format!("/pack/b.bin 0-{}", PIECE_LENGTH - FIRST_FILE % PIECE_LENGTH - 1)), "{asked_good:?}");

    // The default policy keeps web seeds away from this host's own network.
    let guarded = Session::bind("127.0.0.1:0".parse().unwrap(), Settings::default()).await.unwrap();
    let guarded_dir = temp_dir("downloads_from_a_web_seed-guarded");
    let _blocked = start(&guarded, &meta, &guarded_dir, Vec::new());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(log_good.lock().unwrap().len(), asked_good.len(), "a loopback web seed was contacted");
    assert_eq!(log_bad.lock().unwrap().len(), asked_bad.len(), "a loopback web seed was contacted");

    for dir in [dir, guarded_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A session that asks for a port mapping tells the tracker the public
/// port the router gave it, not its own.
#[tokio::test(flavor = "multi_thread")]
async fn announces_the_port_a_router_maps() {
    use athelion_core::session::PortMapping;
    const PUBLIC: u16 = 40123;

    // A router that maps whatever it is asked for to one public port.
    let router = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let gateway = router.local_addr().unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let noted = asked.clone();
    let routing = tokio::spawn(async move {
        let mut request = [0u8; 64];
        loop {
            let (n, from) = router.recv_from(&mut request).await.unwrap();
            assert_eq!(n, 12, "a mapping request");
            if request[8..12] == [0; 4] {
                continue; // the mapping is withdrawn when the session ends
            }
            noted.lock().unwrap().push((request[1], u16::from_be_bytes([request[4], request[5]])));
            let mut answer = [0u8; 16];
            answer[1] = 128 + request[1];
            answer[8..10].copy_from_slice(&request[4..6]);
            answer[10..12].copy_from_slice(&PUBLIC.to_be_bytes());
            answer[12..16].copy_from_slice(&3600u32.to_be_bytes());
            router.send_to(&answer, from).await.unwrap();
        }
    });

    // A tracker that notes the port it is told and knows no peers.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/announce", listener.local_addr().unwrap());
    let ports = Arc::new(Mutex::new(Vec::new()));
    let seen = ports.clone();
    let tracking = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            // A request given up half-way, as at a stop, is not answered.
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                match stream.read_u8().await {
                    Ok(byte) => request.push(byte),
                    Err(_) => break,
                }
            }
            if !request.ends_with(b"\r\n\r\n") {
                continue;
            }
            let request = String::from_utf8(request).unwrap();
            if let Some((_, rest)) = request.split_once("&port=") {
                seen.lock().unwrap().push(rest.split([' ', '&']).next().unwrap().parse::<u16>().unwrap());
            }
            let body = b"d8:intervali1800e5:peers0:e";
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
        }
    });

    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it.port_mapping = Some({
            let mut it = PortMapping::default();
            it.gateway = Some(gateway);
            it
        });
        it
    };
    let session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
    for _ in 0..500 {
        if session.mapped_port().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(session.mapped_port(), Some(PUBLIC));
    // Asked for both protocols (2 is TCP, 1 is UDP), for the port listened on.
    assert_eq!(*asked.lock().unwrap(), vec![(2, session.port()), (1, session.port())]);

    let meta = Metainfo::from_bytes(&build_torrent(&payload(), Some(&url))).unwrap();
    let dir = temp_dir("announces_the_port_a_router_maps");
    let torrent = start(&session, &meta, &dir, Vec::new());
    for _ in 0..500 {
        if !ports.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(ports.lock().unwrap().first(), Some(&PUBLIC));

    // Without a mapping the session has no public port to report.
    assert_eq!(local_session().await.mapped_port(), None);

    drop(torrent);
    routing.abort();
    tracking.abort();
    std::fs::remove_dir_all(dir).ok();
}

/// Connects to a downloader as a seed would, and serves it. With `listen`
/// the peer first says, in an extension handshake, which port it can be
/// reached at.
async fn dial_as_seed(leech: SocketAddr, data: Arc<Vec<u8>>, info_hash: [u8; 20], peer_id: [u8; 20], listen: Option<u16>) -> Result<(), wire::Error> {
    let mut stream = TcpStream::connect(leech).await?;
    let reserved = if listen.is_some() { [0, 0, 0, 0, 0, 0x10, 0, 0] } else { [0; 8] };
    stream.write_all(&Handshake { reserved, info_hash, peer_id }.to_bytes()).await?;
    let mut bytes = [0u8; HANDSHAKE_LEN];
    stream.read_exact(&mut bytes).await?;
    if let Some(port) = listen {
        let payload = format!("d1:pi{port}ee").into_bytes();
        wire::write_message(&mut stream, &Message::Extended { id: 0, payload }).await?;
    }
    wire::write_message(&mut stream, &Message::Bitfield(vec![0xff, 0xc0])).await?;
    wire::write_message(&mut stream, &Message::Unchoke).await?;
    loop {
        if let Message::Request(block) = wire::read_message(&mut stream, 1 << 17).await? {
            let start = block.index as usize * PIECE_LENGTH + block.begin as usize;
            let data = data[start..start + block.length as usize].to_vec();
            wire::write_message(&mut stream, &Message::Piece { index: block.index, begin: block.begin, data }).await?;
        }
    }
}

/// A seed that connected to us while we wanted nothing more is let go, but
/// the address it said it listens on is kept: when more files are selected
/// later, the download continues from it.
#[tokio::test(flavor = "multi_thread")]
async fn remembers_where_a_seed_that_connected_to_us_listens() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("remembers_where_a_seed_that_connected_to_us_listens");
    let reachable = spawn_seeder(data.clone(), meta.info_hash, Arc::new(AtomicBool::new(false))).await;

    // The selected files come from a peer that cannot be called back.
    let session = local_session().await;
    let leech_addr: SocketAddr = ([127, 0, 0, 1], session.port()).into();
    let options = {
        let mut it = Options::new(dir.clone());
        it.file_priorities = vec![(2, Priority::Skip)];
        it
    };
    let mut leech = session.add(meta.clone(), options).unwrap();
    // Connections are taken once the files on disk have been looked at.
    leech.progress().wait_for(|progress| progress.state == State::Downloading).await.unwrap();
    tokio::spawn(dial_as_seed(leech_addr, data.clone(), meta.info_hash, *b"-XX0000-dialer000001", None));
    complete(&mut leech).await;
    assert_eq!(leech.progress().borrow().pieces_done, 4);

    // Another seed connects and names its port; with nothing to exchange it is let go.
    let visit = tokio::spawn(dial_as_seed(leech_addr, data.clone(), meta.info_hash, *b"-XX0000-dialer000002", Some(reachable.port())));
    let ended = tokio::time::timeout(Duration::from_secs(10), visit).await.expect("the seed was not let go").unwrap();
    assert!(ended.is_err());
    assert!(leech.peers().await.is_empty());

    // Wanting the rest, the downloader calls that seed back.
    leech.set_file_priorities(&[]);
    leech.progress().wait_for(|progress| progress.state == State::Downloading).await.unwrap();
    complete(&mut leech).await;
    assert_eq!(leech.progress().borrow().pieces_done, 10);
    assert_eq!(std::fs::read(dir.join("pack/b.bin")).unwrap(), data[FIRST_FILE..]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Connects as a peer that speaks the extension protocol and says what
/// `extensions`, the bencoded handshake, says.
async fn dial_with_extensions(to: SocketAddr, info_hash: [u8; 20], peer_id: [u8; 20], extensions: String) -> TcpStream {
    let mut stream = TcpStream::connect(to).await.unwrap();
    let reserved = [0, 0, 0, 0, 0, 0x10, 0, 0];
    stream.write_all(&Handshake { reserved, info_hash, peer_id }.to_bytes()).await.unwrap();
    let mut bytes = [0u8; HANDSHAKE_LEN];
    stream.read_exact(&mut bytes).await.unwrap();
    wire::write_message(&mut stream, &Message::Extended { id: 0, payload: extensions.into_bytes() }).await.unwrap();
    stream
}

/// The next extension message sent to us under `id`.
async fn next_extended(stream: &mut TcpStream, id: u8) -> Vec<u8> {
    let reading = async {
        loop {
            match wire::read_message(stream, 1 << 17).await.unwrap() {
                Message::Extended { id: under, payload } if under == id => return payload,
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), reading).await.expect("no such extension message arrived")
}

/// A hole punching message (BEP 55) about an IPv4 address on this host.
fn holepunch(kind: u8, port: u16, code: u32) -> Vec<u8> {
    [&[kind, 0, 127, 0, 0, 1][..], &port.to_be_bytes(), &code.to_be_bytes()].concat()
}

/// Two peers that cannot reach each other ask one both are connected to;
/// it tells each of them to connect to the other.
#[tokio::test(flavor = "multi_thread")]
async fn arranges_a_rendezvous_between_two_of_its_peers() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("arranges_a_rendezvous");
    let session = local_session().await;
    let torrent = start(&session, &meta, &dir, Vec::new());
    let mut watching = torrent.progress();
    watching.wait_for(|p| p.state == State::Downloading).await.unwrap();
    let addr: SocketAddr = ([127, 0, 0, 1], session.port()).into();

    // Each says where it listens and under which id it takes the messages.
    let mut first = dial_with_extensions(addr, meta.info_hash, *b"-XX0000-first0000000", "d1:md12:ut_holepunchi7ee1:pi40001ee".into()).await;
    let mut second = dial_with_extensions(addr, meta.info_hash, *b"-XX0000-second000000", "d1:md12:ut_holepunchi9ee1:pi40002ee".into()).await;
    let mut deaf = dial_with_extensions(addr, meta.info_hash, *b"-XX0000-deaf00000000", "d1:mde1:pi40003ee".into()).await;
    watching.wait_for(|p| p.peers == 3).await.unwrap();
    // The handshakes above are read in the order they arrive on each connection.
    tokio::time::sleep(Duration::from_millis(300)).await;

    // We said in our handshake that we take the messages under the id 3.
    let ask = |port| Message::Extended { id: 3, payload: holepunch(0, port, 0) };
    wire::write_message(&mut first, &ask(40002)).await.unwrap();
    assert_eq!(next_extended(&mut first, 7).await, holepunch(1, 40002, 0), "the one that asked is told to connect");
    assert_eq!(next_extended(&mut second, 9).await, holepunch(1, 40001, 0), "and so is the other");

    // With itself, with a stranger, and with a peer that does not take part.
    for (port, code) in [(40001, 4), (40009, 2), (40003, 3)] {
        wire::write_message(&mut first, &ask(port)).await.unwrap();
        assert_eq!(next_extended(&mut first, 7).await, holepunch(2, port, code));
    }
    // A peer that never said it takes such messages gets no answer.
    wire::write_message(&mut deaf, &ask(40001)).await.unwrap();
    wire::write_message(&mut first, &ask(40009)).await.unwrap();
    assert_eq!(next_extended(&mut first, 7).await, holepunch(2, 40009, 2));
    let quiet = tokio::time::timeout(Duration::from_millis(300), next_extended(&mut deaf, 3)).await;
    assert!(quiet.is_err(), "{quiet:?}");

    drop(torrent);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A peer named by another cannot be reached. The one that named it is
/// asked to bring us together, and when it says so we connect over uTP.
/// When another peer asked for us, we open the way for it, and connect
/// ourselves if it does not come.
#[tokio::test(flavor = "multi_thread")]
async fn asks_for_a_rendezvous_with_a_peer_it_cannot_reach() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("asks_for_a_rendezvous");
    let session = local_session().await;
    let torrent = start(&session, &meta, &dir, Vec::new());
    let mut watching = torrent.progress();
    watching.wait_for(|p| p.state == State::Downloading).await.unwrap();
    let addr: SocketAddr = ([127, 0, 0, 1], session.port()).into();

    // The unreachable peer: nothing listens on its TCP port, and what
    // arrives on its UDP port is turned away.
    let hidden = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let hidden_port = hidden.local_addr().unwrap().port();
    let requests = async |refuse: bool| {
        let mut packet = [0u8; 64];
        let (n, from) = tokio::time::timeout(Duration::from_secs(25), hidden.recv_from(&mut packet)).await.expect("no packet").unwrap();
        if refuse {
            // A reset on the connection the request names.
            let mut reset = [0u8; 20];
            (reset[0], reset[2], reset[3]) = (0x31, packet[2], packet[3]);
            hidden.send_to(&reset, from).await.unwrap();
        }
        (n, packet[0], [packet[2], packet[3]])
    };

    let mut relay = dial_with_extensions(addr, meta.info_hash, *b"-XX0000-relay0000000", "d1:md12:ut_holepunchi7ee1:pi40001ee".into()).await;
    watching.wait_for(|p| p.peers == 1).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Peer exchange: one peer, said to be reachable through a rendezvous.
    let mut named = b"d5:added6:".to_vec();
    named.extend([127, 0, 0, 1]);
    named.extend(hidden_port.to_be_bytes());
    named.extend(b"7:added.f1:\x08e");
    wire::write_message(&mut relay, &Message::Extended { id: 2, payload: named }).await.unwrap();

    // TCP is refused, then uTP is: a connection request, 20 bytes long.
    let (len, kind, direct) = requests(true).await;
    assert_eq!((len, kind), (20, 0x41));
    assert_eq!(next_extended(&mut relay, 7).await, holepunch(0, hidden_port, 0), "the relay is asked");

    // The relay agrees, and the connection is tried again, over uTP alone.
    wire::write_message(&mut relay, &Message::Extended { id: 3, payload: holepunch(1, hidden_port, 0) }).await.unwrap();
    let (len, kind, punched) = requests(true).await;
    assert_eq!((len, kind), (20, 0x41));
    assert_ne!(direct, punched, "a new connection, not the old request again");
    // It fails again, and that is the end of it: the relay is not asked twice.
    let again = tokio::time::timeout(Duration::from_millis(500), next_extended(&mut relay, 7)).await;
    assert!(again.is_err(), "{again:?}");

    // Told to connect without having asked, we first send only what
    // opens the way through a router: acknowledgements on no connection.
    wire::write_message(&mut relay, &Message::Extended { id: 3, payload: holepunch(1, hidden_port, 0) }).await.unwrap();
    let told = std::time::Instant::now();
    for _ in 0..3 {
        let (len, kind, _) = requests(false).await;
        assert_eq!((len, kind), (20, 0x21));
    }
    // The peer that asked has its time to connect. It does not come, so
    // the connection is tried from this side, over uTP alone.
    let (len, kind, returned) = requests(true).await;
    assert_eq!((len, kind), (20, 0x41));
    assert!(told.elapsed() >= Duration::from_secs(7), "after {:?}", told.elapsed());
    assert_ne!(returned, punched);

    drop(torrent);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A limit on connections that is lowered while more are open closes
/// those beyond it, and raising it lets peers in again.
#[tokio::test(flavor = "multi_thread")]
async fn closes_connections_beyond_a_lowered_limit() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("closes_connections");
    let session = local_session().await;
    let torrent = start(&session, &meta, &dir, Vec::new());
    let mut watching = torrent.progress();
    watching.wait_for(|p| p.state == State::Downloading).await.unwrap();
    let addr: SocketAddr = ([127, 0, 0, 1], session.port()).into();
    let mut peers = Vec::new();
    for n in 0..5u8 {
        let mut id = *b"-XX0000-peer00000000";
        id[19] = b'0' + n;
        peers.push(dial_with_extensions(addr, meta.info_hash, id, "d1:mdee".into()).await);
    }
    watching.wait_for(|p| p.peers == 5).await.unwrap();

    session.set_max_connections(2);
    tokio::time::timeout(Duration::from_secs(25), watching.wait_for(|p| p.peers == 2)).await.expect("three are closed").unwrap();
    // No more than those: the two stay, and a sixth is not let in.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(torrent.progress().borrow().peers, 2);
    let mut closed = 0;
    for peer in &mut peers {
        let mut rest = Vec::new();
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(300), peer.read_to_end(&mut rest)).await {
            closed += 1;
        }
    }
    assert_eq!(closed, 3, "closed for the peers too");

    session.set_max_connections(4);
    peers.push(dial_with_extensions(addr, meta.info_hash, *b"-XX0000-peer0000000X", "d1:mdee".into()).await);
    tokio::time::timeout(Duration::from_secs(10), watching.wait_for(|p| p.peers == 3)).await.expect("room again").unwrap();

    drop(torrent);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A peer passes on this host's own address, as others see it, for that
/// of a peer. Told by the relay that the address is ours, we do not ask
/// for a rendezvous with it again.
#[tokio::test(flavor = "multi_thread")]
async fn asks_for_no_rendezvous_with_itself_twice() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("no_rendezvous_with_itself");
    let session = local_session().await;
    let torrent = start(&session, &meta, &dir, Vec::new());
    let mut watching = torrent.progress();
    watching.wait_for(|p| p.state == State::Downloading).await.unwrap();
    let addr: SocketAddr = ([127, 0, 0, 1], session.port()).into();

    // What stands for our address from outside: nothing listens on its
    // TCP port, and what arrives on its UDP port is turned away.
    let outside = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = outside.local_addr().unwrap().port();
    let refuse = async || {
        let mut packet = [0u8; 64];
        let (_, from) = outside.recv_from(&mut packet).await.unwrap();
        let mut reset = [0u8; 20];
        (reset[0], reset[2], reset[3]) = (0x31, packet[2], packet[3]);
        outside.send_to(&reset, from).await.unwrap();
    };
    let mut relay = dial_with_extensions(addr, meta.info_hash, *b"-XX0000-relay0000000", "d1:md12:ut_holepunchi7ee1:pi40001ee".into()).await;
    watching.wait_for(|p| p.peers == 1).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let named = |_: bool| {
        let mut message = b"d5:added6:".to_vec();
        message.extend([127, 0, 0, 1]);
        message.extend(port.to_be_bytes());
        message.extend(b"7:added.f1:\x08e");
        Message::Extended { id: 2, payload: message }
    };
    wire::write_message(&mut relay, &named(false)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), refuse()).await.expect("our address is tried");
    assert_eq!(next_extended(&mut relay, 7).await, holepunch(0, port, 0), "the relay is asked");
    // The relay knows us by that address: there is nobody to bring us together with.
    wire::write_message(&mut relay, &Message::Extended { id: 3, payload: holepunch(2, port, 4) }).await.unwrap();
    // Named by another peer, the address may be tried again, since anyone
    // may be there by now; but no peer is asked for a rendezvous with it.
    let mut second = dial_with_extensions(addr, meta.info_hash, *b"-XX0000-relay0000001", "d1:md12:ut_holepunchi7ee1:pi40002ee".into()).await;
    watching.wait_for(|p| p.peers == 2).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    wire::write_message(&mut second, &named(false)).await.unwrap();
    let tried = tokio::time::timeout(Duration::from_secs(12), refuse()).await.is_ok();
    let again = tokio::time::timeout(Duration::from_secs(2), next_extended(&mut second, 7)).await;
    assert!(again.is_err(), "tried again: {tried}; {again:?}");

    drop(torrent);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Two peers hear of each other at about the same time, and each tries
/// the other at once. The word to connect, which the other's request
/// brought about, finds our own attempt still under way: the way is
/// opened all the same, and when that attempt has failed the connection
/// is tried again from this side.
#[tokio::test(flavor = "multi_thread")]
async fn returns_a_rendezvous_that_came_while_it_was_trying() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("returns_a_rendezvous");
    let session = local_session().await;
    let torrent = start(&session, &meta, &dir, Vec::new());
    let mut watching = torrent.progress();
    watching.wait_for(|p| p.state == State::Downloading).await.unwrap();
    let addr: SocketAddr = ([127, 0, 0, 1], session.port()).into();

    // The other peer: nothing listens on its TCP port, and what arrives
    // on its UDP port gets no answer, as behind a router that lets
    // nothing in.
    let hidden = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let hidden_port = hidden.local_addr().unwrap().port();
    let packet = async || {
        let mut packet = [0u8; 64];
        let (n, _) = tokio::time::timeout(Duration::from_secs(25), hidden.recv_from(&mut packet)).await.expect("no packet").unwrap();
        assert_eq!(n, 20);
        (packet[0], [packet[2], packet[3]])
    };

    let mut relay = dial_with_extensions(addr, meta.info_hash, *b"-XX0000-relay0000000", "d1:md12:ut_holepunchi7ee1:pi40001ee".into()).await;
    watching.wait_for(|p| p.peers == 1).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut named = b"d5:added6:".to_vec();
    named.extend([127, 0, 0, 1]);
    named.extend(hidden_port.to_be_bytes());
    named.extend(b"7:added.f1:\x08e");
    wire::write_message(&mut relay, &Message::Extended { id: 2, payload: named }).await.unwrap();

    // Our own attempt has begun: a connection request.
    let (kind, direct) = packet().await;
    assert_eq!(kind, 0x41);
    // The other peer asked for us meanwhile, and the relay says so.
    wire::write_message(&mut relay, &Message::Extended { id: 3, payload: holepunch(1, hidden_port, 0) }).await.unwrap();
    let told = std::time::Instant::now();
    let (mut opened, mut returned) = (0, None);
    while returned.is_none() {
        match packet().await {
            (0x21, _) => opened += 1,
            (0x41, id) if id != direct => returned = Some(told.elapsed()),
            (0x41, _) => {} // our first request again
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(opened, 3, "the way was opened while our own attempt was under way");
    assert!(returned.unwrap() >= Duration::from_secs(7), "after {returned:?}");

    drop(torrent);
    std::fs::remove_dir_all(dir).unwrap();
}

const V2_PIECE: usize = 64 * 1024;
const V2_BLOCK: usize = 16 * 1024;

fn sha256_pair(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    Sha256::new().chain_update(left).chain_update(right).finalize().into()
}

/// Every layer of the tree BitTorrent v2 builds over a file, from the
/// hashes of its blocks up to the root. The tree is built whole here,
/// with zeros where the file has no blocks.
fn v2_layers(data: &[u8]) -> Vec<Vec<[u8; 32]>> {
    let mut layer: Vec<[u8; 32]> = data.chunks(V2_BLOCK).map(|block| Sha256::digest(block).into()).collect();
    layer.resize(layer.len().next_power_of_two(), [0; 32]);
    let mut layers = vec![layer];
    while layers.last().unwrap().len() > 1 {
        let above = layers.last().unwrap().chunks(2).map(|both| sha256_pair(&both[0], &both[1])).collect();
        layers.push(above);
    }
    layers
}

/// The files of the v2 torrent below: path within the torrent and content.
fn v2_files() -> Vec<(&'static str, Vec<u8>)> {
    let bytes = |len: usize, salt: u32| (0..len as u32).map(|i| (i.wrapping_mul(2_654_435_761).wrapping_add(salt) >> 13) as u8).collect();
    // Two pieces, the second short; no data; less than a piece, in three
    // blocks; less than a block.
    vec![("a.bin", bytes(100_000, 1)), ("empty", Vec::new()), ("sub/c.bin", bytes(40_000, 2)), ("tiny", bytes(61, 3))]
}

/// A BitTorrent v2 torrent (BEP 52) named `pack` of the files given, which
/// are in the order of their paths. `spoil` damages one piece hash.
fn build_v2_torrent(files: &[(&str, Vec<u8>)], spoil: bool) -> Vec<u8> {
    build_v2_torrent_of(files, V2_PIECE, spoil)
}

fn build_v2_torrent_of(files: &[(&str, Vec<u8>)], piece: usize, spoil: bool) -> Vec<u8> {
    let (tree, layers) = v2_parts(files, piece, spoil);
    let mut out = b"d4:infod9:file tree".to_vec();
    out.extend(tree);
    // A lone file is the torrent itself and gives it its name.
    let name = if let [(only, _)] = files { only } else { "pack" };
    out.extend(format!("12:meta versioni2e4:name{}:{name}12:piece lengthi{piece}ee12:piece layers", name.len()).bytes());
    out.extend(layers);
    out.push(b'e');
    out
}

/// A torrent of the same files with both kinds of hashes: read the older
/// way it has padding after every file that does not end a piece.
/// `tamper` makes the older file list tell of one byte more than the tree.
fn build_hybrid_torrent(files: &[(&str, Vec<u8>)], piece: usize, tamper: bool) -> Vec<u8> {
    let (tree, layers) = v2_parts(files, piece, false);
    let (mut list, mut data) = (b"l".to_vec(), Vec::new());
    for (at, (path, content)) in files.iter().enumerate() {
        let length = content.len() + usize::from(tamper && at == 0);
        list.extend(format!("d6:lengthi{length}e4:pathl").bytes());
        path.split('/').for_each(|part| list.extend(bstr(part.as_bytes())));
        list.extend(b"ee");
        data.extend(content);
        data.extend(std::iter::repeat_n(0u8, length - content.len()));
        let padding = (piece - data.len() % piece) % piece;
        if padding > 0 && at + 1 < files.len() {
            let name = padding.to_string();
            list.extend(format!("d4:attr1:p6:lengthi{padding}e4:pathl4:.pad{}:{name}ee", name.len()).bytes());
            data.extend(std::iter::repeat_n(0u8, padding));
        }
    }
    list.push(b'e');
    let hashes: Vec<u8> = data.chunks(piece).flat_map(Sha1::digest).collect();
    let mut out = b"d4:infod9:file tree".to_vec();
    out.extend(tree);
    out.extend(b"5:files");
    out.extend(list);
    out.extend(format!("12:meta versioni2e4:name4:pack12:piece lengthi{piece}e6:pieces").bytes());
    out.extend(bstr(&hashes));
    out.extend(b"e12:piece layers");
    out.extend(layers);
    out.push(b'e');
    out
}

/// The file tree of a BitTorrent v2 torrent and its dictionary of piece layers.
fn v2_parts(files: &[(&str, Vec<u8>)], piece: usize, spoil: bool) -> (Vec<u8>, Vec<u8>) {
    let leaf = |data: &[u8]| {
        let mut entry = format!("d0:d6:lengthi{}e", data.len()).into_bytes();
        if !data.is_empty() {
            entry.extend(b"11:pieces root");
            entry.extend(bstr(v2_layers(data).last().unwrap()[0].as_slice()));
        }
        entry.extend(b"ee");
        entry
    };
    // Paths go one directory deep at most, which is enough here.
    let mut tree = b"d".to_vec();
    let mut open: Option<&str> = None;
    for (path, data) in files {
        let (directory, name) = match path.split_once('/') {
            Some((directory, name)) => (Some(directory), name),
            None => (None, *path),
        };
        if open != directory {
            if open.is_some() {
                tree.push(b'e');
            }
            if let Some(directory) = directory {
                tree.extend(bstr(directory.as_bytes()));
                tree.push(b'd');
            }
            open = directory;
        }
        tree.extend(bstr(name.as_bytes()));
        tree.extend(leaf(data));
    }
    if open.is_some() {
        tree.push(b'e');
    }
    tree.push(b'e');

    // The hashes of the pieces of every file longer than one, under its root.
    let mut by_root: Vec<([u8; 32], Vec<u8>)> = Vec::new();
    for (_, data) in files.iter().filter(|(_, data)| data.len() > piece) {
        let layers = v2_layers(data);
        let height = (piece / V2_BLOCK).trailing_zeros() as usize;
        let mut hashes: Vec<u8> = layers[height].iter().take(data.len().div_ceil(piece)).flatten().copied().collect();
        if spoil {
            hashes[40] ^= 1;
        }
        by_root.push((layers.last().unwrap()[0], hashes));
    }
    by_root.sort();

    let mut layers = b"d".to_vec();
    for (root, hashes) in by_root {
        layers.extend(bstr(&root));
        layers.extend(bstr(&hashes));
    }
    layers.push(b'e');
    (tree, layers)
}

#[test]
fn reads_both_ways_a_torrent_with_both_kinds_of_hashes() {
    let files = v2_files();
    let bytes = build_hybrid_torrent(&files, V2_PIECE, false);
    let meta = Metainfo::from_bytes(&bytes).unwrap();
    // Read the older way, with the newer reading beside it.
    assert!(!meta.is_v2());
    assert_eq!(meta.info_hash, <[u8; 20]>::from(Sha1::digest(&meta.info)));
    let twin = meta.v2_reading().expect("both readings tell of the same files");
    assert!(twin.is_v2());
    assert_eq!(twin.info_hash[..], Sha256::digest(&meta.info)[..20]);
    assert_eq!(*twin, Metainfo::from_bytes_known_as(&bytes, &twin.info_hash).unwrap());
    assert_eq!((meta.pieces.len(), twin.pieces.len()), (4, 4));
    assert_eq!(
        meta.files.iter().map(|file| (file.length, file.padding)).collect::<Vec<_>>(),
        [(100_000, false), (31_072, true), (0, false), (40_000, false), (25_536, true), (61, false)]
    );
    // A piece is whole with its padding, of which nothing is asked of peers.
    let lengths = |meta: &Metainfo| (0..4).map(|index| (meta.piece_len(index), meta.data_len(index))).collect::<Vec<_>>();
    assert_eq!(lengths(&meta), [(65_536, 65_536), (65_536, 34_464), (65_536, 40_000), (61, 61)]);
    assert_eq!(lengths(twin), [(65_536, 65_536), (34_464, 34_464), (40_000, 40_000), (61, 61)]);

    // Readings that tell of different files do not go together: the
    // torrent is the older kind alone.
    let odd = Metainfo::from_bytes(&build_hybrid_torrent(&files, V2_PIECE, true)).unwrap();
    assert!(!odd.is_v2() && odd.v2_reading().is_none());
    assert_eq!(odd.files[0].length, 100_001);
}

/// A tracker that knows of one peer, under one info-hash only.
async fn spawn_tracker_of(known: [u8; 20], peer: SocketAddr, asked: Arc<Mutex<Vec<[u8; 20]>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/announce", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                match stream.read_u8().await {
                    Ok(byte) => request.push(byte),
                    Err(_) => break,
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            let Some(rest) = request.strip_prefix("GET /announce?info_hash=") else {
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                continue;
            };
            let encoded = rest.split([' ', '&']).next().unwrap().as_bytes();
            let (mut hash, mut at) = (Vec::new(), 0);
            while at < encoded.len() {
                if encoded[at] == b'%' {
                    hash.push(u8::from_str_radix(std::str::from_utf8(&encoded[at + 1..at + 3]).unwrap(), 16).unwrap());
                    at += 3;
                } else {
                    hash.push(encoded[at]);
                    at += 1;
                }
            }
            let hash: [u8; 20] = hash.try_into().unwrap();
            asked.lock().unwrap().push(hash);
            let SocketAddr::V4(v4) = peer else { panic!("test peer is IPv4") };
            let mut body = b"d8:intervali1800e5:peers".to_vec();
            match hash == known {
                true => body.extend(bstr(&[&v4.ip().octets()[..], &v4.port().to_be_bytes()].concat())),
                false => body.extend(b"0:"),
            }
            body.push(b'e');
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body).await;
        }
    });
    url
}

#[tokio::test]
async fn joins_both_swarms_of_a_torrent_with_both_kinds_of_hashes() {
    let files = v2_files();
    let bytes = build_hybrid_torrent(&files, V2_PIECE, false);
    let meta = Metainfo::from_bytes(&bytes).unwrap();
    let newer = meta.v2_reading().unwrap().clone();
    let written = |dir: &Path| {
        for (path, data) in &files {
            let path = dir.join("pack").join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
    };
    let same = |dir: &Path| files.iter().all(|(path, data)| std::fs::read(dir.join("pack").join(path)).is_ok_and(|read| read == *data));

    // A seed that knows the torrent by both info-hashes.
    let seed_dir = temp_dir("both-seed");
    written(&seed_dir);
    let seed_session = local_session().await;
    let mut seed = start(&seed_session, &meta, &seed_dir, Vec::new());
    complete(&mut seed).await;
    let seed_addr: SocketAddr = ([127, 0, 0, 1], seed_session.port()).into();

    // A peer that knows it as BitTorrent v2 alone is served under that
    // info-hash, pieces that end with their file and all.
    let newer_session = local_session().await;
    let newer_dir = temp_dir("both-newer");
    let mut only_newer = start(&newer_session, &newer, &newer_dir, vec![seed_addr]);
    complete(&mut only_newer).await;
    assert!(same(&newer_dir));
    // ... and is handed the hashes of pieces, which only that reading has.
    let root = v2_layers(&files[0].1).last().unwrap()[0];
    let mut asking = dial_with_extensions(seed_addr, newer.info_hash, *b"-XX0000-hashes000001", "de".into()).await;
    let request = hash_request(&root, 2, 0, 2, 0);
    wire::write_message(&mut asking, &Message::HashRequest(request.clone())).await.unwrap();
    let answer = async {
        loop {
            match wire::read_message(&mut asking, 1 << 17).await.unwrap() {
                Message::Hashes(answer) => return Some(answer),
                Message::HashReject(_) => return None,
                _ => {}
            }
        }
    };
    let answer = tokio::time::timeout(Duration::from_secs(10), answer).await.unwrap().expect("the hashes of the two pieces");
    assert_eq!((&answer[..48], answer.len()), (&request[..], 48 + 64));
    // The list of peers says which of them are of that other swarm.
    let listed = seed.peers().await;
    assert!(!listed.is_empty() && listed.iter().all(|peer| peer.other_swarm), "{listed:?}");
    drop(asking);
    seed.stop().await;

    // One that reads the torrent the older way finds that peer with the
    // tracker under the other info-hash only, and has it all from there
    // without asking for padding, which that peer would refuse.
    let asked = Arc::new(Mutex::new(Vec::new()));
    let newer_addr: SocketAddr = ([127, 0, 0, 1], newer_session.port()).into();
    let tracker = spawn_tracker_of(newer.info_hash, newer_addr, asked.clone()).await;
    let older_session = local_session().await;
    let older_dir = temp_dir("both-older");
    let options = {
        let mut it = Options::new(older_dir.clone());
        it.trackers = Some(vec![vec![tracker]]);
        it
    };
    let mut older = older_session.add(meta.clone(), options).unwrap();
    complete(&mut older).await;
    assert!(same(&older_dir));
    assert_eq!(std::fs::metadata(older_dir.join("pack/a.bin")).unwrap().len(), 100_000);
    assert!(!older_dir.join("pack/.pad").exists());
    let asked = asked.lock().unwrap().clone();
    assert!(asked.contains(&meta.info_hash) && asked.contains(&newer.info_hash), "announced under both info-hashes");

    older.stop().await;
    only_newer.stop().await;
    for dir in [seed_dir, newer_dir, older_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn reads_bittorrent_v2_torrents() {
    let files = v2_files();
    let bytes = build_v2_torrent(&files, false);
    let meta = Metainfo::from_bytes(&bytes).unwrap();
    assert!(meta.is_v2());
    // The info-hash is the start of a SHA-256 this time.
    let info = &bytes[b"d4:info".len()..bytes.windows(13).position(|w| w == b"12:piece laye").unwrap()];
    let whole: [u8; 32] = Sha256::digest(info).into();
    assert_eq!((meta.hashes.sha256(), &meta.info_hash[..]), (Some(whole), &whole[..20]));

    // Every file starts a piece; the sizes are those of the files alone.
    let layout: Vec<(String, u64, u64)> = meta.files.iter().map(|f| (f.path.display().to_string(), f.offset, f.length)).collect();
    let expected = [("pack/a.bin", 0, 100_000), ("pack/empty", 131_072, 0), ("pack/sub/c.bin", 131_072, 40_000), ("pack/tiny", 196_608, 61)];
    assert_eq!(layout, expected.map(|(path, offset, length)| (path.to_owned(), offset, length)));
    assert_eq!((meta.total_length, meta.pieces.len()), (140_061, 4));
    assert_eq!((0..5).map(|index| meta.piece_len(index)).collect::<Vec<_>>(), [65_536, 34_464, 40_000, 61, 0]);

    // Each piece is known by its content, and by nothing else.
    let pieces = [&files[0].1[..V2_PIECE], &files[0].1[V2_PIECE..], &files[2].1[..], &files[3].1[..]];
    for (index, piece) in pieces.iter().enumerate() {
        assert!(meta.piece_matches(index as u32, piece), "piece {index}");
        let mut damaged = piece.to_vec();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(!meta.piece_matches(index as u32, &damaged), "damaged piece {index}");
        assert!(!meta.piece_matches((index as u32 + 1) % 4, piece), "piece {index} in another place");
    }

    // The hashes of the pieces are outside what the info-hash covers, so
    // they must lead to the root inside it.
    let spoiled = Metainfo::from_bytes(&build_v2_torrent(&files, true)).unwrap_err();
    assert!(spoiled.to_string().contains("piece layer"), "{spoiled}");
    let cut = bytes.windows(13).position(|w| w == b"12:piece laye").unwrap();
    let without = [&bytes[..cut], b"e"].concat();
    assert_eq!(Metainfo::from_bytes(&without).unwrap_err().to_string(), "missing or mistyped field `piece layers`");

    // A lone file that bears the torrent's name is the torrent itself,
    // not a file in a directory.
    let lone = Metainfo::from_bytes(&build_v2_torrent(&files[3..], false)).unwrap();
    assert_eq!((lone.files.len(), lone.files[0].path.display().to_string(), lone.pieces.len()), (1, "tiny".to_owned(), 1));
    // Under another name it is the one file of a directory.
    let mut inside = build_v2_torrent(&files[3..], false);
    let at = inside.windows(12).position(|w| w == b"4:name4:tiny").unwrap();
    inside[at + 8..at + 12].copy_from_slice(b"pack");
    let inside = Metainfo::from_bytes(&inside).unwrap();
    assert_eq!((inside.files.len(), inside.files[0].path.display().to_string()), (1, "pack/tiny".to_owned()));
}

/// Torrents made by this crate in the second version of the format, alone
/// and with the first beside it, are seeded and downloaded like any other,
/// in each of their readings.
#[tokio::test(flavor = "multi_thread")]
async fn downloads_the_newer_torrents_this_crate_makes() {
    use athelion_core::create::{Format, Options as Making, create};
    let seed_dir = temp_dir("made-seed");
    // Among them files without data, which a torrent names all the same.
    let contents: [(&str, Vec<u8>); 5] = [
        ("a.bin", (0..150_000u32).map(|i| (i % 251) as u8).collect()),
        ("b.none", Vec::new()),
        ("deep/b.bin", (0..70_001u32).map(|i| (i % 241) as u8).collect()),
        ("small", vec![9u8; 77]),
        ("z.none", Vec::new()),
    ];
    for (path, data) in &contents {
        let path = seed_dir.join("made").join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }
    let make = |format| {
        create(
            &seed_dir.join("made"),
            &{
                let mut it = Making::default();
                it.format = format;
                it.piece_length = Some(32 * 1024);
                it
            },
            |_| std::ops::ControlFlow::Continue(()),
        )
        .unwrap()
        .bytes
    };
    let (older, newer, both) = (make(Format::V1), make(Format::V2), make(Format::Hybrid));
    let readings = [
        Metainfo::from_bytes(&newer).unwrap(),
        Metainfo::from_bytes(&both).unwrap(),
        Metainfo::from_bytes_v2(&both).unwrap(),
        Metainfo::from_bytes(&older).unwrap(),
    ];
    assert_eq!(readings.iter().map(Metainfo::is_v2).collect::<Vec<_>>(), [true, false, true, false]);
    for (number, meta) in readings.iter().enumerate() {
        let seed_session = local_session().await;
        let mut seed = start(&seed_session, meta, &seed_dir, Vec::new());
        complete(&mut seed).await;
        let leech_session = local_session().await;
        let leech_dir = temp_dir(&format!("made-leech-{number}"));
        let mut leech = start(&leech_session, meta, &leech_dir, vec![([127, 0, 0, 1], seed_session.port()).into()]);
        complete(&mut leech).await;
        for (path, data) in &contents {
            assert!(std::fs::read(leech_dir.join("made").join(path)).unwrap() == *data, "reading {number}: {path}");
        }
        assert_eq!(leech.progress().borrow().bytes_done, seed.progress().borrow().bytes_done);
        std::fs::remove_dir_all(leech_dir).unwrap();
    }
    std::fs::remove_dir_all(seed_dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_a_bittorrent_v2_torrent() {
    let files = v2_files();
    let meta = Metainfo::from_bytes(&build_v2_torrent(&files, false)).unwrap();
    let seed_dir = temp_dir("v2-seed");
    for (path, data) in &files {
        let path = seed_dir.join("pack").join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }
    let seed_session = local_session().await;
    let mut seed = start(&seed_session, &meta, &seed_dir, Vec::new());
    complete(&mut seed).await;
    assert_eq!(seed.progress().borrow().bytes_total, 140_061);
    let seed_addr: SocketAddr = ([127, 0, 0, 1], seed_session.port()).into();

    let leech_session = local_session().await;
    let leech_dir = temp_dir("v2-leech");
    let mut leech = start(&leech_session, &meta, &leech_dir, vec![seed_addr]);
    complete(&mut leech).await;
    for (path, data) in &files {
        assert!(std::fs::read(leech_dir.join("pack").join(path)).unwrap() == *data, "{path}");
    }
    // Nothing was put in the gaps between the files.
    assert_eq!(std::fs::metadata(leech_dir.join("pack/a.bin")).unwrap().len(), 100_000);
    let done = leech.progress().borrow().clone();
    assert_eq!((done.pieces_done, done.bytes_done), (4, 140_061));

    // A peer that asks for the hashes between a piece and the root of
    // its file is told at once that it gets none.
    let mut asking = dial_with_extensions(seed_addr, meta.info_hash, *b"-XX0000-hashes000000", "de".into()).await;
    let request = [&[7u8; 32][..], &[0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0]].concat();
    wire::write_message(&mut asking, &Message::HashRequest(request.clone())).await.unwrap();
    let answer = async {
        loop {
            if let Message::HashReject(rejected) = wire::read_message(&mut asking, 1 << 17).await.unwrap() {
                return rejected;
            }
        }
    };
    assert_eq!(tokio::time::timeout(Duration::from_secs(10), answer).await.unwrap(), request);

    for dir in [seed_dir, leech_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

fn hash_request(root: &[u8; 32], base: u32, index: u32, length: u32, proof_layers: u32) -> Vec<u8> {
    [&root[..], &base.to_be_bytes(), &index.to_be_bytes(), &length.to_be_bytes(), &proof_layers.to_be_bytes()].concat()
}

/// Peers that started from a magnet link ask for the hashes of the pieces,
/// and for what leads from them to the root of the file, which they know.
#[test]
fn hands_out_piece_hashes_with_the_way_to_the_root() {
    // Nine pieces of four blocks: a tree sixteen pieces wide.
    let data: Vec<u8> = (0..9 * V2_PIECE as u32 - 5000).map(|i| (i.wrapping_mul(2_246_822_519) >> 11) as u8).collect();
    let meta = Metainfo::from_bytes(&build_v2_torrent(&[("big", data.clone())], false)).unwrap();
    let layers = v2_layers(&data);
    let root = layers.last().unwrap()[0];
    // Counted from the blocks, the pieces are the third layer.
    let pieces = &layers[2];
    assert_eq!((pieces.len(), layers.len()), (16, 7));

    // Two hashes from the middle, and all the way up: the branch beside
    // them at each level, lowest first.
    let request = hash_request(&root, 2, 6, 2, 3);
    let answer = meta.answer_hash_request(&request).unwrap();
    let expected = [pieces[6], pieces[7], layers[3][2], layers[4][0], layers[5][1]];
    assert_eq!(answer[..48], request[..]);
    assert!(answer[48..] == expected.concat(), "the hashes or the way up differ");
    // Only part of the way, and none of it.
    assert!(meta.answer_hash_request(&hash_request(&root, 2, 6, 2, 1)).unwrap()[48..] == expected[..3].concat());
    assert!(meta.answer_hash_request(&hash_request(&root, 2, 6, 2, 0)).unwrap()[48..] == expected[..2].concat());
    // The whole layer needs no way up. Past the file it is the hash of nothing.
    let whole = meta.answer_hash_request(&hash_request(&root, 2, 0, 16, 3)).unwrap();
    assert!(whole[48..] == pieces.concat());
    assert_eq!(whole[48 + 9 * 32..48 + 10 * 32], pieces[15]);
    let half = meta.answer_hash_request(&hash_request(&root, 2, 8, 8, 3)).unwrap();
    assert!(half[48..] == [&pieces[8..], &[layers[5][0]][..]].concat().concat());

    // Another file, another layer, a run that is not a power of two or
    // does not start at a multiple of itself or leaves the tree, a way
    // past the root, and too much at once.
    let refused = [
        hash_request(&[1; 32], 2, 0, 2, 0),
        hash_request(&root, 0, 0, 2, 0),
        hash_request(&root, 2, 0, 3, 0),
        hash_request(&root, 2, 2, 4, 0),
        hash_request(&root, 2, 16, 2, 0),
        hash_request(&root, 2, 0, 2, 4),
        hash_request(&root, 2, 0, 1, 0),
        hash_request(&root, 2, 0, 1024, 0),
    ];
    for request in refused {
        assert_eq!(meta.answer_hash_request(&request), None, "{:?}", &request[32..]);
    }
    assert_eq!(meta.answer_hash_request(&request[..47]), None);
}

/// The hashes of single blocks are not kept; they are worked out from
/// the piece when a peer asks for those of exactly one piece, and they
/// tell which block of a failed piece was wrong.
#[test]
fn hands_out_and_uses_the_hashes_of_the_blocks_of_a_piece() {
    let big: Vec<u8> = (0..9 * V2_PIECE as u32 - 5000).map(|i| (i.wrapping_mul(2_246_822_519) >> 11) as u8).collect();
    let small: Vec<u8> = (0..3 * V2_BLOCK as u32 - 100).map(|i| (i.wrapping_mul(40_503) >> 7) as u8).collect();
    let meta = Metainfo::from_bytes(&build_v2_torrent(&[("big", big.clone()), ("small", small.clone())], false)).unwrap();
    assert_eq!((meta.pieces.len(), V2_PIECE / V2_BLOCK), (10, 4));
    let layers = v2_layers(&big);
    let root = layers.last().unwrap()[0];
    let piece = |index: usize| &big[index * V2_PIECE..big.len().min((index + 1) * V2_PIECE)];

    // A piece in the middle of a file of many: its four blocks, and on
    // request the way up from the piece beside it.
    let request = meta.block_hashes_request(6).unwrap();
    assert_eq!(request, hash_request(&root, 0, 24, 4, 0));
    assert_eq!(meta.piece_of_block_request(&request), Some(6));
    assert!(meta.block_hashes(&request, 6, piece(6)).unwrap()[48..] == layers[0][24..28].concat());
    let with_proof = hash_request(&root, 0, 24, 4, 5);
    assert_eq!(meta.piece_of_block_request(&with_proof), Some(6));
    let expected = [&layers[0][24..28], &[layers[2][7], layers[3][2], layers[4][0], layers[5][1]][..]].concat();
    assert!(meta.block_hashes(&with_proof, 6, piece(6)).unwrap()[48..] == expected.concat());
    // The last piece is short, and so is its last block.
    let last = meta.block_hashes(&meta.block_hashes_request(8).unwrap(), 8, piece(8)).unwrap();
    assert!(last[48..] == layers[0][32..36].concat());
    // A file of one piece has a tree only as wide as it needs, and the
    // piece's hash is its root.
    let small_layers = v2_layers(&small);
    let small_root = small_layers.last().unwrap()[0];
    let request = meta.block_hashes_request(9).unwrap();
    assert_eq!(request, hash_request(&small_root, 0, 0, 4, 0));
    assert_eq!(meta.piece_of_block_request(&request), Some(9));
    let answer = meta.block_hashes(&request, 9, &small).unwrap();
    // Past its data a block's hash is all zeros.
    assert!(answer[48..] == small_layers[0].concat() && answer[48 + 3 * 32..] == [0u8; 32]);

    // What arrived is compared block by block; an answer that does not
    // lead to the piece's hash says nothing.
    let mut arrived: Vec<[u8; 20]> = small_layers[0][..3].iter().map(|leaf| leaf[..20].try_into().unwrap()).collect();
    assert_eq!(meta.wrong_blocks(9, &arrived, &answer), Some(vec![]));
    arrived[1][0] ^= 1;
    assert_eq!(meta.wrong_blocks(9, &arrived, &answer), Some(vec![1]));
    let mut lie = answer.clone();
    lie[48 + 32] ^= 1;
    assert_eq!(meta.wrong_blocks(9, &arrived, &lie), None);
    assert_eq!(meta.wrong_blocks(9, &arrived, &answer[..48 + 3 * 32]), None);

    // Not the blocks of exactly one piece, a piece past the file, a way
    // past the root, another tree.
    let refused = [
        hash_request(&root, 0, 22, 4, 0),
        hash_request(&root, 0, 24, 2, 0),
        hash_request(&root, 0, 24, 8, 0),
        hash_request(&root, 0, 36, 4, 0),
        hash_request(&root, 0, 24, 4, 6),
        hash_request(&small_root, 0, 0, 2, 0),
        hash_request(&small_root, 0, 0, 4, 2),
        hash_request(&[1; 32], 0, 0, 4, 0),
    ];
    for request in refused {
        assert_eq!(meta.piece_of_block_request(&request), None, "{:?}", &request[32..]);
    }
    // A piece of a single block is its own hash; nothing is asked.
    let single = Metainfo::from_bytes(&build_v2_torrent_of(&[("a", big.clone())], V2_BLOCK, false)).unwrap();
    assert_eq!(single.block_hashes_request(3), None);
}

/// When a v2 piece put together from two peers fails, a third is asked
/// for the hashes of its blocks, and only the wrong block comes again.
#[tokio::test(flavor = "multi_thread")]
async fn fetches_only_the_wrong_block_of_a_failed_v2_piece_again() {
    #[derive(Clone, Copy, PartialEq)]
    enum Role {
        /// Sends one block, spoilt, and then chokes.
        Spoiler,
        /// Serves everything, a little later.
        Honest,
        /// Has everything and gives none of it, only hashes.
        Witness,
    }
    let data: Arc<Vec<u8>> = Arc::new((0..3 * V2_PIECE as u32 - 9000).map(|i| (i.wrapping_mul(2_246_822_519) >> 11) as u8).collect());
    let meta = Arc::new(Metainfo::from_bytes(&build_v2_torrent(&[("big", data.to_vec())], false)).unwrap());
    assert_eq!(meta.pieces.len(), 3);
    let served: Arc<Mutex<Vec<(Role, u32, u32)>>> = Arc::default();
    let asked_for_hashes: Arc<Mutex<Vec<Role>>> = Arc::default();

    let peer = |role: Role| {
        let (data, meta, served, asked_for_hashes) = (data.clone(), meta.clone(), served.clone(), asked_for_hashes.clone());
        async move {
            // Each at an address of its own: peers are told apart by it.
            let listener = TcpListener::bind((format!("127.0.0.{}", 2 + role as u8), 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let (data, meta, served, asked_for_hashes) = (data.clone(), meta.clone(), served.clone(), asked_for_hashes.clone());
                    tokio::spawn(async move {
                        // An obfuscated attempt is not understood; the one in the clear follows.
                        let mut bytes = [0u8; HANDSHAKE_LEN];
                        stream.read_exact(&mut bytes).await.ok()?;
                        Handshake::from_bytes(&bytes).ok()?;
                        let peer_id = match role {
                            Role::Spoiler => *b"-XX0000-spoiler00000",
                            Role::Honest => *b"-XX0000-honest000000",
                            Role::Witness => *b"-XX0000-witness00000",
                        };
                        stream.write_all(&Handshake { reserved: [0; 8], info_hash: meta.info_hash, peer_id }.to_bytes()).await.ok()?;
                        wire::write_message(&mut stream, &Message::Bitfield(vec![0b1110_0000])).await.ok()?;
                        if role == Role::Honest {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                        if role != Role::Witness {
                            wire::write_message(&mut stream, &Message::Unchoke).await.ok()?;
                        }
                        let mut choked = false;
                        loop {
                            match wire::read_message(&mut stream, 1 << 17).await.ok()? {
                                Message::Request(block) if !choked && role != Role::Witness => {
                                    let start = block.index as usize * V2_PIECE + block.begin as usize;
                                    let mut chunk = data[start..start + block.length as usize].to_vec();
                                    if role == Role::Spoiler {
                                        chunk[7] ^= 0x55;
                                    }
                                    served.lock().unwrap().push((role, block.index, block.begin));
                                    wire::write_message(&mut stream, &Message::Piece { index: block.index, begin: block.begin, data: chunk }).await.ok()?;
                                    if role == Role::Spoiler {
                                        choked = true;
                                        wire::write_message(&mut stream, &Message::Choke).await.ok()?;
                                    }
                                }
                                Message::HashRequest(request) => {
                                    asked_for_hashes.lock().unwrap().push(role);
                                    let piece = meta.piece_of_block_request(&request).expect("a request for the blocks of a piece");
                                    let whole = &data[piece as usize * V2_PIECE..data.len().min((piece as usize + 1) * V2_PIECE)];
                                    let answer = meta.block_hashes(&request, piece, whole).unwrap();
                                    wire::write_message(&mut stream, &Message::Hashes(answer)).await.ok()?;
                                }
                                _ => {}
                            }
                        }
                        #[allow(unreachable_code)]
                        Some(())
                    });
                }
            });
            addr
        }
    };
    let peers = vec![peer(Role::Spoiler).await, peer(Role::Honest).await, peer(Role::Witness).await];

    let session = local_session().await;
    let dir = temp_dir("v2-wrong-block");
    let mut leech = start(&session, &meta, &dir, peers);
    complete(&mut leech).await;
    assert!(std::fs::read(dir.join("big")).unwrap() == *data);

    // The one that sent no block of the piece was asked, once.
    assert!(*asked_for_hashes.lock().unwrap() == [Role::Witness]);
    // Twelve blocks: one came spoilt and came again; no other came twice.
    let served = served.lock().unwrap().clone();
    let from = |role: Role| served.iter().filter(|(by, ..)| *by == role).map(|(_, index, begin)| (*index, *begin)).collect::<Vec<_>>();
    let (spoilt, mut honest) = (from(Role::Spoiler), from(Role::Honest));
    assert_eq!(spoilt.len(), 1);
    assert!(honest.contains(&spoilt[0]));
    honest.sort_unstable();
    let every: Vec<(u32, u32)> = (0..3).flat_map(|index| (0..4).map(move |block| (index, block * V2_BLOCK as u32))).collect();
    assert_eq!(honest, every, "each block once from the honest peer");

    // Having the piece, the session hands out the hashes of its blocks
    // itself, with the way up when asked, and refuses what is not the
    // blocks of one piece.
    let mut stream = TcpStream::connect(("127.0.0.1", session.port())).await.unwrap();
    stream.write_all(&Handshake { reserved: [0; 8], info_hash: meta.info_hash, peer_id: *b"-XX0000-asksforhash0" }.to_bytes()).await.unwrap();
    let mut bytes = [0u8; HANDSHAKE_LEN];
    stream.read_exact(&mut bytes).await.unwrap();
    let mut request = meta.block_hashes_request(1).unwrap();
    request[47] = 3;
    let odd = [&request[..40], &2u32.to_be_bytes()[..], &[0; 4][..]].concat();
    for asked in [&request, &odd] {
        wire::write_message(&mut stream, &Message::HashRequest(asked.clone())).await.unwrap();
    }
    let (mut answered, mut rejected) = (None, None);
    while answered.is_none() || rejected.is_none() {
        match tokio::time::timeout(Duration::from_secs(10), wire::read_message(&mut stream, 1 << 17)).await.unwrap().unwrap() {
            Message::Hashes(answer) => answered = Some(answer),
            Message::HashReject(request) => rejected = Some(request),
            _ => {}
        }
    }
    let expected = meta.block_hashes(&request, 1, &data[V2_PIECE..2 * V2_PIECE]).unwrap();
    assert_eq!(expected.len(), 48 + (4 + 2) * 32);
    assert!(answered == Some(expected) && rejected == Some(odd));

    drop(leech);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A v2 magnet link names the torrent by a SHA-256. The metadata comes
/// from a peer and is checked against it; the hashes of the pieces come
/// next and are checked against the roots in the metadata.
#[tokio::test(flavor = "multi_thread")]
async fn downloads_from_a_bittorrent_v2_magnet_link() {
    // The first file has more pieces than are asked for at once, so its
    // hashes come in two parts, each with the way to the root.
    let bytes = |len: usize, salt: u32| (0..len as u32).map(|i| (i.wrapping_mul(2_654_435_761).wrapping_add(salt) >> 13) as u8).collect::<Vec<u8>>();
    let files = vec![("large.bin", bytes(600 * V2_BLOCK - 700, 7)), ("small.bin", bytes(3 * V2_BLOCK, 8)), ("tiny", bytes(61, 9))];
    let meta = Metainfo::from_bytes(&build_v2_torrent_of(&files, V2_BLOCK, false)).unwrap();
    assert_eq!(meta.pieces.len(), 604);
    let seed_dir = temp_dir("v2-magnet-seed");
    std::fs::create_dir_all(seed_dir.join("pack")).unwrap();
    for (path, data) in &files {
        std::fs::write(seed_dir.join("pack").join(path), data).unwrap();
    }
    let seed_session = local_session().await;
    let mut seed = start(&seed_session, &meta, &seed_dir, Vec::new());
    complete(&mut seed).await;

    let whole: String = meta.hashes.sha256().unwrap().iter().map(|b| format!("{b:02x}")).collect();
    let link = format!("magnet:?xt=urn:btmh:1220{whole}&x.pe=127.0.0.1:{}", seed_session.port());
    let magnet = athelion_core::magnet::Magnet::parse(&link).unwrap();
    assert_eq!(magnet.info_hash, meta.info_hash);
    let leech_session = local_session().await;
    let leech_dir = temp_dir("v2-magnet-leech");
    let mut leech = leech_session.add_magnet(magnet, Options::new(leech_dir.clone())).unwrap();
    complete(&mut leech).await;
    for (path, data) in &files {
        assert!(std::fs::read(leech_dir.join("pack").join(path)).unwrap() == *data, "{path}");
    }
    // What was put together from the peer is a whole torrent file.
    let file = leech.torrent_file().expect("the torrent file after the metadata arrived");
    let mut bare = meta.clone();
    bare.trackers = Vec::new();
    assert_eq!(Metainfo::from_bytes(&file).unwrap(), bare);

    for dir in [seed_dir, leech_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// The metadata of a v2 magnet link and its piece hashes need not come
/// from the same peer: here one peer has only the first and another only
/// the second.
#[tokio::test(flavor = "multi_thread")]
async fn takes_piece_hashes_from_another_peer_than_the_metadata() {
    let bytes = |len: usize, salt: u32| (0..len as u32).map(|i| (i.wrapping_mul(2_654_435_761).wrapping_add(salt) >> 13) as u8).collect::<Vec<u8>>();
    let files = vec![("large.bin", bytes(40 * V2_BLOCK - 5, 3)), ("other.bin", bytes(5 * V2_BLOCK, 4))];
    let file = build_v2_torrent_of(&files, V2_BLOCK, false);
    let meta = Arc::new(Metainfo::from_bytes(&file).unwrap());
    let info: Arc<Vec<u8>> = Arc::new(athelion_core::bencode::decode(&file).unwrap().as_dict().unwrap().get("info").unwrap().as_dict().unwrap().raw().to_vec());
    let info_hash = meta.info_hash;
    let (refused, handed_out) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));

    // Either kind of peer: `with_metadata` serves the metadata and refuses
    // hashes, the other the reverse.
    let peer = |with_metadata: bool| {
        let (meta, info, refused, handed_out) = (meta.clone(), info.clone(), refused.clone(), handed_out.clone());
        async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let (meta, info, refused, handed_out) = (meta.clone(), info.clone(), refused.clone(), handed_out.clone());
                    tokio::spawn(async move {
                        // An obfuscated attempt is not understood; the one in the clear follows.
                        let mut bytes = [0u8; HANDSHAKE_LEN];
                        stream.read_exact(&mut bytes).await.ok()?;
                        Handshake::from_bytes(&bytes).ok()?;
                        let peer_id = if with_metadata { *b"-XX0000-onlymetadata" } else { *b"-XX0000-onlyhashes00" };
                        stream.write_all(&Handshake::without_fast(info_hash, peer_id).to_bytes()).await.ok()?;
                        let hello = match with_metadata {
                            true => format!("d1:md11:ut_metadatai3ee13:metadata_sizei{}ee", info.len()),
                            false => "d1:mdee".to_owned(),
                        };
                        wire::write_message(&mut stream, &Message::Extended { id: 0, payload: hello.into_bytes() }).await.ok()?;
                        loop {
                            let reply = match wire::read_message(&mut stream, 1 << 20).await.ok()? {
                                Message::Extended { id: 3, payload } if with_metadata => {
                                    let request = athelion_core::bencode::decode(&payload).unwrap();
                                    let piece = request.as_dict().unwrap().get("piece").unwrap().as_int().unwrap() as usize;
                                    let head = format!("d8:msg_typei1e5:piecei{piece}e10:total_sizei{}ee", info.len());
                                    let chunk = &info[piece * 16384..info.len().min((piece + 1) * 16384)];
                                    Message::Extended { id: 1, payload: [head.as_bytes(), chunk].concat() }
                                }
                                Message::HashRequest(request) if with_metadata => {
                                    refused.fetch_add(1, Ordering::SeqCst);
                                    Message::HashReject(request)
                                }
                                Message::HashRequest(request) => {
                                    handed_out.fetch_add(1, Ordering::SeqCst);
                                    Message::Hashes(meta.answer_hash_request(&request).expect("a request that can be served"))
                                }
                                _ => continue,
                            };
                            wire::write_message(&mut stream, &reply).await.ok()?;
                        }
                        #[allow(unreachable_code)]
                        Some(())
                    });
                }
            });
            addr
        }
    };
    let (metadata_peer, hash_peer) = (peer(true).await, peer(false).await);

    let whole: String = meta.hashes.sha256().unwrap().iter().map(|b| format!("{b:02x}")).collect();
    let link = format!("magnet:?xt=urn:btmh:1220{whole}&x.pe={metadata_peer}&x.pe={hash_peer}");
    let session = local_session().await;
    let dir = temp_dir("v2-hashes-elsewhere");
    let leech = session.add_magnet(athelion_core::magnet::Magnet::parse(&link).unwrap(), Options::new(dir.clone())).unwrap();
    let mut put_together = None;
    for _ in 0..400 {
        put_together = leech.torrent_file();
        if put_together.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let put_together = Metainfo::from_bytes(&put_together.expect("the metadata and the hashes from two peers")).unwrap();
    let mut bare = (*meta).clone();
    bare.trackers = Vec::new();
    assert_eq!(put_together, bare);
    // The peer that refused may be asked once more with the others.
    assert!((1..=2).contains(&refused.load(Ordering::SeqCst)));
    assert_eq!(handed_out.load(Ordering::SeqCst), 2, "a request for each file");

    drop(leech);
    let _ = std::fs::remove_dir_all(dir);
}

/// A magnet link can ask for some of the files only (`so`, BEP 53).
#[tokio::test(flavor = "multi_thread")]
async fn downloads_only_the_files_a_magnet_link_asks_for() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let seed_dir = temp_dir("select-only-seed");
    std::fs::create_dir_all(seed_dir.join("pack")).unwrap();
    std::fs::write(seed_dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(seed_dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();
    let seed_session = local_session().await;
    let mut seed = start(&seed_session, &meta, &seed_dir, Vec::new());
    complete(&mut seed).await;

    let hex: String = meta.info_hash.iter().map(|b| format!("{b:02x}")).collect();
    let link = format!("magnet:?xt=urn:btih:{hex}&so=2&x.pe=127.0.0.1:{}", seed_session.port());
    // The third file is the second with data; an empty one lies between.
    let leech_session = local_session().await;
    let leech_dir = temp_dir("select-only-leech");
    let options = Options::new(leech_dir.clone());
    let mut leech = leech_session.add_magnet(athelion_core::magnet::Magnet::parse(&link).unwrap(), options).unwrap();
    complete(&mut leech).await;
    assert!(std::fs::read(leech_dir.join("pack/b.bin")).unwrap() == data[FIRST_FILE..]);
    let progress = leech.progress().borrow().clone();
    let needed = (TOTAL.div_ceil(PIECE_LENGTH) - FIRST_FILE / PIECE_LENGTH) as u32;
    assert!(needed < 10 && progress.pieces_done == needed, "{} pieces of which {needed} were asked for", progress.pieces_done);

    for dir in [seed_dir, leech_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// A peer that has nothing gets a few pieces without waiting to be
/// unchoked (BEP 6), each of them once.
#[tokio::test(flavor = "multi_thread")]
async fn lets_a_choked_peer_fetch_its_allowed_pieces_once() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let dir = temp_dir("allowed-fast-seed");
    std::fs::create_dir_all(dir.join("pack")).unwrap();
    std::fs::write(dir.join("pack/a.bin"), &data[..FIRST_FILE]).unwrap();
    std::fs::write(dir.join("pack/b.bin"), &data[FIRST_FILE..]).unwrap();
    let session = local_session().await;
    let mut seed = start(&session, &meta, &dir, Vec::new());
    complete(&mut seed).await;

    let mut stream = TcpStream::connect(("127.0.0.1", session.port())).await.unwrap();
    let hello = Handshake { reserved: [0, 0, 0, 0, 0, 0, 0, 0x04], info_hash: meta.info_hash, peer_id: *b"-XX0000-choked000000" };
    stream.write_all(&hello.to_bytes()).await.unwrap();
    let mut bytes = [0u8; HANDSHAKE_LEN];
    stream.read_exact(&mut bytes).await.unwrap();
    wire::write_message(&mut stream, &Message::HaveNone).await.unwrap();
    // The torrent has ten pieces, so all of them are allowed.
    let mut allowed = Vec::new();
    while allowed.len() < 10 {
        match tokio::time::timeout(Duration::from_secs(10), wire::read_message(&mut stream, 1 << 17)).await.unwrap().unwrap() {
            Message::AllowedFast(index) => allowed.push(index),
            Message::Unchoke => panic!("the peer never said it was interested"),
            _ => {}
        }
    }
    allowed.sort_unstable();
    assert_eq!(allowed, (0..10).collect::<Vec<u32>>());

    // Never unchoked, it is served: as much as the pieces hold, and then no more.
    let block = wire::Block { index: 3, begin: 0, length: 16_384 };
    let (mut served, mut refused) = (0, 0);
    for _ in 0..25 {
        wire::write_message(&mut stream, &Message::Request(block)).await.unwrap();
        loop {
            match tokio::time::timeout(Duration::from_secs(10), wire::read_message(&mut stream, 1 << 17)).await.unwrap().unwrap() {
                Message::Piece { index: 3, begin: 0, data: sent } => {
                    assert!(sent == data[3 * PIECE_LENGTH..3 * PIECE_LENGTH + 16_384]);
                    served += 1;
                    break;
                }
                Message::Reject(rejected) => {
                    assert_eq!(rejected, block);
                    refused += 1;
                    break;
                }
                Message::Unchoke => panic!("the peer never said it was interested"),
                _ => {}
            }
        }
    }
    assert_eq!((served, refused), (TOTAL / 16_384, 25 - TOTAL / 16_384));

    drop(seed);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A peer that chokes us but allows pieces regardless is asked for those,
/// and for nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn fetches_what_a_choking_peer_allows() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seeder = listener.local_addr().unwrap();
    let (info_hash, content) = (meta.info_hash, data.clone());
    let asked_for = Arc::new(Mutex::new(Vec::new()));
    let noted = asked_for.clone();
    tokio::spawn(async move {
        // The first attempt is obfuscated, which this peer does not
        // speak; the one in the clear follows.
        let mut stream = loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = [0u8; HANDSHAKE_LEN];
            if stream.read_exact(&mut bytes).await.is_ok()
                && let Ok(theirs) = Handshake::from_bytes(&bytes)
            {
                assert!(theirs.supports_fast());
                break stream;
            }
        };
        let ours = Handshake { reserved: [0, 0, 0, 0, 0, 0, 0, 0x04], info_hash, peer_id: *b"-XX0000-miser0000000" };
        stream.write_all(&ours.to_bytes()).await.unwrap();
        wire::write_message(&mut stream, &Message::HaveAll).await.unwrap();
        // Never an unchoke: three pieces may be had regardless, and one
        // of those is taken back when it is asked for.
        for index in [2, 5, 9, 7] {
            wire::write_message(&mut stream, &Message::AllowedFast(index)).await.unwrap();
        }
        while let Ok(message) = wire::read_message(&mut stream, 1 << 17).await {
            let Message::Request(block) = message else { continue };
            noted.lock().unwrap().push(block.index);
            let reply = match block.index {
                7 => Message::Reject(block),
                _ => {
                    let start = block.index as usize * PIECE_LENGTH + block.begin as usize;
                    Message::Piece { index: block.index, begin: block.begin, data: content[start..start + block.length as usize].to_vec() }
                }
            };
            if wire::write_message(&mut stream, &reply).await.is_err() {
                return;
            }
        }
    });

    let dir = temp_dir("allowed-fast-leech");
    let session = local_session().await;
    let leech = start(&session, &meta, &dir, vec![seeder]);
    let mut watching = leech.progress();
    tokio::time::timeout(Duration::from_secs(20), watching.wait_for(|p| p.pieces_done == 3)).await.expect("the allowed pieces did not arrive").unwrap();
    // Time enough to ask for more, were it going to.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(leech.progress().borrow().pieces_done, 3);
    let mut asked: Vec<u32> = asked_for.lock().unwrap().clone();
    let refused = asked.iter().filter(|index| **index == 7).count();
    asked.sort_unstable();
    asked.dedup();
    assert_eq!(asked, [2, 5, 7, 9], "only what was allowed is asked for");
    assert!((1..=2).contains(&refused), "a piece that was refused is not asked for again and again: {refused} times");

    drop(leech);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Which of the pieces still wanted nobody connected has is known, and
/// says nothing while nobody is connected.
#[tokio::test(flavor = "multi_thread")]
async fn tells_which_pieces_no_connected_peer_has() {
    let data = payload();
    let meta = Metainfo::from_bytes(&build_torrent(&data, None)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let partial = listener.local_addr().unwrap();
    let info_hash = meta.info_hash;
    tokio::spawn(async move {
        let mut stream = loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = [0u8; HANDSHAKE_LEN];
            if stream.read_exact(&mut bytes).await.is_ok() && Handshake::from_bytes(&bytes).is_ok() {
                break stream;
            }
        };
        let ours = Handshake { reserved: [0, 0, 0, 0, 0, 0, 0, 0x04], info_hash, peer_id: *b"-XX0000-partial00000" };
        stream.write_all(&ours.to_bytes()).await.unwrap();
        // Two pieces and no more, and never an unchoke.
        for message in [Message::HaveNone, Message::Have(0), Message::Have(3)] {
            wire::write_message(&mut stream, &message).await.unwrap();
        }
        while wire::read_message(&mut stream, 1 << 17).await.is_ok() {}
    });

    let dir = temp_dir("absent-leech");
    let session = local_session().await;
    let alone = start(&session, &meta, &dir, Vec::new());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(alone.absent().await.is_none(), "with nobody connected there is nothing to say");
    drop(alone);

    let leech = start(&session, &meta, &dir, vec![partial]);
    let pieces = meta.pieces.len();
    let mut expected = vec![0u8; pieces.div_ceil(8)];
    (0..pieces).filter(|index| ![0, 3].contains(index)).for_each(|index| expected[index / 8] |= 0x80 >> (index % 8));
    let mut absent = Vec::new();
    for _ in 0..300 {
        absent = leech.absent().await.map(|field| field.as_bytes().to_vec()).unwrap_or_default();
        if absent == expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(absent, expected);
    drop(leech);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A measurement, not a check of behaviour: a torrent of very many
/// pieces between two sessions on this host. Run by hand, optimised:
/// `cargo test --release -p athelion-core --test download very_many -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement that takes minutes and gigabytes"]
async fn measures_a_torrent_of_very_many_pieces() {
    const PIECES: usize = 250_000;
    const PIECE: usize = 16 * 1024;
    // Every piece is zeros, so one hash serves for all and the seed's
    // file can be sparse.
    let hash: [u8; 20] = Sha1::digest(vec![0u8; PIECE]).into();
    let mut file = format!("d4:infod6:lengthi{}e4:name5:zeros12:piece lengthi{PIECE}e6:pieces{}:", PIECES * PIECE, PIECES * 20).into_bytes();
    (0..PIECES).for_each(|_| file.extend(hash));
    file.extend(b"ee");
    let meta = Metainfo::from_bytes(&file).unwrap();
    let (seed_dir, leech_dir) = (temp_dir("many-seed"), temp_dir("many-leech"));
    std::fs::create_dir_all(&seed_dir).unwrap();
    std::fs::File::create(seed_dir.join("zeros")).unwrap().set_len((PIECES * PIECE) as u64).unwrap();

    let seed_session = local_session().await;
    let began = std::time::Instant::now();
    let seed = start(&seed_session, &meta, &seed_dir, Vec::new());
    tokio::time::timeout(Duration::from_secs(600), seed.wait_complete()).await.unwrap().unwrap();
    eprintln!("checked {PIECES} pieces in {:.1} s", began.elapsed().as_secs_f64());

    let leech_session = local_session().await;
    let leech = start(&leech_session, &meta, &leech_dir, vec![([127, 0, 0, 1], seed_session.port()).into()]);
    let began = std::time::Instant::now();
    let (mut slowest, mut asked) = (Duration::ZERO, 0u32);
    let mut marks = Vec::new();
    while began.elapsed() < Duration::from_secs(30) {
        // How long the torrent takes to answer while it works.
        let before = std::time::Instant::now();
        let _ = leech.peers().await;
        slowest = slowest.max(before.elapsed());
        asked += 1;
        tokio::time::sleep(Duration::from_millis(100)).await;
        if asked % 50 == 0 {
            marks.push((began.elapsed().as_secs(), leech.progress().borrow().pieces_done));
        }
    }
    let done = leech.progress().borrow().pieces_done;
    eprintln!("{done} of {PIECES} pieces in 30 s ({:.1} MiB/s); at {marks:?}", f64::from(done) * PIECE as f64 / 30.0 / 1048576.0);
    eprintln!("slowest answer of {asked} while downloading: {} ms", slowest.as_millis());
    assert!(done > 0);
    drop((leech, seed));
    for dir in [seed_dir, leech_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A seed that answers the requests it has gathered four times a second and
/// not one by one, as Transmission does.
async fn spawn_pulsed_seeder(data: Arc<Vec<u8>>, piece_length: usize, info_hash: [u8; 20]) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let data = data.clone();
            tokio::spawn(async move {
                let mut bytes = [0u8; HANDSHAKE_LEN];
                stream.read_exact(&mut bytes).await.ok()?;
                let ours = Handshake { reserved: [0; 8], info_hash, peer_id: *b"-XX0000-pulsedseeder" };
                stream.write_all(&ours.to_bytes()).await.ok()?;
                let pieces = data.len().div_ceil(piece_length);
                wire::write_message(&mut stream, &Message::Bitfield(vec![0xff; pieces.div_ceil(8)])).await.ok()?;
                wire::write_message(&mut stream, &Message::Unchoke).await.ok()?;
                let (mut reader, mut writer) = stream.into_split();
                let (asked, mut queue) = tokio::sync::mpsc::unbounded_channel();
                tokio::spawn(async move {
                    while let Ok(message) = wire::read_message(&mut reader, 1 << 17).await {
                        if let Message::Request(block) = message {
                            let _ = asked.send(block);
                        }
                    }
                });
                loop {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    while let Ok(block) = queue.try_recv() {
                        let start = block.index as usize * piece_length + block.begin as usize;
                        let chunk = data[start..start + block.length as usize].to_vec();
                        let reply = Message::Piece { index: block.index, begin: block.begin, data: chunk };
                        wire::write_message(&mut writer, &reply).await.ok()?;
                    }
                }
                #[allow(unreachable_code)]
                Some(())
            });
        }
    });
    addr
}

/// Sixteen requests at a time would take a peer that answers four times a
/// second sixteen seconds here: the number outstanding follows what the
/// peer delivers.
#[tokio::test(flavor = "multi_thread")]
async fn asks_a_peer_that_answers_in_bursts_for_more_at_a_time() {
    const PIECE: usize = 256 * 1024;
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let data: Arc<Vec<u8>> = Arc::new(
        (0..16 * 1024 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect(),
    );
    let pieces: Vec<u8> = data.chunks(PIECE).flat_map(Sha1::digest).collect();
    let mut bytes = format!("d4:infod6:lengthi{}e4:name9:burst.bin12:piece lengthi{PIECE}e6:pieces", data.len()).into_bytes();
    bytes.extend(bstr(&pieces));
    bytes.extend(b"ee");
    let meta = Metainfo::from_bytes(&bytes).unwrap();
    let seeder = spawn_pulsed_seeder(data.clone(), PIECE, meta.info_hash).await;

    // A plain connection at once: the stand-in knows no other kind.
    let settings = {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it.encryption = Encryption::Allow;
        it.utp = UtpMode::Off;
        it
    };
    let session = Session::bind("127.0.0.1:0".parse().unwrap(), settings).await.unwrap();
    let dir = temp_dir("asks_a_peer_that_answers_in_bursts_for_more_at_a_time");
    let mut torrent = start(&session, &meta, &dir, vec![seeder]);
    let progress = torrent.progress();
    eventually("the first blocks arrive", || progress.borrow().downloaded > 0).await;
    let began = std::time::Instant::now();
    complete(&mut torrent).await;
    let took = began.elapsed();
    assert!(took < Duration::from_secs(9), "took {took:?}");
    assert_eq!(std::fs::read(dir.join("burst.bin")).unwrap(), *data);
}

/// Why a web seed's request failed is on record with it, and is cleared by
/// nothing but a request that succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn says_why_a_web_seed_fails() {
    let data = payload();
    let (base, _) = spawn_web_seed(data.clone(), false).await;
    let missing = format!("{base}elsewhere/");
    let meta = Metainfo::from_bytes(&with_web_seeds(&data, &[&missing])).unwrap();
    let dir = temp_dir("says_why_a_web_seed_fails");
    let session = local_session().await;
    let torrent = start(&session, &meta, &dir, Vec::new());
    let mut seeds = torrent.web_seeds().await;
    for _ in 0..500 {
        // The list is there once the torrent's own check is over.
        if seeds.first().is_some_and(|seed| seed.error.is_some()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        seeds = torrent.web_seeds().await;
    }
    let error = seeds[0].error.clone().expect("a reason is given");
    assert!(error.contains("404"), "{error}");
    assert_eq!(seeds[0].pieces, 0);
}

/// Not a test: how fast one session downloads from several others on
/// this host, to see what more peers and more cores bring. `cargo test
/// --release -p athelion-core --test download measures -- --ignored
/// --nocapture`, with `ATHELION_BENCH_SEEDS` (default 4),
/// `ATHELION_BENCH_MIB` (default 1024) and `ATHELION_BENCH_MODE`
/// (`allow`, the default, for plain connections, or `require`).
#[test]
#[ignore = "a measurement, run by hand"]
fn measures_a_download_from_several_peers() {
    // With `ATHELION_BENCH_WORKERS`, on that many threads and not one for each core.
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    if let Some(workers) = std::env::var("ATHELION_BENCH_WORKERS").ok().and_then(|workers| workers.parse().ok()) {
        runtime.worker_threads(workers);
    }
    runtime.enable_all().build().unwrap().block_on(measure_a_download_from_several_peers());
}

async fn measure_a_download_from_several_peers() {
    fn ticks() -> f64 {
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
        let fields: Vec<&str> = stat.rsplit(')').next().unwrap_or("").split_whitespace().collect();
        (11..=12).map(|at| fields.get(at).and_then(|field| field.parse::<f64>().ok()).unwrap_or(0.0)).sum::<f64>() / 100.0
    }
    let number = |name: &str, otherwise: usize| std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(otherwise);
    let (seeds, mib) = (number("ATHELION_BENCH_SEEDS", 4), number("ATHELION_BENCH_MIB", 1024));
    let mode = if std::env::var("ATHELION_BENCH_MODE").as_deref() == Ok("require") { Encryption::Require } else { Encryption::Allow };
    let (seed_dir, leech_dir) = (temp_dir("measure-seed"), temp_dir("measure-leech"));
    std::fs::create_dir_all(&seed_dir).unwrap();
    {
        use std::io::Write;
        let mut file = std::io::BufWriter::new(std::fs::File::create(seed_dir.join("data.bin")).unwrap());
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..mib * 1024 * 1024 / 8 {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            file.write_all(&state.to_le_bytes()).unwrap();
        }
    }
    let made = athelion_core::create::create(&seed_dir.join("data.bin"), &Default::default(), |_| std::ops::ControlFlow::Continue(())).unwrap().bytes;
    let meta = Metainfo::from_bytes(&made).unwrap();
    let settings = || {
        let mut it = Settings::default();
        it.dht = None;
        it.utp = UtpMode::Off;
        it.encryption = mode;
        it.policy = Policy::default().with_private_addresses(true);
        it
    };
    let mut seeding = Vec::new();
    for _ in 0..seeds {
        let session = Session::bind("127.0.0.1:0".parse().unwrap(), settings()).await.unwrap();
        let torrent = session.add(meta.clone(), Options::new(seed_dir.clone())).unwrap();
        seeding.push((session, torrent));
    }
    for (_, torrent) in &mut seeding {
        torrent.wait_complete().await.unwrap();
    }
    let peers: Vec<SocketAddr> = seeding.iter().map(|(session, _)| SocketAddr::from(([127, 0, 0, 1], session.port()))).collect();
    let session = Session::bind("127.0.0.1:0".parse().unwrap(), settings()).await.unwrap();
    let (before, started) = (ticks(), std::time::Instant::now());
    let leech = start(&session, &meta, &leech_dir, peers);
    leech.wait_complete().await.unwrap();
    let (took, used) = (started.elapsed().as_secs_f64(), ticks() - before);
    println!(
        "{mib} MiB from {seeds} peers ({mode:?}), pieces of {} KiB: {took:.2} s, {:.0} MiB/s; {used:.2} s of processor time on both sides, {:.2} cores busy",
        meta.piece_length / 1024,
        mib as f64 / took,
        used / took
    );
    let _ = std::fs::remove_dir_all(&seed_dir);
    let _ = std::fs::remove_dir_all(&leech_dir);
}

/// Peers over WebRTC data channels, introduced by a WebSocket tracker.
#[cfg(feature = "webrtc")]
mod webtorrent {
    use std::collections::HashMap;

    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message as Frame;

    use super::*;

    /// A WebSocket tracker as WebTorrent's: it passes each offer of an
    /// announce to another peer of the swarm, and each answer to the peer
    /// it is for. What it is told is kept in `announces`.
    async fn spawn_tracker(announces: Arc<Mutex<Vec<Value>>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("ws://{}/announce", listener.local_addr().unwrap());
        let swarm: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<String>>>> = Arc::default();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (announces, swarm) = (announces.clone(), swarm.clone());
                tokio::spawn(async move {
                    let Ok(socket) = tokio_tungstenite::accept_async(stream).await else { return };
                    let (mut sink, mut frames) = socket.split();
                    let (to_peer, mut for_peer) = mpsc::unbounded_channel::<String>();
                    tokio::spawn(async move {
                        while let Some(text) = for_peer.recv().await {
                            if sink.send(Frame::text(text)).await.is_err() {
                                return;
                            }
                        }
                    });
                    while let Some(Ok(frame)) = frames.next().await {
                        let Frame::Text(text) = frame else { continue };
                        let message: Value = serde_json::from_str(&text).unwrap();
                        announces.lock().unwrap().push(message.clone());
                        let from = message["peer_id"].as_str().unwrap().to_owned();
                        let info_hash = message["info_hash"].clone();
                        let mut swarm = swarm.lock().unwrap();
                        if let Some(answer) = message.get("answer") {
                            let passed =
                                json!({ "action": "announce", "answer": answer, "offer_id": message["offer_id"], "peer_id": from, "info_hash": info_hash });
                            let _ = swarm[message["to_peer_id"].as_str().unwrap()].send(passed.to_string());
                            continue;
                        }
                        match message["event"].as_str() {
                            Some("stopped") => drop(swarm.remove(&from)),
                            _ => drop(swarm.insert(from.clone(), to_peer.clone())),
                        }
                        let reply = json!({ "action": "announce", "interval": 120, "info_hash": info_hash, "complete": 1, "incomplete": swarm.len() - 1 });
                        let _ = to_peer.send(reply.to_string());
                        let others = swarm.iter().filter(|(peer, _)| **peer != from);
                        for (offer, (_, other)) in message["offers"].as_array().into_iter().flatten().zip(others) {
                            let passed = json!({ "action": "announce", "offer": offer["offer"], "offer_id": offer["offer_id"], "peer_id": from, "info_hash": info_hash });
                            let _ = other.send(passed.to_string());
                        }
                    }
                });
            }
        });
        address
    }

    fn settings(webrtc: bool) -> Settings {
        let mut it = Settings::default();
        it.policy = Policy::default().with_private_addresses(true);
        it.webrtc = webrtc;
        it
    }

    /// A session downloads a torrent from another that it knows of
    /// through a WebSocket tracker alone: over a data channel, in both
    /// directions of offering, and the tracker is told when it stops.
    #[tokio::test(flavor = "multi_thread")]
    async fn downloads_over_webrtc_from_a_peer_a_websocket_tracker_introduces() {
        let data = payload();
        let announces = Arc::new(Mutex::new(Vec::new()));
        let tracker = spawn_tracker(announces.clone()).await;
        let meta = Metainfo::from_bytes(&build_torrent(&data, Some(&tracker))).unwrap();
        let (seed_dir, leech_dir) = (temp_dir("webrtc-seed"), temp_dir("webrtc-leech"));
        let (seeding, seed) = seeding_session(&seed_dir, &data, &meta, settings(true)).await;
        eventually("the seeding session has announced", || !announces.lock().unwrap().is_empty()).await;
        assert_eq!(announces.lock().unwrap()[0]["event"], "started");
        assert_eq!(announces.lock().unwrap()[0]["numwant"], 0, "one that has everything offers no connections");

        let leeching = Session::bind("127.0.0.1:0".parse().unwrap(), settings(true)).await.unwrap();
        // Slowly at first, so that the connection can be looked at.
        leeching.set_rate_limits(48 * 1024, 0);
        let mut leech = start(&leeching, &meta, &leech_dir, Vec::new());
        let mut peers = Vec::new();
        for _ in 0..500 {
            peers = leech.peers().await;
            if !peers.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(peers.len(), 1, "{peers:?}");
        assert!(peers[0].webrtc && peers[0].outgoing && !peers[0].utp && !peers[0].encrypted, "{peers:?}");
        assert_eq!(peers[0].addr.port(), seeding.port(), "a data channel runs over the session's UDP port");
        // Each side greets by itself: the other may be a moment behind.
        let mut peers = Vec::new();
        for _ in 0..500 {
            peers = seed.peers().await;
            if !peers.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(peers.len() == 1 && peers[0].webrtc && !peers[0].outgoing, "{peers:?}");
        assert_eq!(peers[0].addr.port(), leeching.port());
        let trackers = leech.trackers().await;
        assert_eq!((trackers[0].state, trackers[0].seeders, trackers[0].peers), (TrackerState::Working, Some(1), Some(1)), "{trackers:?}");

        leeching.set_rate_limits(0, 0);
        complete(&mut leech).await;
        assert_eq!(std::fs::read(leech_dir.join("pack/a.bin")).unwrap(), data[..FIRST_FILE]);
        assert_eq!(std::fs::read(leech_dir.join("pack/b.bin")).unwrap(), data[FIRST_FILE..]);

        let told = |event: &str| announces.lock().unwrap().iter().filter(|message| message["event"] == event).count();
        eventually("the tracker is told of the completion", || told("completed") == 1).await;
        leech.stop().await;
        seed.stop().await;
        eventually("the tracker is told that both stopped", || told("stopped") == 2).await;
        let _ = std::fs::remove_dir_all(&seed_dir);
        let _ = std::fs::remove_dir_all(&leech_dir);
    }

    /// A magnet link that names a WebSocket tracker alone gets its
    /// metadata from the peer met there, and then the data, over the
    /// same data channel.
    #[tokio::test(flavor = "multi_thread")]
    async fn fetches_the_metadata_of_a_link_over_webrtc() {
        let data = payload();
        let announces = Arc::new(Mutex::new(Vec::new()));
        let tracker = spawn_tracker(announces.clone()).await;
        let meta = Metainfo::from_bytes(&build_torrent(&data, Some(&tracker))).unwrap();
        let (seed_dir, leech_dir) = (temp_dir("webrtc-link-seed"), temp_dir("webrtc-link-leech"));
        let (_seeding, seed) = seeding_session(&seed_dir, &data, &meta, settings(true)).await;
        eventually("the seeding session has announced", || !announces.lock().unwrap().is_empty()).await;

        let hash: String = meta.info_hash.iter().map(|byte| format!("{byte:02x}")).collect();
        let link = format!("magnet:?xt=urn:btih:{hash}&tr={}", tracker.replace(':', "%3A").replace('/', "%2F"));
        let leeching = Session::bind("127.0.0.1:0".parse().unwrap(), settings(true)).await.unwrap();
        let mut leech = leeching.add_magnet(link.parse().unwrap(), Options::new(leech_dir.clone())).unwrap();
        complete(&mut leech).await;
        assert_eq!(std::fs::read(leech_dir.join("pack/a.bin")).unwrap(), data[..FIRST_FILE]);
        assert_eq!(std::fs::read(leech_dir.join("pack/b.bin")).unwrap(), data[FIRST_FILE..]);
        // While the metadata was looked for the tracker heard no size.
        let lefts: Vec<u64> = announces.lock().unwrap().iter().skip(1).filter_map(|message| message["left"].as_u64()).collect();
        assert_eq!(lefts.first(), Some(&1), "{lefts:?}");
        leech.stop().await;
        seed.stop().await;
        let _ = std::fs::remove_dir_all(&seed_dir);
        let _ = std::fs::remove_dir_all(&leech_dir);
    }

    /// Without the setting a WebSocket tracker is not contacted, and the
    /// list of trackers says why.
    #[tokio::test(flavor = "multi_thread")]
    async fn leaves_websocket_trackers_alone_unless_asked() {
        let data = payload();
        let announces = Arc::new(Mutex::new(Vec::new()));
        let tracker = spawn_tracker(announces.clone()).await;
        let meta = Metainfo::from_bytes(&build_torrent(&data, Some(&tracker))).unwrap();
        let dir = temp_dir("webrtc-off");
        let session = Session::bind("127.0.0.1:0".parse().unwrap(), settings(false)).await.unwrap();
        let torrent = start(&session, &meta, &dir, Vec::new());
        tokio::time::sleep(Duration::from_millis(300)).await;
        let trackers = torrent.trackers().await;
        assert_eq!(trackers[0].state, TrackerState::Failed, "{trackers:?}");
        assert!(trackers[0].error.as_deref().unwrap().contains("WebRTC"), "{trackers:?}");
        assert!(announces.lock().unwrap().is_empty());
        torrent.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
