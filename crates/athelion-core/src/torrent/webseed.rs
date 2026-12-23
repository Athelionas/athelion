//! Pieces fetched from web seeds (BEP 19).

use super::*;

pub(super) const WEB_SEED_OWNER: SocketAddr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0);
/// Web seeds used at once; each fetches one piece at a time.
pub(super) const MAX_WEB_SEEDS_USED: usize = 3;
/// Failures in a row after which a web seed is given up.
pub(super) const WEB_SEED_ATTEMPTS: u32 = 5;
pub(super) const WEB_SEED_RETRY: Duration = Duration::from_secs(10);
/// How long a web seed that failed that often is left alone. After it,
/// one more failure sends it to rest again.
pub(super) const WEB_SEED_REST: Duration = Duration::from_secs(600);
/// How long a web seed waits when there is no piece for it to fetch.
pub(super) const WEB_SEED_IDLE: Duration = Duration::from_secs(5);

/// The address of file number `file` below a web seed's address (BEP 19):
/// for a single file the address itself, or the name appended to one that
/// ends in a slash; otherwise the torrent's name and the file's path.
pub(super) fn web_seed_url(base: &str, meta: &Metainfo, file: usize) -> String {
    let encode = |text: &str| -> String {
        let keep = |byte: &u8| byte.is_ascii_alphanumeric() || b"-._~".contains(byte);
        text.bytes().map(|byte| if keep(&byte) { (byte as char).to_string() } else { format!("%{byte:02X}") }).collect()
    };
    let entry = &meta.files[file];
    // By the name the torrent gives the file, wherever it is kept.
    let single = meta.files.len() == 1 && entry.named() == std::path::Path::new(&meta.name);
    if single && !base.ends_with('/') {
        return base.to_owned();
    }
    let mut url = base.to_owned();
    if !url.ends_with('/') {
        url.push('/');
    }
    let parts: Vec<String> = entry.named().iter().map(|part| encode(&part.to_string_lossy())).collect();
    url.push_str(&parts.join("/"));
    url
}

/// Fetches one piece from a web seed, file by file. Padding files are not
/// asked for; they are zeros.
pub(super) async fn fetch_web_piece(
    url: &str,
    meta: &Metainfo,
    shared: &Shared,
    index: u32,
    count: &(dyn Fn(usize) + Sync),
) -> Result<Vec<u8>, tracker::Error> {
    let length = meta.piece_len(index) as usize;
    let start = piece_offset(meta, index);
    let end = start + length as u64;
    // The limits are waited for part by part as the answer comes in, as
    // for a peer: the server is read no faster than they allow.
    let group = shared.tuning.group();
    let mut limits = vec![&shared.tuning.down, &shared.session.down];
    limits.extend(group.as_ref().map(RateGroup::down));
    let mut data = vec![0u8; length];
    for (file, entry) in meta.files.iter().enumerate() {
        let (from, to) = (start.max(entry.offset), end.min(entry.offset + entry.length));
        if from >= to || entry.padding {
            continue;
        }
        let part = shared.session.trackers.fetch_range(&web_seed_url(url, meta, file), from - entry.offset, (to - from) as usize, &limits, count).await?;
        data[(from - start) as usize..(to - start) as usize].copy_from_slice(&part);
    }
    Ok(data)
}

/// Downloads pieces from one web seed for as long as the torrent is
/// downloading, one at a time, and hands them to the actor to be checked.
pub(super) async fn web_seed_loop(
    seed: usize,
    url: String,
    meta: Arc<Metainfo>,
    shared: Arc<Shared>,
    events: mpsc::Sender<Event>,
    mut phase: watch::Receiver<Phase>,
    status: Arc<Mutex<Vec<WebSeedInfo>>>,
) {
    let note = |state: WebSeedState, delivered: bool| {
        if let Some(info) = status.lock().expect("web seed status lock").get_mut(seed) {
            info.state = state;
            info.pieces += u32::from(delivered);
        }
    };
    let mut failures = 0;
    loop {
        let stopped = match phase.wait_for(|phase| !matches!(phase, Phase::Seeding)).await {
            Ok(phase) => matches!(*phase, Phase::Stopped),
            Err(_) => true,
        };
        if stopped {
            return;
        }
        let (reply, answer) = oneshot::channel();
        if events.send(Event::WebWant { seed, reply }).await.is_err() {
            return;
        }
        let Ok(Some(index)) = answer.await else {
            tokio::time::sleep(WEB_SEED_IDLE).await;
            continue;
        };
        note(WebSeedState::Fetching, false);
        let count = |part: usize| {
            if let Some(info) = status.lock().expect("web seed status lock").get_mut(seed) {
                info.bytes += part as u64;
            }
        };
        let fetched = fetch_web_piece(&url, &meta, &shared, index, &count).await;
        let reason = fetched.as_ref().err().map(|error| match error {
            tracker::Error::Served(what) => (*what).to_owned(),
            other => other.to_string().chars().filter(|c| !c.is_control()).take(200).collect(),
        });
        if let Err(error) = &fetched {
            failures += 1;
            debug!(%error, index, failures, "a web seed could not deliver a piece");
        } else {
            failures = 0;
        }
        if let Some(info) = status.lock().expect("web seed status lock").get_mut(seed) {
            info.error = reason;
        }
        let (verdict, outcome) = oneshot::channel();
        if events.send(Event::WebPiece { seed, index, data: fetched.ok(), verdict }).await.is_err() {
            return;
        }
        // A seed whose piece fails its hash check is not asked again. No
        // answer means that the piece was not checked at all.
        let outcome = outcome.await;
        if outcome == Ok(false) {
            note(WebSeedState::Dropped, false);
            return;
        }
        if failures >= WEB_SEED_ATTEMPTS {
            // It may only be down for a while.
            warn!(seed, "a web seed failed repeatedly; it is left alone for a while");
            note(WebSeedState::Resting, false);
            tokio::time::sleep(WEB_SEED_REST).await;
            failures = WEB_SEED_ATTEMPTS - 1;
        } else if failures > 0 {
            note(WebSeedState::Failing, false);
            tokio::time::sleep(WEB_SEED_RETRY * failures).await;
        } else {
            note(WebSeedState::Idle, outcome == Ok(true));
        }
    }
}
