//! Tracker announces over HTTP (BEP 3, BEP 23) and UDP (BEP 15).
//!
//! Tracker responses are untrusted: sizes are bounded and every field is
//! validated before use.

use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::limiter::RateLimiter;

use reqwest::Url;
use tokio::net::UdpSocket;
use tokio::time::timeout;

use crate::bencode::{self, Value};

const MAX_HTTP_RESPONSE: usize = 2 * 1024 * 1024;
/// A torrent file fetched from an address a magnet link names, at most.
const MAX_TORRENT_FILE: usize = 16 * 1024 * 1024;
const NUM_WANT: u32 = 200;
const UDP_PROTOCOL_ID: u64 = 0x0417_2710_1980;
/// The BEP 15 timeout is `15 * 2^n` seconds; two attempts stay within the
/// one-minute lifetime of a connection ID.
const UDP_ATTEMPTS: u32 = 2;
const UDP_BASE_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_INTERVAL: Duration = Duration::from_secs(1800);

/// The `event` of an announce (BEP 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// A regular announce at the tracker's interval.
    None,
    /// The first announce of a torrent.
    Started,
    /// The download has just completed.
    Completed,
    /// The torrent is being stopped and takes no further part in the swarm.
    Stopped,
}

/// What an announce tells the tracker.
#[derive(Debug, Clone)]
pub struct AnnounceRequest {
    /// The torrent's info-hash.
    pub info_hash: [u8; 20],
    /// This client's peer id.
    pub peer_id: [u8; 20],
    /// The port this client accepts peer connections on.
    pub port: u16,
    /// Bytes uploaded since the `Started` event.
    pub uploaded: u64,
    /// Bytes downloaded since the `Started` event.
    pub downloaded: u64,
    /// Bytes still to download.
    pub left: u64,
    /// What the announce is for.
    pub event: Event,
    /// Asks HTTP trackers for peers that accept obfuscated connections only.
    pub require_encryption: bool,
}

/// What a tracker answers to an announce.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AnnounceResponse {
    /// How long to wait before the next regular announce.
    pub interval: Duration,
    /// Addresses of peers in the swarm.
    pub peers: Vec<SocketAddr>,
    /// How many peers the tracker knows with and without the whole
    /// torrent, if it says.
    pub seeders: Option<u32>,
    /// Peers without the whole torrent, if the tracker says.
    pub leechers: Option<u32>,
}

/// What a tracker says about a torrent's swarm when asked (a "scrape").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Scrape {
    /// Peers with the whole torrent.
    pub seeders: u32,
    /// Peers without the whole torrent.
    pub leechers: u32,
    /// How many times the tracker saw a download complete.
    pub completed: u32,
}

/// Longest tracker URL accepted from a user.
const MAX_URL_LENGTH: usize = 2048;

/// Whether `url` is the address of a WebSocket tracker, which introduces
/// peers over WebRTC and returns no addresses.
pub(crate) fn is_websocket(url: &str) -> bool {
    Url::parse(url).is_ok_and(|parsed| matches!(parsed.scheme(), "ws" | "wss"))
}

/// What a session does about trackers that keep failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Moves {
    /// Nothing: every tracker stays in the tier it was given.
    Off,
    /// One that fails three times in a row is moved a tier later.
    Demote,
    /// Besides, one that was moved is asked now and then whether it
    /// works again, and after three answers in a row goes back to the
    /// tier it came from.
    #[default]
    Promote,
}

/// How a session treats trackers that keep failing: see
/// [`Settings::failing_trackers`](crate::session::Settings::failing_trackers).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Failing {
    /// Whether such trackers are moved, and back.
    pub moves: Moves,
    /// How long after a tracker was moved it is first asked again. Each
    /// time it fails the wait doubles, up to `probe_longest`.
    pub probe_first: Duration,
    /// The longest wait between two such questions, and no shorter than
    /// a minute. A tracker that answers is asked again when it says,
    /// but no later than this.
    pub probe_longest: Duration,
    /// Whether the trackers of private torrents are asked beside the one
    /// of their tier that answers: to see that one that failed fails
    /// again, and that one that was moved works again. For a while two
    /// trackers of a tier then hear of the torrent, which the operators
    /// of some private trackers do not want. Without it, such a tracker
    /// moves only by announces that were due anyway.
    pub probe_private: bool,
}

impl Default for Failing {
    fn default() -> Self {
        Failing { moves: Moves::default(), probe_first: Duration::from_secs(5 * 60), probe_longest: Duration::from_secs(60 * 60), probe_private: false }
    }
}

/// Moves a tracker back into the tier it came from: `home` are the tiers
/// as they were before any tracker was moved, `away` the trackers that
/// are not where `home` has them. It joins those of its tier that are
/// still there, at the end; if none is, it gets a tier of its own where
/// that tier was. Returns whether anything changed.
pub fn promote(tiers: &mut Vec<Vec<String>>, home: &[Vec<String>], away: &[String], url: &str) -> bool {
    let Some(at_home) = home.iter().position(|tier| tier.iter().any(|other| other == url)) else { return false };
    if !tiers.iter().flatten().any(|other| other == url) {
        return false;
    }
    let before = tiers.clone();
    for tier in tiers.iter_mut() {
        tier.retain(|other| other != url);
    }
    // Where a tracker has its home, if it is there at the moment.
    let settled = |other: &String| (other != url && !away.contains(other)).then(|| home.iter().position(|tier| tier.contains(other))).flatten();
    match tiers.iter().position(|tier| tier.iter().any(|other| settled(other) == Some(at_home))) {
        Some(tier) => tiers[tier].push(url.to_owned()),
        None => {
            let later = tiers.iter().position(|tier| tier.iter().any(|other| settled(other).is_some_and(|theirs| theirs > at_home)));
            tiers.insert(later.unwrap_or(tiers.len()), vec![url.to_owned()]);
        }
    }
    tiers.retain(|tier| !tier.is_empty());
    *tiers != before
}

/// What is left of the memory of moved trackers when the tiers are set
/// by hand, from `before` to `after`: the tiers that count as home from
/// then on, and the trackers that are away from them. Where the hand put
/// a tracker is where it belongs. A tracker that was moved for failing
/// stays one that may go back only if the hand left it alone: it is
/// still there, and before, beside and after the same others (of those
/// that both arrangements name).
pub fn rearrange(before: &[Vec<String>], after: &[Vec<String>], home: &[Vec<String>], away: &[String]) -> (Vec<Vec<String>>, Vec<String>) {
    let at = |tiers: &[Vec<String>], url: &String| tiers.iter().position(|tier| tier.contains(url));
    let named = |tiers: &[Vec<String>], url: &String| at(tiers, url).is_some();
    // Whether a tracker is before, beside or after every other as it was,
    // of those that both arrangements name.
    let alone = |url: &String| {
        let (Some(was), Some(is)) = (at(before, url), at(after, url)) else { return false };
        before.iter().flatten().all(|other| match (at(before, other), at(after, other)) {
            (Some(theirs_was), Some(theirs_is)) => theirs_was.cmp(&was) == theirs_is.cmp(&is),
            _ => true,
        })
    };
    let mut candidates: Vec<String> = away.iter().filter(|url| alone(url)).cloned().collect();
    // Home is the new arrangement with those trackers where they came from.
    let old: Vec<Vec<String>> =
        home.iter().map(|tier| tier.iter().filter(|url| named(after, url)).cloned().collect()).filter(|tier: &Vec<String>| !tier.is_empty()).collect();
    let (mut home, mut still) = (after.to_vec(), Vec::new());
    while let Some(url) = candidates.first().cloned() {
        if promote(&mut home, &old, &candidates, &url) {
            still.push(url);
        }
        candidates.remove(0);
    }
    (home, still)
}

/// Moves a tracker one tier later, to the end of that tier, and takes
/// away the tier it leaves empty. Returns whether anything changed:
/// nothing does for a tracker of the last tier or one the tiers do not
/// name. A torrent does this to a tracker that keeps failing (see
/// [`Torrent::take_tracker_moves`](crate::torrent::Torrent::take_tracker_moves)).
pub fn demote(tiers: &mut Vec<Vec<String>>, url: &str) -> bool {
    let Some(from) = tiers.iter().position(|tier| tier.iter().any(|other| other == url)) else { return false };
    if from + 1 >= tiers.len() {
        return false;
    }
    tiers[from].retain(|other| other != url);
    if !tiers[from + 1].iter().any(|other| other == url) {
        tiers[from + 1].push(url.to_owned());
    }
    tiers.retain(|tier| !tier.is_empty());
    true
}

/// Whether `url` is a tracker address this client can announce to. That
/// of a WebSocket tracker is one if the crate is built with its `webrtc`
/// feature; a session uses it only where its settings ask for such peers.
pub fn check_url(url: &str) -> Result<(), Error> {
    let parsed = Url::parse(url).map_err(|_| Error::UnsupportedUrl)?;
    let websocket = matches!(parsed.scheme(), "ws" | "wss");
    if websocket && !cfg!(feature = "webrtc") {
        return Err(Error::WebSocket);
    }
    let supported = websocket || matches!(parsed.scheme(), "http" | "https" | "udp");
    let plain = parsed.username().is_empty() && parsed.password().is_none();
    match supported && plain && parsed.host_str().is_some() && url.len() <= MAX_URL_LENGTH {
        true => Ok(()),
        false => Err(Error::UnsupportedUrl),
    }
}

/// Why a tracker request failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The URL does not parse, has a scheme that is not a tracker's (`http`, `https`, `udp`, `ws`, `wss`),
    /// carries credentials, has no host or is too long.
    #[error("unsupported tracker URL")]
    UnsupportedUrl,
    /// Such trackers introduce peers that speak WebRTC, as browsers do,
    /// and the session does not meet such peers.
    #[error("not used: WebSocket trackers introduce peers over WebRTC (WebTorrent), which is switched off")]
    WebSocket,
    /// The tracker's address, or one it redirects to, is not public and the [`Policy`] forbids such addresses.
    #[error("tracker address is not public and the policy forbids it")]
    Blocked,
    /// The HTTP request failed or was answered with an error status.
    #[error("the request failed: {0}")]
    Http(HttpError),
    /// A socket operation failed.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// No answer came in time.
    #[error("tracker did not respond in time")]
    Timeout,
    /// The tracker answered with the failure reason given.
    #[error("tracker reported failure: {0}")]
    Failure(String),
    /// The answer could not be understood; the text says which part.
    #[error("malformed tracker response: {0}")]
    Malformed(&'static str),
    /// A server of files (a web seed) did not send what was asked of it;
    /// the text says how.
    #[error("{0}")]
    Served(&'static str),
}

/// How an HTTP request failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
#[non_exhaustive]
pub struct HttpError {
    /// The status the server answered with, if it answered.
    pub status: Option<u16>,
    /// What went wrong, in the words of the innermost cause.
    pub message: String,
}

/// The error of the HTTP library as this crate reports it.
fn http_error(error: reqwest::Error) -> Error {
    Error::Http(HttpError { status: error.status().map(|status| status.as_u16()), message: cause(&error) })
}

/// What went wrong with a request, in the words of its innermost cause:
/// a certificate that is not trusted or has run out, a refused connection.
/// The request's address is left out; it is long and shown beside it.
fn cause(error: &reqwest::Error) -> String {
    if let Some(status) = error.status() {
        return format!("status {status}");
    }
    let mut innermost: &dyn std::error::Error = error;
    let mut nested = false;
    while let Some(next) = innermost.source() {
        (innermost, nested) = (next, true);
    }
    match nested {
        // (The resolver's own words are those of a C library.)
        true if innermost.to_string().contains("failed to lookup address information") => "the name of its host could not be found".to_owned(),
        true => innermost.to_string(),
        false if error.is_timeout() => "no answer in time".to_owned(),
        false => error.to_string().split(" for url (").next().unwrap_or_default().to_owned(),
    }
}

/// Which tracker addresses may be contacted. Tracker URLs come from torrent
/// files, which are untrusted: without this restriction a torrent could make
/// the host send requests to services on its own network.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Policy {
    /// Allow loopback, private, link-local and similar non-public addresses.
    pub allow_private_addresses: bool,
}

impl Policy {
    /// The same policy with addresses that are not public allowed or not.
    pub fn with_private_addresses(mut self, allow: bool) -> Self {
        self.allow_private_addresses = allow;
        self
    }
}

/// Announces to trackers while enforcing a [`Policy`]. The check is applied
/// to the addresses actually connected to, including after DNS resolution
/// and HTTP redirects.
pub struct Client {
    http: reqwest::Client,
    policy: Policy,
}

impl Client {
    /// A client that keeps to `policy`. Fails only if the HTTP client cannot be set up.
    pub fn new(policy: Policy) -> Result<Self, Error> {
        let allow_private = policy.allow_private_addresses;
        let redirects = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 3 {
                attempt.error("too many redirects")
            } else if !allow_private && literal_ip(attempt.url()).is_some_and(|ip| !is_public(ip)) {
                attempt.error("redirect to a non-public address")
            } else {
                attempt.follow()
            }
        });
        let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(30)).redirect(redirects);
        if !allow_private {
            builder = builder.dns_resolver(Arc::new(PublicOnlyResolver));
        }
        Ok(Client { http: builder.build().map_err(http_error)?, policy })
    }

    /// Announces to a single tracker URL, dispatching on its scheme.
    pub async fn announce(&self, url: &str, request: &AnnounceRequest) -> Result<AnnounceResponse, Error> {
        let parsed = Url::parse(url).map_err(|_| Error::UnsupportedUrl)?;
        let allow_private = self.policy.allow_private_addresses;
        match parsed.scheme() {
            "http" | "https" => {
                if !allow_private && literal_ip(&parsed).is_some_and(|ip| !is_public(ip)) {
                    return Err(Error::Blocked);
                }
                announce_http(&self.http, url, request).await
            }
            "udp" => announce_udp(&parsed, request, allow_private).await,
            _ => Err(Error::UnsupportedUrl),
        }
    }
}

impl Client {
    /// Asks a tracker for the size of a torrent's swarm without announcing.
    /// HTTP trackers offer this only where the last part of the announce
    /// address begins with `announce`; others are `UnsupportedUrl`.
    pub async fn scrape(&self, url: &str, info_hash: &[u8; 20]) -> Result<Scrape, Error> {
        let parsed = Url::parse(url).map_err(|_| Error::UnsupportedUrl)?;
        let allow_private = self.policy.allow_private_addresses;
        match parsed.scheme() {
            "http" | "https" => {
                if !allow_private && literal_ip(&parsed).is_some_and(|ip| !is_public(ip)) {
                    return Err(Error::Blocked);
                }
                let address = scrape_url(url).ok_or(Error::UnsupportedUrl)?;
                let separator = if address.contains('?') { '&' } else { '?' };
                let full = format!("{address}{separator}info_hash={}", percent_encode(info_hash));
                parse_http_scrape(&fetch_http(&self.http, &full).await?, info_hash)
            }
            "udp" => {
                let (socket, connection_id, _) = udp_connect(&parsed, allow_private).await?;
                let transaction: u32 = rand::random();
                let mut packet = Vec::with_capacity(36);
                packet.extend_from_slice(&connection_id);
                packet.extend_from_slice(&2u32.to_be_bytes());
                packet.extend_from_slice(&transaction.to_be_bytes());
                packet.extend_from_slice(info_hash);
                let reply = udp_exchange(&socket, &packet, 2, transaction).await?;
                let counts = reply.get(8..20).ok_or(Error::Malformed("scrape response"))?;
                let count = |at: usize| u32::from_be_bytes(counts[at..at + 4].try_into().expect("4 bytes"));
                Ok(Scrape { seeders: count(0), completed: count(4), leechers: count(8) })
            }
            _ => Err(Error::UnsupportedUrl),
        }
    }
}

/// The scrape address that goes with an HTTP announce address, by the
/// usual convention: `…/announce…` becomes `…/scrape…`.
fn scrape_url(announce: &str) -> Option<String> {
    let (path, query) = announce.split_once('?').map_or((announce, None), |(path, query)| (path, Some(query)));
    let (base, last) = path.rsplit_once('/')?;
    let rest = last.strip_prefix("announce")?;
    Some(format!("{base}/scrape{rest}{}", query.map(|query| format!("?{query}")).unwrap_or_default()))
}

fn parse_http_scrape(body: &[u8], info_hash: &[u8; 20]) -> Result<Scrape, Error> {
    let root = bencode::decode(body).map_err(|_| Error::Malformed("not bencode"))?;
    let root = root.as_dict().ok_or(Error::Malformed("not a dictionary"))?;
    if let Some(reason) = root.get("failure reason").and_then(Value::as_bytes) {
        return Err(Error::Failure(String::from_utf8_lossy(reason).into_owned()));
    }
    let entry = root
        .get("files")
        .and_then(Value::as_dict)
        .and_then(|files| files.get(info_hash))
        .and_then(Value::as_dict)
        .ok_or(Error::Malformed("the torrent is not in the scrape"))?;
    let count = |key| entry.get(key).and_then(Value::as_int).and_then(|n| u32::try_from(n).ok()).unwrap_or(0);
    Ok(Scrape { seeders: count("complete"), leechers: count("incomplete"), completed: count("downloaded") })
}

/// Longest a web seed may stay silent, before its answer and within it.
const WEB_SEED_SILENCE: Duration = Duration::from_secs(60);
/// The slowest a web seed may be on the whole, in bytes per second; its
/// answer may take two minutes and the time its length takes at this
/// rate, not counting what the caller spends on each part.
const WEB_SEED_SLOWEST: u64 = 16 * 1024;

impl Client {
    /// Fetches `length` bytes from `start` of the file at `url`, for a web
    /// Fetches a torrent file a magnet link names, up to `MAX_TORRENT_FILE`
    /// bytes. The same restrictions apply as for trackers.
    pub(crate) async fn fetch_file(&self, url: &str) -> Result<Vec<u8>, Error> {
        let parsed = Url::parse(url).map_err(|_| Error::UnsupportedUrl)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(Error::UnsupportedUrl);
        }
        if !self.policy.allow_private_addresses && literal_ip(&parsed).is_some_and(|ip| !is_public(ip)) {
            return Err(Error::Blocked);
        }
        let fetch = async {
            let mut response = self.http.get(parsed).send().await.map_err(http_error)?.error_for_status().map_err(http_error)?;
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(http_error)? {
                if body.len() + chunk.len() > MAX_TORRENT_FILE {
                    return Err(Error::Malformed("response too large"));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(body)
        };
        tokio::time::timeout(Duration::from_secs(60), fetch).await.map_err(|_| Error::Timeout)?
    }

    /// seed. The same restrictions apply as for trackers, and the answer
    /// must be exactly that range.
    /// `received` is called with the size of each part as it arrives, and
    /// the next is read only when the `limits` allow that much.
    pub(crate) async fn fetch_range(
        &self,
        url: &str,
        start: u64,
        length: usize,
        limits: &[&RateLimiter],
        received: &(dyn Fn(usize) + Sync),
    ) -> Result<Vec<u8>, Error> {
        self.fetch_range_within(url, start, length, WEB_SEED_SILENCE, limits, received).await
    }

    async fn fetch_range_within(
        &self,
        url: &str,
        start: u64,
        length: usize,
        silence: Duration,
        limits: &[&RateLimiter],
        received: &(dyn Fn(usize) + Sync),
    ) -> Result<Vec<u8>, Error> {
        let parsed = Url::parse(url).map_err(|_| Error::UnsupportedUrl)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(Error::UnsupportedUrl);
        }
        if !self.policy.allow_private_addresses && literal_ip(&parsed).is_some_and(|ip| !is_public(ip)) {
            return Err(Error::Blocked);
        }
        let range = format!("bytes={start}-{}", start + length as u64 - 1);
        // A slow server is given the time a large piece needs, as long as
        // it keeps sending; one that falls silent is given up sooner.
        // The time spent waiting for the server is counted here, since a
        // rate limit of our own may hold the answer up for much longer.
        let whole = Duration::from_secs(120 + length as u64 / WEB_SEED_SLOWEST);
        let mut waited = Duration::ZERO;
        let request = self.http.get(parsed).header(reqwest::header::RANGE, range).timeout(Duration::from_secs(7 * 86400));
        let asked = Instant::now();
        let mut response =
            tokio::time::timeout(silence, request.send()).await.map_err(|_| Error::Timeout)?.map_err(http_error)?.error_for_status().map_err(http_error)?;
        waited += asked.elapsed();
        // A server that ignores the range sends the whole file from its
        // start, which is only right if that is what was asked for.
        let partial = response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        if !partial && start != 0 {
            return Err(Error::Served("the server does not support range requests"));
        }
        let mut body = Vec::with_capacity(length);
        loop {
            let asked = Instant::now();
            let Some(chunk) = tokio::time::timeout(silence, response.chunk()).await.map_err(|_| Error::Timeout)?.map_err(http_error)? else { break };
            waited += asked.elapsed();
            if waited > whole {
                return Err(Error::Timeout);
            }
            let part = chunk.len().min(length - body.len());
            received(part);
            for limit in limits {
                limit.acquire(part as u64).await;
            }
            if body.len() + chunk.len() > length {
                if partial {
                    return Err(Error::Served("more data than was asked for"));
                }
                body.extend_from_slice(&chunk[..length - body.len()]);
                break;
            }
            body.extend_from_slice(&chunk);
        }
        match body.len() == length {
            true => Ok(body),
            false => Err(Error::Served("less data than was asked for")),
        }
    }
}

/// The URL's host if it is an IP address literal rather than a name.
fn literal_ip(url: &Url) -> Option<IpAddr> {
    url.host_str()?.trim_matches(['[', ']']).parse().ok()
}

pub(crate) fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            let shared_nat = a == 100 && (64..128).contains(&b);
            !(a == 0 || v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_multicast() || v4.is_broadcast() || shared_nat)
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_public(v4.into()),
            None => {
                let first = v6.segments()[0];
                let unique_local = first & 0xfe00 == 0xfc00;
                let link_local = first & 0xffc0 == 0xfe80;
                !(v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() || unique_local || link_local)
            }
        },
    }
}

/// DNS resolver for the HTTP client that discards non-public addresses, so
/// that a tracker host name cannot point the client at an internal service.
struct PublicOnlyResolver;

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0)).await?.filter(|addr| is_public(addr.ip())).collect();
            if addrs.is_empty() {
                return Err(Box::new(Error::Blocked) as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

async fn announce_http(http: &reqwest::Client, url: &str, request: &AnnounceRequest) -> Result<AnnounceResponse, Error> {
    let mut full = String::from(url);
    full.push(if url.contains('?') { '&' } else { '?' });
    write!(
        full,
        "info_hash={}&peer_id={}&port={}&uploaded={}&downloaded={}&left={}&compact=1&numwant={NUM_WANT}",
        percent_encode(&request.info_hash),
        percent_encode(&request.peer_id),
        request.port,
        request.uploaded,
        request.downloaded,
        request.left,
    )
    .expect("writing to a String cannot fail");
    match request.event {
        Event::None => {}
        Event::Started => full.push_str("&event=started"),
        Event::Completed => full.push_str("&event=completed"),
        Event::Stopped => full.push_str("&event=stopped"),
    }
    // Obfuscated connections are always accepted, and may be insisted on.
    full.push_str(if request.require_encryption { "&supportcrypto=1&requirecrypto=1" } else { "&supportcrypto=1" });

    parse_http_response(&fetch_http(http, &full).await?)
}

/// Fetches a tracker's answer, up to the size limit.
async fn fetch_http(http: &reqwest::Client, url: &str) -> Result<Vec<u8>, Error> {
    let mut response = http.get(url).send().await.map_err(http_error)?.error_for_status().map_err(http_error)?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(http_error)? {
        if body.len() + chunk.len() > MAX_HTTP_RESPONSE {
            return Err(Error::Malformed("response too large"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn percent_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            write!(out, "%{b:02X}").expect("writing to a String cannot fail");
        }
    }
    out
}

fn parse_http_response(body: &[u8]) -> Result<AnnounceResponse, Error> {
    let root = bencode::decode(body).map_err(|_| Error::Malformed("not bencode"))?;
    let root = root.as_dict().ok_or(Error::Malformed("not a dictionary"))?;
    if let Some(reason) = root.get("failure reason").and_then(Value::as_bytes) {
        return Err(Error::Failure(String::from_utf8_lossy(reason).into_owned()));
    }

    let interval = root.get("interval").and_then(Value::as_int).and_then(|secs| u64::try_from(secs).ok()).map_or(DEFAULT_INTERVAL, Duration::from_secs);

    let mut peers = Vec::new();
    match root.get("peers") {
        Some(Value::Bytes(compact)) => peers.extend(compact_v4(compact)?),
        // The original, non-compact form: a list of dictionaries.
        Some(Value::List(list)) => peers.extend(list.iter().filter_map(|peer| {
            let peer = peer.as_dict()?;
            let ip: IpAddr = peer.get("ip")?.as_str()?.parse().ok()?;
            let port = u16::try_from(peer.get("port")?.as_int()?).ok()?;
            Some(SocketAddr::new(ip, port))
        })),
        Some(_) => return Err(Error::Malformed("peers")),
        None => {}
    }
    if let Some(compact) = root.get("peers6").and_then(Value::as_bytes) {
        peers.extend(compact_v6(compact)?);
    }
    peers.retain(|peer| peer.port() != 0);
    let count = |key| root.get(key).and_then(Value::as_int).and_then(|n| u32::try_from(n).ok());
    Ok(AnnounceResponse { interval, peers, seeders: count("complete"), leechers: count("incomplete") })
}

pub(crate) fn compact_v4(bytes: &[u8]) -> Result<impl Iterator<Item = SocketAddr> + '_, Error> {
    if !bytes.len().is_multiple_of(6) {
        return Err(Error::Malformed("compact IPv4 peer list"));
    }
    Ok(bytes.chunks_exact(6).map(|c| {
        let ip = Ipv4Addr::new(c[0], c[1], c[2], c[3]);
        SocketAddr::new(ip.into(), u16::from_be_bytes([c[4], c[5]]))
    }))
}

pub(crate) fn compact_v6(bytes: &[u8]) -> Result<impl Iterator<Item = SocketAddr> + '_, Error> {
    if !bytes.len().is_multiple_of(18) {
        return Err(Error::Malformed("compact IPv6 peer list"));
    }
    Ok(bytes.chunks_exact(18).map(|c| {
        let ip = Ipv6Addr::from(<[u8; 16]>::try_from(&c[..16]).expect("16 bytes"));
        SocketAddr::new(ip.into(), u16::from_be_bytes([c[16], c[17]]))
    }))
}

/// The peers in a UDP tracker's answer. Asked over IPv6 a tracker is to
/// answer with IPv6 peers of 18 bytes each (BEP 15), but trackers in wide
/// use answer with their IPv4 peers of 6 bytes whichever way they were
/// asked. So a list that is not one of whole IPv6 entries, or whose
/// entries are not addresses a peer on the Internet can have, is read as
/// IPv4.
fn udp_peers(over_ipv6: bool, bytes: &[u8]) -> Result<Vec<SocketAddr>, Error> {
    if !over_ipv6 {
        return Ok(compact_v4(bytes)?.collect());
    }
    // Global unicast addresses all begin with the bits 001 so far.
    let plausible = |peer: &SocketAddr| matches!(peer.ip(), IpAddr::V6(ip) if ip.octets()[0] & 0xe0 == 0x20);
    if let Ok(peers) = compact_v6(bytes) {
        let peers: Vec<SocketAddr> = peers.collect();
        if peers.iter().all(plausible) {
            return Ok(peers);
        }
    }
    match compact_v4(bytes) {
        Ok(peers) => Ok(peers.collect()),
        Err(_) => Err(Error::Malformed("compact IPv6 peer list")),
    }
}

/// Opens a socket to a UDP tracker and obtains a connection id from it.
async fn udp_connect(url: &Url, allow_private: bool) -> Result<(UdpSocket, [u8; 8], SocketAddr), Error> {
    let host = url.host_str().ok_or(Error::UnsupportedUrl)?.trim_matches(['[', ']']);
    let port = url.port().ok_or(Error::UnsupportedUrl)?;
    let tracker = tokio::net::lookup_host((host, port)).await?.find(|addr| allow_private || is_public(addr.ip())).ok_or(Error::Blocked)?;

    let local: SocketAddr = match tracker {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let socket = UdpSocket::bind(local).await?;
    socket.connect(tracker).await?;

    let transaction: u32 = rand::random();
    let mut packet = Vec::with_capacity(16);
    packet.extend_from_slice(&UDP_PROTOCOL_ID.to_be_bytes());
    packet.extend_from_slice(&0u32.to_be_bytes());
    packet.extend_from_slice(&transaction.to_be_bytes());
    let reply = udp_exchange(&socket, &packet, 0, transaction).await?;
    let connection_id = reply.get(8..16).ok_or(Error::Malformed("connect response"))?;
    Ok((socket, connection_id.try_into().expect("8 bytes"), tracker))
}

async fn announce_udp(url: &Url, request: &AnnounceRequest, allow_private: bool) -> Result<AnnounceResponse, Error> {
    let (socket, connection_id, tracker) = udp_connect(url, allow_private).await?;
    let connection_id = &connection_id[..];

    let transaction: u32 = rand::random();
    let event: u32 = match request.event {
        Event::None => 0,
        Event::Completed => 1,
        Event::Started => 2,
        Event::Stopped => 3,
    };
    let mut packet = Vec::with_capacity(98);
    packet.extend_from_slice(connection_id);
    packet.extend_from_slice(&1u32.to_be_bytes());
    packet.extend_from_slice(&transaction.to_be_bytes());
    packet.extend_from_slice(&request.info_hash);
    packet.extend_from_slice(&request.peer_id);
    packet.extend_from_slice(&request.downloaded.to_be_bytes());
    packet.extend_from_slice(&request.left.to_be_bytes());
    packet.extend_from_slice(&request.uploaded.to_be_bytes());
    packet.extend_from_slice(&event.to_be_bytes());
    packet.extend_from_slice(&0u32.to_be_bytes()); // IP address: let the tracker use the source
    packet.extend_from_slice(&rand::random::<u32>().to_be_bytes()); // key
    packet.extend_from_slice(&NUM_WANT.to_be_bytes());
    packet.extend_from_slice(&request.port.to_be_bytes());
    let reply = udp_exchange(&socket, &packet, 1, transaction).await?;

    let header = reply.get(8..20).ok_or(Error::Malformed("announce response"))?;
    let interval = u32::from_be_bytes(header[..4].try_into().expect("4 bytes"));
    let mut peers = udp_peers(tracker.is_ipv6(), &reply[20..])?;
    peers.retain(|peer| peer.port() != 0);
    let count = |at: usize| Some(u32::from_be_bytes(header[at..at + 4].try_into().expect("4 bytes")));
    Ok(AnnounceResponse { interval: Duration::from_secs(interval.into()), peers, leechers: count(4), seeders: count(8) })
}

/// Sends `packet` and waits for the reply carrying `transaction`, retrying
/// with exponential back-off. Returns the whole reply datagram.
async fn udp_exchange(socket: &UdpSocket, packet: &[u8], action: u32, transaction: u32) -> Result<Vec<u8>, Error> {
    let mut buf = vec![0u8; 4096];
    for attempt in 0..UDP_ATTEMPTS {
        socket.send(packet).await?;
        let matching_reply = async {
            loop {
                let n = socket.recv(&mut buf).await?;
                if n >= 8 && buf[4..8] == transaction.to_be_bytes() {
                    return Ok::<usize, std::io::Error>(n);
                }
            }
        };
        let Ok(received) = timeout(UDP_BASE_TIMEOUT * 2u32.pow(attempt), matching_reply).await else {
            continue;
        };
        let n = received?;
        return match u32::from_be_bytes(buf[..4].try_into().expect("4 bytes")) {
            3 => Err(Error::Failure(String::from_utf8_lossy(&buf[8..n]).into_owned())),
            a if a == action => {
                buf.truncate(n);
                Ok(buf)
            }
            _ => Err(Error::Malformed("unexpected action")),
        };
    }
    Err(Error::Timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A web seed that sends slowly is waited for, however long the whole
    /// takes; one that stops sending is given up after the silence allowed.
    #[tokio::test]
    async fn waits_for_a_slow_web_seed_but_not_for_a_silent_one() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        // Eight parts of the answer, 100 ms apart; the second time only four.
        tokio::spawn(async move {
            for parts in [8, 4] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut asked = [0u8; 1024];
                let _ = stream.read(&mut asked).await.unwrap();
                stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 800\r\n\r\n").await.unwrap();
                for _ in 0..parts {
                    stream.write_all(&[7u8; 100]).await.unwrap();
                    stream.flush().await.unwrap();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        });
        let client = Client::new(Policy { allow_private_addresses: true }).unwrap();
        let silence = Duration::from_millis(400);
        // The whole takes twice the silence allowed, and arrives.
        // Each part is reported as it comes, and the next waits for that.
        let parts = std::sync::Mutex::new(Vec::new());
        // A limit of 2000 bytes a second, which 800 bytes do not reach.
        let limit = RateLimiter::new(2000);
        let fetched = client.fetch_range_within(&url, 0, 800, silence, &[&limit], &|part| parts.lock().unwrap().push(part)).await;
        assert_eq!(fetched.unwrap(), vec![7u8; 800]);
        let parts = parts.into_inner().unwrap();
        assert!(parts.len() > 1 && parts.iter().sum::<usize>() == 800, "{parts:?}");
        let began = std::time::Instant::now();
        assert!(matches!(client.fetch_range_within(&url, 0, 800, silence, &[], &|_| {}).await, Err(Error::Timeout)));
        assert!(began.elapsed() < Duration::from_secs(2), "given up after the silence, not at the end of the request");
    }

    fn request() -> AnnounceRequest {
        AnnounceRequest {
            info_hash: [0xaa; 20],
            peer_id: *b"-AT0001-abcdefghijkl",
            port: 6881,
            uploaded: 1,
            downloaded: 2,
            left: 3,
            event: Event::Started,
            require_encryption: false,
        }
    }

    #[test]
    fn percent_encodes_binary_values() {
        assert_eq!(percent_encode(b"aZ9-._~"), "aZ9-._~");
        assert_eq!(percent_encode(&[0x00, 0x20, 0xff, b'/']), "%00%20%FF%2F");
    }

    #[test]
    fn parses_compact_http_response() {
        let body = b"d8:intervali900e5:peers12:\x0a\x00\x00\x01\x1a\xe1\x0a\x00\x00\x02\x00\x006:peers618:\x20\x01\x0d\xb8\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x1a\xe2e";
        let response = parse_http_response(body).unwrap();
        assert_eq!(response.interval, Duration::from_secs(900));
        assert_eq!(response.peers, ["10.0.0.1:6881".parse().unwrap(), "[2001:db8::1]:6882".parse::<SocketAddr>().unwrap()], "the peer with port 0 is dropped");
    }

    /// A tracker asked over IPv6 may answer with IPv4 peers all the same.
    #[test]
    fn reads_ipv4_peers_from_a_tracker_asked_over_ipv6() {
        let v6 = b"\x20\x01\x0d\xb8\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x1a\xe1";
        assert_eq!(udp_peers(true, v6).unwrap(), ["[2001:db8::1]:6881".parse::<SocketAddr>().unwrap()]);
        // Seven IPv4 peers are no whole number of IPv6 ones.
        let mut v4 = Vec::new();
        (1..=7u8).for_each(|n| v4.extend_from_slice(&[192, 0, 2, n, 0x1a, 0xe1]));
        let peers = udp_peers(true, &v4).unwrap();
        assert_eq!((peers.len(), peers[6]), (7, "192.0.2.7:6881".parse().unwrap()));
        // Three are as long as one IPv6 peer, but make no address of one.
        let peers = udp_peers(true, &v4[..18]).unwrap();
        assert_eq!((peers.len(), peers[2]), (3, "192.0.2.3:6881".parse().unwrap()));
        assert_eq!(udp_peers(true, &[]).unwrap(), Vec::<SocketAddr>::new());
        // Over IPv4 there is one reading only, and a ragged list is refused either way.
        assert_eq!(udp_peers(false, &v4).unwrap().len(), 7);
        assert!(udp_peers(false, &v4[..5]).is_err() && udp_peers(true, &v4[..5]).is_err());
    }

    #[test]
    fn reads_the_size_of_the_swarm_from_an_announce() {
        let counted = parse_http_response(b"d8:completei9e10:incompletei4e8:intervali900e5:peers0:e").unwrap();
        assert_eq!((counted.seeders, counted.leechers), (Some(9), Some(4)));
        let silent = parse_http_response(b"d8:intervali900e5:peers0:e").unwrap();
        assert_eq!((silent.seeders, silent.leechers), (None, None));
    }

    #[test]
    fn parses_dictionary_peer_list() {
        let body = b"d8:intervali60e5:peersld2:ip8:10.0.0.94:porti51413eed2:ip3:bad4:porti1eeee";
        let response = parse_http_response(body).unwrap();
        assert_eq!(response.peers, ["10.0.0.9:51413".parse::<SocketAddr>().unwrap()]);
    }

    #[test]
    fn reports_tracker_failures_and_garbage() {
        let failure = parse_http_response(b"d14:failure reason9:not founde");
        assert!(matches!(failure, Err(Error::Failure(reason)) if reason == "not found"));
        assert!(matches!(parse_http_response(b"<html>"), Err(Error::Malformed(_))));
        assert!(matches!(parse_http_response(b"d5:peers5:12345e"), Err(Error::Malformed(_))));
    }

    #[tokio::test]
    async fn announces_over_udp() {
        let tracker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let url = format!("udp://{}/announce", tracker.local_addr().unwrap());

        let server = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let (n, client) = tracker.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, 16);
            assert_eq!(buf[..12], [0, 0, 4, 0x17, 0x27, 0x10, 0x19, 0x80, 0, 0, 0, 0]);
            let mut reply = [&[0, 0, 0, 0][..], &buf[12..16], &[1, 2, 3, 4, 5, 6, 7, 8]].concat();
            tracker.send_to(&reply, client).await.unwrap();

            let (n, client) = tracker.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, 98);
            assert_eq!(buf[..12], [1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 1]);
            assert_eq!(buf[16..36], [0xaa; 20]);
            assert_eq!(buf[80..84], [0, 0, 0, 2], "event: started");
            assert_eq!(buf[96..98], 6881u16.to_be_bytes());
            reply = [&[0, 0, 0, 1][..], &buf[12..16]].concat();
            reply.extend_from_slice(&[0, 0, 0, 120, 0, 0, 0, 1, 0, 0, 0, 2]);
            reply.extend_from_slice(&[10, 0, 0, 7, 0x1a, 0xe1]);
            tracker.send_to(&reply, client).await.unwrap();
        });

        let client = Client::new(Policy { allow_private_addresses: true }).unwrap();
        let response = client.announce(&url, &request()).await.unwrap();
        assert_eq!(response.interval, Duration::from_secs(120));
        assert_eq!(response.peers, ["10.0.0.7:6881".parse::<SocketAddr>().unwrap()]);
        server.await.unwrap();
    }

    #[test]
    fn derives_the_scrape_address_and_reads_the_answer() {
        assert_eq!(scrape_url("http://t.test/announce").unwrap(), "http://t.test/scrape");
        assert_eq!(scrape_url("https://t.test/x/announce.php?key=1").unwrap(), "https://t.test/x/scrape.php?key=1");
        assert_eq!(scrape_url("http://t.test/a1b2/announce").unwrap(), "http://t.test/a1b2/scrape");
        assert_eq!(scrape_url("http://t.test/tracker"), None);
        assert_eq!(scrape_url("http://t.test/announce/more"), None);

        let hash = [0xaa; 20];
        let mut body = b"d5:filesd20:".to_vec();
        body.extend_from_slice(&hash);
        body.extend_from_slice(b"d8:completei5e10:downloadedi50e10:incompletei7eeee");
        assert_eq!(parse_http_scrape(&body, &hash).unwrap(), Scrape { seeders: 5, leechers: 7, completed: 50 });
        assert!(matches!(parse_http_scrape(&body, &[0xbb; 20]), Err(Error::Malformed(_))));
        assert!(matches!(parse_http_scrape(b"d14:failure reason2:noe", &hash), Err(Error::Failure(_))));
    }

    #[tokio::test]
    async fn scrapes_over_udp() {
        let tracker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let url = format!("udp://{}/announce", tracker.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let (_, client) = tracker.recv_from(&mut buf).await.unwrap();
            let reply = [&[0, 0, 0, 0][..], &buf[12..16], &[1, 2, 3, 4, 5, 6, 7, 8]].concat();
            tracker.send_to(&reply, client).await.unwrap();

            let (n, client) = tracker.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, 36);
            assert_eq!(buf[..12], [1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 2]);
            assert_eq!(buf[16..36], [0xaa; 20]);
            let mut reply = [&[0, 0, 0, 2][..], &buf[12..16]].concat();
            reply.extend_from_slice(&[0, 0, 0, 9, 0, 0, 1, 0, 0, 0, 0, 3]);
            tracker.send_to(&reply, client).await.unwrap();
        });
        let client = Client::new(Policy { allow_private_addresses: true }).unwrap();
        let counts = client.scrape(&url, &[0xaa; 20]).await.unwrap();
        assert_eq!(counts, Scrape { seeders: 9, completed: 256, leechers: 3 });
        server.await.unwrap();
        // Without the usual name there is nowhere to ask over HTTP.
        assert!(matches!(client.scrape("http://127.0.0.1:1/tracker", &[0xaa; 20]).await, Err(Error::UnsupportedUrl)));
    }

    #[tokio::test]
    async fn rejects_unsupported_schemes() {
        let client = Client::new(Policy::default()).unwrap();
        let result = client.announce("wss://tracker.test/announce", &request()).await;
        assert!(matches!(result, Err(Error::UnsupportedUrl)));
    }

    #[test]
    fn classifies_addresses() {
        let public = ["1.1.1.1", "93.184.216.34", "2606:4700::1111", "100.128.0.1"];
        let internal = [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
        ];
        for ip in public {
            assert!(is_public(ip.parse().unwrap()), "{ip} is public");
        }
        for ip in internal {
            assert!(!is_public(ip.parse().unwrap()), "{ip} is not public");
        }
    }

    #[tokio::test]
    async fn default_policy_blocks_internal_trackers() {
        let client = Client::new(Policy::default()).unwrap();
        for url in ["http://127.0.0.1:1/announce", "http://[::1]:1/announce", "udp://192.168.0.1:1", "udp://localhost:1"] {
            let result = client.announce(url, &request()).await;
            assert!(matches!(result, Err(Error::Blocked)), "{url}: {result:?}");
        }
        // A host name resolving to loopback is stopped by the resolver.
        assert!(client.announce("http://localhost:1/announce", &request()).await.is_err());
    }

    #[test]
    fn a_tracker_is_moved_a_tier_later() {
        let tiers = |text: &str| -> Vec<Vec<String>> { text.split('|').map(|tier| tier.split(',').map(str::to_owned).collect()).collect() };
        let mut list = tiers("a,b|c|d");
        assert!(demote(&mut list, "a"));
        assert_eq!(list, tiers("b|c,a|d"));
        // The tier it leaves empty is gone, and it goes on from where it is.
        assert!(demote(&mut list, "b"));
        assert_eq!(list, tiers("c,a,b|d"));
        assert!(demote(&mut list, "a"));
        assert_eq!(list, tiers("c,b|d,a"));
        // Not beyond the last tier, and nothing for one that is not named.
        assert!(!demote(&mut list, "a") && !demote(&mut list, "d") && !demote(&mut list, "x"));
        assert_eq!(list, tiers("c,b|d,a"));
        assert!(!demote(&mut Vec::new(), "a"));
    }

    #[test]
    fn a_tracker_goes_back_to_the_tier_it_came_from() {
        let tiers = |text: &str| -> Vec<Vec<String>> { text.split('|').map(|tier| tier.split(',').map(str::to_owned).collect()).collect() };
        let away = |text: &str| -> Vec<String> { text.split(',').filter(|url| !url.is_empty()).map(str::to_owned).collect() };
        let home = tiers("a,b|c|d,e");
        // Beside the one of its tier that stayed, at the end.
        let mut list = tiers("b|c,a|d,e");
        assert!(promote(&mut list, &home, &away("a"), "a"));
        assert_eq!(list, tiers("b,a|c|d,e"));
        // From two tiers later as well, in one go.
        let mut list = tiers("b|c|d,e,a");
        assert!(promote(&mut list, &home, &away("a"), "a"));
        assert_eq!(list, tiers("b,a|c|d,e"));
        // Its tier is gone, both having left: it gets one where that was.
        let mut list = tiers("c,a|d,e,b");
        assert!(promote(&mut list, &home, &away("a,b"), "a"));
        assert_eq!(list, tiers("a|c|d,e,b"));
        assert!(promote(&mut list, &home, &away("b"), "b"));
        assert_eq!(list, home);
        // In the middle: before the first tier of those that belong later.
        let mut list = tiers("a,b|d,e,c");
        assert!(promote(&mut list, &home, &away("c"), "c"));
        assert_eq!(list, home);
        // After everything, when nothing that belongs later is at home.
        let home = tiers("a|b");
        let mut list = tiers("a,b");
        assert!(promote(&mut list, &home, &away("b"), "b"));
        assert_eq!(list, home);
        // Tiers set by hand: a tracker that was moved may still go back
        // if it was left alone, here while another was taken away,
        let first = tiers("a,b|c|d,e");
        let (before, moved) = (tiers("b|c,a|d,e"), away("a"));
        assert_eq!(rearrange(&before, &tiers("b|c,a|d"), &first, &moved), (tiers("b,a|c|d"), away("a")));
        assert_eq!(rearrange(&before, &tiers("b|a|d,e"), &first, &moved), (tiers("b,a|d,e"), away("a")));
        assert_eq!(rearrange(&before, &tiers("x|b|c,a|d,e"), &first, &moved), (tiers("x|b,a|c|d,e"), away("a")));
        // but belongs where the hand put it, or put another beside it;
        assert_eq!(rearrange(&before, &tiers("b|c|a|d,e"), &first, &moved), (tiers("b|c|a|d,e"), away("")));
        assert_eq!(rearrange(&before, &tiers("b|c,a,d|e"), &first, &moved), (tiers("b|c,a,d|e"), away("")));
        assert_eq!(rearrange(&before, &tiers("b,a|c|d,e"), &first, &moved), (tiers("b,a|c|d,e"), away("")));
        // and is forgotten with the torrent's other trackers.
        assert_eq!(rearrange(&before, &tiers("b|c|d,e"), &first, &moved), (tiers("b|c|d,e"), away("")));
        assert_eq!(rearrange(&before, &tiers("x"), &first, &moved), (tiers("x"), away("")));
        // With nothing moved, the tiers are as they are set.
        assert_eq!(rearrange(&first, &tiers("e|a"), &first, &[]), (tiers("e|a"), away("")));

        // Nothing for one that is at home, or that either list does not name.
        let mut list = tiers("a|b");
        assert!(!promote(&mut list, &home, &[], "a") && !promote(&mut list, &home, &[], "x"));
        assert!(!promote(&mut tiers("a"), &home, &[], "b"));
        assert_eq!(list, home);
    }
}
