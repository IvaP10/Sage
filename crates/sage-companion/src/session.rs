//! Native-host session driver. No public network listener or arbitrary RPC.
use std::{
    collections::{BTreeMap, VecDeque},
    fs::File,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use sage_peer::{AuthenticatedPeerStream, PeerId, PeerSecureWriter, split_secure_stream};
use tokio::{
    io::{AsyncRead, AsyncWrite, WriteHalf},
    sync::{Notify, mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
};

use crate::{
    AuthenticatedPacket, CompanionError, CompanionInbox, CompanionResult, ContentKind,
    OutgoingTransfer, Packet, PendingOffer, ReceiverUpdate, Rejection, TransferControl, TransferId,
    TransferOffer, TransferOptions, TransferReceipt, VerifiedDelivery, receive_packet,
    send_packet_with_control,
};

const IO_DEADLINE: Duration = Duration::from_secs(10);
const READ_DEADLINE: Duration = Duration::from_secs(60);
const MAX_TRANSFERS: usize = 4;

#[derive(Clone)]
pub struct SharedInbox {
    inner: Arc<Mutex<CompanionInbox>>,
    local: PeerId,
    control: TransferControl,
}
impl SharedInbox {
    pub fn new(inbox: CompanionInbox) -> Self {
        Self {
            local: inbox.local_peer_id(),
            control: inbox.stop_handle(),
            inner: Arc::new(Mutex::new(inbox)),
        }
    }
    pub fn stop_handle(&self) -> TransferControl {
        self.control.clone()
    }
    pub fn local_peer_id(&self) -> PeerId {
        self.local
    }
    pub fn can_reopen(&self) -> bool {
        Arc::strong_count(&self.inner) == 1
    }
    pub async fn open_received(&self, id: TransferId) -> CompanionResult<crate::ReceivedItem> {
        self.with(move |inbox| inbox.open_received(id)).await
    }
    pub async fn open_received_with_control(
        &self,
        id: TransferId,
        control: TransferControl,
    ) -> CompanionResult<crate::ReceivedItem> {
        self.with(move |inbox| inbox.open_received_with_control(id, &control))
            .await
    }
    pub async fn received_page(
        &self,
        after: Option<TransferId>,
        expected_revision: Option<[u8; 32]>,
    ) -> CompanionResult<crate::ReceivedPage> {
        self.with(move |inbox| inbox.received_page(after, expected_revision))
            .await
    }
    pub async fn received_page_for(
        &self,
        removed: bool,
        after: Option<TransferId>,
        expected_revision: Option<[u8; 32]>,
    ) -> CompanionResult<crate::ReceivedPage> {
        self.with(move |inbox| inbox.received_page_for(removed, after, expected_revision))
            .await
    }
    pub async fn set_received_removed(
        &self,
        id: TransferId,
        review_digest: [u8; 32],
        expected_removed: bool,
        removed: bool,
    ) -> CompanionResult<TransferOffer> {
        self.with(move |inbox| {
            inbox.set_received_removed(id, review_digest, expected_removed, removed)
        })
        .await
    }
    pub async fn purge_received(
        &self,
        id: TransferId,
        review_digest: [u8; 32],
    ) -> CompanionResult<()> {
        self.with(move |inbox| inbox.purge_received(id, review_digest))
            .await
    }

    async fn with<T, F>(&self, work: F) -> CompanionResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut CompanionInbox) -> CompanionResult<T> + Send + 'static,
    {
        let inbox = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let mut inbox = inbox.lock().map_err(|_| CompanionError::InboxUnavailable)?;
            work(&mut inbox)
        })
        .await
        .map_err(|_| CompanionError::InboxUnavailable)?
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPhase {
    Negotiating,
    Ready,
    Closing,
    Closed,
}

#[derive(Debug)]
pub enum SessionEvent {
    Ready {
        peer: PeerId,
        accepts_files: bool,
        accepts_https_links: bool,
        maximum_file_bytes: u64,
    },
    Prepared {
        request_id: TransferId,
        offer: TransferOffer,
    },
    IncomingOffer {
        offer: TransferOffer,
    },
    IncomingAccepted {
        transfer_id: TransferId,
    },
    Offered {
        transfer_id: TransferId,
    },
    Progress {
        transfer_id: TransferId,
        incoming: bool,
        bytes: u64,
        total: u64,
    },
    Delivered {
        receipt: TransferReceipt,
    },
    Received {
        offer: TransferOffer,
    },
    Rejected {
        transfer_id: TransferId,
        reason: Rejection,
    },
    CommandFailed {
        request_id: TransferId,
        detail: String,
    },
    Closing,
    Closed {
        detail: String,
        uncertain_outgoing: Vec<TransferId>,
        cleanup_verified: bool,
    },
}

pub enum ShareSource {
    File(File, String),
    Link(String),
}

/// Exact byte facts reviewed by the host before it requests a disclosure.
pub struct ReviewedContent {
    pub bytes: u64,
    pub sha256: [u8; 32],
}

/// A host-approved send owned independently of other work on the session.
/// Dropping its waiter signals Stop without fabricating a delivery result.
pub struct ReviewedSend {
    control: TransferControl,
    wake: Arc<Notify>,
    result: oneshot::Receiver<CompanionResult<VerifiedDelivery>>,
}

impl ReviewedSend {
    pub async fn delivery(mut self) -> CompanionResult<VerifiedDelivery> {
        (&mut self.result)
            .await
            .map_err(|_| CompanionError::UncertainDelivery)?
    }
}

impl Drop for ReviewedSend {
    fn drop(&mut self) {
        self.control.request_stop();
        self.wake.notify_one();
    }
}

struct ReviewedJob {
    expected: ReviewedContent,
    control: TransferControl,
    result: oneshot::Sender<CompanionResult<VerifiedDelivery>>,
}

enum Command {
    Prepare {
        request_id: TransferId,
        content: ShareSource,
        reviewed: Option<ReviewedJob>,
    },
    Send {
        transfer_id: TransferId,
        review_digest: [u8; 32],
    },
    Review {
        transfer_id: TransferId,
        review_digest: [u8; 32],
        approved: bool,
    },
    Cancel {
        transfer_id: TransferId,
    },
}

struct Inner {
    id: TransferId,
    peer: PeerId,
    control: TransferControl,
    commands: mpsc::Sender<Command>,
    transfers: Mutex<BTreeMap<TransferId, TransferControl>>,
    phase: watch::Sender<SessionPhase>,
    review_stop: Arc<Notify>,
}

/// Commands belong to a native authenticated UI owner. Queue acceptance is
/// not a transfer result; only Prepared/Delivered/Received events establish
/// those respective stages. The host must close this handle on owner loss.
#[derive(Clone)]
pub struct SessionHandle {
    inner: Arc<Inner>,
}
impl SessionHandle {
    pub fn id(&self) -> TransferId {
        self.inner.id
    }
    pub fn peer_id(&self) -> PeerId {
        self.inner.peer
    }
    pub fn phase(&self) -> SessionPhase {
        *self.inner.phase.borrow()
    }
    pub fn stop_handle(&self) -> TransferControl {
        self.inner.control.clone()
    }
    pub fn disconnect(&self) {
        self.inner.control.request_stop();
    }
    pub async fn closed(&self) {
        let mut phase = self.inner.phase.subscribe();
        while *phase.borrow_and_update() != SessionPhase::Closed {
            if phase.changed().await.is_err() {
                break;
            }
        }
    }
    pub fn prepare_file(
        &self,
        request_id: TransferId,
        file: File,
        display_name: String,
    ) -> CompanionResult<()> {
        if !crate::protocol::valid_display_name(&display_name) {
            return Err(CompanionError::InvalidMessage);
        }
        self.enqueue(Command::Prepare {
            request_id,
            content: ShareSource::File(file, display_name),
            reviewed: None,
        })
    }
    pub fn prepare_https_link(&self, request_id: TransferId, link: String) -> CompanionResult<()> {
        crate::protocol::validate_https_link(link.as_bytes())?;
        self.enqueue(Command::Prepare {
            request_id,
            content: ShareSource::Link(link),
            reviewed: None,
        })
    }

    /// Enqueue bytes that the host has already reviewed and approved. A
    /// private immutable file snapshot must be supplied for file sends. The
    /// driver checks the exact bytes against that review before any offer.
    pub fn send_reviewed(
        &self,
        request_id: TransferId,
        content: ShareSource,
        expected: ReviewedContent,
    ) -> CompanionResult<ReviewedSend> {
        let control = self.inner.control.child()?;
        let (reply, result) = oneshot::channel();
        self.enqueue(Command::Prepare {
            request_id,
            content,
            reviewed: Some(ReviewedJob {
                expected,
                control: control.clone(),
                result: reply,
            }),
        })?;
        Ok(ReviewedSend {
            control,
            wake: self.inner.review_stop.clone(),
            result,
        })
    }
    pub fn approve_send(
        &self,
        transfer_id: TransferId,
        review_digest: [u8; 32],
    ) -> CompanionResult<()> {
        self.enqueue(Command::Send {
            transfer_id,
            review_digest,
        })
    }
    pub fn review_receive(
        &self,
        transfer_id: TransferId,
        review_digest: [u8; 32],
        approved: bool,
    ) -> CompanionResult<()> {
        self.enqueue(Command::Review {
            transfer_id,
            review_digest,
            approved,
        })
    }
    pub fn cancel_transfer(&self, transfer_id: TransferId) -> CompanionResult<()> {
        self.signal_cancel(transfer_id)?;
        self.enqueue(Command::Cancel { transfer_id })
    }

    pub fn signal_cancel(&self, transfer_id: TransferId) -> CompanionResult<()> {
        if let Some(control) = self
            .inner
            .transfers
            .lock()
            .map_err(|_| CompanionError::InvalidState)?
            .get(&transfer_id)
        {
            control.request_stop();
        }
        Ok(())
    }
    fn enqueue(&self, command: Command) -> CompanionResult<()> {
        self.inner.control.check()?;
        self.inner
            .commands
            .try_send(command)
            .map_err(|_| CompanionError::Busy)
    }
}

struct Outgoing {
    transfer: Arc<Mutex<OutgoingTransfer>>,
    offer: TransferOffer,
    control: TransferControl,
    offered: bool,
    cancel_sent: bool,
    reviewed: Option<oneshot::Sender<CompanionResult<VerifiedDelivery>>>,
}

struct Preparation {
    request_id: TransferId,
    reviewed: Option<ReviewedJob>,
    result: CompanionResult<OutgoingTransfer>,
}

/// Attach only after the native host persists and rechecks the paired trust.
/// `events` are connection-local and bounded. Receiver bytes require a fresh
/// native Review command; pairing and capability metadata cannot accept them.
pub fn spawn_session<S>(
    authenticated: impl Into<AuthenticatedPeerStream<S>>,
    inbox: SharedInbox,
) -> CompanionResult<(SessionHandle, mpsc::Receiver<SessionEvent>)>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let authenticated = authenticated.into();
    let local = authenticated.local;
    let peer = authenticated.peer.peer_id();
    if local != inbox.local
        || authenticated.channel.local_peer_id() != local
        || authenticated.channel.remote_peer_id() != peer
        || local == peer
    {
        return Err(CompanionError::UnexpectedPeer);
    }
    let control = inbox.control.child()?;
    let (commands, command_rx) = mpsc::channel(16);
    let (events, event_rx) = mpsc::channel(32);
    let (phase, _) = watch::channel(SessionPhase::Negotiating);
    let inner = Arc::new(Inner {
        id: TransferId::generate()?,
        peer,
        control,
        commands,
        transfers: Mutex::new(BTreeMap::new()),
        phase,
        review_stop: Arc::new(Notify::new()),
    });
    let handle = SessionHandle {
        inner: inner.clone(),
    };
    let (writer, mut reader) = split_secure_stream(authenticated.stream, authenticated.channel);
    let (packets, packet_rx) = mpsc::channel(4);
    let reader_task = tokio::spawn(async move {
        loop {
            let packet = receive_packet(&mut reader, READ_DEADLINE).await;
            let failed = packet.is_err();
            if packets.send(packet).await.is_err() || failed {
                break;
            }
        }
    });
    tokio::spawn(async move {
        let mut driver = Driver {
            inner,
            inbox,
            writer,
            reader_task: AbortReader(reader_task),
            command_rx,
            packet_rx,
            events,
            peer_caps: None,
            outgoing: BTreeMap::new(),
            incoming: BTreeMap::new(),
            sending: VecDeque::new(),
            preparations: JoinSet::new(),
            preparation_ids: std::collections::BTreeSet::new(),
            last_progress: BTreeMap::new(),
        };
        let result = driver.run(local).await;
        driver.close(result).await;
    });
    Ok((handle, event_rx))
}

struct AbortReader(JoinHandle<()>);
impl Drop for AbortReader {
    fn drop(&mut self) {
        self.0.abort();
    }
}
struct Driver<S: AsyncRead + AsyncWrite> {
    inner: Arc<Inner>,
    inbox: SharedInbox,
    writer: PeerSecureWriter<WriteHalf<S>>,
    reader_task: AbortReader,
    command_rx: mpsc::Receiver<Command>,
    packet_rx: mpsc::Receiver<CompanionResult<AuthenticatedPacket>>,
    events: mpsc::Sender<SessionEvent>,
    peer_caps: Option<AuthenticatedPacket>,
    outgoing: BTreeMap<TransferId, Outgoing>,
    incoming: BTreeMap<TransferId, PendingOffer>,
    sending: VecDeque<TransferId>,
    preparations: JoinSet<Preparation>,
    preparation_ids: std::collections::BTreeSet<TransferId>,
    last_progress: BTreeMap<TransferId, std::time::Instant>,
}

impl<S> Driver<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    async fn send(&mut self, packet: &Packet) -> CompanionResult<()> {
        send_packet_with_control(&mut self.writer, packet, IO_DEADLINE, &self.inner.control).await
    }
    fn emit(&self, event: SessionEvent) -> CompanionResult<()> {
        // Losing a review or terminal event closes the connection. No release
        // may rely on an event silently dropped behind a blocked native UI.
        self.events
            .try_send(event)
            .map_err(|_| CompanionError::Busy)
    }
    fn progress(&mut self, event: SessionEvent) {
        // Bound UI traffic independently of file size, preserving queue space
        // for reviews and terminal outcomes even when a receiver is fast.
        if let SessionEvent::Progress {
            transfer_id,
            bytes,
            total,
            ..
        } = &event
        {
            let now = std::time::Instant::now();
            if self.events.capacity() <= 16
                || (*bytes != *total
                    && self
                        .last_progress
                        .get(transfer_id)
                        .is_some_and(|last| now.duration_since(*last) < Duration::from_millis(100)))
            {
                return;
            }
            self.last_progress.insert(*transfer_id, now);
        }
        let _ = self.events.try_send(event);
    }
    async fn run(&mut self, local: PeerId) -> CompanionResult<()> {
        let caps = self
            .inbox
            .with(|inbox| inbox.capabilities_packet(now()?))
            .await?;
        self.send(&caps).await?;
        let mut heartbeat = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(15),
            Duration::from_secs(15),
        );
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut expiry = tokio::time::interval(Duration::from_secs(1));
        loop {
            let review_stop = self.inner.review_stop.clone();
            tokio::select! {
                biased;
                _ = self.inner.control.cancelled() => return Err(CompanionError::Cancelled),
                _ = review_stop.notified() => self.stop_reviewed().await?,
                _ = self.events.closed() => return Err(CompanionError::UnexpectedEof),
                packet = self.packet_rx.recv() => self.packet(packet.ok_or(CompanionError::UnexpectedEof)??, local).await?,
                command = self.command_rx.recv() => {
                    let command = command.ok_or(CompanionError::UnexpectedEof)?;
                    let id = match &command { Command::Prepare{request_id,..} => *request_id,
                        Command::Send{transfer_id,..}|Command::Review{transfer_id,..}|Command::Cancel{transfer_id} => *transfer_id };
                    if let Err(error) = self.command(command, local).await {
                        if matches!(error, CompanionError::Transport(_) | CompanionError::Cancelled | CompanionError::UnexpectedEof | CompanionError::InboxUnavailable | CompanionError::Io(_)) {
                            return Err(error);
                        }
                        self.emit(SessionEvent::CommandFailed { request_id: id, detail: error.to_string() })?;
                    }
                }
                result = self.preparations.join_next(), if !self.preparations.is_empty() => {
                    let prepared = result.ok_or(CompanionError::InvalidState)?.map_err(|_| CompanionError::InvalidState)?;
                    self.finish_preparation(prepared).await?;
                }
                _ = heartbeat.tick() => {
                    let caps = self.inbox.with(|inbox| inbox.capabilities_packet(now()?)).await?;
                    self.send(&caps).await?;
                }
                _ = expiry.tick() => self.expire().await?,
                _ = tokio::task::yield_now(), if !self.sending.is_empty() => self.send_next().await?,
            }
        }
    }

    async fn command(&mut self, command: Command, local: PeerId) -> CompanionResult<()> {
        self.inner.control.check()?;
        match command {
            Command::Prepare {
                request_id,
                content,
                reviewed,
            } => {
                let admission = (|| {
                    if self.preparations.len() + self.outgoing.len() >= MAX_TRANSFERS
                        || self.preparation_ids.len() >= 1024
                        || !self.preparation_ids.insert(request_id)
                    {
                        return Err(CompanionError::Busy);
                    }
                    self.peer_caps
                        .as_ref()
                        .ok_or(CompanionError::Unsupported)?
                        .copy_capabilities()
                })();
                let cap = match admission {
                    Ok(cap) => cap,
                    Err(error) => return self.preparation_failed(request_id, reviewed, error),
                };
                let peer = self.inner.peer;
                let control = match &reviewed {
                    Some(job) => job.control.clone(),
                    None => self.inner.control.child()?,
                };
                self.preparations.spawn_blocking(move || {
                    let result = (|| {
                        let options = TransferOptions {
                            lifetime: Duration::from_secs(300),
                            control,
                        };
                        match content {
                            ShareSource::File(file, name) => OutgoingTransfer::prepare_file(
                                file,
                                name,
                                &cap,
                                local,
                                peer,
                                now()?,
                                options,
                            ),
                            ShareSource::Link(link) => OutgoingTransfer::prepare_https_link(
                                &link,
                                &cap,
                                local,
                                peer,
                                now()?,
                                options,
                            ),
                        }
                    })();
                    Preparation {
                        request_id,
                        reviewed,
                        result,
                    }
                });
            }
            Command::Send {
                transfer_id,
                review_digest,
            } => {
                let outgoing = self
                    .outgoing
                    .get(&transfer_id)
                    .ok_or(CompanionError::InvalidState)?;
                if outgoing.reviewed.is_some() {
                    return Err(CompanionError::InvalidState);
                }
                self.offer(transfer_id, review_digest).await?;
                self.emit(SessionEvent::Offered { transfer_id })?;
            }
            Command::Review {
                transfer_id,
                review_digest,
                approved,
            } => {
                if self
                    .incoming
                    .get(&transfer_id)
                    .ok_or(CompanionError::InvalidState)?
                    .offer()
                    .review_digest()
                    != review_digest
                {
                    return Err(CompanionError::InvalidMessage);
                }
                let pending = self
                    .incoming
                    .remove(&transfer_id)
                    .ok_or(CompanionError::InvalidState)?;
                let packet = if approved {
                    let control = self.inner.control.child()?;
                    self.inner
                        .transfers
                        .lock()
                        .map_err(|_| CompanionError::InvalidState)?
                        .insert(transfer_id, control.clone());
                    match self
                        .inbox
                        .with(move |inbox| {
                            inbox.approve_with_control(pending, review_digest, now()?, control)
                        })
                        .await
                    {
                        Ok(packet) => packet,
                        Err(error) => {
                            self.remove_control(transfer_id)?;
                            return Err(error);
                        }
                    }
                } else {
                    pending.decline()
                };
                self.send(&packet).await?;
                if approved {
                    self.emit(SessionEvent::IncomingAccepted { transfer_id })?;
                } else {
                    self.emit(SessionEvent::Rejected {
                        transfer_id,
                        reason: Rejection::Declined,
                    })?;
                }
            }
            Command::Cancel { transfer_id } => {
                if let Some(outgoing) = self.outgoing.get(&transfer_id) {
                    if outgoing.reviewed.is_some() {
                        return Err(CompanionError::InvalidState);
                    }
                    self.cancel_outgoing(transfer_id).await?;
                } else if let Some(pending) = self.incoming.remove(&transfer_id) {
                    let packet = pending.decline();
                    self.send(&packet).await?;
                } else {
                    if !self
                        .inner
                        .transfers
                        .lock()
                        .map_err(|_| CompanionError::InvalidState)?
                        .contains_key(&transfer_id)
                    {
                        return Err(CompanionError::InvalidState);
                    }
                    // Cancellation during a received hash/commit is signalled
                    // out of band. Settlement distinguishes a completed commit.
                    let peer = self.inner.peer;
                    let replies = self
                        .inbox
                        .with(move |inbox| inbox.expire_peer(peer, now()?))
                        .await?;
                    for packet in replies {
                        if let Packet::Rejected { id, reason, .. } = &packet {
                            self.remove_control(*id)?;
                            self.emit(SessionEvent::Rejected {
                                transfer_id: *id,
                                reason: *reason,
                            })?;
                        }
                        self.send(&packet).await?;
                    }
                }
            }
        }
        Ok(())
    }

    fn preparation_failed(
        &self,
        request_id: TransferId,
        reviewed: Option<ReviewedJob>,
        error: CompanionError,
    ) -> CompanionResult<()> {
        if let Some(job) = reviewed {
            let _ = job.result.send(Err(error));
            Ok(())
        } else {
            self.emit(SessionEvent::CommandFailed {
                request_id,
                detail: error.to_string(),
            })
        }
    }

    async fn finish_preparation(&mut self, prepared: Preparation) -> CompanionResult<()> {
        let Preparation {
            request_id,
            reviewed,
            result,
        } = prepared;
        let transfer = match result {
            Ok(transfer) => transfer,
            Err(error) => return self.preparation_failed(request_id, reviewed, error),
        };
        let offer = transfer.offer().clone();
        let id = offer.id();
        let control = transfer.stop_handle();
        let reviewed = if let Some(job) = reviewed {
            if control.stop_requested() {
                return self.preparation_failed(request_id, Some(job), CompanionError::Cancelled);
            }
            if offer.size_bytes() != job.expected.bytes
                || *offer.content_digest() != job.expected.sha256
            {
                return self.preparation_failed(
                    request_id,
                    Some(job),
                    CompanionError::SourceChanged,
                );
            }
            Some(job.result)
        } else {
            self.inner
                .transfers
                .lock()
                .map_err(|_| CompanionError::InvalidState)?
                .insert(id, control.clone());
            None
        };
        let approved = reviewed.is_some();
        self.outgoing.insert(
            id,
            Outgoing {
                transfer: Arc::new(Mutex::new(transfer)),
                offer: offer.clone(),
                control,
                offered: false,
                cancel_sent: false,
                reviewed,
            },
        );
        if !approved {
            return self.emit(SessionEvent::Prepared { request_id, offer });
        }
        if let Err(error) = self.offer(id, offer.review_digest()).await {
            if matches!(
                error,
                CompanionError::Transport(_) | CompanionError::Cancelled | CompanionError::Io(_)
            ) {
                return Err(error);
            }
            if let Some(job) = self
                .outgoing
                .remove(&id)
                .and_then(|outgoing| outgoing.reviewed)
            {
                let _ = job.send(Err(error));
            }
        }
        Ok(())
    }

    async fn offer(
        &mut self,
        transfer_id: TransferId,
        review_digest: [u8; 32],
    ) -> CompanionResult<()> {
        let outgoing = self
            .outgoing
            .get(&transfer_id)
            .ok_or(CompanionError::InvalidState)?;
        if outgoing.offered || outgoing.offer.review_digest() != review_digest {
            return Err(CompanionError::InvalidState);
        }
        let cap = self.peer_caps.as_ref().ok_or(CompanionError::Unsupported)?;
        let Packet::Capabilities(cap) = cap.packet() else {
            return Err(CompanionError::InvalidState);
        };
        cap.check_time(now()?)?;
        if cap.nonce != outgoing.offer.capability_nonce
            || match outgoing.offer.kind() {
                ContentKind::File => {
                    !cap.files || outgoing.offer.size_bytes() > cap.maximum_file_bytes
                }
                ContentKind::HttpsLink => !cap.https_links,
            }
        {
            return Err(CompanionError::Unsupported);
        }
        let packet = blocking_transfer(outgoing.transfer.clone(), |transfer| {
            transfer.offer_packet(now()?)
        })
        .await?;
        send_packet_with_control(&mut self.writer, &packet, IO_DEADLINE, &outgoing.control).await?;
        self.outgoing
            .get_mut(&transfer_id)
            .ok_or(CompanionError::InvalidState)?
            .offered = true;
        Ok(())
    }

    async fn cancel_outgoing(&mut self, id: TransferId) -> CompanionResult<()> {
        let outgoing = self.outgoing.get(&id).ok_or(CompanionError::InvalidState)?;
        if outgoing.cancel_sent {
            return Ok(());
        }
        self.sending.retain(|queued| *queued != id);
        let packet = blocking_transfer(outgoing.transfer.clone(), |transfer| {
            transfer.cancel_packet()
        })
        .await?;
        if let Some(packet) = packet {
            self.send(&packet).await?;
            self.outgoing
                .get_mut(&id)
                .ok_or(CompanionError::InvalidState)?
                .cancel_sent = true;
        } else {
            self.remove_control(id)?;
            let outgoing = self
                .outgoing
                .remove(&id)
                .ok_or(CompanionError::InvalidState)?;
            if let Some(job) = outgoing.reviewed {
                let _ = job.send(Err(CompanionError::Cancelled));
            } else {
                self.emit(SessionEvent::Rejected {
                    transfer_id: id,
                    reason: Rejection::Cancelled,
                })?;
            }
        }
        Ok(())
    }

    async fn stop_reviewed(&mut self) -> CompanionResult<()> {
        let stopped: Vec<_> = self
            .outgoing
            .iter()
            .filter(|(_, transfer)| {
                transfer.reviewed.is_some() && transfer.control.stop_requested()
            })
            .map(|(id, _)| *id)
            .collect();
        for id in stopped {
            self.cancel_outgoing(id).await?;
        }
        Ok(())
    }

    async fn packet(&mut self, message: AuthenticatedPacket, local: PeerId) -> CompanionResult<()> {
        message.for_route(self.inner.peer, local)?;
        match message.packet() {
            Packet::Capabilities(cap) => {
                cap.check_time(now()?)?;
                if self.peer_caps.is_none() {
                    self.inner.phase.send_replace(SessionPhase::Ready);
                    self.emit(SessionEvent::Ready {
                        peer: self.inner.peer,
                        accepts_files: cap.files,
                        accepts_https_links: cap.https_links,
                        maximum_file_bytes: cap.maximum_file_bytes,
                    })?;
                }
                self.peer_caps = Some(message);
            }
            Packet::Offer(offer) => {
                if self.incoming.len() >= MAX_TRANSFERS
                    || self.incoming.contains_key(&offer.id())
                    || self.outgoing.contains_key(&offer.id())
                {
                    return Err(CompanionError::Busy);
                }
                let peer = self.inner.peer;
                let pending = self
                    .inbox
                    .with(move |inbox| inbox.inspect_offer(&message, peer, now()?))
                    .await?;
                let offer = pending.offer().clone();
                self.incoming.insert(offer.id(), pending);
                self.emit(SessionEvent::IncomingOffer { offer })?;
            }
            Packet::Accepted(accepted) => {
                let id = accepted.id;
                let transfer = self
                    .outgoing
                    .get(&id)
                    .ok_or(CompanionError::InvalidState)?
                    .transfer
                    .clone();
                blocking_transfer(transfer, move |transfer| transfer.accept(&message, now()?))
                    .await?;
                if !self.sending.contains(&id) {
                    self.sending.push_back(id);
                }
            }
            Packet::Receipt(receipt) => {
                let id = receipt.transfer_id();
                let outgoing = self.outgoing.get(&id).ok_or(CompanionError::InvalidState)?;
                let delivery = blocking_transfer(outgoing.transfer.clone(), move |transfer| {
                    transfer.verify_receipt(&message)
                })
                .await?;
                let outgoing = self
                    .outgoing
                    .remove(&id)
                    .ok_or(CompanionError::InvalidState)?;
                self.remove_control(id)?;
                if let Some(job) = outgoing.reviewed {
                    let _ = job.send(Ok(delivery));
                } else {
                    self.emit(SessionEvent::Delivered {
                        receipt: delivery.receipt().clone(),
                    })?;
                }
            }
            Packet::Rejected { id, .. } => {
                let id = *id;
                let outgoing = self.outgoing.get(&id).ok_or(CompanionError::InvalidState)?;
                let reason = blocking_transfer(outgoing.transfer.clone(), move |transfer| {
                    transfer.acknowledge_rejection(&message)
                })
                .await?;
                self.sending.retain(|queued| *queued != id);
                let outgoing = self
                    .outgoing
                    .remove(&id)
                    .ok_or(CompanionError::InvalidState)?;
                self.remove_control(id)?;
                if let Some(job) = outgoing.reviewed {
                    let _ = job.send(Err(CompanionError::Rejected(reason)));
                } else {
                    self.emit(SessionEvent::Rejected {
                        transfer_id: id,
                        reason,
                    })?;
                }
            }
            Packet::Chunk { .. } | Packet::Finish { .. } | Packet::Cancel { .. } => {
                let update = self
                    .inbox
                    .with(move |inbox| inbox.receive(message, now()?))
                    .await?;
                match update {
                    ReceiverUpdate::Progress {
                        id,
                        received_bytes,
                        total_bytes,
                    } => self.progress(SessionEvent::Progress {
                        transfer_id: id,
                        incoming: true,
                        bytes: received_bytes,
                        total: total_bytes,
                    }),
                    ReceiverUpdate::Completed { item, reply } => {
                        let offer = item.offer().clone();
                        self.remove_control(offer.id())?;
                        self.emit(SessionEvent::Received { offer })?;
                        self.send(&reply).await?;
                    }
                    ReceiverUpdate::AlreadyCommitted { reply } => self.send(&reply).await?,
                    ReceiverUpdate::Cancelled { reply } => {
                        if let Packet::Rejected { id, reason, .. } = &reply {
                            self.remove_control(*id)?;
                            self.emit(SessionEvent::Rejected {
                                transfer_id: *id,
                                reason: *reason,
                            })?;
                        }
                        self.send(&reply).await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn send_next(&mut self) -> CompanionResult<()> {
        let id = self
            .sending
            .pop_front()
            .ok_or(CompanionError::InvalidState)?;
        let outgoing = self.outgoing.get(&id).ok_or(CompanionError::InvalidState)?;
        let reviewed = outgoing.reviewed.is_some();
        if reviewed && outgoing.control.stop_requested() {
            return self.cancel_outgoing(id).await;
        }
        let result = blocking_transfer(outgoing.transfer.clone(), |transfer| {
            transfer.next_packet(now()?)
        })
        .await;
        let packet = match result {
            Err(CompanionError::Cancelled) if reviewed => return self.cancel_outgoing(id).await,
            result => result?,
        };
        let control = outgoing.control.clone();
        let total = outgoing.offer.size_bytes();
        send_packet_with_control(&mut self.writer, &packet, IO_DEADLINE, &control).await?;
        if let Packet::Chunk { offset, bytes, .. } = packet {
            if !reviewed {
                self.progress(SessionEvent::Progress {
                    transfer_id: id,
                    incoming: false,
                    bytes: offset + bytes.len() as u64,
                    total,
                });
            }
            self.sending.push_back(id);
        }
        Ok(())
    }
    async fn expire(&mut self) -> CompanionResult<()> {
        let current = now()?;
        if self
            .outgoing
            .values()
            .any(|outgoing| outgoing.offer.check_time(current).is_err())
        {
            return Err(CompanionError::Expired);
        }
        let expired: Vec<_> = self
            .incoming
            .iter()
            .filter(|(_, pending)| pending.offer().check_time(current).is_err())
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            self.incoming.remove(&id);
            self.send(&Packet::Rejected {
                id,
                nonce: [0; 16],
                reason: Rejection::Expired,
            })
            .await?;
        }
        // Each session settles only its peer. Do not consume another live
        // connection's expiry notices from the shared inbox.
        let peer = self.inner.peer;
        let replies = self
            .inbox
            .with(move |inbox| inbox.expire_peer(peer, current))
            .await?;
        for packet in replies {
            if let Packet::Rejected { id, reason, .. } = &packet {
                self.remove_control(*id)?;
                self.emit(SessionEvent::Rejected {
                    transfer_id: *id,
                    reason: *reason,
                })?;
            }
            self.send(&packet).await?;
        }
        Ok(())
    }
    fn remove_control(&mut self, id: TransferId) -> CompanionResult<()> {
        self.last_progress.remove(&id);
        self.inner
            .transfers
            .lock()
            .map_err(|_| CompanionError::InvalidState)?
            .remove(&id);
        Ok(())
    }
    async fn close(&mut self, result: CompanionResult<()>) {
        self.inner.phase.send_replace(SessionPhase::Closing);
        self.inner.control.request_stop();
        let _ = self.events.try_send(SessionEvent::Closing);
        self.reader_task.0.abort();
        // Keep ownership until blocking preparations have acknowledged Stop.
        while let Some(prepared) = self.preparations.join_next().await {
            if let Ok(Preparation {
                reviewed: Some(job),
                ..
            }) = prepared
            {
                let _ = job.result.send(Err(CompanionError::Cancelled));
            }
        }
        let uncertain_outgoing = self
            .outgoing
            .iter()
            .filter(|(_, outgoing)| outgoing.offered && outgoing.reviewed.is_none())
            .map(|(id, _)| *id)
            .collect();
        let peer = self.inner.peer;
        let cleanup_verified = self
            .inbox
            .with(move |inbox| inbox.abort_peer(peer).map(|_| ()))
            .await
            .is_ok();
        for outgoing in std::mem::take(&mut self.outgoing).into_values() {
            if let Some(job) = outgoing.reviewed {
                let failure = if outgoing.offered {
                    CompanionError::UncertainDelivery
                } else {
                    CompanionError::Cancelled
                };
                let _ = job.send(Err(failure));
            }
        }
        self.incoming.clear();
        if let Ok(mut transfers) = self.inner.transfers.lock() {
            transfers.clear();
        }
        let detail = result
            .err()
            .map_or_else(|| "Connection closed".into(), |error| error.to_string());
        let _ = self.events.try_send(SessionEvent::Closed {
            detail,
            uncertain_outgoing,
            cleanup_verified,
        });
        self.inner.phase.send_replace(SessionPhase::Closed);
    }
}

async fn blocking_transfer<T, F>(
    transfer: Arc<Mutex<OutgoingTransfer>>,
    work: F,
) -> CompanionResult<T>
where
    T: Send + 'static,
    F: FnOnce(&mut OutgoingTransfer) -> CompanionResult<T> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let mut transfer = transfer.lock().map_err(|_| CompanionError::InvalidState)?;
        work(&mut transfer)
    })
    .await
    .map_err(|_| CompanionError::InvalidState)?
}
fn now() -> CompanionResult<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_secs())
        .map_err(|_| CompanionError::InvalidState)
}
