//! WebSocket trackers, which introduce peers that connect over WebRTC:
//! browsers and other WebTorrent clients. Where the other trackers
//! return addresses, these pass offers and answers of connections
//! between the peers of a swarm, over a connection that stays open.

use std::sync::OnceLock;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, DuplexStream};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use super::*;
use crate::webrtc::{Held, Stage};

/// Connections offered with each announce while the torrent wants data.
const OFFERS: usize = 5;
/// Connections through one tracker that are being set up at a time.
const PENDING: usize = 16;
/// The longest message read from a tracker.
const MAX_MESSAGE: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// The interval of a tracker that names none.
const DEFAULT_INTERVAL: Duration = Duration::from_secs(120);

trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

type Socket = WebSocketStream<Box<dyn Io>>;

/// What a tracker is told of: a torrent, or a link whose metadata is
/// still looked for.
pub(super) struct Swarm {
    pub info_hash: [u8; 20],
    pub session: Arc<SessionInner>,
    /// Bytes uploaded, downloaded and left, at the moment.
    pub numbers: Box<dyn Fn() -> [u64; 3] + Send + Sync>,
    /// Wakes the task for an early announce.
    pub reannounce: Arc<Notify>,
    /// Whether the tracker was moved a tier later for failing: it is
    /// then watched for working again.
    pub away: bool,
}

/// An offer that waits for its answer.
struct Offer {
    answer: oneshot::Sender<String>,
    open: oneshot::Receiver<(SocketAddr, DuplexStream)>,
    pending: OwnedSemaphorePermit,
    /// Whom the connection is with, once the answer says so.
    held: Held,
}

/// Bytes as these trackers write them in JSON: one character each.
fn binary(bytes: &[u8]) -> String {
    bytes.iter().map(|&byte| char::from(byte)).collect()
}

fn bytes20(value: Option<&Value>) -> Option<[u8; 20]> {
    let bytes: Option<Vec<u8>> = value?.as_str()?.chars().map(|character| u8::try_from(u32::from(character)).ok()).collect();
    bytes?.try_into().ok()
}

fn refused(error: impl std::fmt::Display) -> tracker::Error {
    tracker::Error::Io(std::io::Error::other(error.to_string()))
}

/// What verifies the certificates of trackers: the system's authorities.
fn tls() -> Result<Arc<rustls::ClientConfig>, tracker::Error> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(config.clone());
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(refused)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(CONFIG.get_or_init(|| Arc::new(config)).clone())
}

/// Opens the connection to a tracker, at an address the policy allows.
async fn connect(url: &str, allow_private: bool) -> Result<Socket, tracker::Error> {
    let parsed = reqwest::Url::parse(url).map_err(|_| tracker::Error::UnsupportedUrl)?;
    let host = parsed.host_str().ok_or(tracker::Error::UnsupportedUrl)?;
    let port = parsed.port_or_known_default().ok_or(tracker::Error::UnsupportedUrl)?;
    let name = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((name, port)).await?.filter(|addr| allow_private || tracker::is_public(addr.ip())).take(4).collect();
    let mut outcome = Err(tracker::Error::Blocked);
    for addr in addrs {
        match TcpStream::connect(addr).await {
            Ok(stream) => {
                outcome = Ok(stream);
                break;
            }
            Err(error) => outcome = Err(error.into()),
        }
    }
    let stream = outcome?;
    let stream: Box<dyn Io> = match parsed.scheme() {
        "wss" => {
            let config = spawn_blocking(tls).await.map_err(refused)??;
            let name = rustls::pki_types::ServerName::try_from(name.to_owned()).map_err(|_| tracker::Error::UnsupportedUrl)?;
            Box::new(tokio_rustls::TlsConnector::from(config).connect(name, stream).await?)
        }
        _ => Box::new(stream),
    };
    let config = WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE)).max_frame_size(Some(MAX_MESSAGE));
    let (socket, _) = tokio_tungstenite::client_async_with_config(url, stream, Some(config)).await.map_err(refused)?;
    Ok(socket)
}

/// Hands a connection to the torrent once it is open.
async fn hand_over(
    open: oneshot::Receiver<(SocketAddr, DuplexStream)>,
    outgoing: bool,
    slot: OwnedSemaphorePermit,
    pending: OwnedSemaphorePermit,
    events: mpsc::Sender<Event>,
) {
    let Ok((addr, stream)) = open.await else { return };
    drop(pending);
    let link = Box::new(Link::plain(mse::Transport::Channel(stream)));
    let _ = events.send(Event::Linked { addr, link, outgoing, slot }).await;
}

/// Stays with one WebSocket tracker: announces the torrent there at the
/// interval it asks for, offers connections while the torrent wants data,
/// answers the offers of others, and says so when the torrent stops.
/// `at` is the tracker's place in `status`; `retired` ends when the
/// tracker is taken off the torrent.
pub(super) async fn signal_loop(
    url: String,
    at: usize,
    status: Arc<Mutex<Vec<TrackerInfo>>>,
    swarm: Swarm,
    events: mpsc::Sender<Event>,
    mut phase: watch::Receiver<Phase>,
    mut retired: oneshot::Receiver<()>,
) {
    let update = |change: &dyn Fn(&mut TrackerInfo)| {
        if let Some(info) = status.lock().expect("tracker status lock").get_mut(at) {
            change(info);
        }
    };
    let session = &swarm.session;
    let Some(endpoint) = &session.webrtc else { return };
    let (ours, peer_id) = (binary(&swarm.info_hash), binary(&session.peer_id));
    let pending = Arc::new(Semaphore::new(PENDING));
    let mut seeding = *phase.borrow_and_update() == Phase::Seeding;
    let mut event = Some("started");
    let (mut failures, mut warned, mut retiring) = (0u32, false, false);
    // How often in a row the tracker answered an announce.
    let mut answers = 0u32;
    loop {
        update(&|info| info.state = TrackerState::Announcing);
        let connected = timeout(CONNECT_TIMEOUT, connect(&url, session.policy.allow_private_addresses)).await;
        let mut socket = match connected.unwrap_or(Err(tracker::Error::Timeout)) {
            Ok(socket) => Some(socket),
            Err(error) => {
                match std::mem::replace(&mut warned, true) {
                    false => warn!(url, %error, "tracker connection failed"),
                    true => debug!(url, %error, "tracker connection failed again"),
                }
                update(&|info| (info.state, info.error, info.last_announce) = (TrackerState::Failed, Some(clean(&error.to_string())), Some(SystemTime::now())));
                None
            }
        };
        let mut offers: HashMap<[u8; 20], Offer> = HashMap::new();
        let mut interval = DEFAULT_INTERVAL;
        let mut announce = true;
        let mut announced = Instant::now();
        let mut introduced = 0u32;
        while let Some(tracker) = &mut socket {
            if announce {
                // Offers the tracker found no taker for end here.
                offers.clear();
                let stopping = event == Some("stopped");
                let wanted = if seeding || stopping { 0 } else { OFFERS.min(pending.available_permits()) };
                let mut made = Vec::new();
                for _ in 0..wanted {
                    let (opened, open) = oneshot::channel();
                    let Ok(permit) = pending.clone().try_acquire_owned() else { break };
                    let held = Held::default();
                    let Ok((offer, answer)) = endpoint.offer(opened, held.clone()) else { break };
                    let id: [u8; 20] = rand::random();
                    made.push(json!({ "offer": { "type": "offer", "sdp": offer }, "offer_id": binary(&id) }));
                    offers.insert(id, Offer { answer, open, pending: permit, held });
                }
                let [uploaded, downloaded, left] = (swarm.numbers)();
                let mut message = json!({
                    "action": "announce",
                    "info_hash": ours,
                    "peer_id": peer_id,
                    "numwant": made.len(),
                    "uploaded": uploaded,
                    "downloaded": downloaded,
                    "left": left,
                    "offers": made,
                });
                if let Some(event) = event {
                    message["event"] = event.into();
                }
                let sent = timeout(STOP_ANNOUNCE_TIMEOUT, tracker.send(Frame::text(message.to_string()))).await;
                if stopping {
                    let _ = timeout(STOP_ANNOUNCE_TIMEOUT, tracker.close(None)).await;
                    return;
                }
                if !matches!(sent, Ok(Ok(()))) {
                    break;
                }
                (event, announce, announced, introduced) = (None, false, Instant::now(), 0);
                let (now, next) = (SystemTime::now(), SystemTime::now() + interval);
                update(&|info| (info.last_announce, info.next_announce) = (Some(now), Some(next)));
            }
            let text = tokio::select! {
                frame = tracker.next() => match frame {
                    Some(Ok(Frame::Text(text))) => text,
                    Some(Ok(Frame::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => continue,
                },
                _ = tokio::time::sleep(interval.saturating_sub(announced.elapsed())) => {
                    announce = true;
                    continue;
                }
                // An early announce on request, but not more than one a minute.
                _ = swarm.reannounce.notified() => {
                    announce = announced.elapsed() >= MIN_ANNOUNCE_INTERVAL;
                    continue;
                }
                changed = phase.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    match *phase.borrow_and_update() {
                        Phase::Stopped => event = Some("stopped"),
                        Phase::Seeding if !seeding => (seeding, event) = (true, Some("completed")),
                        Phase::Downloading => seeding = false,
                        Phase::Seeding => {}
                    }
                    announce = true;
                    continue;
                }
                _ = &mut retired, if !retiring => {
                    (retiring, event, announce) = (true, Some("stopped"), true);
                    continue;
                }
            };
            let Ok(message) = serde_json::from_str::<Value>(&text) else { continue };
            let before = introduced;
            if let Some(reason) = message.get("failure reason").and_then(Value::as_str) {
                debug!(url, reason, "the tracker refuses the announce");
                update(&|info| (info.state, info.error) = (TrackerState::Failed, Some(clean(&format!("tracker reported failure: {reason}")))));
                continue;
            }
            if bytes20(message.get("info_hash")) != Some(swarm.info_hash) {
                continue;
            }
            if let Some(seconds) = message.get("interval").and_then(Value::as_u64) {
                interval = Duration::from_secs(seconds).clamp(MIN_ANNOUNCE_INTERVAL, MAX_ANNOUNCE_INTERVAL);
                let count = |key: &str| message.get(key).and_then(Value::as_u64).and_then(|count| u32::try_from(count).ok());
                let (seeders, leechers) = (count("complete"), count("incomplete"));
                let next = SystemTime::now() + interval.saturating_sub(announced.elapsed());
                (failures, warned) = (0, false);
                // One that was moved for failing and answers again goes back.
                answers += 1;
                if swarm.away && answers == PROMOTE_AFTER && session.failing_trackers.moves == tracker::Moves::Promote {
                    let _ = events.send(Event::Promote(url.clone())).await;
                }
                update(&|info| {
                    (info.state, info.error, info.next_announce) = (TrackerState::Working, None, Some(next));
                    (info.seeders, info.leechers) = (seeders.or(info.seeders), leechers.or(info.leechers));
                    info.peers = Some(info.peers.unwrap_or(0));
                });
            }
            let description = |key: &str| message.get(key).and_then(|described| described.get("sdp")).and_then(Value::as_str);
            let from = bytes20(message.get("peer_id")).filter(|from| *from != session.peer_id);
            // Another peer's offer: taken while there is room for the
            // connection, and none with that peer made or in the making.
            if let (Some(offer), Some(offer_id), Some(from)) = (description("offer"), message.get("offer_id"), from)
                && let Ok(permit) = pending.clone().try_acquire_owned()
                && let Some(slot) = session.slot()
                && let Some(meeting) = endpoint.meet(swarm.info_hash, from, Stage::Answered)
            {
                let (opened, open) = oneshot::channel();
                match endpoint.answer(offer, opened, Arc::new(Mutex::new(Some(meeting)))) {
                    Ok(answer) => {
                        let reply = json!({
                            "action": "announce",
                            "info_hash": ours,
                            "peer_id": peer_id,
                            "to_peer_id": binary(&from),
                            "answer": { "type": "answer", "sdp": answer },
                            "offer_id": offer_id,
                        });
                        if !matches!(timeout(STOP_ANNOUNCE_TIMEOUT, tracker.send(Frame::text(reply.to_string()))).await, Ok(Ok(()))) {
                            break;
                        }
                        tokio::spawn(hand_over(open, false, slot, permit, events.clone()));
                        introduced += 1;
                    }
                    Err(error) => debug!(url, %error, "an offer was not taken"),
                }
            }
            // The answer to one of our offers. From a peer there is a
            // connection with it is left, and the offer dropped, with one
            // exception: where that connection is in the making by the
            // peer's own offer, each side may have answered the other at
            // the same moment, and leaving both would leave none.
            if let (Some(answer), Some(offer_id), Some(from)) = (description("answer"), bytes20(message.get("offer_id")), from)
                && let Some(offer) = offers.remove(&offer_id)
                && matches!(endpoint.met(swarm.info_hash, from), None | Some(Stage::Answered))
                && let Some(slot) = session.slot()
                && {
                    *offer.held.lock().expect("meeting lock") = endpoint.meet(swarm.info_hash, from, Stage::Offered);
                    offer.answer.send(answer.to_owned()).is_ok()
                }
            {
                tokio::spawn(hand_over(offer.open, true, slot, offer.pending, events.clone()));
                introduced += 1;
            }
            // The peers met since the last announce, while there are any.
            if introduced != before {
                update(&|info| info.peers = Some(introduced));
            }
        }
        if socket.is_some() {
            debug!(url, "the connection to the tracker ended");
            update(&|info| (info.state, info.error) = (TrackerState::Failed, Some("the connection to the tracker ended".to_owned())));
        }
        // Not connected: there is nobody to tell of a stop, and the next
        // attempt waits a minute, then two, four and so on.
        failures += 1;
        answers = 0;
        if failures == DEMOTE_AFTER && session.failing_trackers.moves != tracker::Moves::Off {
            let _ = events.send(Event::Demote(url.clone())).await;
        }
        let wait = (MIN_ANNOUNCE_INTERVAL * 2u32.saturating_pow((failures - 1).min(8))).min(MAX_ANNOUNCE_INTERVAL);
        let next = SystemTime::now() + wait;
        update(&|info| info.next_announce = Some(next));
        let sleep = tokio::time::sleep(wait);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                // On request it is tried early once, not while it keeps failing.
                _ = swarm.reannounce.notified() => {
                    if failures <= 1 {
                        break;
                    }
                }
                changed = phase.changed() => {
                    if changed.is_err() || *phase.borrow_and_update() == Phase::Stopped {
                        return;
                    }
                    seeding = *phase.borrow() == Phase::Seeding;
                }
                _ = &mut retired => return,
            }
        }
    }
}

/// Meets peers through a link's WebSocket trackers while its metadata is
/// looked for: those peers are handed to `events` like a torrent's, and
/// the tasks end with what is returned.
pub(crate) fn for_link(trackers: &[String], info_hash: [u8; 20], session: &Arc<SessionInner>, events: &mpsc::Sender<Event>) -> JoinSet<()> {
    let mut tasks = JoinSet::new();
    if session.webrtc.is_none() {
        return tasks;
    }
    for url in trackers.iter().filter(|url| tracker::is_websocket(url) && tracker::check_url(url).is_ok()) {
        // The size is unknown until the metadata arrives.
        let numbers = Box::new(|| [0, 0, 1]);
        let swarm = Swarm { info_hash, session: session.clone(), numbers, reannounce: Arc::default(), away: false };
        let (url, events) = (url.clone(), events.clone());
        tasks.spawn(async move {
            // Nothing of a torrent is there yet: no list of trackers to
            // keep, no phase that changes, and no end but the task's.
            let status = Arc::new(Mutex::new(Vec::new()));
            let (_phase, phase) = watch::channel(Phase::Downloading);
            let (_retire, retired) = oneshot::channel();
            signal_loop(url, 0, status, swarm, events, phase, retired).await;
        });
    }
    tasks
}
