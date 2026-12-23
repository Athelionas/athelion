//! One connection to a peer: the handshake and the two directions of the wire.

use super::*;

pub(super) enum Origin {
    /// Dialled from here. The peer may be said to prefer obfuscation, and
    /// may be one a rendezvous was arranged with, which uTP alone reaches.
    /// `other`: found under the torrent's other info-hash.
    Outgoing { obfuscated: bool, punched: bool, other: bool },
    /// Accepted by the session, which already read the peer's handshake:
    /// its id, whether it speaks the extension protocol and the fast
    /// extension, and whether it named the torrent's other info-hash.
    Incoming(Box<Link>, [u8; 20], bool, bool, bool),
    /// Greeted already, when it was asked for a magnet link's metadata.
    Adopted(Box<metadata::Kept>),
    /// Open and not greeted by either side, as a WebRTC data channel is;
    /// and whether opening it was our doing.
    #[cfg(feature = "webrtc")]
    Linked(Box<Link>, bool),
}

/// Runs one peer connection and always reports its end to the actor.
pub(super) async fn peer_task(addr: SocketAddr, origin: Origin, slot: OwnedSemaphorePermit, shared: Arc<Shared>, events: mpsc::Sender<Event>) {
    if let Err(error) = peer_session(addr, origin, &shared, &events).await {
        debug!(%addr, %error, "peer connection ended");
    }
    drop(slot);
    let _ = events.send(Event::Disconnected { addr }).await;
}

pub(super) async fn peer_session(addr: SocketAddr, origin: Origin, shared: &Arc<Shared>, events: &mpsc::Sender<Event>) -> Result<(), PeerError> {
    let other = match &origin {
        Origin::Outgoing { other, .. } | Origin::Incoming(.., other) => *other,
        Origin::Adopted(_) => false,
        #[cfg(feature = "webrtc")]
        Origin::Linked(..) => false,
    };
    let info_hash = shared.hash(other);
    let ours = Handshake { reserved: RESERVED, info_hash, peer_id: shared.session.peer_id };
    let outgoing = match &origin {
        Origin::Outgoing { .. } => true,
        Origin::Incoming(..) => false,
        Origin::Adopted(kept) => kept.outgoing,
        #[cfg(feature = "webrtc")]
        Origin::Linked(_, outgoing) => *outgoing,
    };
    let mut heard = Vec::new();
    let greeted = matches!(origin, Origin::Adopted(_));
    let (link, peer_id, extended, fast) = match origin {
        Origin::Adopted(kept) => {
            let kept = *kept;
            heard = kept.heard;
            (kept.link, kept.peer_id, true, kept.fast)
        }
        Origin::Outgoing { obfuscated, punched, .. } => {
            let mode = outgoing_mode(shared.session.encryption(), obfuscated);
            let utp = shared.session.utp.as_ref();
            let mut only_utp = punched;
            let (stream, bytes) = loop {
                let mut stream = Box::new(mse::connect(addr, &info_hash, mode, utp, only_utp).await?);
                let mut bytes = [0u8; HANDSHAKE_LEN];
                let greeted = async {
                    stream.writer.write_all(&ours.to_bytes()).await?;
                    timeout(CONNECT_TIMEOUT, stream.reader.read_exact(&mut bytes)).await.map_err(|_| PeerError::Timeout)??;
                    Ok::<_, PeerError>(())
                };
                match greeted.await {
                    Ok(()) => break (stream, bytes),
                    // A peer that takes a TCP connection only to close it
                    // may speak uTP alone: it is tried that way, once.
                    Err(_) if !only_utp && !stream.utp && utp.is_some() => only_utp = true,
                    Err(error) => return Err(error),
                }
            };
            let theirs = Handshake::from_bytes(&bytes)?;
            if theirs.info_hash != info_hash {
                return Err(PeerError::InfoHashMismatch);
            }
            if theirs.peer_id == ours.peer_id {
                return Err(PeerError::SelfConnection);
            }
            (stream, theirs.peer_id, theirs.supports_extensions(), theirs.supports_fast())
        }
        Origin::Incoming(mut stream, peer_id, extended, fast, _) => {
            stream.writer.write_all(&ours.to_bytes()).await?;
            (stream, peer_id, extended, fast)
        }
        // Both sides greet at once, whoever offered the connection.
        #[cfg(feature = "webrtc")]
        Origin::Linked(mut stream, _) => {
            let mut bytes = [0u8; HANDSHAKE_LEN];
            stream.writer.write_all(&ours.to_bytes()).await?;
            timeout(CONNECT_TIMEOUT, stream.reader.read_exact(&mut bytes)).await.map_err(|_| PeerError::Timeout)??;
            let theirs = Handshake::from_bytes(&bytes)?;
            if theirs.info_hash != info_hash {
                return Err(PeerError::InfoHashMismatch);
            }
            if theirs.peer_id == ours.peer_id {
                return Err(PeerError::SelfConnection);
            }
            (stream, theirs.peer_id, theirs.supports_extensions(), theirs.supports_fast())
        }
    };
    let (encrypted, utp, webrtc) = (link.encrypted, link.utp, link.webrtc);
    let mut reader = BufReader::new(link.reader);
    let mut writer = BufWriter::new(link.writer);
    if extended {
        let handshake = ext::handshake(Some(shared.info.len()), shared.session.public_port(), !shared.private, shared.holepunch(), !shared.session.anonymous);
        wire::write_message(&mut writer, &handshake).await?;
        writer.flush().await?;
    }

    let uploaded = Arc::new(AtomicU64::new(0));
    let cancelled = Cancelled::default();
    let (tx, mut commands) = mpsc::channel(COMMAND_QUEUE);
    let connected = Event::Connected {
        addr,
        peer_id,
        outgoing,
        other,
        encrypted,
        utp,
        webrtc,
        fast,
        greeted,
        tx,
        uploaded: uploaded.clone(),
        cancelled: cancelled.clone(),
    };
    if events.send(connected).await.is_err() {
        return Ok(());
    }
    // What an adopted peer said before, as if it said it now.
    for message in heard {
        if events.send(Event::Message { addr, message }).await.is_err() {
            return Ok(());
        }
    }

    // The limits this peer has for itself, down and up; their rates are
    // taken from the session each time, so a change reaches every peer.
    let own = (RateLimiter::new(0), RateLimiter::new(0));
    let write_loop = async {
        loop {
            match timeout(KEEPALIVE_INTERVAL, commands.recv()).await {
                Ok(Some(command)) => {
                    let mut next = Some(command);
                    while let Some(command) = next {
                        execute(&mut writer, command, shared, &uploaded, &cancelled, fast, &own.1).await?;
                        next = commands.try_recv().ok();
                    }
                }
                Ok(None) => return Ok(()), // dropped by the actor
                Err(_) => wire::write_message(&mut writer, &Message::KeepAlive).await?,
            }
            writer.flush().await?;
        }
    };
    let read_loop = async {
        loop {
            let message = timeout(READ_TIMEOUT, wire::read_message(&mut reader, shared.max_message)).await.map_err(|_| PeerError::Timeout)??;
            // Reading more slowly makes the peer send more slowly.
            if let Message::Piece { data, .. } = &message {
                let amount = data.len() as u64;
                own.0.set(shared.session.per_peer.0.load(Ordering::Relaxed));
                own.0.acquire(amount).await;
                shared.tuning.down.acquire(amount).await;
                if let Some(group) = shared.tuning.group() {
                    group.down().acquire(amount).await;
                }
                shared.session.down.acquire(amount).await;
            }
            if events.send(Event::Message { addr, message }).await.is_err() {
                return Ok(());
            }
        }
    };
    tokio::select! {
        result = write_loop => result,
        result = read_loop => result,
    }
}

pub(super) async fn execute<W: AsyncWrite + Unpin>(
    writer: &mut W,
    command: Command,
    shared: &Arc<Shared>,
    uploaded: &AtomicU64,
    withdrawn: &Withdrawn,
    fast: bool,
    own: &RateLimiter,
) -> Result<(), PeerError> {
    let message = match command {
        Command::Send(message) => message,
        Command::Serve(block, chokes) => {
            let cancelled = withdrawn.blocks.lock().expect("cancel lock").remove(&block);
            if cancelled || chokes != withdrawn.chokes.load(Ordering::Relaxed) {
                // The peer no longer wants it, or was choked. With the
                // fast extension every request gets an answer.
                if fast {
                    wire::write_message(writer, &Message::Reject(block)).await?;
                }
                return Ok(());
            }
            let offset = u64::from(block.index) * u64::from(shared.piece_length) + u64::from(block.begin);
            let source = shared.clone();
            let data = spawn_blocking(move || {
                let mut buf = vec![0u8; block.length as usize];
                source.storage.read(offset, &mut buf).map(|()| buf)
            })
            .await
            .map_err(std::io::Error::other)??;
            let amount = data.len() as u64;
            own.set(shared.session.per_peer.1.load(Ordering::Relaxed));
            own.acquire(amount).await;
            shared.tuning.up.acquire(amount).await;
            if let Some(group) = shared.tuning.group() {
                group.up().acquire(amount).await;
            }
            shared.session.up.acquire(amount).await;
            uploaded.fetch_add(data.len() as u64, Ordering::Relaxed);
            shared.uploaded.fetch_add(data.len() as u64, Ordering::Relaxed);
            Message::Piece { index: block.index, begin: block.begin, data }
        }
    };
    Ok(wire::write_message(writer, &message).await?)
}
