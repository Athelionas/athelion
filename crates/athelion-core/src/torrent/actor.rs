//! The task that runs a torrent: its peers, its pieces and what it is told.

use super::*;

/// Who supplied a block of a failed piece, and the block's digest.
pub(super) type BlockRecord = (Option<IpAddr>, [u8; 20]);
/// Whether a piece passed its check, the digests of its blocks where they
/// are of use, and the piece itself where it may be mended.
pub(super) type Checked = (bool, Vec<[u8; 20]>, Option<Vec<u8>>);

/// A tracker tier with its announce task.
pub(super) struct Tier {
    urls: Vec<String>,
    status: Arc<Mutex<Vec<TrackerInfo>>>,
    /// Ends the tier's announce task, passing the trackers still in use.
    retire: oneshot::Sender<HashSet<String>>,
    /// The tasks of the tier's WebSocket trackers end when this is dropped.
    #[cfg(feature = "webrtc")]
    _signalling: Vec<oneshot::Sender<()>>,
}

/// Requests that are not to be served although they are still queued.
#[derive(Default)]
pub(crate) struct Withdrawn {
    /// Blocks the peer cancelled.
    pub(super) blocks: Mutex<HashSet<Block>>,
    /// Counts the times the peer was choked: requests from before are void.
    pub(super) chokes: AtomicU32,
}

pub(super) type Cancelled = Arc<Withdrawn>;

/// Work for a peer's connection task.
pub(crate) enum Command {
    Send(Message),
    /// Read a block from disk and send it, unless the peer has been
    /// choked since: the number is `Withdrawn::chokes` at the request.
    Serve(Block, u32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Downloading,
    Seeding,
    Stopped,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BlockState {
    Missing,
    Requested,
    Done,
}

/// A piece that failed its check and waits, whole, for a peer to say
/// which of its blocks were wrong.
pub(super) struct Held {
    digests: Vec<[u8; 20]>,
    asked: SocketAddr,
    request: Vec<u8>,
    since: Instant,
}

/// A piece being downloaded.
pub(super) struct ActivePiece {
    buf: Vec<u8>,
    /// Who supplied each block.
    sources: Vec<Option<IpAddr>>,
    /// Set for a piece that failed before: only this peer supplies it, so
    /// that another failure can be attributed.
    owner: Option<SocketAddr>,
    blocks: Vec<BlockState>,
    /// No block before this one is missing: where the search for a
    /// block to ask for begins. Every block received asks for another,
    /// and a piece of which all is asked for is passed over at once.
    missing_from: usize,
    verifying: bool,
}

impl ActivePiece {
    /// Takes the first block that nobody was asked for, if there is one.
    fn take_missing(&mut self) -> Option<usize> {
        let found = self.blocks[self.missing_from..].iter().position(|block| *block == BlockState::Missing).map(|at| at + self.missing_from);
        if let Some(slot) = found {
            self.blocks[slot] = BlockState::Requested;
        }
        self.missing_from = found.map_or(self.blocks.len(), |slot| slot + 1);
        found
    }

    /// Makes a block one to ask for again, if it was asked for.
    fn give_back(&mut self, slot: usize, even_if_there: bool) {
        if even_if_there || self.blocks[slot] == BlockState::Requested {
            self.blocks[slot] = BlockState::Missing;
            self.missing_from = self.missing_from.min(slot);
        }
    }
}

pub(super) struct Peer {
    id: [u8; 20],
    tx: mpsc::Sender<Command>,
    cancelled: Cancelled,
    has: Bitfield,
    choking_us: bool,
    interested: bool,
    choking_them: bool,
    peer_interested: bool,
    inflight: Vec<Block>,
    /// How many requests are kept outstanding, see `PIPELINE`; the most
    /// the peer accepts; and since when how many blocks arrived.
    depth: usize,
    reqq: usize,
    arrived: (Instant, u32),
    last_data: Instant,
    /// Bytes received from the peer since the last choking round.
    round_down: u64,
    /// Total bytes sent to the peer, counted by its connection task.
    uploaded: Arc<AtomicU64>,
    uploaded_mark: u64,
    /// Payload bytes received from the peer.
    downloaded: u64,
    outgoing: bool,
    /// Whether it knows the torrent by its other info-hash.
    other: bool,
    encrypted: bool,
    utp: bool,
    webrtc: bool,
    /// Whether the fast extension (BEP 6) is in use with this peer.
    fast: bool,
    /// Requests the peer rejected since it last sent data.
    rejects: u32,
    /// The client's own description from its extension handshake.
    client: Option<String>,
    /// The address other peers can reach this peer on, if known.
    listen: Option<SocketAddr>,
    /// Extension ids the peer assigned (BEP 10).
    ext_metadata: Option<u8>,
    ext_pex: Option<u8>,
    ext_holepunch: Option<u8>,
    /// When the current minute of hole punching messages began, and how
    /// many arrived in it.
    holepunch_window: (Instant, u32),
    /// The same for requests for piece hashes (BEP 52).
    hash_window: (Instant, u32),
    /// Pieces this peer may fetch while we choke it (BEP 6), and how many
    /// bytes of them it may still have: each piece once.
    allowed_out: Vec<u32>,
    allowed_budget: u64,
    /// Pieces this peer lets us fetch while it chokes us.
    allowed_in: HashSet<u32>,
    /// Addresses this peer has been told about through peer exchange.
    pex_sent: HashSet<SocketAddr>,
    pex_next: Instant,
    pex_received: Option<Instant>,
}

impl Peer {
    fn send(&self, message: Message) -> bool {
        self.tx.try_send(Command::Send(message)).is_ok()
    }
}

pub(super) struct Actor {
    meta: Arc<Metainfo>,
    shared: Arc<Shared>,
    have: Bitfield,
    /// Pieces that need no download: those we have and those no selected
    /// file needs.
    satisfied: Bitfield,
    /// Pieces of files that are fetched before the others.
    /// How urgent each piece is by the files it belongs to; less is sooner.
    rank: Vec<u8>,
    /// The first and the last piece of every selected file.
    edges: Bitfield,
    tiers: Vec<Tier>,
    /// The tiers as they were before trackers that kept failing were
    /// moved, and the trackers that are away from where those have them.
    home: Vec<Vec<String>>,
    away: Vec<String>,
    /// How often each tracker went back to its tier, to be slower to ask
    /// one again that goes back and forth.
    returned: HashMap<String, u32>,
    announcer: JoinSet<()>,
    bytes_have: u64,
    bytes_wanted: u64,
    pieces_done: u32,
    bytes_left: u64,
    /// Number of connected peers that have each piece.
    availability: Vec<u16>,
    active: HashMap<u32, ActivePiece>,
    peers: HashMap<SocketAddr, Peer>,
    /// Addresses with a running connection task.
    live: HashSet<SocketAddr>,
    candidates: VecDeque<SocketAddr>,
    /// Of the addresses waiting to be tried, those found under the
    /// torrent's other info-hash alone.
    others: HashSet<SocketAddr>,
    /// The pieces still wanted in the order they are to be started, as of
    /// `plan_at`; see `replan`.
    plan: Vec<u32>,
    plan_at: Instant,
    /// Endgame mode, for the log: whether it is on, the blocks asked of a
    /// second peer, and those of them that another peer delivered first.
    endgame: (bool, u64, u64),
    plan_age: Duration,
    plan_sequential: bool,
    plan_edges: bool,
    plan_stale: bool,
    /// Addresses from the local network and when each was last tried.
    local_tried: HashMap<SocketAddr, Instant>,
    /// Addresses waiting to be tried whose peers are said to prefer obfuscation.
    prefer_obfuscation: HashSet<SocketAddr>,
    /// Addresses waiting to be tried that may need a rendezvous, and the
    /// peer that named each and can arrange one (BEP 55).
    introduced: HashMap<SocketAddr, SocketAddr>,
    /// Addresses a rendezvous was asked for, and when.
    awaiting: HashMap<SocketAddr, Instant>,
    /// Peers that asked for a rendezvous with us, and when we were told.
    returning: HashMap<SocketAddr, Instant>,
    /// Addresses that a peer said are its own name for us: what other
    /// peers pass on as a peer is then this host, as they see it.
    ourselves: HashSet<SocketAddr>,
    /// Seeds let go when the selected files were complete.
    seeds: Vec<SocketAddr>,
    /// Where peers that had everything can be reached: while this torrent
    /// wants nothing either, they are not dialled again.
    full: HashSet<SocketAddr>,
    /// Failed pieces that came from several peers: the source and digest
    /// of every block, to find the culprit once the piece arrives intact.
    suspects: HashMap<u32, Vec<BlockRecord>>,
    /// Addresses disconnected on request, and when: they are not taken
    /// back for a while.
    turned_away: HashMap<IpAddr, Instant>,
    /// Failed pieces of a BitTorrent v2 torrent whose block hashes were
    /// asked for. They stay among the active ones, marked as being
    /// verified, so that nobody starts them anew.
    held: HashMap<u32, Held>,
    optimistic: Option<SocketAddr>,
    ticks: u32,
    /// When the trackers were last asked early for lack of peers.
    early_announce: Instant,
    /// Whether the resume data records what the files look like, and
    /// whether that is being found out.
    stamped: bool,
    stamping: bool,
    /// Pieces a web seed is fetching: the number of the seed and, once the
    /// piece is being checked, where to report the outcome.
    web_pieces: HashMap<u32, (usize, Option<oneshot::Sender<bool>>)>,
    /// How each web seed is doing, kept up by the tasks that use them.
    web_status: Arc<Mutex<Vec<WebSeedInfo>>>,
    events: mpsc::Sender<Event>,
    tasks: JoinSet<()>,
    phase: watch::Sender<Phase>,
    progress: watch::Sender<Progress>,
    resume: Arc<Mutex<Option<Vec<u8>>>>,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run(
    meta: Arc<Metainfo>,
    options: Options,
    session: Arc<SessionInner>,
    events: mpsc::Sender<Event>,
    mut inbox: mpsc::Receiver<Event>,
    mut stopped: oneshot::Receiver<()>,
    progress: watch::Sender<Progress>,
    resume: Arc<Mutex<Option<Vec<u8>>>>,
    tuning: Arc<Tuning>,
    adopted: Option<Box<metadata::Kept>>,
) -> std::io::Result<()> {
    let piece_count = meta.pieces.len() as u32;
    let trusted = options.resume.as_deref().and_then(|bytes| resume::decode(bytes, piece_count));

    // The check runs on a blocking thread. Meanwhile changes to the files
    // and trackers are kept for later, and a stop ends the check.
    let cancel = Arc::new(AtomicBool::new(false));
    let mut deferred = Vec::new();
    let (storage, have) = {
        let meta = meta.clone();
        let dir = options.download_dir.clone();
        let (unwanted, _, _) = by_priority(&options.file_priorities);
        let (cancelled, progress) = (cancel.clone(), progress.clone());
        let turns = session.checks.clone();
        let reserve = session.reserve_space;
        let check = spawn_blocking(move || -> std::io::Result<_> {
            let (storage, presence) = Storage::open_with(&dir, &meta, &unwanted, reserve)?;
            let mut have = Bitfield::new(meta.pieces.len() as u32);
            // Resume data is believed if the files are as they were when it
            // was taken; without that record, if their sizes are right.
            let believed =
                trusted.filter(|(_, stamps)| presence == Presence::Intact && stamps.as_ref().is_none_or(|then| storage.stamps().is_ok_and(|now| now == *then)));
            if let Some((trusted, _)) = believed {
                have = trusted;
            } else if presence != Presence::Fresh {
                // A few torrents are checked at a time; the others wait
                // their turn, so that the disk is read in long runs.
                let _turn = loop {
                    if cancelled.load(Ordering::Relaxed) {
                        return Err(std::io::Error::other("the check was stopped"));
                    }
                    match turns.clone().try_acquire_owned() {
                        Ok(turn) => break turn,
                        Err(_) => std::thread::sleep(Duration::from_millis(50)),
                    }
                };
                have = check_pieces(&storage, &meta, &cancelled, &progress)?;
            }
            Ok((storage, have))
        });
        tokio::pin!(check);
        loop {
            tokio::select! {
                result = &mut check => break result.map_err(std::io::Error::other)??,
                Some(event) = inbox.recv() => {
                    // (Peers named by hand wait for the check as well: nothing else may know of them.)
                    if matches!(event, Event::SetFiles { .. } | Event::SetTrackers(_) | Event::Named(_)) {
                        deferred.push(event);
                    }
                }
                _ = &mut stopped => {
                    cancel.store(true, Ordering::Relaxed);
                    return Ok(());
                }
            }
        }
    };

    let shared = Arc::new(Shared {
        info_hash: meta.info_hash,
        other: meta.twin.as_ref().map(|twin| twin.info_hash).filter(|other| session.also_known_as(*other, &events)),
        info: meta.info.clone(),
        private: meta.private,
        piece_length: meta.piece_length,
        // Room for a block, the bitfield and extension messages.
        max_message: (2 * BLOCK_SIZE as usize).max(piece_count.div_ceil(8) as usize + 1),
        storage,
        session,
        tuning,
        left: AtomicU64::new(0),
        downloaded: AtomicU64::new(0),
        uploaded: AtomicU64::new(0),
        reannounce: Arc::default(),
    });

    let pieces_done = have.count_ones();
    let (phase, phase_rx) = watch::channel(Phase::Downloading);
    let mut actor = Actor {
        satisfied: Bitfield::new(piece_count),
        rank: vec![RANK_NORMAL; piece_count as usize],
        edges: Bitfield::new(piece_count),
        tiers: Vec::new(),
        home: Vec::new(),
        away: Vec::new(),
        returned: HashMap::new(),
        announcer: JoinSet::new(),
        bytes_have: have.ones().map(|i| u64::from(meta.piece_len(i))).sum(),
        bytes_wanted: 0,
        availability: vec![0; piece_count as usize],
        active: HashMap::new(),
        peers: HashMap::new(),
        live: HashSet::new(),
        candidates: options.peers.into(),
        others: HashSet::new(),
        plan: Vec::new(),
        plan_at: Instant::now(),
        endgame: (false, 0, 0),
        plan_age: PLAN_AGE,
        plan_sequential: false,
        plan_edges: false,
        plan_stale: true,
        local_tried: HashMap::new(),
        prefer_obfuscation: HashSet::new(),
        introduced: HashMap::new(),
        awaiting: HashMap::new(),
        returning: HashMap::new(),
        ourselves: HashSet::new(),
        seeds: Vec::new(),
        full: HashSet::new(),
        suspects: HashMap::new(),
        held: HashMap::new(),
        turned_away: HashMap::new(),
        optimistic: None,
        ticks: 0,
        early_announce: Instant::now(),
        stamped: false,
        stamping: false,
        web_pieces: HashMap::new(),
        web_status: Arc::new(Mutex::new(Vec::new())),
        tasks: JoinSet::new(),
        pieces_done,
        bytes_left: 0,
        meta,
        shared,
        have,
        events,
        phase,
        progress,
        resume,
    };
    // The peer a magnet link's metadata came from is still connected: the
    // download goes on with it, before anyone is dialled.
    if let Some(kept) = adopted {
        actor.handle(Event::Adopted(kept))?;
    }
    let (unwanted, high, low) = by_priority(&options.file_priorities);
    actor.select(&unwanted, &high, &low);
    actor.save_resume();
    actor.publish();

    // Every tier is announced to independently, so one dead tracker does
    // not hold up the others.
    drop(phase_rx);
    let tiers = options.trackers.unwrap_or_else(|| actor.meta.trackers.clone());
    actor.home = options.tracker_home.unwrap_or_else(|| tiers.clone());
    actor.away = options.demoted_trackers;
    actor.arrange(tiers);
    for event in deferred {
        actor.handle(event)?;
    }
    // Private torrents may only learn peers from their trackers.
    let mut dht_lookups = JoinSet::new();
    // A torrent known by two info-hashes looks for peers under both.
    let swarms = [(Some(actor.shared.info_hash), false), (actor.shared.other, true)];
    for (info_hash, other) in swarms.into_iter().filter_map(|(info_hash, other)| Some((info_hash?, other))).filter(|_| !actor.meta.private) {
        let found = if other { other_swarm(actor.events.clone()) } else { actor.events.clone() };
        for dht in actor.shared.session.dhts() {
            dht_lookups.spawn(dht_loop(dht, info_hash, actor.shared.clone(), found.clone()));
        }
        if let Some(lsd) = actor.shared.session.lsd.clone() {
            dht_lookups.spawn(lsd_loop(lsd, info_hash, found));
        }
    }
    *actor.web_status.lock().expect("web seed status lock") = (actor.meta.web_seeds.iter().enumerate())
        .map(|(seed, url)| WebSeedInfo {
            url: url.clone(),
            state: if seed < MAX_WEB_SEEDS_USED { WebSeedState::Idle } else { WebSeedState::Unused },
            pieces: 0,
            bytes: 0,
            error: None,
        })
        .collect();
    for (seed, url) in actor.meta.web_seeds.iter().take(MAX_WEB_SEEDS_USED).enumerate() {
        let (meta, shared, events) = (actor.meta.clone(), actor.shared.clone(), actor.events.clone());
        let status = actor.web_status.clone();
        actor.tasks.spawn(web_seed_loop(seed, url.clone(), meta, shared, events, actor.phase.subscribe(), status));
    }
    actor.connect_more();

    let mut tick = tokio::time::interval(TICK);
    loop {
        tokio::select! {
            Some(event) = inbox.recv() => actor.handle(event)?,
            _ = tick.tick() => actor.on_tick(),
            Some(_) = actor.tasks.join_next() => {}
            Some(_) = actor.announcer.join_next() => {}
            _ = &mut stopped => break,
        }
        actor.publish();
    }

    // Graceful stop: give the announcer a moment to tell the tracker, and
    // record what the files look like now that nothing more is written.
    let _ = actor.phase.send(Phase::Stopped);
    let storage = actor.shared.clone();
    if let Ok(Ok(stamps)) = spawn_blocking(move || storage.storage.stamps()).await {
        *actor.resume.lock().expect("resume lock") = Some(resume::encode(&actor.have, Some(&stamps)));
    }
    let _ = timeout(STOP_ANNOUNCE_TIMEOUT, async { while actor.announcer.join_next().await.is_some() {} }).await;
    Ok(())
}

pub(super) fn piece_offset(meta: &Metainfo, index: u32) -> u64 {
    u64::from(index) * u64::from(meta.piece_length)
}

impl Actor {
    /// Whether everything selected for download is there.
    fn complete(&self) -> bool {
        self.satisfied.is_full()
    }

    /// Starts a task for each WebSocket tracker of a new tier, if the
    /// session meets peers over WebRTC. They end with what is returned.
    #[cfg(feature = "webrtc")]
    fn signal(&mut self, urls: &[String], status: &Arc<Mutex<Vec<TrackerInfo>>>) -> Vec<oneshot::Sender<()>> {
        if self.shared.session.webrtc.is_none() {
            return Vec::new();
        }
        let trackers = urls.iter().enumerate().filter(|(_, url)| tracker::is_websocket(url) && tracker::check_url(url).is_ok());
        trackers
            .map(|(at, url)| {
                let (retire, retired) = oneshot::channel();
                let shared = self.shared.clone();
                let numbers = Box::new(move || [&shared.uploaded, &shared.downloaded, &shared.left].map(|number| number.load(Ordering::Relaxed)));
                let (info_hash, session, reannounce) = (self.shared.info_hash, self.shared.session.clone(), self.shared.reannounce.clone());
                let away = self.away.contains(url);
                let swarm = webtorrent::Swarm { info_hash, session, numbers, reannounce, away };
                let (events, phase) = (self.events.clone(), self.phase.subscribe());
                self.announcer.spawn(webtorrent::signal_loop(url.clone(), at, status.clone(), swarm, events, phase, retired));
                retire
            })
            .collect()
    }

    /// Replaces the tracker tiers as the torrent's owner says: where
    /// these have a tracker is where it belongs from now on.
    fn set_trackers(&mut self, tiers: Vec<Vec<String>>) {
        let before: Vec<Vec<String>> = self.tiers.iter().map(|tier| tier.urls.clone()).collect();
        (self.home, self.away) = tracker::rearrange(&before, &tiers, &self.home, &self.away);
        self.returned.retain(|url, _| tiers.iter().flatten().any(|other| other == url));
        self.arrange(tiers);
    }

    /// Notes a move of the torrent's own for whoever keeps the tiers.
    fn moved(&self, tracker: TrackerMove) {
        let mut moves = self.shared.tuning.moves.lock().expect("moves lock");
        if moves.len() < MAX_TIERS * 64 {
            moves.push(tracker);
        }
    }

    /// Replaces the tracker tiers, keeping the announce tasks of tiers
    /// that did not change.
    fn arrange(&mut self, tiers: Vec<Vec<String>>) {
        let mut old = std::mem::take(&mut self.tiers);
        for (index, urls) in fold_tiers(tiers).into_iter().enumerate() {
            let tier = match old.iter().position(|tier| tier.urls == urls) {
                Some(at) => {
                    let tier = old.swap_remove(at);
                    tier.status.lock().expect("tracker status lock").iter_mut().for_each(|info| info.tier = index);
                    tier
                }
                None => {
                    let status = Arc::new(Mutex::new(urls.iter().map(|url| TrackerInfo::new(url, index)).collect()));
                    let (retire, retired) = oneshot::channel();
                    self.announcer.spawn(announce_loop(
                        urls.clone(),
                        urls.iter().map(|url| self.away.contains(url).then(|| self.returned.get(url).copied().unwrap_or(0))).collect(),
                        status.clone(),
                        self.shared.clone(),
                        self.events.clone(),
                        self.phase.subscribe(),
                        retired,
                    ));
                    #[cfg(feature = "webrtc")]
                    let _signalling = self.signal(&urls, &status);
                    Tier {
                        urls,
                        status,
                        retire,
                        #[cfg(feature = "webrtc")]
                        _signalling,
                    }
                }
            };
            self.tiers.push(tier);
        }
        // Trackers that are gone from the list are told that we stopped.
        let kept: HashSet<String> = self.tiers.iter().flat_map(|tier| tier.urls.iter().cloned()).collect();
        old.into_iter().for_each(|tier| {
            let _ = tier.retire.send(kept.clone());
        });
    }

    fn select(&mut self, unwanted: &[usize], high: &[usize], low: &[usize]) {
        self.plan_stale = true;
        // A file that was kept out of sight and is wanted now goes to its
        // place; one that cannot stays where it is, and is used there.
        for index in (0..self.meta.files.len()).filter(|index| !unwanted.contains(index)) {
            if let Err(error) = self.shared.storage.bring_out(index) {
                warn!(file = %self.meta.files[index].path.display(), %error, "a file that is wanted now could not be put in its place");
            }
        }
        let wanted = wanted_pieces(&self.meta, unwanted);
        // A piece shared by two files goes by the more urgent of them.
        let first = file_pieces(&self.meta, |index| high.contains(&index) && !unwanted.contains(&index));
        let normal = file_pieces(&self.meta, |index| !high.contains(&index) && !low.contains(&index) && !unwanted.contains(&index));
        self.rank = (0..self.have.len())
            .map(|index| {
                if first.get(index) {
                    RANK_HIGH
                } else if normal.get(index) {
                    RANK_NORMAL
                } else {
                    RANK_LOW
                }
            })
            .collect();
        self.edges = Bitfield::new(self.have.len());
        let piece_length = u64::from(self.meta.piece_length);
        for (index, file) in self.meta.files.iter().enumerate() {
            if file.length > 0 && !file.padding && !unwanted.contains(&index) {
                self.edges.set((file.offset / piece_length) as u32);
                self.edges.set(((file.offset + file.length - 1) / piece_length) as u32);
            }
        }
        self.satisfied = Bitfield::new(self.have.len());
        (self.bytes_wanted, self.bytes_left) = (0, 0);
        for index in 0..self.have.len() {
            let length = u64::from(self.meta.piece_len(index));
            if wanted.get(index) {
                self.bytes_wanted += length;
            }
            if wanted.get(index) && !self.have.get(index) {
                self.bytes_left += length;
            } else {
                self.satisfied.set(index);
            }
        }
        // Pieces in progress that are no longer needed are abandoned.
        let abandoned: Vec<u32> = self.active.iter().filter(|(index, piece)| !piece.verifying && !wanted.get(**index)).map(|(i, _)| *i).collect();
        for index in abandoned {
            self.active.remove(&index);
            for peer in self.peers.values_mut() {
                let (cancelled, kept): (Vec<Block>, Vec<Block>) = peer.inflight.iter().partition(|b| b.index == index);
                cancelled.into_iter().for_each(|block| {
                    peer.send(Message::Cancel(block));
                });
                peer.inflight = kept;
            }
        }
        if !self.complete() {
            // A seed whose old connection is still closing is taken up
            // when that connection has ended.
            let (closing, free): (Vec<SocketAddr>, Vec<SocketAddr>) = self.seeds.drain(..).partition(|addr| self.live.contains(addr));
            self.seeds = closing;
            self.candidates.extend(free);
        }
        self.phase.send_if_modified(|phase| {
            let now = if self.satisfied.is_full() { Phase::Seeding } else { Phase::Downloading };
            *phase != Phase::Stopped && std::mem::replace(phase, now) != now
        });
        for addr in self.peers.keys().copied().collect::<Vec<_>>() {
            if !self.update_interest(addr) {
                self.drop_peer(addr);
            }
        }
        self.fill_all();
        self.connect_more();
    }

    /// Publishes which pieces are verified. The files may be changing, so
    /// what they look like is recorded later, in a quiet moment.
    fn save_resume(&mut self) {
        self.stamped = false;
        *self.resume.lock().expect("resume lock") = Some(resume::encode(&self.have, None));
    }

    fn publish(&self) {
        self.shared.left.store(self.bytes_left, Ordering::Relaxed);
        let now = Progress {
            state: if self.complete() { State::Seeding } else { State::Downloading },
            error: None,
            pieces_done: self.pieces_done,
            pieces_total: self.have.len(),
            checked: self.have.len(),
            bytes_done: self.bytes_have,
            bytes_total: self.meta.total_length,
            bytes_wanted: self.bytes_wanted,
            bytes_left: self.bytes_left,
            downloaded: self.shared.downloaded.load(Ordering::Relaxed),
            uploaded: self.shared.uploaded.load(Ordering::Relaxed),
            peers: self.peers.len(),
        };
        self.progress.send_if_modified(|current| {
            let changed = *current != now;
            *current = now;
            changed
        });
    }

    fn handle(&mut self, event: Event) -> std::io::Result<()> {
        match event {
            Event::Peers(addrs) => self.add_candidates(addrs, false, false),
            Event::LocalPeers(addrs) => self.add_candidates(addrs, true, false),
            Event::OtherPeers(addrs, local) => self.add_candidates(addrs, local, true),
            Event::Incoming { addr, link, info_hash, peer_id, extended, fast, slot } => {
                // Not beyond its share while another torrent waits for a connection.
                let room = self.live.len() < MAX_PEERS && !(self.live.len() >= self.shared.session.share() && self.shared.session.contended());
                if !self.is_turned_away(&addr.ip()) && !self.is_duplicate(&peer_id) && room && self.live.insert(addr) {
                    let origin = Origin::Incoming(link, peer_id, extended, fast, info_hash != self.shared.info_hash);
                    self.tasks.spawn(peer_task(addr, origin, slot, self.shared.clone(), self.events.clone()));
                }
            }
            #[cfg(feature = "webrtc")]
            Event::Linked { addr, link, outgoing, slot } => {
                let room = self.live.len() < MAX_PEERS && !(self.live.len() >= self.shared.session.share() && self.shared.session.contended());
                if !self.is_turned_away(&addr.ip()) && room && self.live.insert(addr) {
                    self.tasks.spawn(peer_task(addr, Origin::Linked(link, outgoing), slot, self.shared.clone(), self.events.clone()));
                }
            }
            Event::Adopted(mut kept) => {
                let (addr, slot) = (kept.addr, kept.slot.take());
                if let Some(slot) = slot
                    && !self.is_turned_away(&addr.ip())
                    && !self.is_duplicate(&kept.peer_id)
                    && self.live.len() < MAX_PEERS
                    && self.live.insert(addr)
                {
                    self.tasks.spawn(peer_task(addr, Origin::Adopted(kept), slot, self.shared.clone(), self.events.clone()));
                }
            }
            Event::Connected { addr, peer_id, outgoing, other, encrypted, utp, webrtc, fast, greeted, tx, uploaded, cancelled } => {
                if self.is_duplicate(&peer_id) {
                    return Ok(()); // dropping `tx` ends the connection task
                }
                let peer = Peer {
                    id: peer_id,
                    tx,
                    cancelled,
                    has: Bitfield::new(self.have.len()),
                    choking_us: true,
                    interested: false,
                    choking_them: true,
                    peer_interested: false,
                    inflight: Vec::new(),
                    depth: PIPELINE,
                    reqq: DEFAULT_REQQ,
                    arrived: (Instant::now(), 0),
                    last_data: Instant::now(),
                    round_down: 0,
                    uploaded,
                    uploaded_mark: 0,
                    downloaded: 0,
                    outgoing,
                    other,
                    encrypted,
                    utp,
                    webrtc,
                    client: None,
                    // Nothing listens at the address of a data channel.
                    listen: outgoing.then_some(addr).filter(|_| !webrtc),
                    ext_metadata: None,
                    ext_pex: None,
                    ext_holepunch: None,
                    holepunch_window: (Instant::now(), 0),
                    hash_window: (Instant::now(), 0),
                    allowed_out: Vec::new(),
                    allowed_budget: 0,
                    allowed_in: HashSet::new(),
                    pex_sent: HashSet::new(),
                    pex_next: Instant::now(),
                    pex_received: None,
                    fast,
                    rejects: 0,
                };
                // A fresh channel always has room for the first message.
                // With the fast extension one of the three is owed.
                if greeted {
                    // It was told that we have nothing when the metadata
                    // was asked for; what there is since is named singly.
                    for index in (0..self.have.len()).filter(|index| self.have.get(*index)) {
                        peer.send(Message::Have(index));
                    }
                } else if fast && self.pieces_done == 0 {
                    peer.send(Message::HaveNone);
                } else if fast && self.have.is_full() {
                    peer.send(Message::HaveAll);
                } else if self.pieces_done > 0 {
                    peer.send(Message::Bitfield(self.have.as_bytes().to_vec()));
                }
                // A few pieces the peer may have without waiting to be
                // unchoked. Which they are follows from its address, so
                // that coming back does not yield others.
                let mut peer = peer;
                if let (true, IpAddr::V4(ip)) = (fast, addr.ip()) {
                    let offered: Vec<u32> =
                        allowed_fast(ip, &self.shared.hash(other), self.have.len()).into_iter().filter(|index| self.have.get(*index)).collect();
                    peer.allowed_budget = offered.iter().map(|index| u64::from(self.meta.piece_len(*index))).sum();
                    for index in &offered {
                        peer.send(Message::AllowedFast(*index));
                    }
                    peer.allowed_out = offered;
                }
                self.peers.insert(addr, peer);
            }
            Event::Message { addr, message } => {
                if !self.on_message(addr, message) {
                    self.drop_peer(addr);
                }
            }
            Event::Disconnected { addr } => {
                let reached = self.peers.contains_key(&addr);
                self.live.remove(&addr);
                self.drop_peer(addr);
                if !reached {
                    self.ask_for_rendezvous(addr);
                }
                if let (false, Some(at)) = (self.complete(), self.seeds.iter().position(|seed| *seed == addr)) {
                    self.candidates.push_back(self.seeds.swap_remove(at));
                }
                self.connect_more();
            }
            Event::WebWant { seed, reply } => {
                // The first piece that is needed and that nobody works on.
                let free = |index: &u32| !self.satisfied.get(*index) && !self.active.contains_key(index);
                let index = (0..self.meta.pieces.len() as u32).find(free);
                if let Some(index) = index {
                    let blocks = self.meta.data_len(index).div_ceil(BLOCK_SIZE) as usize;
                    let piece = ActivePiece {
                        buf: Vec::new(),
                        sources: vec![None; blocks],
                        owner: Some(WEB_SEED_OWNER),
                        blocks: vec![BlockState::Requested; blocks],
                        missing_from: blocks,
                        verifying: false,
                    };
                    self.active.insert(index, piece);
                    self.web_pieces.insert(index, (seed, None));
                }
                let _ = reply.send(index);
            }
            Event::WebPiece { seed, index, data, verdict } => {
                let ours = self.web_pieces.get(&index).is_some_and(|(owner, _)| *owner == seed);
                let piece = self.active.get_mut(&index).filter(|piece| ours && !piece.verifying);
                match (piece, data) {
                    (Some(piece), Some(data)) if data.len() == self.meta.piece_len(index) as usize => {
                        self.shared.downloaded.fetch_add(data.len() as u64, Ordering::Relaxed);
                        piece.buf = data;
                        piece.blocks.fill(BlockState::Done);
                        self.web_pieces.insert(index, (seed, Some(verdict)));
                        self.verify(index);
                    }
                    // The fetch failed: the piece is free for others again.
                    (Some(_), _) => {
                        self.active.remove(&index);
                        self.web_pieces.remove(&index);
                        self.fill_all();
                    }
                    // The piece was given up meanwhile, for example deselected.
                    (None, _) if ours => drop(self.web_pieces.remove(&index)),
                    (None, _) => {}
                }
            }
            Event::Verified { index, result } => {
                let piece = self.active.remove(&index);
                let from_web = piece.as_ref().is_some_and(|piece| piece.owner == Some(WEB_SEED_OWNER));
                let sources = piece.map(|piece| piece.sources).unwrap_or_default();
                let web_seed = self.web_pieces.remove(&index).filter(|_| from_web);
                let (intact, digests, failed) = result?;
                if let Some((seed, verdict)) = web_seed {
                    if !intact {
                        warn!(index, seed, "a web seed delivered data that failed its hash check; it is not used again");
                    }
                    if let Some(verdict) = verdict {
                        let _ = verdict.send(intact);
                    }
                }
                let mut culprits: Vec<IpAddr> = Vec::new();
                if intact {
                    // Blocks that differ from the failed attempt were the bad ones.
                    if let Some(failed) = self.suspects.remove(&index) {
                        let changed = failed.iter().zip(&digests).filter(|((_, before), now)| before != *now);
                        culprits.extend(changed.filter_map(|((source, _), _)| *source));
                    }
                    self.on_piece_verified(index);
                } else {
                    warn!(index, "piece failed its hash check; downloading it again");
                    let mut distinct: Vec<IpAddr> = sources.iter().flatten().copied().collect();
                    distinct.sort_unstable();
                    distinct.dedup();
                    // The tree of a BitTorrent v2 file tells which block
                    // was wrong: a peer that has the piece is asked for
                    // the hashes of its blocks, preferably one that sent
                    // none of them. It cannot lie, as they must lead to
                    // the hash of the piece.
                    let second_opinion = failed.filter(|_| distinct.len() > 1 && self.held.len() < MAX_HELD_PIECES).and_then(|data| {
                        let request = self.meta.block_hashes_request(index)?;
                        let having = || self.peers.iter().filter(|(_, peer)| peer.has.get(index)).map(|(addr, _)| *addr);
                        let asked = having().find(|addr| !distinct.contains(&addr.ip())).or_else(|| having().next())?;
                        Some((data, request, asked))
                    });
                    if distinct.len() == 1 {
                        culprits = distinct;
                    } else if let Some((data, request, asked)) = second_opinion {
                        if let Some(peer) = self.peers.get(&asked) {
                            peer.send(Message::HashRequest(request.clone()));
                        }
                        let blocks = vec![BlockState::Done; sources.len()];
                        self.active.insert(index, ActivePiece { buf: data, sources, owner: None, blocks, missing_from: 0, verifying: true });
                        self.held.insert(index, Held { digests, asked, request, since: Instant::now() });
                    } else if self.suspects.len() < MAX_SUSPECT_PIECES || self.suspects.contains_key(&index) {
                        self.suspects.insert(index, sources.into_iter().zip(digests).collect());
                    }
                }
                self.punish(culprits);
                self.fill_all();
            }
            Event::ListPeers(reply) => {
                let peers = self.peers.iter().map(|(addr, peer)| PeerInfo {
                    addr: *addr,
                    client: peer.client.clone().unwrap_or_else(|| client_name(&peer.id)),
                    outgoing: peer.outgoing,
                    encrypted: peer.encrypted,
                    utp: peer.utp,
                    webrtc: peer.webrtc,
                    pieces: peer.has.count_ones(),
                    downloaded: peer.downloaded,
                    uploaded: peer.uploaded.load(Ordering::Relaxed),
                    choking_us: peer.choking_us,
                    interested: peer.interested,
                    choking_them: peer.choking_them,
                    peer_interested: peer.peer_interested,
                    other_swarm: peer.other,
                });
                let _ = reply.send(peers.collect());
            }
            Event::ListFetching(reply) => {
                let mut fetching: Vec<u32> = self.active.keys().copied().collect();
                fetching.sort_unstable();
                let _ = reply.send(fetching);
            }
            Event::ListWebSeeds(reply) => {
                let _ = reply.send(self.web_status.lock().expect("web seed status lock").clone());
            }
            Event::ListAbsent(reply) => {
                let mut absent = None;
                if !self.peers.is_empty() && self.meta.web_seeds.is_empty() {
                    let mut field = Bitfield::new(self.availability.len() as u32);
                    for (index, _) in self.availability.iter().enumerate().filter(|(_, peers)| **peers == 0) {
                        if !self.satisfied.get(index as u32) {
                            field.set(index as u32);
                        }
                    }
                    absent = Some(field);
                }
                let _ = reply.send(absent);
            }
            Event::ListTrackers(reply) => {
                // Within a tier as it is tried: the one that answers
                // first, those whose last announce failed last.
                let lists = self.tiers.iter().map(|tier| {
                    let mut list = tier.status.lock().expect("tracker status lock").clone();
                    list.sort_by_key(|info| match info.state {
                        TrackerState::Working => 0,
                        TrackerState::Failed => 2,
                        _ => 1,
                    });
                    list
                });
                let _ = reply.send(lists.flatten().collect());
            }
            Event::SetFiles { unwanted, high, low } => self.select(&unwanted, &high, &low),
            Event::SetTrackers(tiers) => self.set_trackers(tiers),
            Event::Demote(url) => {
                let mut tiers: Vec<Vec<String>> = self.tiers.iter().map(|tier| tier.urls.clone()).collect();
                if tracker::demote(&mut tiers, &url) {
                    tracing::info!(url, "the tracker keeps failing and is moved a tier later");
                    if !self.away.contains(&url) {
                        self.away.push(url.clone());
                    }
                    self.arrange(tiers);
                    self.moved(TrackerMove::Demoted(url));
                }
            }
            Event::Promote(url) => {
                let mut tiers: Vec<Vec<String>> = self.tiers.iter().map(|tier| tier.urls.clone()).collect();
                if self.away.contains(&url) {
                    // Where it is may be where it belongs by now: it is
                    // then only no longer one that was moved.
                    if tracker::promote(&mut tiers, &self.home, &self.away, &url) {
                        tracing::info!(url, "the tracker works again and is moved back to its tier");
                    }
                    self.away.retain(|other| *other != url);
                    *self.returned.entry(url.clone()).or_default() += 1;
                    self.arrange(tiers);
                    self.moved(TrackerMove::Promoted(url));
                }
            }
            Event::Reannounce => self.shared.reannounce.notify_waiters(),
            Event::Disconnect(addr) => {
                self.turned_away.retain(|_, since| since.elapsed() < TURNED_AWAY_FOR);
                if self.turned_away.len() < MAX_TURNED_AWAY {
                    self.turned_away.insert(addr.ip(), Instant::now());
                }
                self.drop_peer(addr);
                self.candidates.retain(|known| *known != addr);
                self.seeds.retain(|known| *known != addr);
            }
            Event::Named(addrs) => {
                for addr in &addrs {
                    self.turned_away.remove(&addr.ip());
                }
                self.add_candidates(addrs.clone(), false, false);
                self.candidates = moved_to_front(std::mem::take(&mut self.candidates), &addrs);
                self.connect_more();
            }
            Event::Banned(range) => self.shut_out(range),
            Event::Stamped(stamps) => {
                // Only if nothing was written in the meantime.
                if self.stamping && !self.stamped && self.active.is_empty() {
                    self.stamped = true;
                    *self.resume.lock().expect("resume lock") = Some(resume::encode(&self.have, Some(&stamps)));
                }
                self.stamping = false;
            }
        }
        Ok(())
    }

    /// Whether a peer at this address was disconnected on request not
    /// long ago.
    fn is_turned_away(&self, ip: &IpAddr) -> bool {
        self.turned_away.get(ip).is_some_and(|since| since.elapsed() < TURNED_AWAY_FOR)
    }

    /// Whoever keeps supplying bad data is shut out for a while.
    fn punish(&mut self, mut culprits: Vec<IpAddr>) {
        culprits.sort_unstable();
        culprits.dedup();
        for ip in culprits {
            if self.shared.session.strike(ip) {
                warn!(%ip, "peer banned for sending corrupt data");
                self.shut_out(Network::single(ip));
            }
        }
    }

    /// A peer's word on the blocks of a failed piece it was asked about:
    /// their hashes, or none if it will not say. The blocks that were
    /// right are kept and only the others are fetched again.
    fn on_block_hashes(&mut self, addr: SocketAddr, request: &[u8], answer: Option<&[u8]>) {
        let Some(index) = self.held.iter().find(|(_, held)| held.asked == addr && held.request == request).map(|(index, _)| *index) else {
            return;
        };
        let wrong = answer.and_then(|answer| self.meta.wrong_blocks(index, &self.held[&index].digests, answer)).filter(|wrong| !wrong.is_empty());
        let (Some(wrong), Some(piece)) = (wrong, self.active.get_mut(&index)) else {
            self.let_go(index);
            return;
        };
        self.held.remove(&index);
        debug!(index, ?wrong, "blocks of a failed piece are fetched again");
        let culprits = wrong.iter().filter_map(|block| piece.sources[*block]).collect();
        for block in wrong {
            piece.give_back(block, true);
            piece.sources[block] = None;
        }
        piece.verifying = false;
        self.punish(culprits);
        self.fill_all();
    }

    /// Gives up on learning which blocks of a held piece were wrong: it
    /// is fetched again whole, from one peer if it came from several.
    fn let_go(&mut self, index: u32) {
        let Some(held) = self.held.remove(&index) else { return };
        let sources = self.active.remove(&index).map(|piece| piece.sources).unwrap_or_default();
        if self.suspects.len() < MAX_SUSPECT_PIECES {
            self.suspects.insert(index, sources.into_iter().zip(held.digests).collect());
        }
        self.fill_all();
    }

    /// Drops the connections to banned addresses and forgets them.
    fn shut_out(&mut self, range: Network) {
        let same = |addr: &SocketAddr| range.contains(addr.ip());
        let connected: Vec<SocketAddr> = self.peers.keys().filter(|addr| same(addr)).copied().collect();
        connected.into_iter().for_each(|addr| self.drop_peer(addr));
        self.candidates.retain(|addr| !same(addr));
        self.seeds.retain(|addr| !same(addr));
    }

    fn is_duplicate(&self, peer_id: &[u8; 20]) -> bool {
        *peer_id == self.shared.session.peer_id || self.peers.values().any(|p| p.id == *peer_id)
    }

    fn on_piece_verified(&mut self, index: u32) {
        let length = u64::from(self.meta.piece_len(index));
        self.have.set(index);
        self.pieces_done += 1;
        self.bytes_have += length;
        // A piece deselected while it was in progress was not counted as missing.
        if !self.satisfied.get(index) {
            self.satisfied.set(index);
            self.bytes_left -= length;
        }
        self.save_resume();

        let complete = self.complete();
        let mut dropped = Vec::new();
        for (addr, peer) in &self.peers {
            // Once complete, other seeds are of no use to us nor we to them.
            if !peer.send(Message::Have(index)) || (complete && peer.has.is_full()) {
                dropped.push(*addr);
                if let (true, Some(listen)) = (peer.has.is_full(), peer.listen) {
                    if self.full.len() >= MAX_KNOWN_FULL {
                        self.full.clear();
                    }
                    self.full.insert(listen);
                }
                // Remembered in case more files are selected later.
                if let Some(listen) = peer.listen.filter(|listen| self.seeds.len() < MAX_PEERS && !self.seeds.contains(listen)) {
                    self.seeds.push(listen);
                }
            }
        }
        dropped.into_iter().for_each(|addr| self.drop_peer(addr));
        for addr in self.peers.keys().copied().collect::<Vec<_>>() {
            if !self.update_interest(addr) {
                self.drop_peer(addr);
            }
        }
        if complete {
            let _ = self.phase.send(Phase::Seeding);
        }
    }

    /// Queues peer addresses from an untrusted source for connection.
    /// Those found on the local network (`local`) need not be public.
    /// Takes in addresses to call on. Those found under the torrent's
    /// `other` info-hash are greeted with it, unless they are known
    /// under the first one too.
    fn add_candidates(&mut self, addrs: Vec<SocketAddr>, local: bool, other: bool) {
        if local {
            return self.meet_local_peers(addrs, other);
        }
        if self.others.len() >= 2 * MAX_CANDIDATES {
            self.others.retain(|addr| self.candidates.contains(addr));
        }
        // Complete, it still calls on those who may want it, but not on
        // those known to have everything themselves.
        let complete = self.complete();
        for addr in addrs {
            if complete && self.full.contains(&addr) {
                continue;
            }
            if self.candidates.len() < MAX_CANDIDATES
                && self.shared.session.may_connect(&addr)
                && !self.is_turned_away(&addr.ip())
                && !self.live.contains(&addr)
                && !self.candidates.contains(&addr)
            {
                self.candidates.push_back(addr);
                if other {
                    self.others.insert(addr);
                }
            } else if !other {
                self.others.remove(&addr);
            }
        }
        self.connect_more();
    }

    /// Handles an extension message (BEP 10). Returns `false` if the peer
    /// must be dropped.
    fn on_extended(&mut self, addr: SocketAddr, id: u8, payload: &[u8]) -> bool {
        let Some(peer) = self.peers.get_mut(&addr) else { return true };
        match id {
            0 => {
                let Some(theirs) = ext::parse_handshake(payload) else { return true };
                peer.ext_metadata = theirs.ut_metadata;
                peer.ext_pex = theirs.ut_pex.filter(|_| !self.shared.private);
                peer.ext_holepunch = theirs.ut_holepunch.filter(|_| self.shared.holepunch());
                peer.client = theirs.client;
                peer.reqq = theirs.reqq.unwrap_or(DEFAULT_REQQ);
                peer.depth = peer.depth.min(peer.reqq);
                if peer.listen.is_none() {
                    peer.listen = theirs.listen_port.map(|port| SocketAddr::new(addr.ip(), port));
                }
                self.exchange_peers(addr);
            }
            ext::UT_METADATA => {
                if let (Some(MetadataMessage::Request(piece)), Some(theirs)) = (ext::parse_metadata(payload), peer.ext_metadata) {
                    let reply = ext::metadata_reply(theirs, &self.shared.info, piece);
                    let _ = peer.tx.try_send(Command::Send(reply));
                }
            }
            ext::UT_HOLEPUNCH => {
                let Some(message) = ext::parse_holepunch(payload) else { return true };
                if peer.holepunch_window.0.elapsed() >= Duration::from_secs(60) {
                    peer.holepunch_window = (Instant::now(), 0);
                }
                peer.holepunch_window.1 += 1;
                if peer.holepunch_window.1 <= HOLEPUNCH_PER_MINUTE && self.shared.holepunch() {
                    let (theirs, listens) = (peer.ext_holepunch, peer.listen.unwrap_or(addr));
                    self.on_holepunch(addr, listens, theirs, message);
                }
            }
            ext::UT_PEX => {
                let (can_introduce, other) = (peer.ext_holepunch.is_some(), peer.other);
                let too_soon = peer.pex_received.is_some_and(|at| at.elapsed() < PEX_MIN_INTERVAL);
                if !self.shared.private && !too_soon {
                    peer.pex_received = Some(Instant::now());
                    // Peers said to be seeds or known to accept connections
                    // are tried before the others. The flags are only a
                    // peer's word, so they decide the order and no more.
                    let useful = ext::PEX_SEED | ext::PEX_REACHABLE;
                    let learned = ext::parse_pex(payload);
                    if self.prefer_obfuscation.len() < MAX_CANDIDATES {
                        self.prefer_obfuscation.extend(learned.iter().filter(|(_, flags)| flags & ext::PEX_ENCRYPTION != 0).map(|(addr, _)| *addr));
                    }
                    if can_introduce && self.introduced.len() < MAX_CANDIDATES {
                        let reachable = learned.iter().filter(|(_, flags)| flags & ext::PEX_HOLEPUNCH != 0);
                        self.introduced.extend(reachable.map(|(named, _)| (*named, addr)));
                    }
                    let (first, rest): (Vec<_>, Vec<_>) = learned.into_iter().partition(|(_, flags)| flags & useful != 0);
                    let first: Vec<SocketAddr> = first.into_iter().map(|(addr, _)| addr).collect();
                    self.add_candidates(rest.into_iter().map(|(addr, _)| addr).collect(), false, other);
                    self.add_candidates(first.clone(), false, other);
                    self.candidates = moved_to_front(std::mem::take(&mut self.candidates), &first);
                    // Only addresses that wait to be tried are kept.
                    self.prefer_obfuscation.retain(|addr| self.candidates.contains(addr));
                    self.introduced.retain(|addr, _| self.candidates.contains(addr) || self.live.contains(addr));
                }
            }
            _ => {}
        }
        true
    }

    /// Asks the peer that named `addr`, which could not be reached, to
    /// bring us together with it (BEP 55).
    fn ask_for_rendezvous(&mut self, addr: SocketAddr) {
        let Some(relay) = self.introduced.remove(&addr) else { return };
        if self.complete() || !self.shared.holepunch() {
            return;
        }
        // Not for a peer that is connected after all, having come by
        // itself, nor for this host under the address others know it by.
        if self.connected_to(&addr) || self.ourselves.contains(&addr) {
            return;
        }
        let Some(peer) = self.peers.get(&relay) else { return };
        let Some(id) = peer.ext_holepunch else { return };
        self.awaiting.retain(|_, since| since.elapsed() < RENDEZVOUS_PATIENCE);
        if self.awaiting.len() < MAX_OUTGOING && peer.send(ext::holepunch_message(id, Holepunch::Rendezvous(addr))) {
            debug!(%addr, %relay, "asking for a rendezvous");
            self.awaiting.insert(addr, Instant::now());
        }
    }

    /// Handles a hole punching message (BEP 55) from the peer at `addr`,
    /// which accepts connections at `listens` and takes such messages
    /// under the id `theirs`.
    fn on_holepunch(&mut self, addr: SocketAddr, listens: SocketAddr, theirs: Option<u8>, message: Holepunch) {
        match message {
            // The peer wants to reach another of our peers: both are told
            // to connect to each other now.
            Holepunch::Rendezvous(target) => {
                let Some(theirs) = theirs else { return };
                let known = self.peers.iter().find(|(other, peer)| **other == target || peer.listen == Some(target));
                let arranged = match known {
                    _ if target == addr || target == listens => Err(ext::HOLEPUNCH_NO_SELF),
                    None => Err(ext::HOLEPUNCH_NOT_CONNECTED),
                    Some((_, other)) => match other.ext_holepunch {
                        Some(id) if other.send(ext::holepunch_message(id, Holepunch::Connect(listens))) => Ok(()),
                        _ => Err(ext::HOLEPUNCH_NO_SUPPORT),
                    },
                };
                let answer = match arranged {
                    Ok(()) => Holepunch::Connect(target),
                    Err(code) => Holepunch::Error(target, code),
                };
                if let Some(peer) = self.peers.get(&addr) {
                    peer.send(ext::holepunch_message(theirs, answer));
                }
            }
            Holepunch::Connect(target) => {
                if !self.shared.session.may_connect(&target) || self.connected_to(&target) {
                    return;
                }
                let trying = self.live.contains(&target);
                match self.awaiting.get(&target).copied() {
                    // We asked for it, so the connection is ours to open.
                    Some(since) => {
                        if trying {
                            return;
                        }
                        self.awaiting.remove(&target);
                        if since.elapsed() >= RENDEZVOUS_PATIENCE || self.complete() || self.live.len() >= MAX_PEERS {
                            return;
                        }
                        let Some(slot) = self.shared.session.slot() else { return };
                        self.live.insert(target);
                        let origin = Origin::Outgoing { obfuscated: false, punched: true, other: self.others.remove(&target) };
                        self.tasks.spawn(peer_task(target, origin, slot, self.shared.clone(), self.events.clone()));
                    }
                    // The other peer asked and will connect: what it sends
                    // is let through the router by sending to it first.
                    // Should its connection not come, ours is tried: also
                    // where an attempt of our own, made when we heard of
                    // the peer, is still under way and will fail, as it
                    // began before the peer's router knew our address.
                    None => {
                        if let Some(utp) = &self.shared.session.utp {
                            utp.open_path(target);
                            if self.returning.len() < MAX_OUTGOING {
                                self.returning.insert(target, Instant::now());
                            }
                        }
                    }
                }
            }
            Holepunch::Error(target, code) => {
                debug!(%target, code, "a rendezvous could not be arranged");
                self.awaiting.remove(&target);
                // The address is our own, as that peer sees us.
                if code == ext::HOLEPUNCH_NO_SELF && self.ourselves.len() < MAX_OUTGOING {
                    self.ourselves.insert(target);
                }
            }
        }
    }

    /// Tells a peer which other peers joined and left since the last
    /// message to it (BEP 11).
    fn exchange_peers(&mut self, addr: SocketAddr) {
        let pieces = self.have.len();
        let flags = |p: &Peer| {
            let seed = if p.has.count_ones() == pieces { ext::PEX_SEED } else { 0 };
            let encrypted = if p.encrypted { ext::PEX_ENCRYPTION } else { 0 };
            let utp = if p.utp { ext::PEX_UTP } else { 0 } | if p.ext_holepunch.is_some() { ext::PEX_HOLEPUNCH } else { 0 };
            seed | encrypted | utp | if p.outgoing { ext::PEX_REACHABLE } else { 0 }
        };
        // Only those who know the torrent by the same info-hash: the
        // others could not be greeted by this peer.
        let swarm = self.peers.get(&addr).is_some_and(|peer| peer.other);
        let current: HashMap<SocketAddr, u8> =
            self.peers.iter().filter(|(other, peer)| **other != addr && peer.other == swarm).filter_map(|(_, p)| Some((p.listen?, flags(p)))).collect();
        let Some(peer) = self.peers.get_mut(&addr) else { return };
        let Some(theirs) = peer.ext_pex.filter(|_| peer.pex_next <= Instant::now()) else { return };
        let limit = ext::PEX_MAX_ADDRESSES;
        let new = current.iter().filter(|(listen, _)| !peer.pex_sent.contains(*listen));
        let added: Vec<(SocketAddr, u8)> = new.map(|(listen, flags)| (*listen, *flags)).take(limit).collect();
        let gone = peer.pex_sent.iter().filter(|listen| !current.contains_key(*listen));
        let dropped: Vec<SocketAddr> = gone.copied().take(limit).collect();
        if added.is_empty() && dropped.is_empty() {
            return;
        }
        if peer.send(ext::pex_message(theirs, &added, &dropped)) {
            peer.pex_sent.extend(added.iter().map(|(listen, _)| *listen));
            dropped.iter().for_each(|gone| {
                peer.pex_sent.remove(gone);
            });
            peer.pex_next = Instant::now() + PEX_INTERVAL;
        }
    }

    /// Connects to peers that announced themselves on the local network,
    /// also while seeding: such a peer may not hear of us for minutes
    /// otherwise. An address is tried once in a while only, since anyone
    /// on the network can announce anything.
    fn meet_local_peers(&mut self, addrs: Vec<SocketAddr>, other: bool) {
        let now = Instant::now();
        self.local_tried.retain(|_, tried| now.duration_since(*tried) < LOCAL_RETRY);
        for addr in addrs {
            if addr.port() == 0
                || self.shared.session.is_banned(&addr.ip())
                || self.is_turned_away(&addr.ip())
                || self.live.contains(&addr)
                || self.live.len() >= MAX_OUTGOING
                || self.local_tried.len() >= MAX_LOCAL_TRIED
                || self.local_tried.contains_key(&addr)
            {
                continue;
            }
            let Some(slot) = self.shared.session.slot() else { break };
            self.local_tried.insert(addr, now);
            self.live.insert(addr);
            self.tasks.spawn(peer_task(addr, Origin::Outgoing { obfuscated: false, punched: false, other }, slot, self.shared.clone(), self.events.clone()));
        }
    }

    /// Gives up connections beyond this torrent's share while another
    /// torrent waits for one: a few at a time, those of least use first.
    fn yield_connections(&mut self) {
        let share = self.shared.session.share();
        if self.live.len() <= share || !self.shared.session.contended() {
            return;
        }
        let mut peers: Vec<(SocketAddr, (bool, bool, bool))> = (self.peers.iter())
            .map(|(addr, peer)| (*addr, (!peer.inflight.is_empty(), peer.round_down > 0, peer.peer_interested && !peer.choking_them)))
            .collect();
        peers.sort_by_key(|(_, use_of_it)| *use_of_it);
        for (addr, _) in peers.into_iter().take((self.live.len() - share).min(YIELD_AT_ONCE)) {
            debug!(%addr, "giving up a connection for a torrent that has none to spare");
            self.drop_peer(addr);
        }
    }

    fn connect_more(&mut self) {
        let share = self.shared.session.share();
        let complete = self.complete();
        let most = if complete { MAX_OUTGOING_SEEDING } else { MAX_OUTGOING };
        while self.live.len() < most && !self.candidates.is_empty() {
            if complete && self.candidates.front().is_some_and(|addr| self.full.contains(addr)) {
                self.candidates.pop_front();
                continue;
            }
            // The session limits connections across all torrents. When
            // they run out, a torrent with less than its share says so,
            // and one with more leaves what comes free to the others.
            if self.live.len() >= share && self.shared.session.contended() {
                break;
            }
            let Some(slot) = self.shared.session.slot() else {
                if self.live.len() < share {
                    self.shared.session.note_starved();
                }
                break;
            };
            let Some(addr) = self.candidates.pop_front() else { break };
            let obfuscated = self.prefer_obfuscation.remove(&addr);
            let other = self.others.remove(&addr);
            if self.live.insert(addr) {
                self.tasks.spawn(peer_task(addr, Origin::Outgoing { obfuscated, punched: false, other }, slot, self.shared.clone(), self.events.clone()));
            }
        }
    }

    /// Whether a peer that accepts connections at `target` is connected,
    /// whichever side opened the connection.
    fn connected_to(&self, target: &SocketAddr) -> bool {
        self.peers.iter().any(|(addr, peer)| addr == target || peer.listen == Some(*target))
    }

    /// Connects to the peers that asked for a rendezvous with us and did
    /// not get through in their time. Their router lets through what
    /// comes from our address since they sent to it; where ours gave what
    /// we sent another port than the one they tried, theirs may still take
    /// our request when it did not take us for the one they had tried.
    fn return_rendezvous(&mut self) {
        let due: Vec<(SocketAddr, Instant)> =
            self.returning.iter().filter(|(_, since)| since.elapsed() >= RENDEZVOUS_RETURN).map(|(addr, since)| (*addr, *since)).collect();
        for (target, since) in due {
            // An attempt of our own that is still under way is waited for,
            // for as long as the peer waits for us.
            let connected = self.connected_to(&target);
            if !connected && self.live.contains(&target) && since.elapsed() < RENDEZVOUS_PATIENCE {
                continue;
            }
            self.returning.remove(&target);
            if connected || self.live.contains(&target) || self.live.len() >= MAX_PEERS || !self.shared.session.may_connect(&target) {
                continue;
            }
            let Some(slot) = self.shared.session.slot() else { continue };
            debug!(%target, "the peer that asked for a rendezvous did not connect; trying from this side");
            self.live.insert(target);
            let origin = Origin::Outgoing { obfuscated: false, punched: true, other: self.others.remove(&target) };
            self.tasks.spawn(peer_task(target, origin, slot, self.shared.clone(), self.events.clone()));
        }
    }

    /// Closes connections where the session has more than a lowered
    /// limit allows: first those nothing is asked of, and of them those
    /// from which nothing came for longest.
    fn shed(&mut self) {
        let excess = self.shared.session.excess(self.peers.len());
        if excess == 0 {
            return;
        }
        let mut peers: Vec<(bool, Instant, SocketAddr)> = self.peers.iter().map(|(addr, peer)| (!peer.inflight.is_empty(), peer.last_data, *addr)).collect();
        peers.sort();
        for (_, _, addr) in peers.into_iter().take(excess) {
            debug!(%addr, "closing a connection beyond the lowered limit");
            self.drop_peer(addr);
        }
    }

    fn on_tick(&mut self) {
        self.return_rendezvous();
        self.shed();
        let unanswered = |held: &Held| held.since.elapsed() > HELD_PATIENCE || !self.peers.contains_key(&held.asked);
        let unanswered: Vec<u32> = self.held.iter().filter(|(_, held)| unanswered(held)).map(|(index, _)| *index).collect();
        unanswered.into_iter().for_each(|index| self.let_go(index));
        // Picks up what a rejected request left idle.
        self.fill_all();
        let snubbed: Vec<SocketAddr> =
            self.peers.iter().filter(|(_, p)| !p.inflight.is_empty() && p.last_data.elapsed() > SNUB_TIMEOUT).map(|(addr, _)| *addr).collect();
        for addr in snubbed {
            debug!(%addr, "dropping snubbed peer");
            self.drop_peer(addr);
        }
        if self.complete() {
            let full: Vec<(SocketAddr, Option<SocketAddr>)> =
                self.peers.iter().filter(|(_, peer)| peer.has.is_full()).map(|(addr, peer)| (*addr, peer.listen)).collect();
            for (addr, listen) in full {
                if let Some(listen) = listen {
                    if self.full.len() >= MAX_KNOWN_FULL {
                        self.full.clear();
                    }
                    self.full.insert(listen);
                }
                if let Some(listen) = listen.filter(|listen| self.seeds.len() < MAX_PEERS && !self.seeds.contains(listen)) {
                    self.seeds.push(listen);
                }
                self.drop_peer(addr);
            }
        }
        for addr in self.peers.keys().copied().collect::<Vec<_>>() {
            self.exchange_peers(addr);
        }
        // Once the download rests, note what the files look like.
        if self.complete() && !self.stamped && !self.stamping && self.active.is_empty() {
            self.stamping = true;
            let (shared, events) = (self.shared.clone(), self.events.clone());
            self.tasks.spawn(async move {
                if let Ok(Ok(stamps)) = spawn_blocking(move || shared.storage.stamps()).await {
                    let _ = events.send(Event::Stamped(stamps)).await;
                }
            });
        }
        self.yield_connections();
        // Candidates may have been waiting for a free connection slot.
        self.connect_more();
        let short_of_peers = !self.complete() && self.live.len() < FEW_PEERS && self.candidates.is_empty();
        if short_of_peers && self.early_announce.elapsed() >= EARLY_ANNOUNCE_INTERVAL {
            self.early_announce = Instant::now();
            self.shared.reannounce.notify_waiters();
        }
        self.ticks += 1;
        self.rechoke(self.ticks.is_multiple_of(3));
        self.fill_all();
    }

    /// The choking algorithm: unchoke the interested peers with the best
    /// transfer rate over the last round (download rate while leeching,
    /// upload rate while seeding), plus one optimistic unchoke that rotates
    /// so that new peers get a chance to prove themselves.
    fn rechoke(&mut self, rotate_optimistic: bool) {
        let seeding = self.complete();
        let mut ranked: Vec<(u64, SocketAddr)> = Vec::new();
        for (addr, peer) in &mut self.peers {
            let uploaded = peer.uploaded.load(Ordering::Relaxed);
            let rate = if seeding { uploaded - peer.uploaded_mark } else { peer.round_down };
            peer.uploaded_mark = uploaded;
            peer.round_down = 0;
            if peer.peer_interested {
                ranked.push((rate, *addr));
            }
        }
        ranked.sort_unstable_by_key(|&(rate, _)| std::cmp::Reverse(rate));
        let mut unchoked: HashSet<SocketAddr> = ranked.iter().take(UPLOAD_SLOTS).map(|(_, addr)| *addr).collect();

        let others: Vec<SocketAddr> = ranked.iter().skip(UPLOAD_SLOTS).map(|(_, addr)| *addr).collect();
        if rotate_optimistic || !self.optimistic.is_some_and(|addr| others.contains(&addr)) {
            self.optimistic = (!others.is_empty()).then(|| others[rand::random_range(0..others.len())]);
        }
        unchoked.extend(self.optimistic);

        let mut dropped = Vec::new();
        for (addr, peer) in &mut self.peers {
            let choke = !unchoked.contains(addr);
            if choke != peer.choking_them {
                peer.choking_them = choke;
                if choke {
                    // What the peer asked for so far is no longer owed.
                    peer.cancelled.chokes.fetch_add(1, Ordering::Relaxed);
                    peer.cancelled.blocks.lock().expect("cancel lock").clear();
                }
                if !peer.send(if choke { Message::Choke } else { Message::Unchoke }) {
                    dropped.push(*addr);
                }
            }
        }
        dropped.into_iter().for_each(|addr| self.drop_peer(addr));
    }

    /// Forgets a peer and returns its outstanding blocks to the pool. The
    /// connection task ends once its command channel is dropped here.
    fn drop_peer(&mut self, addr: SocketAddr) {
        let Some(peer) = self.peers.remove(&addr) else { return };
        for index in peer.has.ones() {
            self.availability[index as usize] -= 1;
        }
        release(&mut self.active, &peer.inflight, addr);
        self.fill_all();
    }

    /// Handles a peer message. Returns `false` if the peer misbehaved or
    /// cannot keep up and must be dropped.
    fn on_message(&mut self, addr: SocketAddr, message: Message) -> bool {
        if let Message::Extended { id, payload } = &message {
            return self.on_extended(addr, *id, payload);
        }
        // Unchoke immediately if an upload slot is free, rather than making
        // the peer wait for the next choking round.
        let free_slot = self.peers.values().filter(|p| p.peer_interested && !p.choking_them).count() <= UPLOAD_SLOTS;
        let Some(peer) = self.peers.get_mut(&addr) else {
            return true; // late message from a peer already dropped
        };
        let all = message == Message::HaveAll;
        // A peer that has everything is of no use once we want nothing
        // more, and we are of none to it.
        let complete = self.satisfied.is_full();
        match message {
            Message::Choke => {
                peer.choking_us = true;
                if peer.fast && !peer.inflight.is_empty() {
                    // With the fast extension the peer answers each open
                    // request itself, with the block or a rejection.
                    return true;
                }
                release(&mut self.active, &peer.inflight, addr);
                peer.inflight.clear();
                self.fill_all();
                return true;
            }
            Message::Unchoke => peer.choking_us = false,
            Message::Interested => {
                peer.peer_interested = true;
                if peer.choking_them && free_slot {
                    peer.choking_them = false;
                    return peer.send(Message::Unchoke);
                }
                return true;
            }
            Message::NotInterested => {
                peer.peer_interested = false;
                if !peer.choking_them {
                    // Its upload slot is free for others at once, and what
                    // it asked for so far is no longer owed.
                    peer.choking_them = true;
                    peer.cancelled.chokes.fetch_add(1, Ordering::Relaxed);
                    peer.cancelled.blocks.lock().expect("cancel lock").clear();
                    return peer.send(Message::Choke);
                }
                return true;
            }
            Message::Have(index) => {
                if index >= self.have.len() {
                    return false;
                }
                if !peer.has.get(index) {
                    peer.has.set(index);
                    self.availability[index as usize] += 1;
                }
            }
            Message::Bitfield(bytes) => {
                let Some(bits) = Bitfield::from_bytes(&bytes, self.have.len()) else {
                    return false;
                };
                for index in peer.has.ones() {
                    self.availability[index as usize] -= 1;
                }
                for index in bits.ones() {
                    self.availability[index as usize] += 1;
                }
                peer.has = bits;
                // Two seeds have nothing for each other. The address the
                // peer can be reached at is remembered in case more files
                // are selected later; one that connected to us may still
                // be about to say it, so the next tick lets it go.
                if complete
                    && peer.has.is_full()
                    && let Some(listen) = peer.listen
                {
                    if self.full.len() >= MAX_KNOWN_FULL {
                        self.full.clear();
                    }
                    self.full.insert(listen);
                    if self.seeds.len() < MAX_PEERS && !self.seeds.contains(&listen) {
                        self.seeds.push(listen);
                    }
                    return false;
                }
            }
            Message::HaveAll | Message::HaveNone => {
                let mut bits = Bitfield::new(self.have.len());
                if all {
                    (0..bits.len()).for_each(|index| bits.set(index));
                }
                for index in peer.has.ones() {
                    self.availability[index as usize] -= 1;
                }
                for index in bits.ones() {
                    self.availability[index as usize] += 1;
                }
                peer.has = bits;
                // Two seeds have nothing for each other. The address the
                // peer can be reached at is remembered in case more files
                // are selected later; one that connected to us may still
                // be about to say it, so the next tick lets it go.
                if complete
                    && peer.has.is_full()
                    && let Some(listen) = peer.listen
                {
                    if self.full.len() >= MAX_KNOWN_FULL {
                        self.full.clear();
                    }
                    self.full.insert(listen);
                    if self.seeds.len() < MAX_PEERS && !self.seeds.contains(&listen) {
                        self.seeds.push(listen);
                    }
                    return false;
                }
            }
            Message::Reject(block) => {
                let Some(position) = peer.inflight.iter().position(|b| *b == block) else {
                    return true; // not asked for, or given up already
                };
                peer.inflight.swap_remove(position);
                if peer.choking_us {
                    // What it allowed while choking us it allows no more.
                    peer.allowed_in.remove(&block.index);
                    release_block(&mut self.active, block);
                    return true;
                }
                peer.rejects += 1;
                if peer.rejects > MAX_REJECTS {
                    return false; // unchoked, yet it serves nothing
                }
                if !peer.inflight.is_empty() {
                    release_block(&mut self.active, block);
                    return true;
                }
                // Nothing is owed by this peer any more: others may take
                // over its pieces. It is asked again at the next tick
                // rather than at once, so that a peer which keeps
                // rejecting is not asked in a tight loop.
                release(&mut self.active, &[block], addr);
                for other in self.peers.keys().copied().filter(|other| *other != addr).collect::<Vec<_>>() {
                    if !self.fill(other) {
                        self.drop_peer(other);
                    }
                }
                return true;
            }
            // Advice we do not act on: pieces are picked by rarity.
            Message::Suggest(_) => return true,
            // A piece that may be asked for while the peer chokes us.
            Message::AllowedFast(index) => {
                if !peer.fast || index >= self.have.len() || peer.allowed_in.len() >= MAX_ALLOWED_FAST {
                    return true;
                }
                peer.allowed_in.insert(index);
            }
            Message::Request(block) => {
                if peer.choking_them {
                    // One of the few pieces the peer may have regardless,
                    // each once.
                    let allowed = peer.allowed_out.contains(&block.index) && u64::from(block.length) <= peer.allowed_budget;
                    if !allowed {
                        // Raced with our choke. With the fast extension the
                        // peer is told that nothing will come.
                        if peer.fast {
                            let _ = peer.send(Message::Reject(block));
                        }
                        return true;
                    }
                }
                let valid = self.have.get(block.index)
                    && (1..=MAX_REQUEST_LENGTH).contains(&block.length)
                    && block.begin.checked_add(block.length).is_some_and(|end| end <= self.meta.piece_len(block.index));
                if !valid {
                    return false;
                }
                if peer.choking_them {
                    peer.allowed_budget -= u64::from(block.length);
                }
                // A new request for a block replaces an earlier cancellation.
                peer.cancelled.blocks.lock().expect("cancel lock").remove(&block);
                // If the queue is full the request is dropped; the peer will ask again.
                let _ = peer.tx.try_send(Command::Serve(block, peer.cancelled.chokes.load(Ordering::Relaxed)));
                return true;
            }
            Message::Piece { index, begin, data } => {
                let wanted = |b: &Block| b.index == index && b.begin == begin && b.length as usize == data.len();
                let Some(position) = peer.inflight.iter().position(wanted) else {
                    return true; // unsolicited or already released; ignore
                };
                peer.inflight.swap_remove(position);
                peer.last_data = Instant::now();
                peer.arrived.1 += 1;
                let since = peer.arrived.0.elapsed().as_secs_f64();
                if since >= 1.0 {
                    let wanted = (f64::from(peer.arrived.1) / since * PIPELINE_SECONDS) as usize;
                    peer.depth = wanted.clamp(PIPELINE, MAX_PIPELINE).min(peer.reqq);
                    peer.arrived = (Instant::now(), 0);
                }
                peer.rejects = 0;
                peer.round_down += data.len() as u64;
                peer.downloaded += data.len() as u64;
                self.shared.downloaded.fetch_add(data.len() as u64, Ordering::Relaxed);
                if let Some(piece) = self.active.get_mut(&index).filter(|p| !p.verifying) {
                    let begin = begin as usize;
                    piece.buf[begin..begin + data.len()].copy_from_slice(&data);
                    piece.sources[begin / BLOCK_SIZE as usize] = Some(addr.ip());
                    piece.blocks[begin / BLOCK_SIZE as usize] = BlockState::Done;
                    if piece.blocks.iter().all(|b| *b == BlockState::Done) {
                        self.verify(index);
                    }
                }
                // In endgame mode others were asked for the same block.
                let block = Block { index, begin, length: data.len() as u32 };
                for (other, peer) in &mut self.peers {
                    if *other != addr
                        && let Some(position) = peer.inflight.iter().position(|b| *b == block)
                    {
                        peer.inflight.swap_remove(position);
                        peer.send(Message::Cancel(block));
                        self.endgame.2 += 1;
                    }
                }
            }
            Message::Cancel(block) => {
                // The block may be waiting in the peer's queue; its
                // connection task skips it there.
                let mut cancelled = peer.cancelled.blocks.lock().expect("cancel lock");
                if cancelled.len() < MAX_CANCELLED {
                    cancelled.insert(block);
                }
                return true;
            }
            // The hashes between a piece and its file's root are not
            // handed out; a peer that needs them is told so at once and
            // asks another.
            Message::HashRequest(request) => {
                if let Some(peer) = self.peers.get_mut(&addr) {
                    if peer.hash_window.0.elapsed() >= Duration::from_secs(60) {
                        peer.hash_window = (Instant::now(), 0);
                    }
                    // The hashes of the blocks of a piece we have are
                    // worked out from the piece, off this task.
                    // A torrent with both kinds of hashes that is read the
                    // older way answers from its other reading.
                    let trees = self.meta.twin.as_deref().unwrap_or(&self.meta);
                    let blocks_of = trees.piece_of_block_request(&request).filter(|piece| self.have.get(*piece));
                    peer.hash_window.1 += if blocks_of.is_some() { BLOCK_HASHES_COST } else { 1 };
                    let within = peer.hash_window.1 <= HASH_REQUESTS_PER_MINUTE;
                    if let Some(piece) = blocks_of.filter(|_| within) {
                        let (meta, shared, tx) = (self.meta.clone(), self.shared.clone(), peer.tx.clone());
                        self.tasks.spawn(async move {
                            let asked = request.clone();
                            let answer = spawn_blocking(move || {
                                let trees = meta.twin.as_deref().unwrap_or(&meta);
                                let mut data = vec![0u8; trees.piece_len(piece) as usize];
                                shared.storage.read(piece_offset(trees, piece), &mut data).ok()?;
                                trees.block_hashes(&asked, piece, &data)
                            });
                            let reply = match answer.await {
                                Ok(Some(answer)) => Message::Hashes(answer),
                                _ => Message::HashReject(request),
                            };
                            let _ = tx.send(Command::Send(reply)).await;
                        });
                        return true;
                    }
                    let answer = trees.answer_hash_request(&request).filter(|_| within);
                    peer.send(match answer {
                        Some(answer) => Message::Hashes(answer),
                        None => Message::HashReject(request),
                    });
                }
                return true;
            }
            Message::Hashes(answer) => {
                self.on_block_hashes(addr, &answer[..48], Some(&answer));
                return true;
            }
            Message::HashReject(request) => {
                self.on_block_hashes(addr, &request, None);
                return true;
            }
            Message::KeepAlive | Message::Extended { .. } | Message::Unknown(_) => return true,
        }
        self.update_interest(addr) && self.fill(addr)
    }

    /// Works out the order in which new pieces are started: those of
    /// high-priority files first, then the rarest with ties in random
    /// order, or simply the first that is missing. Looking through every
    /// piece for each new one would be slow for large torrents, so the
    /// order is kept for a while; pieces finished since are skipped.
    fn replan(&mut self, sequential: bool, edges_first: bool) {
        let started = Instant::now();
        let mut plan: Vec<u32> = (0..self.have.len()).filter(|&index| !self.satisfied.get(index)).collect();
        let (rank, edges) = (&self.rank, &self.edges);
        let rank = |index: u32| if edges_first && edges.get(index) { RANK_EDGE } else { rank[index as usize] };
        if sequential {
            plan.sort_by_key(|&index| rank(index));
        } else {
            plan.shuffle(&mut rand::rng());
            plan.sort_by_key(|&index| (rank(index), self.availability[index as usize]));
        }
        self.plan = plan;
        self.plan_sequential = sequential;
        self.plan_edges = edges_first;
        self.plan_stale = false;
        self.plan_at = Instant::now();
        // The larger the torrent, the longer the order is kept.
        self.plan_age = PLAN_AGE.max(started.elapsed() * 20);
    }

    fn update_interest(&mut self, addr: SocketAddr) -> bool {
        let Some(peer) = self.peers.get_mut(&addr) else { return true };
        let wanted = peer.has.has_any_missing_from(&self.satisfied);
        if wanted == peer.interested {
            return true;
        }
        peer.interested = wanted;
        peer.send(if wanted { Message::Interested } else { Message::NotInterested })
    }

    /// Tops up the peer's request pipeline. Returns `false` if the peer's
    /// command queue is full, in which case it must be dropped.
    fn fill(&mut self, addr: SocketAddr) -> bool {
        // Endgame: every missing piece is already being downloaded.
        let needed = (self.have.len() - self.satisfied.count_ones()) as usize;
        let endgame = needed > 0 && self.active.len() >= needed;
        if endgame != self.endgame.0 {
            self.endgame.0 = endgame;
            debug!(on = endgame, pieces_missing = needed, asked_twice = self.endgame.1, cancelled = self.endgame.2, "endgame mode");
        }
        let sequential = self.shared.tuning.sequential.load(Ordering::Relaxed);
        // Nothing can be asked of a peer that chokes us and allows no
        // piece regardless, has nothing we lack, or has been asked for
        // enough. A download in order takes no piece out of turn, so it
        // leaves the allowed ones alone.
        let idle = |peer: &Peer| {
            (peer.choking_us && (sequential || peer.allowed_in.is_empty())) || !peer.interested || peer.inflight.len() >= peer.depth.max(ENDGAME_PIPELINE)
        };
        if self.peers.get(&addr).is_none_or(idle) {
            return true;
        }
        let edges_first = self.shared.tuning.edges_first.load(Ordering::Relaxed);
        let changed = self.plan_sequential != sequential || self.plan_edges != edges_first;
        if !endgame && (self.plan_stale || changed || self.plan_at.elapsed() > self.plan_age) {
            self.replan(sequential, edges_first);
        }
        // In endgame no piece is left to start.
        let plan: &[u32] = if endgame { &[] } else { &self.plan };
        let Some(peer) = self.peers.get_mut(&addr) else { return true };
        // While it chokes us, only the pieces it allows count as its own.
        let allowed = peer.choking_us.then(|| {
            let mut allowed = Bitfield::new(peer.has.len());
            peer.allowed_in.iter().filter(|index| peer.has.get(**index)).for_each(|index| allowed.set(*index));
            allowed
        });
        // Requests never take up the whole command queue: what the peer
        // asks of us goes through it as well.
        while peer.inflight.len() < peer.depth && peer.tx.capacity() > COMMAND_QUEUE / 4 {
            let single = |index: u32| self.suspects.contains_key(&index).then_some(addr);
            let picked = pick(&mut self.active, &self.satisfied, plan, allowed.as_ref().unwrap_or(&peer.has), &self.meta, addr, single);
            let Some(block) = picked else {
                break;
            };
            if peer.inflight.is_empty() {
                peer.last_data = Instant::now();
            }
            peer.inflight.push(block);
            if !peer.send(Message::Request(block)) {
                return false;
            }
        }
        // Rather than wait for a slow peer to deliver the last blocks, ask
        // this one for them as well; the first copy to arrive wins.
        while endgame && !peer.choking_us && peer.inflight.len() < ENDGAME_PIPELINE {
            let Some(block) = pick_duplicate(&self.active, &peer.has, &peer.inflight, &self.meta) else { break };
            if peer.inflight.is_empty() {
                peer.last_data = Instant::now();
            }
            peer.inflight.push(block);
            self.endgame.1 += 1;
            if !peer.send(Message::Request(block)) {
                return false;
            }
        }
        true
    }

    fn fill_all(&mut self) {
        let addrs: Vec<SocketAddr> = self.peers.keys().copied().collect();
        for addr in addrs {
            if !self.fill(addr) {
                self.drop_peer(addr);
            }
        }
    }

    /// Hashes a fully received piece off the async threads and, if it is
    /// correct, writes it to disk. The outcome returns as `Event::Verified`.
    fn verify(&mut self, index: u32) {
        let Some(piece) = self.active.get_mut(&index) else { return };
        piece.verifying = true;
        let data = std::mem::take(&mut piece.buf);
        let suspect = self.suspects.contains_key(&index);
        let (meta, shared, events) = (self.meta.clone(), self.shared.clone(), self.events.clone());
        self.tasks.spawn(async move {
            let job = spawn_blocking(move || {
                // For BitTorrent v2 the digests are the start of what the
                // file's tree holds for each block.
                let short = |block: &[u8]| -> [u8; 20] {
                    match meta.is_v2() {
                        true => sha2::Sha256::digest(block)[..20].try_into().expect("20 bytes"),
                        false => Sha1::digest(block).into(),
                    }
                };
                let digests = || data.chunks(BLOCK_SIZE as usize).map(short).collect();
                if !meta.piece_matches(index, &data) {
                    let digests = digests();
                    return Ok((false, digests, meta.is_v2().then_some(data)));
                }
                shared.storage.write(piece_offset(&meta, index), &data)?;
                Ok((true, if suspect { digests() } else { Vec::new() }, None))
            });
            let result = job.await.unwrap_or_else(|e| Err(std::io::Error::other(e)));
            let _ = events.send(Event::Verified { index, result }).await;
        });
    }
}

/// A readable client name from an Azureus-style peer id such as
/// `-TR4060-…`; other ids are untrusted bytes and yield "Unknown".
pub(super) fn client_name(peer_id: &[u8; 20]) -> String {
    let known = [
        ("AT", "Athelion"),
        ("A2", "aria2"),
        ("AZ", "Vuze"),
        ("BI", "BiglyBT"),
        ("BT", "BitTorrent"),
        ("DE", "Deluge"),
        ("KT", "KTorrent"),
        ("LT", "libtorrent"),
        ("lt", "libtorrent"),
        ("qB", "qBittorrent"),
        ("TR", "Transmission"),
        ("UT", "uTorrent"),
        ("UW", "uTorrent Web"),
        ("WW", "WebTorrent"),
    ];
    let valid = peer_id[0] == b'-' && peer_id[7] == b'-' && peer_id[1..7].iter().all(u8::is_ascii_alphanumeric);
    if !valid {
        return "Unknown".to_owned();
    }
    let code = std::str::from_utf8(&peer_id[1..3]).unwrap_or_default();
    let version: Vec<String> = peer_id[3..7].iter().map(|b| (*b as char).to_string()).collect();
    match known.iter().find(|(known, _)| *known == code) {
        Some((_, name)) => format!("{name} {}", version.join(".")),
        None => format!("{code} {}", version.join(".")),
    }
}

/// Returns requested blocks to the pool after a choke or disconnect.
/// A piece that only this peer was to supply is started afresh.
pub(super) fn release(active: &mut HashMap<u32, ActivePiece>, blocks: &[Block], addr: SocketAddr) {
    active.retain(|_, piece| piece.verifying || piece.owner != Some(addr));
    for block in blocks {
        if let Some(piece) = active.get_mut(&block.index) {
            piece.give_back((block.begin / BLOCK_SIZE) as usize, false);
        }
    }
}

/// Makes one requested block available to be asked for again.
pub(super) fn release_block(active: &mut HashMap<u32, ActivePiece>, block: Block) {
    if let Some(piece) = active.get_mut(&block.index) {
        piece.give_back((block.begin / BLOCK_SIZE) as usize, false);
    }
}

pub(super) fn block_at(meta: &Metainfo, index: u32, slot: usize) -> Block {
    let begin = slot as u32 * BLOCK_SIZE;
    Block { index, begin, length: BLOCK_SIZE.min(meta.data_len(index) - begin) }
}

/// The pieces a peer at `ip` may fetch while choked (BEP 6): up to
/// [`ALLOWED_FAST`] of them, the same ones for every address in its /24
/// network and for nobody else.
pub(super) fn allowed_fast(ip: std::net::Ipv4Addr, info_hash: &[u8; 20], pieces: u32) -> Vec<u32> {
    let wanted = ALLOWED_FAST.min(pieces as usize);
    let mut seed = (u32::from(ip) & 0xffff_ff00).to_be_bytes().to_vec();
    seed.extend(info_hash);
    let mut allowed = Vec::with_capacity(wanted);
    while allowed.len() < wanted {
        seed = Sha1::digest(&seed).to_vec();
        for part in seed.chunks_exact(4) {
            let index = u32::from_be_bytes(part.try_into().expect("4 bytes")) % pieces;
            if allowed.len() < wanted && !allowed.contains(&index) {
                allowed.push(index);
            }
        }
    }
    allowed
}

pub(super) fn outgoing_mode(session: mse::Encryption, peer_prefers: bool) -> mse::Encryption {
    match (session, peer_prefers) {
        (mse::Encryption::Allow, true) => mse::Encryption::Prefer,
        (mode, _) => mode,
    }
}

/// The queue with the addresses named moved to its front; the order within
/// each part stays.
pub(super) fn moved_to_front(queue: VecDeque<SocketAddr>, named: &[SocketAddr]) -> VecDeque<SocketAddr> {
    let (mut front, back): (VecDeque<SocketAddr>, VecDeque<SocketAddr>) = queue.into_iter().partition(|addr| named.contains(addr));
    front.extend(back);
    front
}

/// Reads every piece from disk and tells which match their hashes. One
/// thread reads, in order, and a few others hash what it read, as hashing
/// is the slower of the two on a fast disk; at most twice as many pieces
/// as there are hashing threads are held at a time.
pub(super) fn check_pieces(storage: &Storage, meta: &Metainfo, cancelled: &AtomicBool, progress: &watch::Sender<Progress>) -> std::io::Result<Bitfield> {
    let count = meta.pieces.len() as u32;
    let hashers = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, CHECK_HASHERS);
    let (work, queue) = std::sync::mpsc::sync_channel::<(u32, Vec<u8>)>(hashers);
    let queue = Mutex::new(queue);
    let (verdicts, results) = std::sync::mpsc::channel::<(u32, Option<u64>)>();
    let mut have = Bitfield::new(count);
    let (mut checked, mut pieces_done, mut bytes_done) = (0u32, 0u32, 0u64);
    let mut note = |(index, matched): (u32, Option<u64>), have: &mut Bitfield| {
        checked += 1;
        if let Some(length) = matched {
            have.set(index);
            pieces_done += 1;
            bytes_done += length;
        }
        if checked % CHECK_REPORT_EVERY == 0 || checked == count {
            progress.send_modify(|p| (p.checked, p.pieces_done, p.bytes_done) = (checked, pieces_done, bytes_done));
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..hashers {
            let (queue, verdicts) = (&queue, verdicts.clone());
            scope.spawn(move || {
                loop {
                    let next = queue.lock().expect("check queue lock").recv();
                    let Ok((index, data)) = next else { break };
                    let matched = meta.piece_matches(index, &data).then_some(data.len() as u64);
                    if verdicts.send((index, matched)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(verdicts);
        let read = (|| {
            for index in 0..count {
                if cancelled.load(Ordering::Relaxed) {
                    return Err(std::io::Error::other("the check was stopped"));
                }
                let mut data = vec![0u8; meta.piece_len(index) as usize];
                storage.read(piece_offset(meta, index), &mut data)?;
                if work.send((index, data)).is_err() {
                    return Err(std::io::Error::other("the check ended early"));
                }
                while let Ok(verdict) = results.try_recv() {
                    note(verdict, &mut have);
                }
            }
            Ok(())
        })();
        // The hashing threads end when there is no more work.
        drop(work);
        for verdict in &results {
            note(verdict, &mut have);
        }
        read
    })?;
    Ok(have)
}

/// The tiers to announce to: at most [`MAX_TIERS`] at a time. Where a
/// torrent names more, the trackers of the further tiers join the last
/// one, where they are tried in turn when those before them fail, so that
/// none is left out.
pub(super) fn fold_tiers(tiers: Vec<Vec<String>>) -> Vec<Vec<String>> {
    let mut tiers: Vec<Vec<String>> = tiers.into_iter().filter(|urls| !urls.is_empty()).collect();
    if tiers.len() > MAX_TIERS {
        let further: Vec<String> = tiers.drain(MAX_TIERS..).flatten().collect();
        let last = &mut tiers[MAX_TIERS - 1];
        for url in further {
            if !last.contains(&url) {
                last.push(url);
            }
        }
    }
    tiers
}

/// For endgame mode: a block that another peer was asked for and has not
/// delivered, which this peer has and was not asked for yet.
pub(super) fn pick_duplicate(active: &HashMap<u32, ActivePiece>, peer_has: &Bitfield, inflight: &[Block], meta: &Metainfo) -> Option<Block> {
    let shared = active.iter().filter(|(index, piece)| !piece.verifying && piece.owner.is_none() && peer_has.get(**index));
    shared.into_iter().find_map(|(&index, piece)| {
        let pending = piece.blocks.iter().enumerate().filter(|(_, state)| **state == BlockState::Requested);
        pending.map(|(slot, _)| block_at(meta, index, slot)).find(|block| !inflight.contains(block))
    })
}

/// Chooses the next block to request from a peer and marks it requested.
/// Pieces already in progress are finished first; otherwise the first
/// piece of `plan` that the peer has is started (see `Actor::replan`).
pub(super) fn pick(
    active: &mut HashMap<u32, ActivePiece>,
    have: &Bitfield,
    plan: &[u32],
    peer_has: &Bitfield,
    meta: &Metainfo,
    addr: SocketAddr,
    owner_of: impl Fn(u32) -> Option<SocketAddr>,
) -> Option<Block> {
    for (&index, piece) in active.iter_mut() {
        if piece.verifying || !peer_has.get(index) || piece.owner.is_some_and(|owner| owner != addr) {
            continue;
        }
        if let Some(slot) = piece.take_missing() {
            return Some(block_at(meta, index, slot));
        }
    }

    let index = plan.iter().copied().find(|&index| !have.get(index) && peer_has.get(index) && !active.contains_key(&index))?;

    // Padding at the end of a piece is not asked for: the buffer has it.
    let len = meta.piece_len(index);
    let mut blocks = vec![BlockState::Missing; meta.data_len(index).div_ceil(BLOCK_SIZE) as usize];
    blocks[0] = BlockState::Requested;
    let sources = vec![None; blocks.len()];
    active.insert(index, ActivePiece { buf: vec![0; len as usize], sources, owner: owner_of(index), blocks, missing_from: 1, verifying: false });
    Some(block_at(meta, index, 0))
}
