//! Bounded command lanes keep the authenticated reader available while ordinary
//! commands await models or services. Control does not queue behind that work.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sage_protocol::sage::ipc::v2 as wire;
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

use crate::{CoreError, CoreResult, SageCore};

pub(crate) struct CommandDispatcher {
    core: Arc<SageCore>,
    regular: mpsc::Sender<wire::UiCommand>,
    control: mpsc::Sender<wire::UiCommand>,
    observation: mpsc::Sender<wire::UiCommand>,
    preparation: watch::Sender<Option<wire::UiCommand>>,
    connected: Arc<AtomicBool>,
    peer_session: Arc<PeerIpcSession>,
    intent_revisions: std::sync::Mutex<std::collections::HashMap<uuid::Uuid, u64>>,
    streamed_prefixes: Arc<std::sync::Mutex<std::collections::HashSet<uuid::Uuid>>>,
}

struct PeerOperation {
    id: Uuid,
    invitation_id: Option<Uuid>,
    cancellation_generation: u64,
}

/// Pairing prompts and their one-shot answers belong to one authenticated UI
/// connection. They never use the process-wide Core event broadcast.
pub(super) struct PeerIpcSession {
    owner_id: Uuid,
    companion_enabled: AtomicBool,
    responses: mpsc::Sender<wire::frame::Payload>,
    connected: Arc<AtomicBool>,
    confirmations: std::sync::Mutex<std::collections::HashMap<Uuid, oneshot::Sender<bool>>>,
    operation: std::sync::Mutex<Option<PeerOperation>>,
    cancellation: watch::Sender<u64>,
}

impl PeerIpcSession {
    fn new(responses: mpsc::Sender<wire::frame::Payload>, connected: Arc<AtomicBool>) -> Self {
        let (cancellation, _) = watch::channel(0_u64);
        Self {
            owner_id: Uuid::new_v4(),
            companion_enabled: AtomicBool::new(false),
            responses,
            connected,
            confirmations: std::sync::Mutex::new(std::collections::HashMap::new()),
            operation: std::sync::Mutex::new(None),
            cancellation,
        }
    }

    pub(super) fn owner_id(&self) -> Uuid {self.owner_id}
    pub(super) fn companion_owner(&self) -> crate::companion_sessions::NativeCompanionOwner {
        crate::companion_sessions::NativeCompanionOwner {
            id: self.owner_id,
            responses: self.responses.clone(),
            connected: self.connected.clone(),
        }
    }
    pub(super) async fn retain_companion(&self, core:&Arc<SageCore>, paired:sage_peer::PairedPeerStream<tokio::net::TcpStream>) -> CoreResult<()> {
        if !self.companion_enabled.load(Ordering::Acquire) {return Ok(());}
        core.companion_sessions.attach(core,self.owner_id,paired,self.responses.clone(),self.connected.clone()).await?;
        Ok(())
    }

    pub(super) fn begin_operation(
        &self,
        id: Uuid,
        invitation_id: Option<Uuid>,
    ) -> CoreResult<watch::Receiver<u64>> {
        let mut operation = self.operation.lock().expect("peer operation lock poisoned");
        if operation.is_some() {
            return Err(CoreError::Busy(
                "This Sage session already has a peer-pairing operation".into(),
            ));
        }
        let cancellation_generation = *self.cancellation.borrow();
        *operation = Some(PeerOperation {
            id,
            invitation_id,
            cancellation_generation,
        });
        Ok(self.cancellation.subscribe())
    }

    fn operation_is_live(&self, id: Uuid, generation: u64) -> bool {
        self.operation
            .lock()
            .expect("peer operation lock poisoned")
            .as_ref()
            .is_some_and(|active| active.id == id && active.cancellation_generation == generation)
    }

    pub(super) fn finish_operation(&self, id: Uuid) {
        let mut operation = self.operation.lock().expect("peer operation lock poisoned");
        if operation.as_ref().is_some_and(|active| active.id == id) {
            operation.take();
        }
    }

    pub(super) fn cancel_operation(&self, id: Uuid) -> CoreResult<Option<Uuid>> {
        let operation = self.operation.lock().expect("peer operation lock poisoned");
        let Some(active) = operation.as_ref().filter(|active| active.id == id) else {
            return Err(CoreError::InvalidAction(
                "That peer-pairing operation is no longer active".into(),
            ));
        };
        let invitation_id = active.invitation_id;
        self.cancellation.send_modify(|generation| {
            *generation = generation.wrapping_add(1);
        });
        Ok(invitation_id)
    }

    pub(super) fn resolve_confirmation(&self, id: Uuid, approved: bool) -> bool {
        self.confirmations
            .lock()
            .expect("peer confirmation lock poisoned")
            .remove(&id)
            .is_some_and(|sender| sender.send(approved).is_ok())
    }

    fn cancel_all(&self) {
        self.connected.store(false, Ordering::Release);
        self.cancellation.send_modify(|generation| {
            *generation = generation.wrapping_add(1);
        });
        let confirmations = std::mem::take(
            &mut *self
                .confirmations
                .lock()
                .expect("peer confirmation lock poisoned"),
        );
        for (_, sender) in confirmations {
            let _ = sender.send(false);
        }
    }

    pub(super) async fn request_confirmation(
        &self,
        operation_id: Uuid,
        peer_id: [u8; 32],
        phase: &'static str,
        authentication_code: String,
        mut cancellation: watch::Receiver<u64>,
    ) -> bool {
        let generation = *cancellation.borrow();
        if !self.connected.load(Ordering::Acquire)
            || !self.operation_is_live(operation_id, generation)
        {
            return false;
        }
        let challenge_id = Uuid::new_v4();
        let (sender, receiver) = oneshot::channel();
        {
            let mut pending = self
                .confirmations
                .lock()
                .expect("peer confirmation lock poisoned");
            if pending.len() >= 4 {
                return false;
            }
            pending.insert(challenge_id, sender);
        }
        let event = wire::CoreEvent {
            event_id: Uuid::new_v4().to_string(),
            occurred_at_unix_ms: chrono::Utc::now().timestamp_millis(),
            event: Some(wire::core_event::Event::PeerPairingState(
                wire::PeerPairingState {
                    operation_id: operation_id.to_string(),
                    phase: phase.into(),
                    invitation_id: String::new(),
                    qr_payload: String::new(),
                    peer_id: peer_id.to_vec(),
                    authentication_code,
                    expires_at_unix_ms: chrono::Utc::now()
                        .timestamp_millis()
                        .saturating_add(60_000),
                    detail: String::new(),
                    challenge_id: challenge_id.to_string(),
                    request_id: String::new(),
                },
            )),
        };
        if self
            .responses
            .send(wire::frame::Payload::CoreEvent(event))
            .await
            .is_err()
        {
            self.confirmations
                .lock()
                .expect("peer confirmation lock poisoned")
                .remove(&challenge_id);
            return false;
        }
        if !self.connected.load(Ordering::Acquire)
            || !self.operation_is_live(operation_id, generation)
        {
            self.confirmations
                .lock()
                .expect("peer confirmation lock poisoned")
                .remove(&challenge_id);
            return false;
        }
        let approved = tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(60), receiver) => {
                matches!(result, Ok(Ok(true)))
            }
            _ = cancellation.changed() => false,
        };
        self.confirmations
            .lock()
            .expect("peer confirmation lock poisoned")
            .remove(&challenge_id);
        approved
    }

    pub(super) async fn emit(&self, state: wire::PeerPairingState) -> CoreResult<()> {
        let event = wire::CoreEvent {
            event_id: Uuid::new_v4().to_string(),
            occurred_at_unix_ms: chrono::Utc::now().timestamp_millis(),
            event: Some(wire::core_event::Event::PeerPairingState(state)),
        };
        self.responses
            .send(wire::frame::Payload::CoreEvent(event))
            .await
            .map_err(|_| CoreError::Protocol("Sage UI disconnected during peer pairing".into()))
    }
}

impl CommandDispatcher {
    pub(super) fn enable_companions(&self) {self.peer_session.companion_enabled.store(true,Ordering::Release);}
    pub fn new(core: Arc<SageCore>, responses: mpsc::Sender<wire::frame::Payload>) -> Self {
        let (regular, regular_rx) = mpsc::channel(16);
        let (control, control_rx) = mpsc::channel(8);
        let (observation, observation_rx) = mpsc::channel(1);
        let (preparation, preparation_rx) = watch::channel(None);
        let connected = Arc::new(AtomicBool::new(true));
        let peer_session = Arc::new(PeerIpcSession::new(responses.clone(), connected.clone()));
        let streamed_prefixes = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        tokio::spawn(run_lane(
            core.clone(),
            connected.clone(),
            regular_rx,
            responses.clone(),
            streamed_prefixes.clone(),
            peer_session.clone(),
        ));
        tokio::spawn(run_lane(
            core.clone(),
            connected.clone(),
            control_rx,
            responses.clone(),
            streamed_prefixes.clone(),
            peer_session.clone(),
        ));
        tokio::spawn(run_lane(
            core.clone(),
            connected.clone(),
            observation_rx,
            responses.clone(),
            streamed_prefixes.clone(),
            peer_session.clone(),
        ));
        tokio::spawn(run_preparation(
            core.clone(),
            connected.clone(),
            preparation_rx,
            responses,
        ));
        Self {
            core,
            regular,
            control,
            observation,
            preparation,
            connected,
            peer_session,
            intent_revisions: Default::default(),
            streamed_prefixes,
        }
    }

    pub(super) fn resolve_peer_confirmation(&self, id: Uuid, approved: bool) -> bool {
        self.peer_session.resolve_confirmation(id, approved)
    }

    pub(super) fn cancel_peer_operation(&self, id: Uuid) -> CoreResult<Option<Uuid>> {
        self.peer_session.cancel_operation(id)
    }

    pub(super) fn stop_companion_listener(&self, id: Uuid) -> CoreResult<()> {
        self.core.companion_sessions.stop_listener(self.peer_session.owner_id, id)
    }

    pub fn enqueue(&self, command: wire::UiCommand) -> CoreResult<()> {
        let companion_control=if let Some(wire::ui_command::Command::CompanionCommand(request))=command.command.as_ref() {
            self.core.companion_sessions.signal_control(self.peer_session.owner_id,&request.json)?
        } else {false};
        let mut interrupted = false;
        let mut intent_control = false;
        // Typed corrections use the priority lane. Receipt lookup and Hold
        // happen there, never under the authenticated frame reader: a database
        // lock must not delay admission of a subsequent Stop. Voice reflexes
        // below still interrupt synchronously before the sentence is complete.
        let correction = matches!(command.command.as_ref(), Some(wire::ui_command::Command::SubmitTask(input)) if !input.supersedes_task_id.is_empty());
        let streamed_submit = matches!(
            command.command.as_ref(),
            Some(wire::ui_command::Command::SubmitTask(input))
                if input.streamed_prefix || input.finalize_stream
        );
        if let Some(wire::ui_command::Command::UpdateIntent(input)) = command.command.as_ref() {
            let stream = uuid::Uuid::parse_str(&input.stream_id)
                .map_err(|_| CoreError::Protocol("Invalid intent stream".into()))?;
            if input.revision == 0
                || input.text.len() > crate::intent::MAX_INTENT_BYTES
                || input.folder_roots.len() > 32
                || input.folder_roots.iter().any(|p| p.len() > 4096)
            {
                return Err(CoreError::Protocol(
                    "Intent input exceeds its bounds".into(),
                ));
            }
            let mut revisions = self
                .intent_revisions
                .lock()
                .expect("intent revisions poisoned");
            if revisions
                .get(&stream)
                .is_some_and(|revision| input.revision <= *revision)
            {
                return Err(CoreError::Protocol("Stale intent revision".into()));
            }
            if !revisions.contains_key(&stream) && revisions.len() >= 16 {
                return Err(CoreError::Busy(
                    "This connection has reached its intent stream limit".into(),
                ));
            }
            revisions.insert(stream, input.revision);
            if !self.core.stream_prefix_is_current(stream, &input.text) {
                self.core.hold_stream_for_revision(stream);
            }
            if input.allow_interrupt
                && let Some(reflex) = crate::intent::reflex(&input.text)
            {
                let status = if reflex == crate::intent::Reflex::Stop {
                    crate::domain::TaskStatus::Cancelled
                } else {
                    crate::domain::TaskStatus::Paused
                };
                intent_control = true;
                interrupted = match reflex {
                    crate::intent::Reflex::Stop => self.core.signal_stream_control(stream, status),
                    crate::intent::Reflex::Hold => self.core.signal_stream_control(stream, status),
                    crate::intent::Reflex::Correct => self.core.hold_stream_for_revision(stream),
                };
                if !interrupted && !input.active_task_id.is_empty() {
                    let task = uuid::Uuid::parse_str(&input.active_task_id)
                        .map_err(|_| CoreError::Protocol("Invalid active task".into()))?;
                    interrupted = match reflex {
                        crate::intent::Reflex::Stop => self.core.signal_stop(task),
                        _ => self.core.signal_hold(task),
                    };
                }
            }
            if !intent_control {
                if self.preparation.is_closed() {
                    return Err(CoreError::Busy("Intent preparation disconnected".into()));
                }
                // Only the latest draft matters. Slow identity work and stale
                // queued drafts cannot delay a new transcript or typed edit.
                self.preparation.send_replace(Some(command));
                return Ok(());
            }
            // A reflex also retires speculative work, but its durable control
            // command must never be dropped by a subsequent draft revision.
            self.preparation.send_replace(None);
        }
        // Only the authenticated native-UI session can reach this dispatcher.
        // Signal Stop at admission, even when a control command is awaiting
        // storage or its response queue is full. Saving Stop still uses the lane.
        let stop_signalled = match command.command.as_ref() {
            Some(wire::ui_command::Command::WorldModelCommand(request))
                if is_global_stop(request) =>
            {
                self.core.signal_stop_all();
                true
            }
            Some(wire::ui_command::Command::ControlTask(control))
                if control.operation == wire::control_task::Operation::Cancel as i32 =>
            {
                uuid::Uuid::parse_str(&control.task_id).is_ok_and(|id| self.core.signal_stop(id))
            }
            Some(wire::ui_command::Command::ControlTask(control))
                if control.operation == wire::control_task::Operation::Pause as i32 =>
            {
                uuid::Uuid::parse_str(&control.task_id).is_ok_and(|id| self.core.signal_hold(id))
            }
            _ => false,
        };
        let sender = if companion_control || intent_control
            || correction
            || streamed_submit
            || matches!(command.command.as_ref(), Some(wire::ui_command::Command::WorldModelCommand(command)) if command.operation == "cancel_setup_check" || is_global_stop(command))
            || matches!(
                command.command,
                Some(
                    wire::ui_command::Command::ControlTask(_)
                        | wire::ui_command::Command::ApprovalResponse(_)
                        | wire::ui_command::Command::UserAnswer(_)
                )
            ) {
            &self.control
        } else if is_observation_command(&command) {
            &self.observation
        } else {
            &self.regular
        };
        let streamed_prefix = match command.command.as_ref() {
            Some(wire::ui_command::Command::SubmitTask(input))
                if input.streamed_prefix || input.finalize_stream =>
            {
                Some(
                    uuid::Uuid::parse_str(&input.voice_stream_id)
                        .map_err(|_| CoreError::Protocol("Invalid voice stream identity".into()))?,
                )
            }
            _ => None,
        };
        if let Some(stream_id) = streamed_prefix {
            self.streamed_prefixes
                .lock()
                .expect("streamed prefixes poisoned")
                .insert(stream_id);
        }
        if sender.try_send(command).is_err() {
            if let Some(stream_id) = streamed_prefix {
                self.streamed_prefixes
                    .lock()
                    .expect("streamed prefixes poisoned")
                    .remove(&stream_id);
            }
            return Err(CoreError::Busy(
                if stop_signalled || interrupted {
                    "Interruption was signalled, but its save request could not be queued. Retry the control to confirm its saved state."
                } else {
                    "The command queue is full or disconnected. Retry after pending requests finish."
                }.into(),
            ));
        }
        Ok(())
    }
}

pub(crate) fn is_global_stop(request: &wire::WorldModelCommand) -> bool {
    request.operation == "stop_all_tasks"
        && request.id.is_empty()
        && request.json.is_empty()
        && request.upnp_renderer_observation_target.is_none()
}

fn is_observation_command(command: &wire::UiCommand) -> bool {
    matches!(
        command.command.as_ref(),
        Some(wire::ui_command::Command::WorldModelCommand(world_model))
            if matches!(world_model.operation.as_str(), "discover_upnp_media_renderers" | "observe_upnp_transport" | "observe_upnp_protocol_info" | "check_setup_accessibility" | "check_setup_browser")
    ) || matches!(
        command.command.as_ref(),
        Some(wire::ui_command::Command::ReadFileActivity(_)) |
        Some(wire::ui_command::Command::ReadStoredData(_)) |
        Some(wire::ui_command::Command::PeerCommand(wire::PeerCommand {
            command: Some(wire::peer_command::Command::Discover(_)),
        }))
    )
}

async fn run_preparation(
    core: Arc<SageCore>,
    connected: Arc<AtomicBool>,
    mut commands: watch::Receiver<Option<wire::UiCommand>>,
    responses: mpsc::Sender<wire::frame::Payload>,
) {
    let mut pending = None;
    loop {
        if pending.is_none() {
            if commands.changed().await.is_err() {
                return;
            }
            pending = commands.borrow_and_update().clone();
        }
        if !connected.load(Ordering::Acquire) {
            return;
        }
        let Some(command) = pending.take() else {
            continue;
        };
        let work = async {
            let Some(wire::ui_command::Command::UpdateIntent(input)) = command.command.clone()
            else {
                return;
            };
            let event = match super::server::handle_command(&core, command.clone()).await {
                Ok(Some(event)) => event,
                Ok(None) => return,
                Err(error) => super::server::error_event(command.request_id, error),
            };
            // Previews are best effort. Backpressure must not hold a worker or
            // delay a control response; the UI discards older stream revisions.
            let _ = responses.try_send(wire::frame::Payload::CoreEvent(event.clone()));
            if let Some(event) = super::server::prepare_preview(&core, &input, event).await {
                let _ = responses.try_send(wire::frame::Payload::CoreEvent(event));
            }
        };
        tokio::select! {
            biased;
            changed = commands.changed() => {
                if changed.is_err() { return; }
                pending = commands.borrow_and_update().clone();
            }
            _ = work => {}
        }
        // Replacing or closing the watch drops the request future. The adapter
        // bridge then sends cancellation and retires any late native reply.
    }
}

impl Drop for CommandDispatcher {
    fn drop(&mut self) {
        self.connected.store(false, Ordering::Release);
        self.core.companion_sessions.stop_owner(self.peer_session.owner_id);
        self.peer_session.cancel_all();
        let streams = self
            .streamed_prefixes
            .lock()
            .expect("streamed prefixes poisoned")
            .drain()
            .collect::<Vec<_>>();
        for stream_id in streams {
            self.core
                .signal_stream_control(stream_id, crate::domain::TaskStatus::Cancelled);
        }
    }
}

async fn run_lane(
    core: Arc<SageCore>,
    connected: Arc<AtomicBool>,
    mut commands: mpsc::Receiver<wire::UiCommand>,
    responses: mpsc::Sender<wire::frame::Payload>,
    streamed_prefixes: Arc<std::sync::Mutex<std::collections::HashSet<uuid::Uuid>>>,
    peer_session: Arc<PeerIpcSession>,
) {
    while let Some(command) = commands.recv().await {
        if !connected.load(Ordering::Acquire) {
            break;
        }
        let request_id = command.request_id.clone();
        let finalized_stream = match command.command.as_ref() {
            Some(wire::ui_command::Command::SubmitTask(input)) if input.finalize_stream => {
                uuid::Uuid::parse_str(&input.voice_stream_id).ok()
            }
            _ => None,
        };
        let completed_stream = command.command.as_ref().and_then(|command| match command {
            wire::ui_command::Command::UpdateIntent(input)
                if input.allow_interrupt
                    && matches!(
                        crate::intent::reflex(&input.text),
                        Some(crate::intent::Reflex::Stop | crate::intent::Reflex::Hold)
                    ) =>
            {
                uuid::Uuid::parse_str(&input.stream_id).ok()
            }
            _ => None,
        });
        // Once started, let the command finish its durable transition even if
        // the connection closes. Unstarted queued commands are discarded.
        let event =
            match super::server::handle_dispatch_command(&core, command, &peer_session).await {
                Ok(event) => event,
                Err(error) => Some(super::server::error_event(request_id, error)),
            };
        if let Some(stream_id) = finalized_stream
            && !matches!(
                event.as_ref().and_then(|event| event.event.as_ref()),
                Some(wire::core_event::Event::Error(_))
            )
        {
            streamed_prefixes
                .lock()
                .expect("streamed prefixes poisoned")
                .remove(&stream_id);
        }
        if let Some(stream_id) = completed_stream {
            streamed_prefixes
                .lock()
                .expect("streamed prefixes poisoned")
                .remove(&stream_id);
        }
        if let Some(event) = event
            && responses
                .send(wire::frame::Payload::CoreEvent(event))
                .await
                .is_err()
        {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ActionGraph, TaskStatus};
    use crate::model::{
        ModelProvider, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext,
        UnconfiguredModelProvider,
    };
    use tokio::sync::Notify;
    use tokio::time::{Duration, timeout};
    use uuid::Uuid;

    struct StalledModel {
        entered: Notify,
        dropped: Arc<Notify>,
    }
    struct Dropped(Arc<Notify>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    #[async_trait::async_trait]
    impl ModelProvider for StalledModel {
        fn descriptor(&self) -> ProviderDescriptor {
            UnconfiguredModelProvider.descriptor()
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, _: TurnContext) -> CoreResult<ModelTurn> {
            let _guard = Dropped(self.dropped.clone());
            self.entered.notify_one();
            std::future::pending().await
        }
    }
    fn stop(task_id: String) -> wire::UiCommand {
        wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::ControlTask(wire::ControlTask {
                task_id,
                operation: wire::control_task::Operation::Cancel as i32,
            })),
        }
    }

    #[test]
    fn lan_renderer_discovery_and_reads_use_the_bounded_observation_lane() {
        let lan_discovery = wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::WorldModelCommand(
                wire::WorldModelCommand {
                    operation: "discover_upnp_media_renderers".into(),
                    ..Default::default()
                },
            )),
        };
        assert!(is_observation_command(&lan_discovery));

        let renderer_state = wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::WorldModelCommand(
                wire::WorldModelCommand {
                    operation: "observe_upnp_transport".into(),
                    ..Default::default()
                },
            )),
        };
        assert!(is_observation_command(&renderer_state));

        let renderer_protocols = wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::WorldModelCommand(
                wire::WorldModelCommand {
                    operation: "observe_upnp_protocol_info".into(),
                    ..Default::default()
                },
            )),
        };
        assert!(is_observation_command(&renderer_protocols));

        for operation in ["check_setup_accessibility", "check_setup_browser"] {
            assert!(is_observation_command(&wire::UiCommand {
                request_id: Uuid::new_v4().to_string(),
                command: Some(wire::ui_command::Command::WorldModelCommand(
                    wire::WorldModelCommand {
                        operation: operation.into(),
                        ..Default::default()
                    }
                )),
            }));
        }

        let application_discovery = wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::WorldModelCommand(
                wire::WorldModelCommand {
                    operation: "discover_current_application".into(),
                    ..Default::default()
                },
            )),
        };
        assert!(!is_observation_command(&application_discovery));
        assert!(!is_observation_command(&stop(Uuid::new_v4().to_string())));

        let peer_discovery = wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::PeerCommand(wire::PeerCommand {
                command: Some(wire::peer_command::Command::Discover(
                    wire::PeerDiscoveryRequest {
                        interface_ipv4: String::new(),
                        scan_duration_ms: 1_000,
                    },
                )),
            })),
        };
        assert!(is_observation_command(&peer_discovery));
    }

    #[tokio::test]
    async fn setup_cancellation_bypasses_a_saturated_regular_lane() {
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new_with_secret_store(
            crate::config::CoreConfig::for_test(data.path()),
            Arc::new(crate::model::UnconfiguredModelProvider),
            Arc::new(crate::secrets::testing::MemorySecretStore::default()),
        )
        .unwrap();
        core.unlock_storage().await.unwrap();
        let (responses, mut receiver) = mpsc::channel(1);
        let dispatcher = CommandDispatcher::new(core.clone(), responses);
        let state = || wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::GetState(Default::default())),
        };
        dispatcher.enqueue(state()).unwrap();
        timeout(Duration::from_secs(1), async {
            while receiver.len() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        dispatcher.enqueue(state()).unwrap();
        timeout(Duration::from_secs(1), async {
            while dispatcher.regular.capacity() != 16 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        for _ in 0..16 {
            dispatcher.enqueue(state()).unwrap();
        }
        let key = crate::commands::SubmissionKey {
            id: Uuid::new_v4(),
            digest: "a".repeat(64),
        };
        dispatcher
            .enqueue(wire::UiCommand {
                request_id: Uuid::new_v4().to_string(),
                command: Some(wire::ui_command::Command::WorldModelCommand(
                    wire::WorldModelCommand {
                        operation: "cancel_setup_check".into(),
                        id: key.id.to_string(),
                        json: serde_json::json!({"submission_digest": key.digest}).to_string(),
                        ..Default::default()
                    },
                )),
            })
            .unwrap();
        timeout(Duration::from_secs(1), async {
            while let Some(wire::frame::Payload::CoreEvent(event)) = receiver.recv().await {
                if let Some(wire::core_event::Event::WorldModelState(state)) = event.event {
                    let reply: serde_json::Value = serde_json::from_str(&state.json).unwrap();
                    if reply["setup_check_cancelled"]["id"] == key.id.to_string() {
                        return;
                    }
                }
            }
            panic!("setup cancellation response was lost");
        })
        .await
        .expect("setup cancellation was held behind regular work");
        drop(dispatcher);
        drop(receiver);
    }

    #[tokio::test]
    async fn stop_signals_even_when_control_commands_and_responses_are_saturated() {
        let data = tempfile::tempdir().unwrap();
        let dropped = Arc::new(Notify::new());
        let provider = Arc::new(StalledModel {
            entered: Notify::new(),
            dropped: dropped.clone(),
        });
        let core = SageCore::new_with_secret_store(
            crate::config::CoreConfig::for_test(data.path()),
            provider.clone(),
            Arc::new(crate::secrets::testing::MemorySecretStore::default()),
        )
        .unwrap();
        let id = core
            .submit_task("Wait for the fixture provider")
            .await
            .unwrap();
        timeout(Duration::from_secs(5), provider.entered.notified())
            .await
            .unwrap();
        let (responses, receiver) = mpsc::channel(1);
        let dispatcher = CommandDispatcher::new(core.clone(), responses);
        // One error fills the response queue; the next blocks its consumer lane.
        dispatcher.enqueue(stop("invalid-task".into())).unwrap();
        timeout(Duration::from_secs(1), async {
            while receiver.len() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        dispatcher.enqueue(stop("invalid-task".into())).unwrap();
        timeout(Duration::from_secs(1), async {
            while dispatcher.control.capacity() != 8 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        for _ in 0..8 {
            dispatcher.enqueue(stop("invalid-task".into())).unwrap();
        }
        let error = dispatcher.enqueue(stop(id.to_string())).unwrap_err();
        assert!(matches!(error, CoreError::Busy(_)));
        assert!(error.to_string().contains("Interruption was signalled"));
        timeout(Duration::from_secs(1), dropped.notified())
            .await
            .unwrap();
        assert_eq!(
            core.snapshot(true)
                .await
                .tasks
                .iter()
                .find(|task| task.id == id)
                .unwrap()
                .status,
            TaskStatus::Cancelled
        );
        drop(dispatcher);
        drop(receiver);
    }

    #[tokio::test]
    async fn global_stop_is_signalled_even_when_its_durable_control_cannot_be_queued() {
        let data = tempfile::tempdir().unwrap();
        let provider = Arc::new(StalledModel {
            entered: Notify::new(),
            dropped: Arc::new(Notify::new()),
        });
        let core = SageCore::new(
            crate::config::CoreConfig::for_test(data.path()),
            provider.clone(),
        )
        .unwrap();
        let id = core
            .submit_task("Wait for a global Stop test")
            .await
            .unwrap();
        timeout(Duration::from_secs(5), provider.entered.notified())
            .await
            .unwrap();
        let (responses, receiver) = mpsc::channel(1);
        let dispatcher = CommandDispatcher::new(core.clone(), responses);
        dispatcher.enqueue(stop("invalid-task".into())).unwrap();
        timeout(Duration::from_secs(1), async {
            while receiver.len() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        dispatcher.enqueue(stop("invalid-task".into())).unwrap();
        timeout(Duration::from_secs(1), async {
            while dispatcher.control.capacity() != 8 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        for _ in 0..8 {
            dispatcher.enqueue(stop("invalid-task".into())).unwrap();
        }
        let command = wire::WorldModelCommand {
            operation: "stop_all_tasks".into(),
            ..Default::default()
        };
        assert!(is_global_stop(&command));
        let malformed = wire::WorldModelCommand {
            json: "{}".into(),
            ..command.clone()
        };
        assert!(!is_global_stop(&malformed));
        let error = dispatcher
            .enqueue(wire::UiCommand {
                request_id: Uuid::new_v4().to_string(),
                command: Some(wire::ui_command::Command::WorldModelCommand(command)),
            })
            .unwrap_err();
        assert!(error.to_string().contains("Interruption was signalled"));
        timeout(Duration::from_secs(2), provider.dropped.notified())
            .await
            .unwrap();
        assert!(matches!(
            core.submit_task("Cannot dispatch before Stop is saved")
                .await,
            Err(CoreError::Cancelled)
        ));
        core.stop_all_tasks().await.unwrap();
        assert_eq!(
            core.snapshot(true)
                .await
                .tasks
                .iter()
                .find(|task| task.id == id)
                .unwrap()
                .status,
            TaskStatus::Cancelled
        );
        drop(dispatcher);
        drop(receiver);
    }

    #[tokio::test]
    async fn voice_reflex_holds_at_admission_and_rejects_stale_transcripts() {
        let data = tempfile::tempdir().unwrap();
        let provider = Arc::new(StalledModel {
            entered: Notify::new(),
            dropped: Arc::new(Notify::new()),
        });
        let core = SageCore::new(
            crate::config::CoreConfig::for_test(data.path()),
            provider.clone(),
        )
        .unwrap();
        let id = core.submit_task("Fixture reasoning").await.unwrap();
        timeout(Duration::from_secs(3), provider.entered.notified())
            .await
            .unwrap();
        let (responses, mut receiver) = mpsc::channel(16);
        let dispatcher = CommandDispatcher::new(core.clone(), responses);
        let stream_id = Uuid::new_v4().to_string();
        let input = |revision, text: &str| wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::UpdateIntent(
                wire::UpdateIntent {
                    stream_id: stream_id.clone(),
                    revision,
                    text: text.into(),
                    active_task_id: id.to_string(),
                    allow_interrupt: true,
                    folder_roots: vec![],
                    voice_input: false,
                },
            )),
        };
        // Snapshot projects the admission signal even before its durable save.
        dispatcher.enqueue(input(2, "No, open Firefox")).unwrap();
        dispatcher
            .enqueue(input(3, "open Firefox and then"))
            .unwrap();
        assert_eq!(
            core.snapshot(true)
                .await
                .tasks
                .iter()
                .find(|t| t.id == id)
                .unwrap()
                .status,
            TaskStatus::Paused
        );
        assert!(dispatcher.enqueue(input(1, "Stop")).is_err());
        assert_ne!(
            core.snapshot(true)
                .await
                .tasks
                .iter()
                .find(|t| t.id == id)
                .unwrap()
                .status,
            TaskStatus::Cancelled
        );
        // A newer ordinary draft cannot replace the durable Hold response.
        timeout(Duration::from_secs(2), async {
            loop {
                if let Some(wire::frame::Payload::CoreEvent(event)) = receiver.recv().await
                    && let Some(wire::core_event::Event::IntentPreview(preview)) = event.event
                    && preview.revision == 2
                {
                    assert_eq!(preview.status, "paused");
                    break;
                }
            }
        })
        .await
        .unwrap();
        dispatcher.enqueue(input(4, "Stop")).unwrap();
        dispatcher.enqueue(input(5, "open Notes")).unwrap();
        assert_eq!(
            core.snapshot(true)
                .await
                .tasks
                .iter()
                .find(|t| t.id == id)
                .unwrap()
                .status,
            TaskStatus::Cancelled
        );
        timeout(Duration::from_secs(2), async {
            loop {
                if let Some(wire::frame::Payload::CoreEvent(event)) = receiver.recv().await
                    && let Some(wire::core_event::Event::IntentPreview(preview)) = event.event
                    && preview.revision == 4
                {
                    assert_eq!(preview.status, "stopping");
                    break;
                }
            }
        })
        .await
        .unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn changing_and_closing_drafts_cancel_native_preparation_without_launching() {
        use crate::preparation::tests::{core, native, reply, target};
        let (_data, core) = core();
        let (mut requests, mut cancelled) = native(&core, "preview-session").await;
        let (responses, mut receiver) = mpsc::channel(4);
        let dispatcher = CommandDispatcher::new(core.clone(), responses);
        let stream = Uuid::new_v4().to_string();
        let input = |revision, text: &str| wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::UpdateIntent(
                wire::UpdateIntent {
                    stream_id: stream.clone(),
                    revision,
                    text: text.into(),
                    ..Default::default()
                },
            )),
        };
        dispatcher
            .enqueue(input(1, "open Notes and then read"))
            .unwrap();
        let first = timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.operation, "application_identity");
        assert!(first.grant.is_none());
        // Recognition arrives before the slow native observation.
        let wire::frame::Payload::CoreEvent(event) = receiver.recv().await.unwrap() else {
            panic!("expected event")
        };
        let Some(wire::core_event::Event::IntentPreview(preview)) = event.event else {
            panic!("expected preview")
        };
        assert_eq!(preview.status, "preparing");
        assert_eq!(preview.steps, ["Open Notes"]);
        assert!(!preview.compiled_locally);

        dispatcher.enqueue(input(2, "open Firefox")).unwrap();
        assert_eq!(
            timeout(Duration::from_secs(2), cancelled.recv())
                .await
                .unwrap()
                .unwrap()
                .request_id,
            first.request_id
        );
        let second = timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.operation, "application_identity");
        assert!(second.grant.is_none());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&second.json).unwrap()["application"],
            "Firefox"
        );
        let mut firefox = target();
        firefox.identifier = "org.mozilla.firefox".into();
        firefox.bundle_path = "/Applications/Firefox.app".into();
        reply(&core, "preview-session", &second, firefox, 0).await;
        timeout(Duration::from_secs(2), async {
            loop {
                let wire::frame::Payload::CoreEvent(event) = receiver.recv().await.unwrap() else {
                    panic!("expected event")
                };
                let Some(wire::core_event::Event::IntentPreview(preview)) = event.event else {
                    panic!("expected preview")
                };
                assert_eq!(preview.revision, 2);
                if preview.status == "prepared" {
                    break;
                }
            }
        })
        .await
        .unwrap();
        // A late response from the cancelled request never populates the cache.
        reply(&core, "preview-session", &first, target(), 0).await;
        dispatcher.enqueue(input(3, "open Notes")).unwrap();
        let third = timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(third.operation, "application_identity");
        assert!(third.grant.is_none());
        dispatcher.enqueue(input(4, "")).unwrap();
        assert_eq!(
            timeout(Duration::from_secs(2), cancelled.recv())
                .await
                .unwrap()
                .unwrap()
                .request_id,
            third.request_id
        );
        dispatcher.enqueue(input(5, "open Notes")).unwrap();
        let fourth = timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        drop(dispatcher);
        assert_eq!(
            timeout(Duration::from_secs(2), cancelled.recv())
                .await
                .unwrap()
                .unwrap()
                .request_id,
            fourth.request_id
        );
        assert!(core.snapshot(true).await.tasks.is_empty());
    }

    #[tokio::test]
    async fn draft_bursts_keep_only_latest_revision() {
        let (_data, core) = crate::preparation::tests::core();
        let (responses, mut receiver) = mpsc::channel(1);
        let dispatcher = CommandDispatcher::new(core.clone(), responses);
        let stream = Uuid::new_v4().to_string();
        let input = |revision| wire::UiCommand {
            request_id: Uuid::new_v4().to_string(),
            command: Some(wire::ui_command::Command::UpdateIntent(
                wire::UpdateIntent {
                    stream_id: stream.clone(),
                    revision,
                    text: format!("read \"/tmp/draft-{revision}\""),
                    ..Default::default()
                },
            )),
        };
        for revision in 1..=512 {
            dispatcher.enqueue(input(revision)).unwrap();
        }
        let event = timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        let wire::frame::Payload::CoreEvent(event) = event else {
            panic!("expected event")
        };
        let Some(wire::core_event::Event::IntentPreview(preview)) = event.event else {
            panic!("expected preview")
        };
        assert_eq!(preview.revision, 512);
        assert!(core.snapshot(true).await.tasks.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn prepared_single_app_prefix_is_explicitly_marked_for_streaming() {
        use crate::preparation::tests::{core, native, reply, target};
        let (_data, core) = core();
        let (mut requests, _cancelled) = native(&core, "stream-preview-session").await;
        let (responses, mut receiver) = mpsc::channel(4);
        let dispatcher = CommandDispatcher::new(core.clone(), responses);
        let stream_id = Uuid::new_v4().to_string();
        for (revision, voice_input, expected_prefix) in [(1, false, ""), (2, true, "Open Notes")] {
            dispatcher
                .enqueue(wire::UiCommand {
                    request_id: Uuid::new_v4().to_string(),
                    command: Some(wire::ui_command::Command::UpdateIntent(
                        wire::UpdateIntent {
                            stream_id: stream_id.clone(),
                            revision,
                            text: "Open Notes and then".into(),
                            voice_input,
                            ..Default::default()
                        },
                    )),
                })
                .unwrap();
            if revision == 1 {
                let request = timeout(Duration::from_secs(2), requests.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(request.operation, "application_identity");
                assert!(request.grant.is_none());
                reply(&core, "stream-preview-session", &request, target(), 0).await;
            }
            let preview = timeout(Duration::from_secs(2), async {
                loop {
                    let wire::frame::Payload::CoreEvent(event) = receiver.recv().await.unwrap()
                    else {
                        panic!("expected preview")
                    };
                    if let Some(wire::core_event::Event::IntentPreview(preview)) = event.event
                        && preview.revision == revision
                        && preview.status == "prepared"
                    {
                        break preview;
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(preview.streamed_prefix, expected_prefix);
            assert_eq!(preview.steps, ["Open Notes"]);
        }
        assert!(core.snapshot(true).await.tasks.is_empty());
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn prepared_file_prefix_requires_a_selected_read_folder_and_never_reads_early() {
        use crate::preparation::tests::core;

        let (_data, core) = core();
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let file = root.join("notes.txt");
        std::fs::write(&file, "fixture content").unwrap();
        let (responses, mut receiver) = mpsc::channel(8);
        let dispatcher = CommandDispatcher::new(core.clone(), responses);
        let stream_id = Uuid::new_v4().to_string();
        dispatcher
            .enqueue(wire::UiCommand {
                request_id: Uuid::new_v4().to_string(),
                command: Some(wire::ui_command::Command::UpdateIntent(
                    wire::UpdateIntent {
                        stream_id: stream_id.clone(),
                        revision: 1,
                        text: format!("Read \"{}\" and then", file.display()),
                        folder_roots: vec![root.display().to_string()],
                        voice_input: true,
                        ..Default::default()
                    },
                )),
            })
            .unwrap();
        let prepared = timeout(Duration::from_secs(2), async {
            loop {
                let wire::frame::Payload::CoreEvent(event) = receiver.recv().await.unwrap() else {
                    panic!("expected prepared read preview")
                };
                if let Some(wire::core_event::Event::IntentPreview(preview)) = event.event
                    && preview.revision == 1
                    && preview.status == "prepared"
                {
                    break preview;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(prepared.steps, [format!("Read {}", file.display())]);
        assert_eq!(
            prepared.streamed_prefix,
            format!("Read \"{}\"", file.display())
        );
        assert!(prepared.detail.contains("selected read folder"));
        assert!(!prepared.detail.contains("fixture content"));
        assert!(core.snapshot(true).await.tasks.is_empty());

        dispatcher
            .enqueue(wire::UiCommand {
                request_id: Uuid::new_v4().to_string(),
                command: Some(wire::ui_command::Command::UpdateIntent(
                    wire::UpdateIntent {
                        stream_id,
                        revision: 2,
                        text: format!("Read \"{}\" and then", file.display()),
                        voice_input: true,
                        ..Default::default()
                    },
                )),
            })
            .unwrap();
        let denied = timeout(Duration::from_secs(2), async {
            loop {
                let wire::frame::Payload::CoreEvent(event) = receiver.recv().await.unwrap() else {
                    panic!("expected unscoped read preview")
                };
                if let Some(wire::core_event::Event::IntentPreview(preview)) = event.event
                    && preview.revision == 2
                    && preview.status == "unavailable"
                {
                    break preview;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(denied.status, "unavailable");
        assert!(denied.streamed_prefix.is_empty());
        assert!(denied.detail.contains("selected read folder"));
        assert!(core.snapshot(true).await.tasks.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn disconnect_stops_a_streamed_prefix_before_an_unapproved_launch() {
        use crate::events::CoreEventKind;
        use crate::preparation::tests::{core, lookup, native, target};
        let (_data, core) = core();
        let mut events = core.events().subscribe();
        let session = Uuid::new_v4().to_string();
        let (mut requests, _cancellations) = native(&core, &session).await;
        lookup(&core, &mut requests, &session, target())
            .await
            .unwrap();
        let (responses, mut receiver) = mpsc::channel(16);
        let dispatcher = CommandDispatcher::new(core.clone(), responses);
        let stream_id = Uuid::new_v4();
        let conversation_id = Uuid::new_v4();
        dispatcher
            .enqueue(wire::UiCommand {
                request_id: Uuid::new_v4().to_string(),
                command: Some(wire::ui_command::Command::SubmitTask(wire::SubmitTask {
                    text: "Open Notes".into(),
                    source: wire::InputSource::Voice as i32,
                    conversation_id: conversation_id.to_string(),
                    voice_stream_id: stream_id.to_string(),
                    streamed_prefix: true,
                    ..Default::default()
                })),
            })
            .unwrap();
        let task_id = timeout(Duration::from_secs(3), async {
            loop {
                if let Some(wire::frame::Payload::CoreEvent(event)) = receiver.recv().await
                    && let Some(wire::core_event::Event::TaskAccepted(receipt)) = event.event
                {
                    break Uuid::parse_str(&receipt.task_id).unwrap();
                }
            }
        })
        .await
        .unwrap();
        timeout(Duration::from_secs(3), async {
            loop {
                if matches!(
                    events.recv().await.unwrap().kind,
                    CoreEventKind::ApprovalRequested { .. }
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        drop(dispatcher);
        timeout(Duration::from_secs(3), async {
            loop {
                let task = core
                    .snapshot(true)
                    .await
                    .tasks
                    .into_iter()
                    .find(|task| task.id == task_id)
                    .unwrap();
                if task.status == TaskStatus::Cancelled {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn peer_pairing_confirmation_is_private_to_its_session_and_one_use() {
        let (first_sender, mut first_receiver) = mpsc::channel(4);
        let (second_sender, mut second_receiver) = mpsc::channel(4);
        let first = Arc::new(PeerIpcSession::new(
            first_sender,
            Arc::new(AtomicBool::new(true)),
        ));
        let second = PeerIpcSession::new(second_sender, Arc::new(AtomicBool::new(true)));
        let operation_id = Uuid::new_v4();
        let cancellation = first.begin_operation(operation_id, None).unwrap();
        let pending = {
            let first = Arc::clone(&first);
            tokio::spawn(async move {
                first
                    .request_confirmation(
                        operation_id,
                        [7; 32],
                        "confirm_code",
                        "amber birch coral delta ember frost".into(),
                        cancellation,
                    )
                    .await
            })
        };
        let wire::frame::Payload::CoreEvent(event) = first_receiver.recv().await.unwrap() else {
            panic!("expected a pairing prompt")
        };
        let Some(wire::core_event::Event::PeerPairingState(prompt)) = event.event else {
            panic!("expected a session-private pairing state")
        };
        assert_eq!(prompt.operation_id, operation_id.to_string());
        assert_eq!(prompt.peer_id, vec![7; 32]);
        assert_eq!(
            prompt.authentication_code,
            "amber birch coral delta ember frost"
        );
        assert!(second_receiver.try_recv().is_err());
        let challenge_id = Uuid::parse_str(&prompt.challenge_id).unwrap();
        assert!(!second.resolve_confirmation(challenge_id, true));
        assert!(!pending.is_finished());
        assert!(first.resolve_confirmation(challenge_id, true));
        assert!(pending.await.unwrap());
        assert!(!first.resolve_confirmation(challenge_id, true));
    }

    #[tokio::test]
    async fn peer_pairing_cancellation_fences_pending_confirmation() {
        let (responses, mut receiver) = mpsc::channel(4);
        let session = Arc::new(PeerIpcSession::new(
            responses,
            Arc::new(AtomicBool::new(true)),
        ));
        let operation_id = Uuid::new_v4();
        let cancellation = session.begin_operation(operation_id, None).unwrap();
        let pending = {
            let session = Arc::clone(&session);
            tokio::spawn(async move {
                session
                    .request_confirmation(
                        operation_id,
                        [8; 32],
                        "confirm_code",
                        "cedar dune frost grove harbor iris".into(),
                        cancellation,
                    )
                    .await
            })
        };
        let wire::frame::Payload::CoreEvent(event) = receiver.recv().await.unwrap() else {
            panic!("expected a pairing prompt")
        };
        let Some(wire::core_event::Event::PeerPairingState(prompt)) = event.event else {
            panic!("expected a pairing state")
        };
        assert_eq!(session.cancel_operation(operation_id).unwrap(), None);
        assert!(!pending.await.unwrap());
        assert!(
            !session.resolve_confirmation(Uuid::parse_str(&prompt.challenge_id).unwrap(), true)
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[ignore = "release-mode latency measurement"]
    async fn warm_application_preview_latency() {
        use crate::preparation::tests::{core, native, reply, target};
        let (_data, core) = core();
        let (mut requests, _cancelled) = native(&core, "latency-session").await;
        let lookup = core.clone();
        let preparing = tokio::spawn(async move { lookup.prepared_application("Notes").await });
        let request = requests.recv().await.unwrap();
        reply(&core, "latency-session", &request, target(), 0).await;
        preparing.await.unwrap().unwrap();
        let (responses, mut receiver) = mpsc::channel(4);
        let dispatcher = CommandDispatcher::new(core, responses);
        let stream = Uuid::new_v4().to_string();
        let mut samples = Vec::with_capacity(1000);
        for revision in 1..=1000 {
            let started = std::time::Instant::now();
            dispatcher
                .enqueue(wire::UiCommand {
                    request_id: Uuid::new_v4().to_string(),
                    command: Some(wire::ui_command::Command::UpdateIntent(
                        wire::UpdateIntent {
                            stream_id: stream.clone(),
                            revision,
                            text: "open Notes and then read".into(),
                            ..Default::default()
                        },
                    )),
                })
                .unwrap();
            loop {
                let wire::frame::Payload::CoreEvent(event) = receiver.recv().await.unwrap() else {
                    panic!("expected event")
                };
                let Some(wire::core_event::Event::IntentPreview(preview)) = event.event else {
                    panic!("expected preview")
                };
                assert_eq!(preview.revision, revision);
                if preview.status == "prepared" {
                    break;
                }
            }
            samples.push(started.elapsed().as_nanos());
        }
        assert!(
            requests.is_empty(),
            "warm preparation must not query the native worker again"
        );
        samples.sort_unstable();
        println!(
            "warm_application_preview samples={} p50_ns={} p95_ns={} p99_ns={}",
            samples.len(),
            samples[500],
            samples[950],
            samples[990]
        );
    }
}
