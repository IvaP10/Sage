//! Native-owner-bound sharing sessions. Pairing never grants file authority.
use crate::{CoreError, CoreResult, SageCore};
use cap_fs_ext::DirExt;
#[cfg(unix)]
use cap_std::fs::DirBuilderExt;
use cap_std::fs::{Dir, DirBuilder};
use sage_companion::{
    CompanionInbox, InboxPolicy, SessionEvent, SessionHandle, SessionPhase, SharedInbox,
    TransferControl, TransferId, TransferOffer,
};
use sage_peer::{
    AuthenticatedPeerStream, PairedPeerStream, PeerId, PeerTrustVersion, PublicPeerIdentity,
    StoredPeerTrust, reconnect_as_host,
};
use sage_protocol::sage::ipc::v2 as wire;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
};
use uuid::Uuid;

pub(crate) const FEATURE: &str = "companion_sessions_v1";
pub(crate) const RECONNECT_FEATURE: &str = "companion_reconnect_v1";

#[derive(Clone)]
pub(crate) struct NativeCompanionOwner {
    pub id: Uuid,
    pub responses: mpsc::Sender<wire::frame::Payload>,
    pub connected: Arc<AtomicBool>,
}

struct ListenerEntry {
    owner: Uuid,
    id: Uuid,
    stop: watch::Sender<bool>,
}

#[derive(Clone, Copy)]
struct ListenerPermit {
    id: Uuid,
    generation: u64,
}

struct Entry {
    owner: Uuid,
    identity: PublicPeerIdentity,
    trust: PeerTrustVersion,
    handle: SessionHandle,
}
#[derive(Clone)]
pub(crate) struct CompanionSessions {
    profile: PathBuf,
    entries: Arc<Mutex<BTreeMap<Uuid, Entry>>>,
    inbox: Arc<Mutex<Option<SharedInbox>>>,
    opening: Arc<tokio::sync::Mutex<()>>,
    opening_control: Arc<Mutex<Option<TransferControl>>>,
    epoch: Arc<AtomicU64>,
    active_work: Arc<AtomicUsize>,
    listener: Arc<Mutex<Option<ListenerEntry>>>,
}

struct NativeWork(Arc<AtomicUsize>);
impl Drop for NativeWork {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

// The blocking worker owns both guards. Cancelling its async waiter must not
// unlock the inbox or declare this profile idle while recovery still runs.
struct InboxOpening {
    control: Arc<Mutex<Option<TransferControl>>>,
    _work: NativeWork,
    _permit: tokio::sync::OwnedMutexGuard<()>,
}
impl Drop for InboxOpening {
    fn drop(&mut self) {
        if let Ok(mut control) = self.control.lock() {
            control.take();
        }
    }
}
impl CompanionSessions {
    pub(crate) fn new(profile: PathBuf) -> Self {
        Self {
            profile,
            entries: Arc::new(Mutex::new(BTreeMap::new())),
            inbox: Arc::new(Mutex::new(None)),
            opening: Arc::new(tokio::sync::Mutex::new(())),
            opening_control: Arc::new(Mutex::new(None)),
            epoch: Arc::new(AtomicU64::new(0)),
            active_work: Arc::new(AtomicUsize::new(0)),
            listener: Arc::new(Mutex::new(None)),
        }
    }
    fn begin_work(&self) -> CoreResult<NativeWork> {
        self.active_work
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < 32).then_some(count + 1)
            })
            .map_err(|_| CoreError::Busy("Companion work is still settling".into()))?;
        Ok(NativeWork(self.active_work.clone()))
    }
    pub(crate) fn stop_all(&self) {
        if let Ok(listener) = self.listener.lock()
            && let Some(listener) = listener.as_ref()
        {
            listener.stop.send_replace(true);
        }
        if let Ok(inbox) = self.inbox.lock()
            && let Some(inbox) = inbox.as_ref()
        {
            inbox.stop_handle().request_stop();
        }
        if let Ok(control) = self.opening_control.lock()
            && let Some(control) = control.as_ref()
        {
            control.request_stop();
        }
        if let Ok(entries) = self.entries.lock() {
            for entry in entries.values() {
                entry.handle.disconnect();
            }
        }
    }
    pub(crate) fn stop_owner(&self, owner: Uuid) {
        if let Ok(listener) = self.listener.lock()
            && let Some(listener) = listener.as_ref().filter(|entry| entry.owner == owner)
        {
            listener.stop.send_replace(true);
        }
        if let Ok(entries) = self.entries.lock() {
            for entry in entries.values().filter(|entry| entry.owner == owner) {
                entry.handle.disconnect();
            }
        }
    }
    pub(crate) fn stop_peer(&self, peer: PeerId) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(entries) = self.entries.lock() {
            for entry in entries
                .values()
                .filter(|entry| entry.identity.peer_id() == peer)
            {
                entry.handle.disconnect();
            }
        }
    }

    pub(crate) fn ready_share_session(
        &self,
        peer: PeerId,
    ) -> CoreResult<(Uuid, SessionHandle, PeerTrustVersion)> {
        let entries = self.entries.lock().map_err(|_| unavailable())?;
        let (id, entry) = entries
            .iter()
            .find(|(_, entry)| {
                entry.identity.peer_id() == peer
                    && entry.handle.phase() == SessionPhase::Ready
                    && !entry.handle.stop_handle().stop_requested()
            })
            .ok_or_else(|| {
                CoreError::ExecutorUnavailable(
                    "Connect the selected paired device before sharing".into(),
                )
            })?;
        Ok((*id, entry.handle.clone(), entry.trust))
    }
    pub(crate) fn signal_control(&self, owner: Uuid, bytes: &[u8]) -> CoreResult<bool> {
        if bytes.is_empty() || bytes.len() > 16 * 1024 {
            return Err(CoreError::Protocol(
                "Companion command exceeds its bound".into(),
            ));
        }
        let command: NativeCommand = serde_json::from_slice(bytes)?;
        let handle = match &command {
            NativeCommand::Cancel { session_id, .. } | NativeCommand::Disconnect { session_id } => {
                let entries = self.entries.lock().map_err(|_| unavailable())?;
                entries
                    .get(session_id)
                    .filter(|entry| entry.owner == owner)
                    .map(|entry| entry.handle.clone())
                    .ok_or_else(|| {
                        CoreError::PermissionRequired(
                            "This companion session does not belong to this native connection"
                                .into(),
                        )
                    })?
            }
            _ => return Ok(false),
        };
        match command {
            NativeCommand::Cancel {
                transfer_id: id, ..
            } => handle
                .signal_cancel(transfer_id(id)?)
                .map_err(companion_error)?,
            NativeCommand::Disconnect { .. } => handle.disconnect(),
            _ => {}
        }
        Ok(true)
    }
    async fn shared_inbox(
        &self,
        core: &Arc<SageCore>,
        generation: u64,
        local: PeerId,
    ) -> CoreResult<SharedInbox> {
        let permit = self.opening.clone().lock_owned().await;
        // A request queued behind another recovery cannot open a fresh inbox
        // after Stop changed the admission generation.
        core.check_companion_admission(generation)?;
        {
            let mut inbox = self.inbox.lock().map_err(|_| unavailable())?;
            if let Some(current) = inbox.as_ref() {
                if !current.stop_handle().stop_requested() {
                    return Ok(current.clone());
                }
                if !current.can_reopen() {
                    return Err(CoreError::Busy(
                        "Companion storage is still settling stopped work".into(),
                    ));
                }
                inbox.take();
            }
        }
        let work = self.begin_work()?;
        let control = TransferControl::default();
        {
            let mut pending = self.opening_control.lock().map_err(|_| unavailable())?;
            // Stop advances its generation before taking this registry lock.
            // It either rejects this registration or reaches this same handle.
            core.check_companion_admission(generation)?;
            *pending = Some(control.clone());
        }
        let opening = InboxOpening {
            control: self.opening_control.clone(),
            _work: work,
            _permit: permit,
        };
        let profile = self.profile.clone();
        let sessions = self.clone();
        let core = core.clone();
        tokio::task::spawn_blocking(move || {
            let _opening = opening;
            core.check_companion_admission(generation)?;
            if control.stop_requested() {
                return Err(CoreError::Cancelled);
            }
            let profile = Dir::open_ambient_dir(profile, cap_std::ambient_authority())?;
            let mut builder = DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            match profile.create_dir_with("companion-inbox", &builder) {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(CoreError::from(error)),
            }
            let root = profile.open_dir_nofollow("companion-inbox")?;
            let opened =
                CompanionInbox::open_with_control(root, local, InboxPolicy::default(), control)
                    .map(SharedInbox::new)
                    .map_err(companion_error)?;
            let mut inbox = sessions.inbox.lock().map_err(|_| unavailable())?;
            core.check_companion_admission(generation)?;
            if opened.stop_handle().stop_requested() {
                return Err(CoreError::Cancelled);
            }
            *inbox = Some(opened.clone());
            Ok(opened)
        })
        .await
        .map_err(|_| unavailable())?
    }

    pub(crate) async fn attach(
        &self,
        core: &Arc<SageCore>,
        owner: Uuid,
        paired: PairedPeerStream<tokio::net::TcpStream>,
        responses: mpsc::Sender<wire::frame::Payload>,
        connected: Arc<AtomicBool>,
    ) -> CoreResult<Uuid> {
        let owner = NativeCompanionOwner {
            id: owner,
            responses,
            connected,
        };
        let version = StoredPeerTrust::from_protected_storage(
            paired.outcome.trusted_peer,
            paired.outcome.trust_material.copy_for_key_store(),
        )
        .version();
        self.attach_authenticated(core, owner, paired.into(), version, None)
            .await
    }

    async fn attach_authenticated(
        &self,
        core: &Arc<SageCore>,
        owner: NativeCompanionOwner,
        authenticated: AuthenticatedPeerStream<TcpStream>,
        version: PeerTrustVersion,
        listener: Option<ListenerPermit>,
    ) -> CoreResult<Uuid> {
        let _work = self.begin_work()?;
        let generation = listener.map_or_else(
            || core.companion_generation(),
            |listener| listener.generation,
        );
        let epoch = self.epoch.load(Ordering::Acquire);
        core.check_companion_admission(generation)?;
        let identity = authenticated.peer;
        if core.paired_peer_identity(identity.peer_id()).await? != Some(identity) {
            return Err(CoreError::AuthenticationFailed);
        }
        core.unlock_storage().await?;
        let inbox = self
            .shared_inbox(core, generation, authenticated.local)
            .await?;
        let (handle, mut events) = {
            // Keep trust current through registration. Forget acquires this
            // fence before deleting trust and stopping the registered peer.
            let _trust_fence = core.peer_trust_changes.lock().await;
            if !core
                .paired_peer_trust(identity.peer_id())
                .await?
                .is_some_and(|trust| trust.identity() == identity && trust.version() == version)
            {
                return Err(CoreError::AuthenticationFailed);
            }
            let _listener_fence = if let Some(listener) = listener {
                let fence = self.listener.lock().map_err(|_| unavailable())?;
                if !fence.as_ref().is_some_and(|entry| {
                    entry.owner == owner.id && entry.id == listener.id && !*entry.stop.borrow()
                }) {
                    return Err(CoreError::Cancelled);
                }
                Some(fence)
            } else {
                None
            };
            let mut entries = self.entries.lock().map_err(|_| unavailable())?;
            // Stop increments its generation before taking this same registry
            // lock. A late pair cannot escape a concurrent global Stop.
            core.check_companion_admission(generation)?;
            if !owner.connected.load(Ordering::Acquire)
                || self.epoch.load(Ordering::Acquire) != epoch
            {
                return Err(CoreError::Cancelled);
            }
            if entries.len() >= 4
                || entries
                    .values()
                    .any(|entry| entry.identity.peer_id() == identity.peer_id())
            {
                return Err(CoreError::Busy(
                    "That device is connected or the companion connection limit is reached".into(),
                ));
            }
            let (handle, events) =
                sage_companion::spawn_session(authenticated, inbox).map_err(companion_error)?;
            let id = uuid(handle.id());
            entries.insert(
                id,
                Entry {
                    owner: owner.id,
                    identity,
                    trust: version,
                    handle: handle.clone(),
                },
            );
            (handle, events)
        };
        let id = uuid(handle.id());
        let sessions = self.clone();
        let responses = owner.responses;
        let announced=responses.try_send(wire::frame::Payload::CoreEvent(response_event(String::new(),json!({"phase":"attached","session_id":id,"peer_id":hex(identity.peer_id().as_bytes())})))).is_ok();
        if !announced {
            handle.disconnect();
        }
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let terminal = matches!(event, SessionEvent::Closed { .. });
                let state = state_event(id, identity.peer_id(), event);
                if !matches!(
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        responses.send(wire::frame::Payload::CoreEvent(state))
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    handle.disconnect();
                    break;
                }
                if terminal {
                    break;
                }
            }
            handle.disconnect();
            handle.closed().await;
            if let Ok(mut entries) = sessions.entries.lock() {
                entries.remove(&id);
            }
        });
        if announced {
            Ok(id)
        } else {
            Err(CoreError::Busy(
                "Native companion event queue is full; connection is closing".into(),
            ))
        }
    }

    pub(crate) async fn start_listener(
        &self,
        core: &Arc<SageCore>,
        owner: NativeCompanionOwner,
        request_id: String,
        interface: Option<Ipv4Addr>,
    ) -> CoreResult<()> {
        let work = self.begin_work()?;
        let generation = core.companion_generation();
        core.check_companion_admission(generation)?;
        let address = match interface {
            Some(address) => address,
            None => crate::peer_discovery::select_lan_interface()?,
        };
        if !(address.is_private() || address.is_link_local()) {
            return Err(CoreError::PermissionRequired(
                "Companion availability requires a private IPv4 address".into(),
            ));
        }
        let identity = core.local_peer_identity().await?;
        let socket = TcpListener::bind((address, 0)).await?;
        let bound = socket.local_addr()?;
        let id = Uuid::new_v4();
        let (stop, cancellation) = watch::channel(false);
        {
            let mut listener = self.listener.lock().map_err(|_| unavailable())?;
            core.check_companion_admission(generation)?;
            if !owner.connected.load(Ordering::Acquire) {
                return Err(CoreError::Cancelled);
            }
            if listener.is_some() {
                return Err(CoreError::Busy(
                    "Companion availability is already active or stopping".into(),
                ));
            }
            let event = response_event(
                request_id,
                json!({
                    "phase": "listener_started",
                    "listener_id": id,
                    "peer_id": hex(identity.peer_id().as_bytes()),
                    "service_name": sage_companion::companion_service_name(identity.peer_id()),
                    "service_type": sage_companion::BONJOUR_SERVICE_TYPE,
                    "ipv4": address,
                    "port": bound.port()
                }),
            );
            owner
                .responses
                .try_send(wire::frame::Payload::CoreEvent(event))
                .map_err(|_| CoreError::Busy("Native companion event queue is full".into()))?;
            *listener = Some(ListenerEntry {
                owner: owner.id,
                id,
                stop,
            });
        }
        let core = core.clone();
        let sessions = self.clone();
        tokio::spawn(async move {
            let _work = work;
            let permit = ListenerPermit { id, generation };
            let closed = sessions
                .serve_listener(&core, &owner, permit, &identity, &socket, cancellation)
                .await;
            drop(socket);
            if let Ok(mut listener) = sessions.listener.lock()
                && listener.as_ref().is_some_and(|entry| entry.id == id)
            {
                listener.take();
            }
            let detail = closed.err().map(|error| error.to_string());
            let event = response_event(
                String::new(),
                json!({
                    "phase": "listener_stopped",
                    "listener_id": id,
                    "detail": detail,
                }),
            );
            let _ = owner
                .responses
                .try_send(wire::frame::Payload::CoreEvent(event));
        });
        Ok(())
    }

    pub(crate) fn stop_listener(&self, owner: Uuid, id: Uuid) -> CoreResult<()> {
        let listener = self.listener.lock().map_err(|_| unavailable())?;
        let entry = listener
            .as_ref()
            .filter(|entry| entry.owner == owner && entry.id == id)
            .ok_or_else(|| CoreError::InvalidAction("This companion listener has closed".into()))?;
        entry.stop.send_replace(true);
        Ok(())
    }

    async fn serve_listener(
        &self,
        core: &Arc<SageCore>,
        owner: &NativeCompanionOwner,
        permit: ListenerPermit,
        identity: &sage_peer::DeviceIdentity,
        socket: &TcpListener,
        mut cancellation: watch::Receiver<bool>,
    ) -> CoreResult<()> {
        // A single bounded handshake runs at a time. Unknown peers cannot
        // allocate sessions or occupy the listener beyond the I/O deadline.
        loop {
            let (stream, remote) = tokio::select! {
                biased;
                _ = cancellation.changed() => return Ok(()),
                accepted = socket.accept() => accepted?,
            };
            if !matches!(remote, SocketAddr::V4(remote)
                if remote.ip().is_private() || remote.ip().is_link_local())
            {
                continue;
            }
            let handshake = reconnect_as_host(
                stream,
                identity,
                |peer| async move { core.paired_peer_trust(peer).await.ok().flatten() },
                Duration::from_secs(5),
            );
            let result = tokio::select! {
                biased;
                _ = cancellation.changed() => return Ok(()),
                result = handshake => result,
            };
            let Ok(reconnected) = result else {
                continue;
            };
            tokio::select! {
                biased;
                _ = cancellation.changed() => return Ok(()),
                _ = self.attach_authenticated(core, owner.clone(), reconnected.authenticated, reconnected.verified_trust, Some(permit)) => {}
            }
        }
    }

    pub(crate) async fn command(
        &self,
        core: &Arc<SageCore>,
        owner: Uuid,
        request_id: Uuid,
        bytes: &[u8],
    ) -> CoreResult<Value> {
        if bytes.is_empty() || bytes.len() > 16 * 1024 {
            return Err(CoreError::Protocol(
                "Companion command exceeds its bound".into(),
            ));
        }
        let command: NativeCommand = serde_json::from_slice(bytes)?;
        if matches!(command, NativeCommand::List) {
            let entries = self.entries.lock().map_err(|_| unavailable())?;
            let profile_settled = entries.is_empty()
                && self.active_work.load(Ordering::Acquire) == 0
                && self
                    .opening_control
                    .lock()
                    .map_err(|_| unavailable())?
                    .is_none()
                && self
                    .inbox
                    .lock()
                    .map_err(|_| unavailable())?
                    .as_ref()
                    .is_none_or(SharedInbox::can_reopen);
            return Ok(
                json!({"phase":"sessions", "profile_settled":profile_settled, "sessions":entries.iter().filter(|(_,entry)|entry.owner==owner).map(|(id,entry)|json!({
                "id":id, "peer_id":hex(entry.identity.peer_id().as_bytes()), "phase":phase(entry.handle.phase())
            })).collect::<Vec<_>>() }),
            );
        }
        if let NativeCommand::ListReceived {
            after_transfer_id,
            expected_revision,
            removed,
        } = &command
        {
            let _work = self.begin_work()?;
            let generation = core.companion_generation();
            core.check_companion_admission(generation)?;
            let after = after_transfer_id.map(transfer_id).transpose()?;
            let revision = expected_revision.as_deref().map(digest).transpose()?;
            let local = core.local_peer_identity().await?.peer_id();
            let inbox = self.shared_inbox(core, generation, local).await?;
            let page = inbox
                .received_page_for(*removed, after, revision)
                .await
                .map_err(companion_error)?;
            core.check_companion_admission(generation)?;
            let value = json!({"phase":"received_inbox", "revision":hex(&page.revision), "removed":page.removed,
                "after_transfer_id":page.after.map(uuid), "next_after_transfer_id":page.next_after.map(uuid),
                "total_items":page.total_items, "stored_bytes":page.stored_bytes,
                "items":page.items.iter().map(|offer| json!({"offer":offer_value(offer),"peer_id":hex(offer.source_peer().as_bytes())})).collect::<Vec<_>>()});
            if value.to_string().len() > 16 * 1024 {
                return Err(CoreError::Protocol(
                    "Received inbox page exceeds its bound".into(),
                ));
            }
            return Ok(value);
        }
        if let NativeCommand::SetReceivedRemoved {
            transfer_id: id,
            review_digest,
            ..
        }
        | NativeCommand::PurgeReceived {
            transfer_id: id,
            review_digest,
        } = &command
        {
            let _work = self.begin_work()?;
            let generation = core.companion_generation();
            core.check_companion_admission(generation)?;
            let reviewed = digest(review_digest)?;
            let transfer = transfer_id(*id)?;
            let local = core.local_peer_identity().await?.peer_id();
            let inbox = self.shared_inbox(core, generation, local).await?;
            core.check_companion_admission(generation)?;
            // Once a local mutation commits, preserve its verified outcome even
            // if Stop arrives before this response. No new peer release occurs.
            return match &command {
                NativeCommand::SetReceivedRemoved {
                    expected_removed,
                    removed,
                    ..
                } => {
                    let offer = inbox
                        .set_received_removed(transfer, reviewed, *expected_removed, *removed)
                        .await
                        .map_err(companion_error)?;
                    Ok(
                        json!({"phase":"received_item_state","transfer_id":id,"review_digest":review_digest,"offer":offer_value(&offer),"removed":removed}),
                    )
                }
                NativeCommand::PurgeReceived { .. } => {
                    inbox
                        .purge_received(transfer, reviewed)
                        .await
                        .map_err(companion_error)?;
                    Ok(
                        json!({"phase":"received_item_deleted","transfer_id":id,"review_digest":review_digest}),
                    )
                }
                _ => unreachable!(),
            };
        }
        if let NativeCommand::ReadLink {
            transfer_id: id,
            sha256,
            bytes,
        }
        | NativeCommand::ExportFile {
            transfer_id: id,
            sha256,
            bytes,
            ..
        } = &command
        {
            let _work = self.begin_work()?;
            let generation = core.companion_generation();
            core.check_companion_admission(generation)?;
            digest(sha256)?;
            let local = core.local_peer_identity().await?.peer_id();
            let inbox = self.shared_inbox(core, generation, local).await?;
            let mut item = inbox
                .open_received(transfer_id(*id)?)
                .await
                .map_err(companion_error)?;
            if item.offer().size_bytes() != *bytes || hex(item.offer().content_digest()) != *sha256
            {
                return Err(CoreError::VerificationFailed(
                    "Received item no longer matches this review".into(),
                ));
            }
            core.check_companion_admission(generation)?;
            return match &command {
                NativeCommand::ReadLink { .. } => {
                    let link = tokio::task::spawn_blocking(move || item.https_link())
                        .await
                        .map_err(|_| unavailable())?
                        .map_err(companion_error)?;
                    core.check_companion_admission(generation)?;
                    Ok(
                        json!({"phase":"link_ready","transfer_id":id,"bytes":bytes,"sha256":sha256,"link":link.as_str()}),
                    )
                }
                NativeCommand::ExportFile { destination, .. } => {
                    if item.offer().kind() != sage_companion::ContentKind::File {
                        return Err(CoreError::InvalidAction(
                            "Choose a received file to save".into(),
                        ));
                    }
                    let control = inbox.stop_handle().child().map_err(companion_error)?;
                    core.native_companion_export(
                        item.into_file(),
                        destination.clone(),
                        *bytes,
                        sha256.clone(),
                        control,
                    )
                    .await?;
                    Ok(
                        json!({"phase":"exported_verified","transfer_id":id,"bytes":bytes,"sha256":sha256,"destination":destination}),
                    )
                }
                _ => unreachable!(),
            };
        }
        let session_id = command.session_id().ok_or_else(unavailable)?;
        let (identity, version, handle) = {
            let entries = self.entries.lock().map_err(|_| unavailable())?;
            let entry = entries
                .get(&session_id)
                .filter(|entry| entry.owner == owner)
                .ok_or_else(|| {
                    CoreError::PermissionRequired(
                        "This companion session does not belong to this native connection".into(),
                    )
                })?;
            (entry.identity, entry.trust, entry.handle.clone())
        };
        if matches!(command, NativeCommand::Disconnect { .. }) {
            handle.disconnect();
            return Ok(json!({"phase":"disconnect_requested", "session_id":session_id}));
        }
        if !core
            .paired_peer_trust(identity.peer_id())
            .await?
            .is_some_and(|trust| trust.identity() == identity && trust.version() == version)
        {
            handle.disconnect();
            return Err(CoreError::AuthenticationFailed);
        }
        let generation = core.companion_generation();
        core.check_companion_admission(generation)?;
        match command {
            NativeCommand::PrepareLink { link, .. } => handle
                .prepare_https_link(transfer_id(request_id)?, link)
                .map_err(companion_error)?,
            NativeCommand::PrepareFile { path, .. } => {
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| {
                        CoreError::InvalidAction("Select a sharing file with a valid name".into())
                    })?
                    .to_owned();
                let file = core
                    .native_companion_file(path, handle.stop_handle())
                    .await?;
                core.check_companion_admission(generation)?;
                handle
                    .prepare_file(transfer_id(request_id)?, file, name)
                    .map_err(companion_error)?;
            }
            NativeCommand::ApproveSend {
                transfer_id: id,
                review_digest,
                ..
            } => handle
                .approve_send(transfer_id(id)?, digest(&review_digest)?)
                .map_err(companion_error)?,
            NativeCommand::ReviewReceive {
                transfer_id: id,
                review_digest,
                approved,
                ..
            } => handle
                .review_receive(transfer_id(id)?, digest(&review_digest)?, approved)
                .map_err(companion_error)?,
            NativeCommand::Cancel {
                transfer_id: id, ..
            } => handle
                .cancel_transfer(transfer_id(id)?)
                .map_err(companion_error)?,
            _ => return Err(CoreError::Protocol("Invalid companion operation".into())),
        }
        Ok(json!({"phase":"queued", "session_id":session_id, "request_id":request_id}))
    }
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum NativeCommand {
    List,
    ListReceived {
        after_transfer_id: Option<Uuid>,
        expected_revision: Option<String>,
        #[serde(default)]
        removed: bool,
    },
    SetReceivedRemoved {
        transfer_id: Uuid,
        review_digest: String,
        expected_removed: bool,
        removed: bool,
    },
    PurgeReceived {
        transfer_id: Uuid,
        review_digest: String,
    },
    ReadLink {
        transfer_id: Uuid,
        sha256: String,
        bytes: u64,
    },
    ExportFile {
        transfer_id: Uuid,
        sha256: String,
        bytes: u64,
        destination: PathBuf,
    },
    PrepareLink {
        session_id: Uuid,
        link: String,
    },
    PrepareFile {
        session_id: Uuid,
        path: PathBuf,
    },
    ApproveSend {
        session_id: Uuid,
        transfer_id: Uuid,
        review_digest: String,
    },
    ReviewReceive {
        session_id: Uuid,
        transfer_id: Uuid,
        review_digest: String,
        approved: bool,
    },
    Cancel {
        session_id: Uuid,
        transfer_id: Uuid,
    },
    Disconnect {
        session_id: Uuid,
    },
}
impl NativeCommand {
    fn session_id(&self) -> Option<Uuid> {
        match self {
            Self::List
            | Self::ListReceived { .. }
            | Self::SetReceivedRemoved { .. }
            | Self::PurgeReceived { .. }
            | Self::ReadLink { .. }
            | Self::ExportFile { .. } => None,
            Self::PrepareLink { session_id, .. }
            | Self::PrepareFile { session_id, .. }
            | Self::ApproveSend { session_id, .. }
            | Self::ReviewReceive { session_id, .. }
            | Self::Cancel { session_id, .. }
            | Self::Disconnect { session_id } => Some(*session_id),
        }
    }
}
pub(crate) fn response_event(request_id: String, value: Value) -> wire::CoreEvent {
    wire::CoreEvent {
        event_id: Uuid::new_v4().to_string(),
        occurred_at_unix_ms: chrono::Utc::now().timestamp_millis(),
        event: Some(wire::core_event::Event::CompanionState(
            wire::CompanionState {
                request_id,
                json: value.to_string(),
            },
        )),
    }
}
fn state_event(id: Uuid, peer: PeerId, event: SessionEvent) -> wire::CoreEvent {
    let mut request_id = String::new();
    let mut value = match event {
        SessionEvent::Ready {
            accepts_files,
            accepts_https_links,
            maximum_file_bytes,
            ..
        } => {
            json!({"phase":"ready","accepts_files":accepts_files,"accepts_https_links":accepts_https_links,"maximum_file_bytes":maximum_file_bytes})
        }
        SessionEvent::Prepared {
            request_id: id,
            offer,
        } => {
            request_id = uuid(id).to_string();
            json!({"phase":"prepared","offer":offer_value(&offer)})
        }
        SessionEvent::IncomingOffer { offer } => {
            json!({"phase":"incoming_review","offer":offer_value(&offer)})
        }
        SessionEvent::IncomingAccepted { transfer_id: id } => {
            json!({"phase":"incoming_accepted","transfer_id":uuid(id)})
        }
        SessionEvent::Offered { transfer_id: id } => {
            json!({"phase":"offered","transfer_id":uuid(id)})
        }
        SessionEvent::Progress {
            transfer_id: id,
            incoming,
            bytes,
            total,
        } => {
            json!({"phase":"progress","transfer_id":uuid(id),"incoming":incoming,"bytes":bytes,"total":total})
        }
        SessionEvent::Delivered { receipt } => {
            json!({"phase":"receiver_reported_stored","transfer_id":uuid(receipt.transfer_id()),"bytes":receipt.size_bytes(),"sha256":hex(receipt.content_digest())})
        }
        SessionEvent::Received { offer } => {
            json!({"phase":"received_verified","offer":offer_value(&offer)})
        }
        SessionEvent::Rejected {
            transfer_id: id,
            reason,
        } => json!({"phase":"rejected","transfer_id":uuid(id),"reason":format!("{reason:?}")}),
        SessionEvent::CommandFailed {
            request_id: id,
            detail,
        } => {
            request_id = uuid(id).to_string();
            json!({"phase":"command_failed","detail":detail})
        }
        SessionEvent::Closing => json!({"phase":"closing"}),
        SessionEvent::Closed {
            detail,
            uncertain_outgoing,
            cleanup_verified,
        } => {
            json!({"phase":"closed","detail":detail,"uncertain_outgoing":uncertain_outgoing.into_iter().map(uuid).collect::<Vec<_>>(),"cleanup_verified":cleanup_verified})
        }
    };
    value["session_id"] = json!(id);
    value["peer_id"] = json!(hex(peer.as_bytes()));
    response_event(request_id, value)
}
fn offer_value(offer: &TransferOffer) -> Value {
    json!({"id":uuid(offer.id()),"kind":match offer.kind(){sage_companion::ContentKind::File=>"file",sage_companion::ContentKind::HttpsLink=>"https_link"},
    "display_name":offer.display_name(),"bytes":offer.size_bytes(),"sha256":hex(offer.content_digest()),"review_digest":hex(&offer.review_digest()),"expires_at_unix_seconds":offer.expires_at_unix_seconds()})
}
fn uuid(id: TransferId) -> Uuid {
    Uuid::from_bytes(*id.as_bytes())
}
fn transfer_id(id: Uuid) -> CoreResult<TransferId> {
    TransferId::from_bytes(*id.as_bytes()).map_err(companion_error)
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
pub(crate) fn digest(value: &str) -> CoreResult<[u8; 32]> {
    if !crate::features::valid_lower_hex_digest(value) {
        return Err(CoreError::Protocol(
            "Use the exact current companion review digest".into(),
        ));
    }
    let mut bytes = [0; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[i * 2..i * 2 + 2], 16).map_err(|_| unavailable())?;
    }
    Ok(bytes)
}
fn phase(value: SessionPhase) -> &'static str {
    match value {
        SessionPhase::Negotiating => "negotiating",
        SessionPhase::Ready => "ready",
        SessionPhase::Closing => "closing",
        SessionPhase::Closed => "closed",
    }
}
fn unavailable() -> CoreError {
    CoreError::ExecutionFailed("Companion state is unavailable".into())
}
fn companion_error(error: sage_companion::CompanionError) -> CoreError {
    match error {
        sage_companion::CompanionError::Cancelled => CoreError::Cancelled,
        sage_companion::CompanionError::Busy => CoreError::Busy(error.to_string()),
        _ => CoreError::ExecutionFailed(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::CoreConfig, model::UnconfiguredModelProvider};
    use tokio::net::{TcpListener, TcpStream};

    async fn paired(
        a: &Arc<SageCore>,
        b: &Arc<SageCore>,
    ) -> (PairedPeerStream<TcpStream>, PairedPeerStream<TcpStream>) {
        let invite = b.create_peer_pairing_invitation().await.unwrap();
        let payload = invite.qr_payload().to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            a.complete_peer_pairing_from_qr(
                stream,
                &payload,
                Duration::from_secs(5),
                |_| async { true },
                |_, _| async { true }
            ),
            b.accept_peer_pairing(&listener, Duration::from_secs(5), |_, _| async { true })
        );
        (a.unwrap(), b.unwrap())
    }
    async fn state(rx: &mut mpsc::Receiver<wire::frame::Payload>, wanted: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let Some(wire::frame::Payload::CoreEvent(event)) = rx.recv().await else {
                    panic!("native response queue closed")
                };
                if let Some(wire::core_event::Event::CompanionState(state)) = event.event {
                    let value: Value = serde_json::from_str(&state.json).unwrap();
                    if value["phase"] == wanted {
                        return value;
                    }
                }
            }
        })
        .await
        .expect("native companion state did not arrive")
    }
    async fn command(core: &Arc<SageCore>, owner: Uuid, value: Value) -> CoreResult<Value> {
        core.companion_sessions
            .command(
                core,
                owner,
                Uuid::new_v4(),
                &serde_json::to_vec(&value).unwrap(),
            )
            .await
    }

    #[cfg(target_os = "macos")]
    struct ShareProvider(Mutex<Option<crate::domain::Action>>);

    #[cfg(target_os = "macos")]
    #[async_trait::async_trait]
    impl crate::model::ModelProvider for ShareProvider {
        fn descriptor(&self) -> crate::model::ProviderDescriptor {
            crate::model::ModelProvider::descriptor(&UnconfiguredModelProvider)
        }
        async fn create_plan(
            &self,
            _: crate::model::PlanningContext,
        ) -> CoreResult<crate::domain::ActionGraph> {
            unreachable!()
        }
        async fn replan(
            &self,
            _: crate::model::ReplanContext,
        ) -> CoreResult<crate::domain::ActionGraph> {
            unreachable!()
        }
        async fn next_turn(
            &self,
            context: crate::model::TurnContext,
        ) -> CoreResult<crate::model::ModelTurn> {
            use crate::domain::{
                ActionGraph, ActionNode, ActionProposal, ExpectedOutcome, Provenance,
            };
            use crate::model::ModelTurn;
            if !context.results.is_empty() {
                return Ok(ModelTurn::Answer("The companion transfer finished.".into()));
            }
            let action = self
                .0
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| CoreError::Model("No share fixture remains".into()))?;
            Ok(ModelTurn::Actions(ActionGraph {
                goal: "Share one selected item".into(),
                nodes: vec![ActionNode {
                    proposal: ActionProposal {
                        id: Uuid::new_v4(),
                        task_id: context.planning.task_id,
                        action,
                        expected_outcome: ExpectedOutcome::UserAnswered,
                        target_resource: "untrusted fixture hint".into(),
                        provenance: Provenance::model(Vec::new()),
                        metadata: Default::default(),
                    },
                    depends_on: Default::default(),
                }],
            }))
        }
    }

    #[cfg(target_os = "macos")]
    async fn settle_task(core: &Arc<SageCore>, task_id: Uuid) -> crate::domain::Task {
        tokio::time::timeout(Duration::from_secs(45), async {
            loop {
                let task = core.get_task(task_id).await.unwrap();
                if !task.status.is_active() {
                    return task;
                }
                assert!(
                    task.completed_count() == 0
                        || !matches!(
                            task.status,
                            crate::domain::TaskStatus::WaitingForApproval
                                | crate::domain::TaskStatus::WaitingForUser
                        ),
                    "The single-item request produced another review or question after delivery"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn conversational_sharing_binds_the_default_exact_bytes_and_authenticated_receipt() {
        let provider = Arc::new(ShareProvider(Mutex::new(None)));
        exercise_conversation_sharing(
            provider.clone(),
            Some(&provider),
            &[
                "no_default",
                "no_scope",
                "link",
                "file",
                "changed_file",
                "changed_default",
                "decline",
                "stop",
            ],
        )
        .await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn current_item_sharing_binds_the_initial_document_and_requires_scope() {
        let provider = Arc::new(ShareProvider(Mutex::new(None)));
        exercise_conversation_sharing(
            provider.clone(),
            Some(&provider),
            &[
                "current_link",
                "current_file",
                "current_no_scope",
                "current_changed",
                "current_unrequested",
            ],
        )
        .await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[ignore = "requires the selected 2B model serving on local Ollama"]
    async fn local_2b_can_deliver_a_reviewed_companion_link() {
        exercise_conversation_sharing(local_companion_provider(), None, &["link"]).await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[ignore = "requires the selected 2B model serving on local Ollama"]
    async fn local_2b_can_share_the_current_item() {
        exercise_conversation_sharing(local_companion_provider(), None, &["current_link"]).await;
    }

    #[cfg(target_os = "macos")]
    fn local_companion_provider() -> Arc<dyn crate::model::ModelProvider> {
        let model = std::env::var("SAGE_COMPANION_TEST_MODEL").unwrap();
        assert_eq!(model, "qwen3.5:2b-q4_K_M");
        let provider = crate::openai_provider::OpenAIResponsesProvider::configured(
            crate::secrets::SecretBytes::new(Vec::new()),
            model,
            "http://127.0.0.1:11434/api/chat",
        )
        .unwrap();
        Arc::new(provider)
    }

    #[cfg(target_os = "macos")]
    async fn exercise_conversation_sharing(
        provider: Arc<dyn crate::model::ModelProvider>,
        scripted: Option<&ShareProvider>,
        scenarios: &[&str],
    ) {
        use crate::companion_devices::{
            CompanionContent, CompanionRecipient, DeviceKind, DeviceProfileInput, ShareMethod,
            ShareReferenceKind, ShareRoute,
        };
        use crate::contracts::{Effect, ResourceScope, Verdict};
        use crate::{
            domain::{Action, TaskStatus},
            engine::ApprovalResolution,
            events::CoreEventKind,
        };

        let data_a = tempfile::tempdir().unwrap();
        let data_b = tempfile::tempdir().unwrap();
        let selected = tempfile::tempdir().unwrap();
        let fixture = selected.path().join("Share fixture.txt");
        let original = b"Harmless Sage paired task fixture.".repeat(3500);
        std::fs::write(&fixture, &original).unwrap();
        let a = SageCore::new(CoreConfig::for_test(data_a.path()), provider).unwrap();
        let b = SageCore::new(
            CoreConfig::for_test(data_b.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let reference = Arc::new(Mutex::new(serde_json::Value::Null));
        let observations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let native_worker = if scenarios
            .iter()
            .any(|scenario| scenario.starts_with("current_"))
        {
            let session = Uuid::new_v4().to_string();
            let (requests, mut receiver) = mpsc::channel(4);
            a.adapters
                .register(
                    "native",
                    &session,
                    wire::ClientKind::Macos as i32,
                    crate::execution::bridge::AdapterEndpoint {
                        requests,
                        cancellations: None,
                        terminate: tokio::sync::watch::channel(false).0,
                    },
                    &[crate::share_reference::FEATURE.into()],
                )
                .await
                .unwrap();
            let adapter = a.adapters.clone();
            let reference = reference.clone();
            let observations = observations.clone();
            Some(tokio::spawn(async move {
                while let Some(request) = receiver.recv().await {
                    let payload: serde_json::Value = serde_json::from_str(&request.json).unwrap();
                    assert_eq!(request.operation, crate::share_reference::OPERATION);
                    assert!(request.grant.is_none() && request.application_target.is_none());
                    assert!(matches!(
                        payload["source"].as_str(),
                        Some("foreground" | "file" | "https_link")
                    ));
                    assert_eq!(payload.as_object().unwrap().len(), 1);
                    observations.fetch_add(1, Ordering::SeqCst);
                    let json = reference.lock().unwrap().to_string();
                    adapter
                        .complete(
                            &session,
                            wire::AdapterResult {
                                request_id: request.request_id,
                                success: true,
                                json,
                                ..Default::default()
                            },
                        )
                        .await
                        .unwrap();
                }
            }))
        } else {
            None
        };
        let (ap, bp) = paired(&a, &b).await;
        let peer = hex(ap.outcome.trusted_peer.peer_id().as_bytes());
        let owner_a = Uuid::new_v4();
        let owner_b = Uuid::new_v4();
        let (at, mut ae) = mpsc::channel(64);
        let (bt, mut be) = mpsc::channel(64);
        let aid = a
            .companion_sessions
            .attach(&a, owner_a, ap, at, Arc::new(AtomicBool::new(true)))
            .await
            .unwrap();
        let bid = b
            .companion_sessions
            .attach(&b, owner_b, bp, bt, Arc::new(AtomicBool::new(true)))
            .await
            .unwrap();
        state(&mut ae, "ready").await;
        state(&mut be, "ready").await;

        let mut profile = DeviceProfileInput {
            id: None,
            name: "Pocket recipient fixture".into(),
            device_kind: DeviceKind::Iphone,
            route: ShareRoute::Companion {
                peer_id: peer.clone(),
            },
            default_for_sharing: !scenarios.contains(&"no_default"),
        };
        let save = |revision, profile| wire::DeviceDirectoryCommand {
            operation: Some(wire::device_directory_command::Operation::Save(
                wire::SaveDeviceProfile {
                    expected_revision: revision,
                    profile_json: serde_json::to_vec(&profile).unwrap(),
                },
            )),
        };
        let mut directory = a
            .device_directory_command(save(0, profile.clone()))
            .await
            .unwrap();
        profile.id = Some(directory.devices[0].id);
        let link = "https://example.com/reviewed-companion-task";
        let recipient = CompanionRecipient::Default {
            device_kind: DeviceKind::Iphone,
        };
        let scopes = vec![ResourceScope {
            root: selected.path().canonicalize().unwrap(),
            effects: [Effect::Read].into(),
        }];

        for &scenario in scenarios {
            let using_current = scenario.starts_with("current_");
            let is_file = matches!(
                scenario,
                "no_scope" | "file" | "changed_file" | "current_file" | "current_no_scope"
            );
            let observations_before = observations.load(Ordering::SeqCst);
            if scenario == "no_scope" || scenario == "decline" {
                profile.default_for_sharing = true;
                directory = a
                    .device_directory_command(save(directory.revision, profile.clone()))
                    .await
                    .unwrap();
            }
            let content = if is_file {
                CompanionContent::File {
                    path: fixture.clone(),
                }
            } else {
                CompanionContent::HttpsLink { url: link.into() }
            };
            let content = if using_current {
                *reference.lock().unwrap() = json!({"application_id":"com.example.share-fixture",
                    "process_id":23456,"content":content});
                CompanionContent::CurrentItem {
                    source: ShareReferenceKind::Foreground,
                }
            } else {
                content
            };
            let action = if matches!(scenario, "link" | "current_link") {
                Action::ShareWithDevice {
                    method: ShareMethod::SavedRoute,
                    recipient: Some(recipient.clone()),
                    content,
                }
            } else {
                Action::ShareWithCompanion {
                    recipient: recipient.clone(),
                    content,
                }
            };
            if let Some(scripted) = scripted {
                *scripted.0.lock().unwrap() = Some(action);
            }
            let mut events = a.events().subscribe();
            let task = a.submit_scoped(
                if scenario == "current_unrequested" { "Share the supplied link with my iPhone".into() }
                else if using_current { "Share this to my iPhone.".into() }
                else if scripted.is_some() { "Share the requested item with my iPhone".into() }
                else { format!("Share {link} with my iPhone using Sage Companion. Use my saved iPhone default.") },
                None, false, None,
                if matches!(scenario, "no_scope" | "current_no_scope") { Vec::new() } else { scopes.clone() },
            ).await.unwrap();
            if matches!(
                scenario,
                "no_default" | "no_scope" | "current_no_scope" | "current_unrequested"
            ) {
                let ended = settle_task(&a, task).await;
                assert_ne!(ended.status, TaskStatus::Succeeded);
                assert_eq!(ended.completed_count(), 0);
                assert!(
                    tokio::time::timeout(Duration::from_millis(40), be.recv())
                        .await
                        .is_err()
                );
                if scenario == "current_unrequested" {
                    assert_eq!(observations.load(Ordering::SeqCst), observations_before);
                }
                continue;
            }
            let approval_wait = if scripted.is_some() { 5 } else { 120 };
            let (approval_id, action_id, digest, explanation) =
                tokio::time::timeout(Duration::from_secs(approval_wait), async {
                    loop {
                        if let CoreEventKind::ApprovalRequested {
                            approval_id,
                            action_id,
                            digest,
                            explanation,
                            ..
                        } = events.recv().await.unwrap().kind
                        {
                            break (approval_id, action_id, digest, explanation);
                        }
                        let current = a.get_task(task).await.unwrap();
                        assert!(
                            current.status.is_active()
                                && current.status != TaskStatus::WaitingForUser,
                            "Share planning did not reach the expected review: {:?}, {:?}, {:?}",
                            current.status,
                            current.final_outcome,
                            current
                                .actions
                                .values()
                                .map(|action| (&action.proposal.action, &action.error))
                                .collect::<Vec<_>>()
                        );
                    }
                })
                .await
                .unwrap();
            let content_bytes = if is_file {
                original.as_slice()
            } else {
                link.as_bytes()
            };
            use sha2::{Digest, Sha256};
            let wanted_sha = format!("{:x}", Sha256::digest(content_bytes));
            assert!(explanation.contains(&peer) && explanation.contains(&wanted_sha));
            assert!(
                tokio::time::timeout(Duration::from_millis(40), be.recv())
                    .await
                    .is_err()
            );
            if scenario == "changed_file" {
                std::fs::write(&fixture, vec![b'x'; original.len()]).unwrap();
            }
            if scenario == "changed_default" {
                profile.default_for_sharing = false;
                directory = a
                    .device_directory_command(save(directory.revision, profile.clone()))
                    .await
                    .unwrap();
            }
            if scenario == "current_changed" {
                reference.lock().unwrap()["content"]["url"] =
                    json!("https://example.com/new-foreground-item");
            }
            a.resolve_approval(
                approval_id,
                task,
                action_id,
                &digest,
                ApprovalResolution::Approved {
                    native_authentication_satisfied: false,
                },
            )
            .await
            .unwrap();
            if matches!(
                scenario,
                "changed_file" | "changed_default" | "current_changed"
            ) {
                assert_ne!(settle_task(&a, task).await.status, TaskStatus::Succeeded);
                assert!(
                    tokio::time::timeout(Duration::from_millis(40), be.recv())
                        .await
                        .is_err()
                );
                continue;
            }
            let incoming = state(&mut be, "incoming_review").await;
            let offer = &incoming["offer"];
            assert_eq!(offer["sha256"], wanted_sha);
            assert_eq!(offer["bytes"], content_bytes.len());
            assert!(a.get_task(task).await.unwrap().status.is_active());
            if scenario == "stop" {
                a.control_task(task, TaskStatus::Cancelled).await.unwrap();
                assert_ne!(settle_task(&a, task).await.status, TaskStatus::Succeeded);
                let page = command(&b, owner_b, json!({"operation":"list_received"}))
                    .await
                    .unwrap();
                assert_eq!(page["total_items"], 2);
                break;
            }
            // A separate sharing-window command cannot cancel the chat-owned transfer.
            command(
                &a,
                owner_a,
                json!({"operation":"cancel","session_id":aid,"transfer_id":offer["id"]}),
            )
            .await
            .unwrap();
            assert_eq!(
                state(&mut ae, "command_failed").await["session_id"],
                json!(aid)
            );
            command(&b, owner_b, json!({"operation":"review_receive","session_id":bid,
                "transfer_id":offer["id"],"review_digest":offer["review_digest"],"approved":scenario!="decline"})).await.unwrap();
            if scenario == "decline" {
                state(&mut be, "rejected").await;
                assert_ne!(settle_task(&a, task).await.status, TaskStatus::Succeeded);
                continue;
            }
            assert_eq!(state(&mut be, "received_verified").await["offer"], *offer);
            if !is_file {
                let stored = command(
                    &b,
                    owner_b,
                    json!({"operation":"read_link",
                    "transfer_id":offer["id"],"sha256":offer["sha256"],"bytes":offer["bytes"]}),
                )
                .await
                .unwrap();
                assert_eq!(stored["link"], link);
            }
            let ended = settle_task(&a, task).await;
            let result = ended
                .tool_results
                .iter()
                .find(|result| {
                    matches!(
                        result.tool.as_str(),
                        "share_with_companion" | "share_with_device"
                    )
                })
                .unwrap();
            assert_eq!(result.verdict, Verdict::Confirmed);
            assert_eq!(result.output["transfer_id"], offer["id"]);
            assert_eq!(result.output["sha256"], wanted_sha);
            assert_eq!(result.output["receiver_reported_stored"], true);
            assert_eq!(ended.actions.len(), 1);
            assert_eq!(ended.completed_count(), 1);
            if using_current {
                // Initial observation, pre-review check, and both dispatch fences.
                assert!(observations.load(Ordering::SeqCst) >= observations_before + 4);
            }
            assert_eq!(
                ended.status,
                TaskStatus::Succeeded,
                "{:?}",
                ended.final_outcome
            );
        }
        if let Some(worker) = native_worker {
            worker.abort();
            let _ = worker.await;
        }
    }

    #[tokio::test]
    async fn stop_rejects_queued_inbox_opening_before_it_creates_storage() {
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let owner = Uuid::new_v4();
        let opening = core.companion_sessions.opening.lock().await;
        let worker = core.clone();
        let request = tokio::spawn(async move {
            command(&worker, owner, json!({"operation":"read_link","transfer_id":Uuid::new_v4(),"sha256":"00".repeat(32),"bytes":1})).await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while core.companion_sessions.active_work.load(Ordering::Acquire) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            command(&core, owner, json!({"operation":"list"}))
                .await
                .unwrap()["profile_settled"],
            false
        );
        core.signal_stop_all();
        drop(opening);
        assert!(matches!(request.await.unwrap(), Err(CoreError::Cancelled)));
        assert!(!data.path().join("companion-inbox").exists());
        assert_eq!(
            command(&core, owner, json!({"operation":"list"}))
                .await
                .unwrap()["profile_settled"],
            true
        );
    }

    #[test]
    fn stopped_recovery_retains_its_worker_and_lock_after_the_waiter_is_cancelled() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let data = tempfile::tempdir().unwrap();
            let core = SageCore::new(
                CoreConfig::for_test(data.path()),
                Arc::new(UnconfiguredModelProvider),
            )
            .unwrap();
            let local = core.local_peer_identity().await.unwrap().peer_id();
            let generation = core.companion_generation();
            // Occupy the blocking lane so recovery is registered but cannot
            // start. This makes Stop and cancellation ordering deterministic.
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = ready_tx.send(());
                let _ = release_rx.recv();
            });
            ready_rx.await.unwrap();
            let worker = core.clone();
            let request = tokio::spawn(async move {
                worker
                    .companion_sessions
                    .shared_inbox(&worker, generation, local)
                    .await
            });
            let control = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(control) = core
                        .companion_sessions
                        .opening_control
                        .lock()
                        .unwrap()
                        .as_ref()
                        .cloned()
                    {
                        break control;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            core.signal_stop_all();
            assert!(control.stop_requested());
            request.abort();
            assert!(matches!(request.await, Err(error) if error.is_cancelled()));
            assert!(core.companion_sessions.opening.try_lock().is_err());
            assert_eq!(
                command(&core, Uuid::new_v4(), json!({"operation":"list"}))
                    .await
                    .unwrap()["profile_settled"],
                false
            );
            release_tx.send(()).unwrap();
            blocker.await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while core.companion_sessions.active_work.load(Ordering::Acquire) != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(
                core.companion_sessions
                    .opening_control
                    .lock()
                    .unwrap()
                    .is_none()
            );
            assert!(core.companion_sessions.inbox.lock().unwrap().is_none());
            assert!(!data.path().join("companion-inbox").exists());
            assert_eq!(
                command(&core, Uuid::new_v4(), json!({"operation":"list"}))
                    .await
                    .unwrap()["profile_settled"],
                true
            );
        });
    }

    #[tokio::test]
    async fn native_owner_session_transfers_only_after_both_reviews_and_global_stop_closes_it() {
        let data_a = tempfile::tempdir().unwrap();
        let data_b = tempfile::tempdir().unwrap();
        let a = SageCore::new(
            CoreConfig::for_test(data_a.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let b = SageCore::new(
            CoreConfig::for_test(data_b.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let (ap, bp) = paired(&a, &b).await;
        let owner_a = Uuid::new_v4();
        let owner_b = Uuid::new_v4();
        let (at, mut ae) = mpsc::channel(64);
        let (bt, mut be) = mpsc::channel(64);
        let aid = a
            .companion_sessions
            .attach(&a, owner_a, ap, at, Arc::new(AtomicBool::new(true)))
            .await
            .unwrap();
        let bid = b
            .companion_sessions
            .attach(&b, owner_b, bp, bt, Arc::new(AtomicBool::new(true)))
            .await
            .unwrap();
        state(&mut ae, "ready").await;
        state(&mut be, "ready").await;
        assert_eq!(
            command(&a, Uuid::new_v4(), json!({"operation":"list"}))
                .await
                .unwrap()["sessions"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert!(matches!(
            command(
                &a,
                owner_b,
                json!({"operation":"prepare_link","session_id":aid,"link":"https://example.com"})
            )
            .await,
            Err(CoreError::PermissionRequired(_))
        ));
        assert_eq!(
            command(
                &a,
                owner_a,
                json!({"operation":"prepare_link","session_id":aid,"link":"https://example.com"})
            )
            .await
            .unwrap()["phase"],
            "queued"
        );
        let prepared = state(&mut ae, "prepared").await;
        let offer = &prepared["offer"];
        assert_eq!(
            std::fs::read_dir(data_b.path().join("companion-inbox"))
                .unwrap()
                .count(),
            1,
            "no content before sender review"
        );
        command(&a,owner_a,json!({"operation":"approve_send","session_id":aid,"transfer_id":offer["id"],"review_digest":offer["review_digest"]})).await.unwrap();
        let incoming = state(&mut be, "incoming_review").await;
        assert_eq!(incoming["offer"], *offer);
        assert_eq!(
            std::fs::read_dir(data_b.path().join("companion-inbox"))
                .unwrap()
                .count(),
            1,
            "no content before receiver review"
        );
        command(&b,owner_b,json!({"operation":"review_receive","session_id":bid,"transfer_id":offer["id"],"review_digest":offer["review_digest"],"approved":true})).await.unwrap();
        state(&mut be, "received_verified").await;
        let receipt = state(&mut ae, "receiver_reported_stored").await;
        assert_eq!(receipt["sha256"], offer["sha256"]);
        assert_eq!(receipt["bytes"], offer["bytes"]);
        let read_link = json!({"operation":"read_link","transfer_id":offer["id"],"sha256":offer["sha256"],"bytes":offer["bytes"]});
        let link = command(&b, owner_b, read_link.clone()).await.unwrap();
        assert_eq!(link["phase"], "link_ready");
        assert_eq!(link["link"], "https://example.com");
        let mut wrong = read_link.clone();
        wrong["sha256"] = json!("ab".repeat(32));
        assert!(matches!(
            command(&b, owner_b, wrong).await,
            Err(CoreError::VerificationFailed(_))
        ));
        let mut wrong = read_link;
        wrong["bytes"] = json!(0);
        assert!(matches!(
            command(&b, owner_b, wrong).await,
            Err(CoreError::VerificationFailed(_))
        ));
        let selected_root = tempfile::tempdir().unwrap();
        let selected = selected_root
            .path()
            .canonicalize()
            .unwrap()
            .join("selected-notes.txt");
        let source = b"Explicit native file-selection fixture.\n";
        std::fs::write(&selected, source).unwrap();
        command(
            &a,
            owner_a,
            json!({"operation":"prepare_file","session_id":aid,"path":selected}),
        )
        .await
        .unwrap();
        let file_prepared = state(&mut ae, "prepared").await;
        let file_offer = &file_prepared["offer"];
        command(&a,owner_a,json!({"operation":"approve_send","session_id":aid,"transfer_id":file_offer["id"],"review_digest":file_offer["review_digest"]})).await.unwrap();
        state(&mut be, "incoming_review").await;
        command(&b,owner_b,json!({"operation":"review_receive","session_id":bid,"transfer_id":file_offer["id"],"review_digest":file_offer["review_digest"],"approved":true})).await.unwrap();
        state(&mut be, "received_verified").await;
        let file_receipt = state(&mut ae, "receiver_reported_stored").await;
        use sha2::Digest;
        assert_eq!(file_receipt["sha256"], hex(&sha2::Sha256::digest(source)));
        assert_eq!(file_receipt["bytes"], source.len());
        let saved_inbox = command(&b, owner_b, json!({"operation":"list_received"}))
            .await
            .unwrap();
        assert_eq!(saved_inbox["phase"], "received_inbox");
        assert_eq!(saved_inbox["total_items"], 2);
        assert!(saved_inbox.to_string().len() <= 16 * 1024);
        let source_peer = hex(a.local_peer_identity().await.unwrap().peer_id().as_bytes());
        assert!(
            saved_inbox["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["offer"]["id"] == file_offer["id"]
                    && item["peer_id"] == source_peer)
        );
        let destination = selected_root
            .path()
            .canonicalize()
            .unwrap()
            .join("received-copy.txt");
        let export = json!({"operation":"export_file","transfer_id":file_offer["id"],"sha256":file_offer["sha256"],"bytes":file_offer["bytes"],"destination":destination});
        let saved = command(&b, owner_b, export.clone()).await.unwrap();
        assert_eq!(saved["phase"], "exported_verified");
        assert_eq!(std::fs::read(&destination).unwrap(), source);
        std::fs::write(&destination, b"keep existing copy").unwrap();
        assert!(command(&b, owner_b, export.clone()).await.is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"keep existing copy");
        let mut protected_export = export.clone();
        protected_export["destination"] = json!(
            data_b
                .path()
                .canonicalize()
                .unwrap()
                .join("unexpected-copy.txt")
        );
        assert!(matches!(
            command(&b, owner_b, protected_export).await,
            Err(CoreError::PolicyDenied(_))
        ));
        assert!(!data_b.path().join("unexpected-copy.txt").exists());
        let wrong_kind = json!({"operation":"read_link","transfer_id":file_offer["id"],"sha256":file_offer["sha256"],"bytes":file_offer["bytes"]});
        assert!(command(&b, owner_b, wrong_kind).await.is_err());
        let received = std::fs::read_dir(data_b.path().join("companion-inbox"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .map(|path| std::fs::read(path.join("content")).unwrap())
            .collect::<Vec<_>>();
        assert!(received.iter().any(|bytes| bytes == source));
        let protected = data_a.path().canonicalize().unwrap().join("sage.db");
        assert!(matches!(
            command(
                &a,
                owner_a,
                json!({"operation":"prepare_file","session_id":aid,"path":protected})
            )
            .await,
            Err(CoreError::PolicyDenied(_))
        ));
        assert!(a.snapshot(false).await.tasks.is_empty());
        assert!(b.snapshot(false).await.tasks.is_empty());
        a.signal_stop_all();
        let closed = state(&mut ae, "closed").await;
        assert_eq!(closed["cleanup_verified"], true);
        state(&mut be, "closed").await;
        b.companion_sessions.stop_all();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let settled = b
                    .companion_sessions
                    .inbox
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(SharedInbox::can_reopen);
                if settled {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let reopened_inbox = command(&b, owner_b, json!({"operation":"list_received"}))
            .await
            .unwrap();
        assert_eq!(reopened_inbox["revision"], saved_inbox["revision"]);
        assert_eq!(reopened_inbox["items"], saved_inbox["items"]);
        let remove = json!({"operation":"set_received_removed","transfer_id":file_offer["id"],"review_digest":file_offer["review_digest"],"expected_removed":false,"removed":true});
        let changed = command(&b, owner_b, remove.clone()).await.unwrap();
        assert_eq!(changed["phase"], "received_item_state");
        assert_eq!(changed["removed"], true);
        assert!(
            command(&b, owner_b, remove.clone()).await.is_err(),
            "stale views cannot repeat a state change"
        );
        let deleted = command(
            &b,
            owner_b,
            json!({"operation":"list_received","removed":true}),
        )
        .await
        .unwrap();
        assert_eq!(deleted["total_items"], 1);
        assert_eq!(deleted["items"][0]["offer"]["id"], file_offer["id"]);
        let mut restore = remove.clone();
        restore["expected_removed"] = json!(true);
        restore["removed"] = json!(false);
        assert_eq!(
            command(&b, owner_b, restore).await.unwrap()["removed"],
            false
        );
        assert_eq!(
            command(&b, owner_b, json!({"operation":"list_received"}))
                .await
                .unwrap()["total_items"],
            2
        );
        command(&b, owner_b, remove).await.unwrap();
        let purge = json!({"operation":"purge_received","transfer_id":file_offer["id"],"review_digest":file_offer["review_digest"]});
        let mut wrong = purge.clone();
        wrong["review_digest"] = json!("00".repeat(32));
        assert!(command(&b, owner_b, wrong).await.is_err());
        assert_eq!(
            command(&b, owner_b, purge).await.unwrap()["phase"],
            "received_item_deleted"
        );
        assert_eq!(
            command(
                &b,
                owner_b,
                json!({"operation":"list_received","removed":true})
            )
            .await
            .unwrap()["total_items"],
            0
        );
        assert_eq!(std::fs::read(&destination).unwrap(), b"keep existing copy");
    }

    #[tokio::test]
    async fn owner_loss_and_revocation_close_live_sessions_and_cannot_be_replaced_by_a_name() {
        let data_a = tempfile::tempdir().unwrap();
        let data_b = tempfile::tempdir().unwrap();
        let a = SageCore::new(
            CoreConfig::for_test(data_a.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let b = SageCore::new(
            CoreConfig::for_test(data_b.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let (ap, bp) = paired(&a, &b).await;
        let owner_a = Uuid::new_v4();
        let owner_b = Uuid::new_v4();
        let peer = ap.outcome.trusted_peer.peer_id();
        let (at, mut ae) = mpsc::channel(64);
        let (bt, mut be) = mpsc::channel(64);
        a.companion_sessions
            .attach(&a, owner_a, ap, at, Arc::new(AtomicBool::new(true)))
            .await
            .unwrap();
        b.companion_sessions
            .attach(&b, owner_b, bp, bt, Arc::new(AtomicBool::new(true)))
            .await
            .unwrap();
        state(&mut ae, "ready").await;
        state(&mut be, "ready").await;
        a.forget_paired_peer(peer).await.unwrap();
        assert!(a.paired_peer_identity(peer).await.unwrap().is_none());
        state(&mut ae, "closed").await;
        state(&mut be, "closed").await;
        let (ap, bp) = paired(&a, &b).await;
        let (at, mut ae) = mpsc::channel(64);
        let (bt, mut be) = mpsc::channel(64);
        a.companion_sessions
            .attach(&a, owner_a, ap, at, Arc::new(AtomicBool::new(true)))
            .await
            .unwrap();
        b.companion_sessions
            .attach(&b, owner_b, bp, bt, Arc::new(AtomicBool::new(true)))
            .await
            .unwrap();
        state(&mut ae, "ready").await;
        state(&mut be, "ready").await;
        a.companion_sessions.stop_owner(Uuid::new_v4());
        assert_eq!(
            command(&a, owner_a, json!({"operation":"list"}))
                .await
                .unwrap()["sessions"][0]["phase"],
            "ready"
        );
        a.companion_sessions.stop_owner(owner_a);
        state(&mut ae, "closed").await;
        state(&mut be, "closed").await;
    }

    #[tokio::test]
    async fn pairing_completed_after_native_owner_disconnect_is_not_admitted() {
        let data_a = tempfile::tempdir().unwrap();
        let data_b = tempfile::tempdir().unwrap();
        let a = SageCore::new(
            CoreConfig::for_test(data_a.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let b = SageCore::new(
            CoreConfig::for_test(data_b.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let (ap, _bp) = paired(&a, &b).await;
        let (sender, _) = mpsc::channel(8);
        assert!(matches!(
            a.companion_sessions
                .attach(
                    &a,
                    Uuid::new_v4(),
                    ap,
                    sender,
                    Arc::new(AtomicBool::new(false))
                )
                .await,
            Err(CoreError::Cancelled)
        ));
        assert!(a.companion_sessions.entries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn closing_one_peer_preserves_another_connection_using_the_same_inbox() {
        let dirs = [
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        ];
        let a = SageCore::new(
            CoreConfig::for_test(dirs[0].path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let b = SageCore::new(
            CoreConfig::for_test(dirs[1].path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let c = SageCore::new(
            CoreConfig::for_test(dirs[2].path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let owner_a = Uuid::new_v4();
        let owner_b = Uuid::new_v4();
        let owner_c = Uuid::new_v4();
        let (ap, bp) = paired(&a, &b).await;
        let (at, mut ae) = mpsc::channel(64);
        let (bt, mut be) = mpsc::channel(64);
        a.companion_sessions
            .attach(&a, owner_a, ap, at, Arc::new(AtomicBool::new(true)))
            .await
            .unwrap();
        b.companion_sessions
            .attach(&b, owner_b, bp, bt, Arc::new(AtomicBool::new(true)))
            .await
            .unwrap();
        state(&mut ae, "ready").await;
        state(&mut be, "ready").await;
        let (cp, bp) = paired(&c, &b).await;
        let (ct, mut ce) = mpsc::channel(64);
        let (bt, mut bce) = mpsc::channel(64);
        let cid = c
            .companion_sessions
            .attach(&c, owner_c, cp, ct, Arc::new(AtomicBool::new(true)))
            .await
            .unwrap();
        let bid = b
            .companion_sessions
            .attach(&b, owner_b, bp, bt, Arc::new(AtomicBool::new(true)))
            .await
            .unwrap();
        state(&mut ce, "ready").await;
        state(&mut bce, "ready").await;
        a.companion_sessions.stop_owner(owner_a);
        state(&mut ae, "closed").await;
        state(&mut be, "closed").await;
        assert!(
            !b.companion_sessions
                .inbox
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .stop_handle()
                .stop_requested()
        );
        command(&c,owner_c,json!({"operation":"prepare_link","session_id":cid,"link":"https://example.com/second-peer"})).await.unwrap();
        let prepared = state(&mut ce, "prepared").await;
        let offer = &prepared["offer"];
        command(&c,owner_c,json!({"operation":"approve_send","session_id":cid,"transfer_id":offer["id"],"review_digest":offer["review_digest"]})).await.unwrap();
        state(&mut bce, "incoming_review").await;
        command(&b,owner_b,json!({"operation":"review_receive","session_id":bid,"transfer_id":offer["id"],"review_digest":offer["review_digest"],"approved":true})).await.unwrap();
        state(&mut bce, "received_verified").await;
        state(&mut ce, "receiver_reported_stored").await;
        b.signal_stop_all();
        state(&mut bce, "closed").await;
        state(&mut ce, "closed").await;
    }
}
