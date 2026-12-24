//! Where peers are learned of: trackers, the DHT and local discovery.

use super::*;

/// Announces the torrent on the local network, at the start and every few
/// minutes, and has the peers that do the same reported to the torrent.
pub(super) async fn lsd_loop(lsd: Arc<Lsd>, info_hash: [u8; 20], events: mpsc::Sender<Event>) {
    let _membership = lsd.join(info_hash, events.clone());
    loop {
        lsd.announce(&info_hash).await;
        // Not all at the same moment after a restart with many torrents.
        let wait = LSD_INTERVAL + Duration::from_millis(rand::random_range(0..30_000));
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = events.closed() => return,
        }
    }
}

/// A way into `events` for what looks for peers under the torrent's
/// other info-hash: the peers it finds are passed on as that swarm's.
pub(super) fn other_swarm(events: mpsc::Sender<Event>) -> mpsc::Sender<Event> {
    let (found, mut finds) = mpsc::channel(16);
    tokio::spawn(async move {
        loop {
            let event = tokio::select! {
                event = finds.recv() => event,
                _ = events.closed() => None,
            };
            let passed = match event {
                Some(Event::Peers(peers)) => Event::OtherPeers(peers, false),
                Some(Event::LocalPeers(peers)) => Event::OtherPeers(peers, true),
                Some(_) => continue,
                None => return,
            };
            if events.send(passed).await.is_err() {
                return;
            }
        }
    });
    found
}

/// Looks for peers in the DHT and announces us there, periodically.
pub(super) async fn dht_loop(dht: Arc<Dht>, info_hash: [u8; 20], shared: Arc<Shared>, events: mpsc::Sender<Event>) {
    loop {
        let early = events.clone();
        let forward = move |peers| {
            let _ = early.try_send(Event::Peers(peers));
        };
        let peers = dht.get_peers(info_hash, Some(shared.session.public_port()), forward).await;
        if events.is_closed() {
            return;
        }
        tokio::time::sleep(if peers.is_empty() { DHT_RETRY_INTERVAL } else { DHT_INTERVAL }).await;
    }
}

/// Announces to the first tracker of a tier that answers, then re-announces
/// at the interval it asks for, on completion, and when the torrent stops.
/// Text from a tracker, made safe to show: short and without control characters.
pub(super) fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(200).collect()
}

/// Moves the trackers of a tier that failed to the end of the order
/// they are tried in, keeping the order they failed in.
fn demote(order: &mut Vec<usize>, failed: Vec<usize>) {
    order.retain(|at| !failed.contains(at));
    order.extend(failed);
}

/// `away` says of each tracker of the tier whether it was moved here for
/// failing where it belongs, and how often it has gone back before.
pub(super) async fn announce_loop(
    tier: Vec<String>,
    away: Vec<Option<u32>>,
    status: Arc<Mutex<Vec<TrackerInfo>>>,
    shared: Arc<Shared>,
    events: mpsc::Sender<Event>,
    mut phase: watch::Receiver<Phase>,
    mut retired: oneshot::Receiver<HashSet<String>>,
) {
    let mut seeding = *phase.borrow_and_update() == Phase::Seeding;
    let mut event = tracker::Event::Started;
    let mut reachable: Option<&String> = None;
    // Trackers within a tier are tried in random order, and the one that
    // answered is tried first from then on (BEP 12). One that failed is
    // tried last from then on, after those not tried yet.
    let mut order: Vec<usize> = (0..tier.len()).collect();
    order.shuffle(&mut rand::rng());
    let mut last_scrape: Option<Instant> = None;
    // An address this client cannot announce to is said so once and then
    // left alone: asking again would change nothing.
    let usable: Vec<bool> = tier
        .iter()
        .enumerate()
        .map(|(at, url)| match tracker::check_url(url) {
            // A WebSocket tracker has a task of its own, where the
            // session meets the peers it introduces.
            #[cfg(feature = "webrtc")]
            Ok(()) if tracker::is_websocket(url) && shared.session.webrtc.is_some() => false,
            Ok(()) if tracker::is_websocket(url) => {
                let info = &mut status.lock().expect("tracker status lock")[at];
                (info.state, info.error) = (TrackerState::Failed, Some(clean(&tracker::Error::WebSocket.to_string())));
                false
            }
            Ok(()) => true,
            Err(error) => {
                debug!(url, %error, "tracker left out");
                let info = &mut status.lock().expect("tracker status lock")[at];
                (info.state, info.error) = (TrackerState::Failed, Some(clean(&error.to_string())));
                false
            }
        })
        .collect();
    let mut warned = vec![false; tier.len()];
    // How often in a row each tracker failed, and answered.
    let mut failures = vec![0u32; tier.len()];
    let mut answers = vec![0u32; tier.len()];
    // What is done about trackers that keep failing. Asking a tracker
    // beside the one of the tier that answers is left for the trackers
    // of private torrents unless the settings allow it.
    let care = shared.session.failing_trackers;
    let (moving, beside) = (care.moves != tracker::Moves::Off, care.moves != tracker::Moves::Off && (!shared.private || care.probe_private));
    // A tracker that was moved here is asked now and then whether it
    // works again: first after a while, and longer after each failure.
    let longest = care.probe_longest.max(MIN_ANNOUNCE_INTERVAL);
    let probed: Vec<bool> = (0..tier.len()).map(|at| away[at].is_some() && usable[at] && beside && care.moves == tracker::Moves::Promote).collect();
    // One that went back and failed again waits twice as long each time.
    let mut probe_wait: Vec<Duration> =
        away.iter().map(|returned| care.probe_first.saturating_mul(2u32.pow(returned.unwrap_or(0).min(16))).min(longest)).collect();
    let away: Vec<bool> = away.iter().map(Option::is_some).collect();
    let mut probe_at: Vec<Instant> = probe_wait.iter().map(|wait| Instant::now() + *wait).collect();
    // Trackers that answered beside the one the tier announces to: they
    // are told of a stop as well.
    let mut others: Vec<usize> = Vec::new();
    // A tracker that says it does not know the torrent by its other
    // info-hash is not asked about that one again.
    let mut refused = vec![false; tier.len()];
    let mut told_of_other = false;
    let mut failed_rounds = 0u32;
    loop {
        let request = AnnounceRequest {
            info_hash: shared.info_hash,
            peer_id: shared.session.peer_id,
            port: shared.session.public_port(),
            uploaded: shared.uploaded.load(Ordering::Relaxed),
            downloaded: shared.downloaded.load(Ordering::Relaxed),
            left: shared.left.load(Ordering::Relaxed),
            event,
            require_encryption: shared.session.encryption() == mse::Encryption::Require,
        };
        if event == tracker::Event::Stopped {
            let _ = timeout(STOP_ANNOUNCE_TIMEOUT, async {
                if let Some(url) = reachable {
                    let _ = shared.session.trackers.announce(url, &request).await;
                    if let Some(other) = shared.other.filter(|_| told_of_other) {
                        let _ = shared.session.trackers.announce(url, &AnnounceRequest { info_hash: other, ..request.clone() }).await;
                    }
                }
                for url in others.iter().map(|at| &tier[*at]).filter(|url| Some(*url) != reachable) {
                    let _ = shared.session.trackers.announce(url, &request).await;
                }
            })
            .await;
            return;
        }

        let update = |at: usize, change: &dyn Fn(&mut TrackerInfo)| {
            change(&mut status.lock().expect("tracker status lock")[at]);
        };
        // A tier of which none answers is tried again after one minute,
        // then two, four and so on up to the longest interval.
        let mut wait = (MIN_ANNOUNCE_INTERVAL * 2u32.saturating_pow(failed_rounds.min(8))).min(MAX_ANNOUNCE_INTERVAL);
        let attempted = Instant::now();
        let mut answered = None;
        let mut failed: Vec<usize> = Vec::new();
        for position in 0..order.len() {
            let at = order[position];
            if !usable[at] {
                continue;
            }
            let url = &tier[at];
            update(at, &|info| info.state = TrackerState::Announcing);
            let result = shared.session.trackers.announce(url, &request).await;
            let now = SystemTime::now();
            match result {
                Ok(response) => {
                    debug!(url, peers = response.peers.len(), "tracker announce succeeded");
                    reachable = Some(url);
                    answered = Some(at);
                    (warned[at], failures[at]) = (false, 0);
                    answers[at] += 1;
                    if away[at]
                        && answers[at] == PROMOTE_AFTER
                        && care.moves == tracker::Moves::Promote
                        && events.send(Event::Promote(url.clone())).await.is_err()
                    {
                        return;
                    }
                    order[..=position].rotate_right(1);
                    wait = response.interval.clamp(MIN_ANNOUNCE_INTERVAL, MAX_ANNOUNCE_INTERVAL);
                    event = tracker::Event::None;
                    update(at, &|info| {
                        info.state = TrackerState::Working;
                        info.error = None;
                        info.peers = Some(response.peers.len() as u32);
                        // An announce that gives no counts leaves those of a scrape.
                        info.seeders = response.seeders.or(info.seeders);
                        info.leechers = response.leechers.or(info.leechers);
                        info.last_announce = Some(now);
                    });
                    if events.send(Event::Peers(response.peers)).await.is_err() {
                        return;
                    }
                    // The same is said under the torrent's other info-hash
                    // (BEP 52): that swarm's peers are with this tracker too.
                    told_of_other = false;
                    if let Some(other) = shared.other.filter(|_| !refused[at]) {
                        let request = AnnounceRequest { info_hash: other, ..request.clone() };
                        match shared.session.trackers.announce(url, &request).await {
                            Ok(response) => {
                                debug!(url, peers = response.peers.len(), "tracker announce under the other info-hash succeeded");
                                told_of_other = true;
                                if events.send(Event::OtherPeers(response.peers, false)).await.is_err() {
                                    return;
                                }
                            }
                            Err(tracker::Error::Failure(reason)) => {
                                debug!(url, reason, "the tracker refuses the torrent's other info-hash and is not asked about it again");
                                refused[at] = true;
                            }
                            Err(error) => debug!(url, %error, "tracker announce under the other info-hash failed"),
                        }
                    }
                    break;
                }
                Err(error) => {
                    // Said once for a tracker that keeps failing; the
                    // list of trackers shows the latest reason.
                    match std::mem::replace(&mut warned[at], true) {
                        false => warn!(url, %error, "tracker announce failed"),
                        true => debug!(url, %error, "tracker announce failed again"),
                    }
                    update(at, &|info| {
                        info.state = TrackerState::Failed;
                        info.error = Some(clean(&error.to_string()));
                        info.last_announce = Some(now);
                    });
                    failed.push(at);
                    // One that keeps failing goes a tier later; the
                    // torrent starts the tiers that change anew.
                    (failures[at], answers[at]) = (failures[at] + 1, 0);
                    // Asked just now, it is not asked on its own as well.
                    probe_at[at] = Instant::now() + probe_wait[at];
                    if moving && failures[at] == DEMOTE_AFTER && events.send(Event::Demote(url.clone())).await.is_err() {
                        return;
                    }
                }
            }
        }
        // Beside the one that answered, a tracker that failed before is
        // asked once more each time, until it answers or has failed
        // often enough to leave the tier: left alone, it would stay
        // where it is for good.
        let again: Vec<usize> = order.iter().copied().filter(|at| beside && answered.is_some() && failures[*at] > 0 && !failed.contains(at)).collect();
        for at in again {
            let url = &tier[at];
            let result = shared.session.trackers.announce(url, &request).await;
            let now = SystemTime::now();
            match result {
                Ok(response) => {
                    debug!(url, peers = response.peers.len(), "a tracker that failed answers again");
                    (warned[at], failures[at]) = (false, 0);
                    answers[at] += 1;
                    probe_at[at] = Instant::now() + response.interval.clamp(MIN_ANNOUNCE_INTERVAL, longest);
                    if !others.contains(&at) {
                        others.push(at);
                    }
                    update(at, &|info| {
                        (info.state, info.error, info.last_announce) = (TrackerState::Working, None, Some(now));
                        info.peers = Some(response.peers.len() as u32);
                        (info.seeders, info.leechers) = (response.seeders.or(info.seeders), response.leechers.or(info.leechers));
                    });
                    if events.send(Event::Peers(response.peers)).await.is_err() {
                        return;
                    }
                }
                Err(error) => {
                    debug!(url, %error, "tracker announce failed again");
                    update(at, &|info| (info.error, info.last_announce) = (Some(clean(&error.to_string())), Some(now)));
                    (failures[at], answers[at]) = (failures[at] + 1, 0);
                    probe_at[at] = Instant::now() + probe_wait[at];
                    if failures[at] == DEMOTE_AFTER && events.send(Event::Demote(url.clone())).await.is_err() {
                        return;
                    }
                }
            }
        }
        demote(&mut order, failed);
        failed_rounds = if answered.is_some() { 0 } else { failed_rounds + 1 };
        let next = SystemTime::now() + wait;
        for (info, _) in status.lock().expect("tracker status lock").iter_mut().zip(&usable).filter(|(_, usable)| **usable) {
            info.next_announce = Some(next);
        }

        // The tracker that answered is also asked for the size of the
        // swarm, while waiting and not too often.
        let due = answered.filter(|_| last_scrape.is_none_or(|at| at.elapsed() >= SCRAPE_INTERVAL));
        let scrape = async {
            match due {
                Some(at) => {
                    let asked = shared.session.trackers.scrape(&tier[at], &shared.info_hash);
                    timeout(SCRAPE_TIMEOUT, asked).await.ok().and_then(Result::ok).map(|counts| (at, counts))
                }
                None => std::future::pending().await,
            }
        };
        tokio::pin!(scrape);
        let mut scraped = false;

        let sleep = tokio::time::sleep(wait);
        tokio::pin!(sleep);
        loop {
            // The tracker to ask next whether it works again; not the
            // one the tier announces to, which shows that as it goes.
            let next = (0..tier.len()).filter(|at| probed[*at] && answered != Some(*at)).min_by_key(|at| probe_at[*at]);
            let probe = async {
                match next {
                    Some(at) => {
                        tokio::time::sleep_until(probe_at[at].into()).await;
                        (at, shared.session.trackers.announce(&tier[at], &AnnounceRequest { event: tracker::Event::None, ..request.clone() }).await)
                    }
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = &mut sleep => break,
                (at, result) = probe => {
                    let (url, now) = (&tier[at], SystemTime::now());
                    match result {
                        Ok(response) => {
                            debug!(url, peers = response.peers.len(), "a tracker that was moved for failing answers");
                            (warned[at], failures[at], answers[at]) = (false, 0, answers[at] + 1);
                            // Again when it asks to be, but not as rarely as that may be.
                            probe_at[at] = Instant::now() + response.interval.clamp(MIN_ANNOUNCE_INTERVAL, longest);
                            if !others.contains(&at) {
                                others.push(at);
                            }
                            update(at, &|info| {
                                (info.state, info.error, info.last_announce) = (TrackerState::Working, None, Some(now));
                                info.peers = Some(response.peers.len() as u32);
                                (info.seeders, info.leechers) = (response.seeders.or(info.seeders), response.leechers.or(info.leechers));
                            });
                            if events.send(Event::Peers(response.peers)).await.is_err() {
                                return;
                            }
                            if answers[at] == PROMOTE_AFTER && events.send(Event::Promote(url.clone())).await.is_err() {
                                return;
                            }
                        }
                        Err(error) => {
                            debug!(url, %error, "a tracker that was moved for failing still fails");
                            (failures[at], answers[at]) = (failures[at] + 1, 0);
                            probe_wait[at] = probe_wait[at].saturating_mul(2).min(longest);
                            probe_at[at] = Instant::now() + probe_wait[at];
                            update(at, &|info| (info.state, info.error, info.last_announce) = (TrackerState::Failed, Some(clean(&error.to_string())), Some(now)));
                            if failures[at] == DEMOTE_AFTER && events.send(Event::Demote(url.clone())).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                result = &mut scrape, if !scraped => {
                    scraped = true;
                    last_scrape = Some(Instant::now());
                    if let Some((at, counts)) = result {
                        debug!(seeders = counts.seeders, leechers = counts.leechers, completed = counts.completed, "tracker scraped");
                        update(at, &|info| {
                            (info.seeders, info.leechers) = (Some(counts.seeders), Some(counts.leechers));
                            info.completed = Some(counts.completed);
                        });
                    }
                }
                // The tier was removed from the torrent's trackers.
                Ok(kept) = &mut retired => {
                    if reachable.is_some_and(|url| kept.contains(url)) {
                        return; // still announced to, from another tier
                    }
                    event = tracker::Event::Stopped;
                    break;
                }
                // An early announce on request, but not more than one a minute.
                _ = shared.reannounce.notified() => {
                    if attempted.elapsed() >= MIN_ANNOUNCE_INTERVAL {
                        break;
                    }
                }
                changed = phase.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    match *phase.borrow_and_update() {
                        Phase::Stopped => event = tracker::Event::Stopped,
                        Phase::Seeding if !seeding => {
                            seeding = true;
                            event = tracker::Event::Completed;
                        }
                        // More files were selected: announce again for peers.
                        Phase::Downloading => seeding = false,
                        _ => {}
                    }
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::demote;

    /// A tracker that failed is tried after those that were not tried
    /// yet; the one that answered was put first before.
    #[test]
    fn trackers_that_failed_are_tried_last() {
        // 3 and 0 failed, then 2 answered and was put first.
        let mut order = vec![2, 3, 0, 1, 4];
        demote(&mut order, vec![3, 0]);
        assert_eq!(order, [2, 1, 4, 3, 0]);
        // Later 2 fails as well: the ones not tried come first.
        demote(&mut order, vec![2]);
        assert_eq!(order, [1, 4, 3, 0, 2]);
        demote(&mut order, Vec::new());
        assert_eq!(order, [1, 4, 3, 0, 2]);
    }
}
