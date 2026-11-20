use std::{
    fs::File,
    future::pending,
    mem,
    net::{Ipv4Addr, SocketAddrV4},
    sync::{Arc, Mutex},
};

use sage_companion::{SessionEvent, SessionHandle, SharedInbox, TransferControl, spawn_session};
use sage_peer::{DeviceIdentity, DirectPairingQr, PeerId};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};
use uuid::Uuid;

use crate::{
    Error, Result,
    pairing::{Handshake, PairEvent, Pairing},
    storage::{Export, Storage},
    timestamp,
    wire::{ConnectionEvent, Event, Request, Update, digest, hex, transfer_id, uuid},
};

pub(crate) struct Command {
    pub(crate) epoch: u64,
    pub(crate) request: Request,
    pub(crate) file: Option<File>,
}

enum Active {
    Idle,
    Pairing(Pairing),
    Sharing {
        handle: SessionHandle,
        events: mpsc::Receiver<SessionEvent>,
    },
}

enum Network {
    Pair(Option<PairEvent>),
    Share(Option<SessionEvent>),
}

impl Active {
    async fn next(&mut self) -> Network {
        match self {
            Self::Idle => pending().await,
            Self::Pairing(pairing) => Network::Pair(pairing.events.recv().await),
            Self::Sharing { events, .. } => Network::Share(events.recv().await),
        }
    }

    fn session(&self, id: Uuid) -> Result<&SessionHandle> {
        match self {
            Self::Sharing { handle, .. } if uuid(handle.id()) == id => Ok(handle),
            _ => Err(Error::Disconnected),
        }
    }

    async fn settle(self) {
        match self {
            Self::Pairing(mut pairing) => pairing.cancel().await,
            Self::Sharing { handle, .. } => {
                handle.disconnect();
                handle.closed().await;
            }
            Self::Idle => {}
        }
    }
}

struct Work {
    request: Uuid,
    epoch: u64,
    cancelled: TransferControl,
    task: JoinHandle<Result<(Event, Option<Export>)>>,
}

impl Work {
    fn stop(&self) {
        self.cancelled.request_stop();
    }
}

pub(crate) struct Client {
    identity: Arc<DeviceIdentity>,
    storage: Arc<Storage>,
    inbox: SharedInbox,
    commands: mpsc::Receiver<Command>,
    output: mpsc::Sender<Event>,
    stops: watch::Receiver<u64>,
    connected: Arc<Mutex<Option<SessionHandle>>>,
    active: Active,
    work: Option<Work>,
    export: Option<(Uuid, Export)>,
}

impl Client {
    pub(crate) fn new(
        identity: DeviceIdentity,
        storage: Storage,
        inbox: SharedInbox,
        commands: mpsc::Receiver<Command>,
        output: mpsc::Sender<Event>,
        stops: watch::Receiver<u64>,
        connected: Arc<Mutex<Option<SessionHandle>>>,
    ) -> Self {
        Self {
            identity: Arc::new(identity),
            storage: Arc::new(storage),
            inbox,
            commands,
            output,
            stops,
            connected,
            active: Active::Idle,
            work: None,
            export: None,
        }
    }

    pub(crate) async fn run(mut self) {
        loop {
            let continued = tokio::select! {
                biased;
                stopped = self.stops.changed() => stopped.is_ok() && self.stop().await,
                event = self.active.next() => self.network(event).await,
                result = wait_for_work(&mut self.work) => self.finished_work(result),
                command = self.commands.recv() => command.is_some_and(|command| self.command(command)),
            };
            if !continued {
                break;
            }
        }
        if let Some(work) = self.work.take() {
            work.stop();
            let _ = work.task.await;
        }
        self.active.settle().await;
        if let Ok(mut connected) = self.connected.lock() {
            connected.take();
        }
    }

    async fn stop(&mut self) -> bool {
        if let Some(work) = &self.work {
            work.stop();
        }
        match &mut self.active {
            Active::Pairing(pairing) => {
                let request = pairing.request;
                pairing.cancel().await;
                self.active = Active::Idle;
                self.emit(Event::PairFailed {
                    request,
                    detail: Error::Stopped.to_string(),
                })
            }
            Active::Sharing { handle, .. } => {
                handle.disconnect();
                true
            }
            Active::Idle => true,
        }
    }

    fn command(&mut self, command: Command) -> bool {
        if command.epoch != *self.stops.borrow()
            && !matches!(command.request, Request::ReleaseExport { .. })
        {
            return true;
        }
        let request = match &command.request {
            Request::Pair { request, .. }
            | Request::KnownPeers { request }
            | Request::Reconnect { request, .. }
            | Request::Confirm { request, .. }
            | Request::PrepareFile { request, .. }
            | Request::PrepareLink { request, .. }
            | Request::Inbox { request, .. }
            | Request::ReadLink { request, .. }
            | Request::StageExport { request, .. }
            | Request::ReleaseExport { request } => *request,
            Request::Send { id, .. } | Request::Receive { id, .. } | Request::Cancel { id, .. } => {
                *id
            }
        };
        match self.dispatch(command) {
            Ok(()) => true,
            Err(error) => self.emit(Event::Failure {
                request,
                detail: error.to_string(),
            }),
        }
    }

    fn dispatch(
        &mut self,
        Command {
            epoch,
            request,
            file,
        }: Command,
    ) -> Result<()> {
        match request {
            Request::Pair {
                request,
                invitation,
            } => {
                if !matches!(self.active, Active::Idle) {
                    return Err(Error::Busy);
                }
                let invitation = DirectPairingQr::from_payload(&invitation, timestamp()?)?;
                self.active =
                    Active::Pairing(Pairing::start(request, self.identity.clone(), invitation));
            }
            Request::KnownPeers { request } => {
                let local = self.identity.peer_id();
                let storage = self.storage.clone();
                self.start_work(epoch, request, move |_| async move {
                    let peers = tokio::task::spawn_blocking(move || storage.known_peers(local))
                        .await
                        .map_err(|_| Error::Storage)??;
                    Ok((
                        Event::KnownPeers {
                            request,
                            service_type: sage_companion::BONJOUR_SERVICE_TYPE,
                            peers,
                        },
                        None,
                    ))
                })?;
            }
            Request::Reconnect {
                request,
                peer,
                ipv4,
                port,
            } => {
                if !matches!(self.active, Active::Idle) {
                    return Err(Error::Busy);
                }
                let peer = PeerId::from_bytes(digest(&peer)?);
                let address = ipv4.parse::<Ipv4Addr>().map_err(|_| Error::Disconnected)?;
                if address.to_string() != ipv4
                    || port == 0
                    || !(address.is_private() || address.is_link_local())
                {
                    return Err(Error::Disconnected);
                }
                self.active = Active::Pairing(Pairing::reconnect(
                    request,
                    self.identity.clone(),
                    self.storage.clone(),
                    peer,
                    SocketAddrV4::new(address, port),
                ));
            }
            Request::Confirm {
                request,
                review,
                approved,
            } => {
                let Active::Pairing(pairing) = &mut self.active else {
                    return Err(Error::InvalidReview);
                };
                pairing.confirm(request, review, approved)?;
            }
            Request::PrepareFile {
                session,
                request,
                name,
            } => {
                let handle = self.active.session(session)?;
                let file = file.ok_or(Error::Selection)?;
                if !file.metadata()?.is_file() {
                    return Err(Error::Selection);
                }
                handle.prepare_file(transfer_id(request)?, file, name)?;
            }
            Request::PrepareLink {
                session,
                request,
                link,
            } => {
                self.active
                    .session(session)?
                    .prepare_https_link(transfer_id(request)?, link)?;
            }
            Request::Send {
                session,
                id,
                digest: reviewed,
            } => {
                self.active
                    .session(session)?
                    .approve_send(transfer_id(id)?, digest(&reviewed)?)?;
            }
            Request::Receive {
                session,
                id,
                digest: reviewed,
                approved,
            } => {
                self.active.session(session)?.review_receive(
                    transfer_id(id)?,
                    digest(&reviewed)?,
                    approved,
                )?;
            }
            Request::Cancel { session, id } => {
                self.active
                    .session(session)?
                    .cancel_transfer(transfer_id(id)?)?;
            }
            Request::Inbox {
                request,
                after,
                revision,
            } => {
                let inbox = self.inbox.clone();
                self.start_work(epoch, request, move |_control| async move {
                    let page = inbox
                        .received_page(
                            after.map(transfer_id).transpose()?,
                            revision.as_deref().map(digest).transpose()?,
                        )
                        .await?;
                    Ok((
                        Event::Inbox {
                            request,
                            revision: hex(&page.revision),
                            after: page.after.map(uuid),
                            next: page.next_after.map(uuid),
                            total: page.total_items,
                            items: page.items.iter().map(Into::into).collect(),
                        },
                        None,
                    ))
                })?;
            }
            Request::ReadLink {
                request,
                id,
                digest: reviewed,
            } => {
                let inbox = self.inbox.clone();
                self.start_work(epoch, request, move |control| async move {
                    let mut received = inbox
                        .open_received_with_control(transfer_id(id)?, control)
                        .await?;
                    if received.offer().review_digest() != digest(&reviewed)? {
                        return Err(Error::InvalidReview);
                    }
                    let link = received.https_link()?;
                    Ok((
                        Event::Link {
                            request,
                            id,
                            digest: reviewed,
                            link,
                        },
                        None,
                    ))
                })?;
            }
            Request::StageExport {
                request,
                id,
                digest: reviewed,
            } => {
                if self.export.is_some() {
                    return Err(Error::Busy);
                }
                let inbox = self.inbox.clone();
                let root = self.storage.export_root();
                self.start_work(epoch, request, move |control| async move {
                    let received = inbox
                        .open_received_with_control(transfer_id(id)?, control.clone())
                        .await?;
                    if received.offer().review_digest() != digest(&reviewed)? {
                        return Err(Error::InvalidReview);
                    }
                    let export = tokio::task::spawn_blocking(move || {
                        Export::stage(&root, received, &control)
                    })
                    .await
                    .map_err(|_| Error::Storage)??;
                    Ok((
                        Event::Export {
                            request,
                            id,
                            digest: reviewed,
                            path: export.path.clone(),
                        },
                        Some(export),
                    ))
                })?;
            }
            Request::ReleaseExport { request } => {
                if self.export.as_ref().is_none_or(|(id, _)| *id != request) {
                    return Err(Error::InvalidReview);
                }
                self.export = None;
            }
        }
        Ok(())
    }

    fn start_work<F>(
        &mut self,
        epoch: u64,
        request: Uuid,
        work: impl FnOnce(TransferControl) -> F,
    ) -> Result<()>
    where
        F: Future<Output = Result<(Event, Option<Export>)>> + Send + 'static,
    {
        if self.work.is_some() {
            return Err(Error::Busy);
        }
        let cancelled = self.inbox.stop_handle().child()?;
        let task = tokio::spawn(work(cancelled.clone()));
        self.work = Some(Work {
            request,
            epoch,
            cancelled,
            task,
        });
        Ok(())
    }

    fn finished_work(&mut self, result: Result<(Event, Option<Export>)>) -> bool {
        let Some(work) = self.work.take() else {
            return false;
        };
        if work.epoch != *self.stops.borrow() {
            return true;
        }
        match result {
            Ok((event, export)) => {
                if let Some(export) = export {
                    self.export = Some((work.request, export));
                }
                self.emit(event)
            }
            Err(error) => self.emit(Event::Failure {
                request: work.request,
                detail: error.to_string(),
            }),
        }
    }

    async fn network(&mut self, event: Network) -> bool {
        match event {
            Network::Pair(Some(PairEvent::Review { peer, code, reply })) => {
                let Active::Pairing(pairing) = &mut self.active else {
                    return false;
                };
                let review = pairing.review(peer, code, reply);
                self.emit(review)
            }
            Network::Pair(event) => {
                let Active::Pairing(pairing) = mem::replace(&mut self.active, Active::Idle) else {
                    return false;
                };
                let result = match event {
                    Some(PairEvent::Complete(result)) => result,
                    _ => Err(Error::Disconnected),
                };
                let outcome = match result {
                    Ok(paired) => self.attach(paired).await,
                    Err(error) => Err(error),
                };
                match outcome {
                    Ok((session, peer, reconnected)) => self.emit(if reconnected {
                        Event::Reconnected {
                            request: pairing.request,
                            session,
                            peer,
                        }
                    } else {
                        Event::Paired {
                            request: pairing.request,
                            session,
                            peer,
                        }
                    }),
                    Err(error) => self.emit(Event::PairFailed {
                        request: pairing.request,
                        detail: error.to_string(),
                    }),
                }
            }
            Network::Share(event) => self.session_event(event).await,
        }
    }

    async fn attach(&mut self, handshake: Handshake) -> Result<(Uuid, String, bool)> {
        let storage = self.storage.clone();
        let (connection, reconnected) = tokio::task::spawn_blocking(move || match handshake {
            Handshake::First(paired) => {
                storage.persist_trust(&paired.outcome)?;
                Ok::<_, Error>(((*paired).into(), false))
            }
            Handshake::Known(peer) => {
                let stored = storage
                    .load_trust(peer.authenticated.local, peer.authenticated.peer.peer_id())?;
                if stored.version() != peer.verified_trust {
                    return Err(Error::Disconnected);
                }
                Ok((peer.authenticated, true))
            }
        })
        .await
        .map_err(|_| Error::Storage)??;
        let mut connected = self.connected.lock().map_err(|_| Error::Disconnected)?;
        if self.stops.has_changed().unwrap_or(true) || self.commands.is_closed() {
            return Err(Error::Stopped);
        }
        let (handle, events) = spawn_session(connection, self.inbox.clone())?;
        let id = uuid(handle.id());
        let peer = hex(handle.peer_id().as_bytes());
        *connected = Some(handle.clone());
        self.active = Active::Sharing { handle, events };
        Ok((id, peer, reconnected))
    }

    async fn session_event(&mut self, event: Option<SessionEvent>) -> bool {
        let Active::Sharing { handle, .. } = &self.active else {
            return false;
        };
        let session = uuid(handle.id());
        let peer = hex(handle.peer_id().as_bytes());
        let terminal = matches!(event, Some(SessionEvent::Closed { .. }) | None);
        let update = match event {
            Some(event) => convert(event),
            None => Update::Closed {
                detail: "Connection ended before settlement was reported".into(),
                uncertain: Vec::new(),
                cleanup_verified: false,
            },
        };
        if terminal {
            mem::replace(&mut self.active, Active::Idle).settle().await;
            if let Ok(mut connected) = self.connected.lock() {
                connected.take();
            }
        }
        self.emit(Event::Connection(ConnectionEvent {
            session,
            peer,
            update,
        }))
    }

    fn emit(&self, event: Event) -> bool {
        // Progress is advisory. Keep space for review and settlement.
        if matches!(
            &event,
            Event::Connection(ConnectionEvent {
                update: Update::Progress { .. },
                ..
            })
        ) && self.output.capacity() < 16
        {
            return !self.output.is_closed();
        }
        self.output.try_send(event).is_ok()
    }
}

async fn wait_for_work(work: &mut Option<Work>) -> Result<(Event, Option<Export>)> {
    match work {
        Some(work) => (&mut work.task).await.map_err(|_| Error::Storage)?,
        None => pending().await,
    }
}

fn convert(event: SessionEvent) -> Update {
    match event {
        SessionEvent::Ready {
            accepts_files,
            accepts_https_links,
            maximum_file_bytes,
            ..
        } => Update::Ready {
            accepts_files,
            accepts_links: accepts_https_links,
            maximum_file_bytes,
        },
        SessionEvent::Prepared { request_id, offer } => Update::Prepared {
            request: uuid(request_id),
            offer: (&offer).into(),
        },
        SessionEvent::IncomingOffer { offer } => Update::IncomingReview {
            offer: (&offer).into(),
        },
        SessionEvent::IncomingAccepted { transfer_id } => Update::IncomingAccepted {
            id: uuid(transfer_id),
        },
        SessionEvent::Offered { transfer_id } => Update::Offered {
            id: uuid(transfer_id),
        },
        SessionEvent::Progress {
            transfer_id,
            incoming,
            bytes,
            total,
        } => Update::Progress {
            id: uuid(transfer_id),
            incoming,
            bytes,
            total,
        },
        SessionEvent::Delivered { receipt } => Update::Delivered {
            id: uuid(receipt.transfer_id()),
            bytes: receipt.size_bytes(),
            sha256: hex(receipt.content_digest()),
        },
        SessionEvent::Received { offer } => Update::Received {
            offer: (&offer).into(),
        },
        SessionEvent::Rejected {
            transfer_id,
            reason,
        } => Update::Rejected {
            id: uuid(transfer_id),
            detail: format!("{reason:?}"),
        },
        SessionEvent::CommandFailed { request_id, detail } => Update::CommandFailed {
            id: uuid(request_id),
            detail,
        },
        SessionEvent::Closing => Update::Closing,
        SessionEvent::Closed {
            detail,
            uncertain_outgoing,
            cleanup_verified,
        } => Update::Closed {
            detail,
            uncertain: uncertain_outgoing.into_iter().map(uuid).collect(),
            cleanup_verified,
        },
    }
}
