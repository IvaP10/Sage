use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use chrono::{Duration as ChronoDuration, Utc};
use serde_json::json;
use sha2::Digest;
use tokio::sync::{Mutex, Notify, RwLock, oneshot};
use tokio::time::{Duration, timeout};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::capability::CapabilityBroker;
use crate::compiler::{ActionCompiler, ExecutorAvailability};
use crate::config::CoreConfig;
use crate::domain::{
    Action, ActionGraph, ActionNode, ActionProposal, ActionStatus, ExpectedOutcome, Provenance,
    Task, TaskStatus,
};
use crate::error::{CoreError, CoreResult};
use crate::events::{CoreEvent, CoreEventKind, EventHub, StateSnapshot};
use crate::execution::bridge::{AdapterBridge, BrowserExecutor, PlatformObserver};
use crate::execution::{ExecutionBroker, ExecutionReceipt, NativeExecutor};
#[cfg(not(test))]
use crate::file_secret_store::FileSecretStore;
use crate::knowledge::{KnowledgeSnapshot, Message};
use crate::model::{ModelProvider, ModelTurn, ToolDescriptor, TurnContext};
use crate::observation::Observer;
use crate::policy::{PolicyContext, PolicyDecision, PolicyEngine, RiskLevel};
use crate::redaction::redact_for_persistence;
use crate::resources::ResourceResolver;
#[cfg(test)]
use crate::secrets::SecretBytes;
use crate::secrets::SecretStore;
use crate::storage::LocalStore;
use crate::verification::Verifier;

const APPROVAL_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const QUESTION_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const STORAGE_UNLOCK_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
const PEER_PAIRING_INVITATION_LIFETIME: Duration = Duration::from_secs(120);
const MAX_PENDING_PEER_PAIRINGS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalResolution {
    Approved {
        native_authentication_satisfied: bool,
    },
    Denied,
}

struct PendingApproval {
    task_id: Uuid,
    action_id: Uuid,
    digest: String,
    requires_native_authentication: bool,
    expires_at: chrono::DateTime<Utc>,
    record: crate::contracts::ApprovalRecord,
    sender: oneshot::Sender<ApprovalResolution>,
}

struct PendingQuestion {
    task_id: Uuid,
    action_id: Uuid,
    record: crate::decisions::QuestionRecord,
    sender: oneshot::Sender<String>,
}

struct PendingPeerPairing {
    pending: sage_peer::PendingInitiator,
    expires_at_unix_seconds: u64,
}

/// A short-lived QR payload for an explicitly confirmed pairing flow.
pub struct PeerPairingInvitation {
    pub id: Uuid,
    qr_payload: Zeroizing<String>,
    pub expires_at_unix_seconds: u64,
}

impl PeerPairingInvitation {
    /// The payload contains a short-lived pairing secret and should only be
    /// displayed as a QR code to the local user.
    pub fn qr_payload(&self) -> &str {
        self.qr_payload.as_str()
    }
}

impl std::fmt::Debug for PeerPairingInvitation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PeerPairingInvitation")
            .field("id", &self.id)
            .field("qr_payload", &"[redacted]")
            .field("expires_at_unix_seconds", &self.expires_at_unix_seconds)
            .finish()
    }
}

struct StepFailure {
    error: CoreError,
    recoverable: bool,
    observation: serde_json::Value,
}

/// Once a probe lease is durably dispatched, any early return or cancelled
/// future must leave a durable review obligation for the exact learning
/// session. A successful independent restoration receipt disarms the guard.
struct ProbeSettlementGuard {
    store: LocalStore,
    session_id: Uuid,
    armed: bool,
}

fn peer_unix_time_seconds() -> CoreResult<u64> {
    Utc::now()
        .timestamp()
        .try_into()
        .map_err(|_| CoreError::Protocol("System clock is before the Unix epoch".into()))
}

fn peer_pairing_error(error: sage_peer::PairingTransportError) -> CoreError {
    match error {
        sage_peer::PairingTransportError::Rejected => {
            CoreError::ApprovalRejected("Peer pairing was declined on a device".into())
        }
        sage_peer::PairingTransportError::TimedOut => {
            CoreError::Timeout("Peer pairing stream timed out".into())
        }
        error => CoreError::Protocol(format!("Peer pairing failed: {error}")),
    }
}

impl ProbeSettlementGuard {
    fn new(store: LocalStore, session_id: Uuid) -> Self {
        Self {
            store,
            session_id,
            armed: true,
        }
    }

    fn settled(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProbeSettlementGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.store.stop_learning_session(
                self.session_id,
                crate::world_model::LearningSessionState::InterruptedNeedsReview,
            );
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AdapterReadback {
    value: serde_json::Value,
    observed_at: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AdapterProbeResponse {
    application_target: crate::application_target::ApplicationTarget,
    observed_process_id: u32,
    control_id: String,
    restoration_verified: bool,
    observations: Vec<AdapterReadback>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowserDiscoveryControl {
    role: String,
    kind: String,
    label: String,
    enabled: bool,
    ancestors: Vec<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowserDiscoveryResponse {
    available: bool,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    browser_target: Option<crate::browser_target::BrowserTarget>,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    controls: Vec<BrowserDiscoveryControl>,
}

#[derive(Debug, serde::Serialize)]
struct BrowserSemanticControl {
    id: String,
    role: String,
    kind: String,
    label: String,
    enabled: bool,
    ancestors: Vec<String>,
}

struct PreparedBrowserDiscovery {
    system: crate::world_model::SystemDescriptor,
    observation: crate::world_model::ObservationEnvelope,
    interface_fingerprint: String,
    observed_controls: usize,
    skipped_controls: usize,
    truncated: bool,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplicationDiscoveryControl {
    id: String,
    role: String,
    label: String,
    enabled: bool,
    #[serde(default)]
    ancestors: Vec<String>,
    value: Option<serde_json::Value>,
    step: Option<f64>,
    minimum: Option<f64>,
    maximum: Option<f64>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplicationDiscoveryResponse {
    application_target: crate::application_target::ApplicationTarget,
    observed_process_id: u32,
    application_name: String,
    bundle_identifier: String,
    accessibility_available: bool,
    active_window: String,
    #[serde(default)]
    truncated: bool,
    controls: Vec<ApplicationDiscoveryControl>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct ApplicationSemanticControl {
    id: String,
    role: String,
    label: String,
    enabled: bool,
    ancestors: Vec<String>,
}

#[derive(Debug, Clone)]
struct ValidatedApplicationControl {
    semantic: ApplicationSemanticControl,
    value: Option<serde_json::Value>,
    step: Option<f64>,
    minimum: Option<f64>,
    maximum: Option<f64>,
}

struct PreparedApplicationControls {
    controls: Vec<ValidatedApplicationControl>,
    semantic_controls: Vec<ApplicationSemanticControl>,
    facts: Vec<crate::world_model::ObservedFact>,
    interface_fingerprint: String,
    skipped_controls: usize,
    truncated: bool,
}

fn build_learned_application_control_graph(
    request: &str,
    task_id: Uuid,
    discovered: Vec<(
        crate::world_model::SystemDescriptor,
        crate::world_model::CapabilityAssessment,
    )>,
) -> CoreResult<Option<ActionGraph>> {
    let Some((requested_label, value)) = crate::intent::parse_control_assignment(request) else {
        return Ok(None);
    };
    let normalize = |text: &str| {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let requested_label = normalize(&requested_label);
    let mut matches = discovered.into_iter().filter(|(system, assessment)| {
        let descriptor = &assessment.descriptor;
        system.kind == crate::world_model::SystemKind::Application
            && descriptor.system_id == system.id
            && descriptor.system_fingerprint == system.fingerprint
            && descriptor
                .label
                .strip_prefix("Set ")
                .is_some_and(|label| normalize(label) == requested_label)
    });
    let Some((system, assessment)) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(CoreError::InvalidAction(
            "That learned control name matches more than one current application; use a more specific control name".into(),
        ));
    }

    let descriptor = assessment.descriptor;
    if assessment.evidence_state
        != crate::world_model::CapabilityEvidenceState::ReversiblyExperimented
        || descriptor.executor_id.as_deref() != Some("set_application_control")
    {
        return Ok(None);
    }
    descriptor.validate()?;
    let Some(control_id) = descriptor.interface_control_id.clone() else {
        return Ok(None);
    };
    let type_matches = matches!(
        (descriptor.interface_probe_kind, &value),
        (
            Some(crate::world_model::ProbeKind::RestoreSliderValue),
            crate::domain::ApplicationControlValue::Number(_)
        ) | (
            Some(crate::world_model::ProbeKind::RestoreToggleState),
            crate::domain::ApplicationControlValue::Boolean(_)
        )
    );
    if !type_matches {
        return Err(CoreError::InvalidAction(
            "The requested value type does not match the learned slider or toggle".into(),
        ));
    }
    let proposal = ActionProposal {
        id: Uuid::new_v4(),
        task_id,
        action: Action::SetApplicationControl {
            application: system.key.clone(),
            system_id: system.id,
            system_fingerprint: system.fingerprint,
            capability_id: descriptor.id,
            control_id,
            value,
        },
        // The standard executor replaces this placeholder from its sealed
        // verifier contract before the action is committed as prepared.
        expected_outcome: ExpectedOutcome::UserAnswered,
        target_resource: system.key,
        provenance: Provenance::user(),
        metadata: BTreeMap::from([("intent_compiler".into(), "learned_control_v1".into())]),
    };
    let graph = ActionGraph {
        goal: request.trim().to_owned(),
        nodes: vec![ActionNode {
            proposal,
            depends_on: BTreeSet::new(),
        }],
    };
    graph.validate(task_id).map_err(CoreError::InvalidAction)?;
    Ok(Some(graph))
}

/// Compile one currently ready wave from the supported, data-only procedure
/// subset into Sage's ordinary task graph. Result bindings are resolved only
/// from values already committed by independent verification. The task runner
/// still performs fresh target resolution, policy, permission, one-use
/// capability, execution, and independent verification for every action.
struct ProcedureCompilationContext<'a> {
    systems: &'a [crate::world_model::SystemDescriptor],
    assessments: &'a [crate::world_model::CapabilityAssessment],
    current_evidence_ids: &'a BTreeSet<Uuid>,
    runtime: &'a crate::agency::ProcedureRuntimeState,
    selected_node_ids: &'a [String],
    existing_action_ids: &'a BTreeMap<String, Uuid>,
}

fn compile_application_control_procedure(
    procedure: &crate::agency::ProcedureIr,
    request: &str,
    task_id: Uuid,
    context: ProcedureCompilationContext<'_>,
) -> CoreResult<ActionGraph> {
    use crate::agency::{
        CompletionCondition, ProcedureNodeKind, ProcedureValue, ResolvedProcedureInput,
    };
    use crate::contracts::Effect;
    use crate::domain::{ProvenanceSource, TrustClass};
    use crate::world_model::{CapabilityEvidenceState, PortType, ProbeKind, SystemKind};

    let ProcedureCompilationContext {
        systems,
        assessments,
        current_evidence_ids,
        runtime,
        selected_node_ids,
        existing_action_ids,
    } = context;

    if !procedure.streams.is_empty() {
        return compile_native_file_stream_procedure(
            procedure,
            request,
            task_id,
            ProcedureCompilationContext {
                systems,
                assessments,
                current_evidence_ids,
                runtime,
                selected_node_ids,
                existing_action_ids,
            },
        );
    }

    procedure.validate()?;
    if procedure.nodes.len() > 32
        || procedure.completion.len() != 1
        || !matches!(
            procedure.completion[0],
            CompletionCondition::AllNodesSucceeded
        )
        || procedure
            .nodes
            .iter()
            .any(|node| !matches!(node.kind, ProcedureNodeKind::CapabilityCall { .. }))
    {
        return Err(CoreError::ExecutorUnavailable(
            "The task runner currently accepts bounded non-streaming procedures that complete after all nodes succeed".into(),
        ));
    }

    let system_by_id = systems
        .iter()
        .map(|system| (system.id, system))
        .collect::<BTreeMap<_, _>>();
    let assessment_by_id = assessments
        .iter()
        .map(|assessment| (assessment.descriptor.id.as_str(), assessment))
        .collect::<BTreeMap<_, _>>();
    if assessment_by_id.len() != assessments.len() {
        return Err(CoreError::VerificationFailed(
            "Current capability identities are ambiguous".into(),
        ));
    }

    let selected_count = selected_node_ids.len();
    let selected_node_ids = selected_node_ids.iter().cloned().collect::<BTreeSet<_>>();
    if selected_node_ids.is_empty()
        || selected_node_ids.len() != selected_count
        || selected_node_ids
            .iter()
            .any(|id| !procedure.nodes.iter().any(|node| node.id == *id))
    {
        return Err(CoreError::InvalidAction(
            "Procedure execution requires a non-empty unique ready-node wave".into(),
        ));
    }
    let mut action_ids = existing_action_ids.clone();
    for node_id in &selected_node_ids {
        action_ids
            .entry(node_id.clone())
            .or_insert_with(Uuid::new_v4);
    }
    let capabilities = assessments
        .iter()
        .map(|assessment| assessment.descriptor.clone())
        .collect::<Vec<_>>();
    let mut nodes = Vec::with_capacity(selected_node_ids.len());
    for node in &procedure.nodes {
        let ProcedureNodeKind::CapabilityCall {
            capability_id,
            system_id,
            system_fingerprint,
            input_bindings,
        } = &node.kind
        else {
            return Err(CoreError::ExecutorUnavailable(
                "Branch, repeat, and nested-skill nodes need their product runtime before execution".into(),
            ));
        };
        let assessment = assessment_by_id
            .get(capability_id.as_str())
            .ok_or_else(|| {
                CoreError::ExecutorUnavailable("Procedure capability is no longer current".into())
            })?;
        let descriptor = &assessment.descriptor;
        let system = system_by_id.get(system_id).ok_or_else(|| {
            CoreError::ExecutorUnavailable("Procedure target system is no longer current".into())
        })?;
        if assessment.evidence_state != CapabilityEvidenceState::ReversiblyExperimented
            || descriptor.executor_id.as_deref() != Some("set_application_control")
            || descriptor.system_id != *system_id
            || descriptor.system_fingerprint != *system_fingerprint
            || system.kind != SystemKind::Application
            || system.fingerprint != *system_fingerprint
            || descriptor.effects != BTreeSet::from([Effect::ControlApplication])
            || descriptor.input_ports.len() != 1
            || descriptor.input_ports[0].name != "value"
            || descriptor.output_ports.len() != 1
            || descriptor.output_ports[0].name != "observed_value"
            || descriptor
                .evidence_ids
                .iter()
                .chain(&descriptor.preconditions.observed_state_fact_ids)
                .any(|evidence| !current_evidence_ids.contains(evidence))
        {
            return Err(CoreError::PermissionRequired(
                "Procedure capability lacks a current restored application-control assessment"
                    .into(),
            ));
        }
        descriptor.validate()?;
        let control_id = if let Some(binding) = &node.controller_binding {
            binding.control_id.clone()
        } else {
            descriptor.interface_control_id.clone().ok_or_else(|| {
                CoreError::VerificationFailed(
                    "Learned capability has no semantic control identity".into(),
                )
            })?
        };
        let (expected_probe, port_type) = match descriptor.interface_probe_kind {
            Some(ProbeKind::RestoreSliderValue) => {
                (ProbeKind::RestoreSliderValue, PortType::Number)
            }
            Some(ProbeKind::RestoreToggleState) => {
                (ProbeKind::RestoreToggleState, PortType::Boolean)
            }
            None => {
                return Err(CoreError::PermissionRequired(
                    "Application capability is not bound to a reversible learning probe".into(),
                ));
            }
        };
        if descriptor.input_ports[0].value_type != port_type
            || descriptor.output_ports[0].value_type != port_type
            || node.outputs.get("observed_value") != Some(&descriptor.output_ports[0])
        {
            return Err(CoreError::VerificationFailed(
                "Procedure ports differ from the current learned-control contract".into(),
            ));
        }
        if !selected_node_ids.contains(&node.id) {
            continue;
        }
        if input_bindings.len() != 1 || !input_bindings.contains_key("value") {
            return Err(CoreError::ExecutorUnavailable(
                "Application-control procedures require one typed value input per step".into(),
            ));
        }
        let resolved_inputs =
            crate::agency::resolve_call_inputs(node, procedure, runtime, &capabilities)
                .ok_or_else(|| {
                    CoreError::PermissionRequired(
                        "Procedure input is not backed by a completed, verified dependency".into(),
                    )
                })?;
        let Some(ResolvedProcedureInput::Value {
            value,
            source_port,
            target_port,
        }) = resolved_inputs.get("value")
        else {
            return Err(CoreError::VerificationFailed(
                "Application control accepts only a resolved scalar value".into(),
            ));
        };
        if source_port.value_type != port_type
            || target_port != &descriptor.input_ports[0]
            || target_port.value_type != port_type
        {
            return Err(CoreError::VerificationFailed(
                "Procedure input does not match the exact typed control contract".into(),
            ));
        }
        let value = match (expected_probe, value) {
            (ProbeKind::RestoreSliderValue, ProcedureValue::Number(value)) if value.is_finite() => {
                crate::domain::ApplicationControlValue::Number(*value)
            }
            (ProbeKind::RestoreToggleState, ProcedureValue::Boolean(value)) => {
                crate::domain::ApplicationControlValue::Boolean(*value)
            }
            _ => {
                return Err(CoreError::InvalidAction(
                    "Procedure value type does not match the learned slider or toggle".into(),
                ));
            }
        };
        let action_id = action_ids[&node.id];
        let mut metadata = BTreeMap::from([
            ("procedure_id".into(), procedure.id.clone()),
            ("procedure_node_id".into(), node.id.clone()),
        ]);
        if let Some(binding) = &node.controller_binding {
            metadata.insert("controller_id".into(), binding.controller_id.clone());
            metadata.insert(
                "controller_revision".into(),
                binding.controller_revision.to_string(),
            );
            metadata.insert("controller_step_id".into(), node.id.clone());
        }
        if procedure
            .streams
            .iter()
            .any(|channel| channel.producer_node == node.id || channel.consumer_node == node.id)
        {
            metadata.insert("procedure_stream_node".into(), "true".into());
        }
        let proposal = ActionProposal {
            id: action_id,
            task_id,
            action: Action::SetApplicationControl {
                application: system.key.clone(),
                system_id: *system_id,
                system_fingerprint: system_fingerprint.clone(),
                capability_id: capability_id.clone(),
                control_id,
                value,
            },
            expected_outcome: ExpectedOutcome::UserAnswered,
            target_resource: system.key.clone(),
            provenance: crate::domain::Provenance {
                source: ProvenanceSource::SageCore,
                trust: TrustClass::TrustedComponent,
                source_id: Some(format!("procedure:{}", procedure.id)),
                parent_ids: vec![
                    format!("capability:{capability_id}"),
                    format!("node:{}", node.id),
                ],
            },
            metadata,
        };
        let depends_on = node
            .depends_on
            .iter()
            .map(|dependency| action_ids.get(dependency).copied())
            .collect::<Option<BTreeSet<_>>>()
            .ok_or_else(|| {
                CoreError::VerificationFailed(
                    "A ready procedure call has no task action for a dependency".into(),
                )
            })?;
        nodes.push(crate::domain::ActionNode {
            proposal,
            depends_on,
        });
    }
    let graph = ActionGraph {
        goal: request.trim().to_owned(),
        nodes,
    };
    let graph_ids = graph
        .nodes
        .iter()
        .map(|node| node.proposal.id)
        .collect::<BTreeSet<_>>();
    let mut internally_validated = graph.clone();
    for node in &mut internally_validated.nodes {
        node.depends_on
            .retain(|dependency| graph_ids.contains(dependency));
    }
    internally_validated
        .validate(task_id)
        .map_err(CoreError::InvalidAction)?;
    Ok(graph)
}

/// Compile the currently supported live-stream product subset: one bounded
/// local file read connected directly to one local file write. Both actions
/// still enter the ordinary policy, grant, broker, verifier, and receipt path.
fn compile_native_file_stream_procedure(
    procedure: &crate::agency::ProcedureIr,
    request: &str,
    task_id: Uuid,
    context: ProcedureCompilationContext<'_>,
) -> CoreResult<ActionGraph> {
    use crate::agency::{
        CompletionCondition, ProcedureNodeKind, ProcedureValue, ResolvedProcedureInput,
        ValueBinding,
    };
    use crate::contracts::Effect;
    use crate::domain::{ProvenanceSource, TrustClass};
    use crate::world_model::{CapabilityEvidenceState, PortType};

    let ProcedureCompilationContext {
        systems,
        assessments,
        current_evidence_ids,
        runtime,
        selected_node_ids,
        existing_action_ids,
    } = context;
    procedure.validate()?;
    if procedure.nodes.len() != 2
        || procedure.streams.len() != 1
        || procedure.completion.len() != 1
        || !matches!(
            procedure.completion[0],
            CompletionCondition::AllNodesSucceeded
        )
    {
        return Err(CoreError::ExecutorUnavailable(
            "The task runner currently streams only one local file directly into another file"
                .into(),
        ));
    }

    let channel = &procedure.streams[0];
    let source_node = procedure
        .nodes
        .iter()
        .find(|node| node.id == channel.producer_node)
        .ok_or_else(|| CoreError::InvalidAction("File stream producer is missing".into()))?;
    let sink_node = procedure
        .nodes
        .iter()
        .find(|node| node.id == channel.consumer_node)
        .ok_or_else(|| CoreError::InvalidAction("File stream consumer is missing".into()))?;
    if source_node.id == sink_node.id
        || !source_node.depends_on.is_empty()
        || !sink_node.depends_on.is_empty()
        || channel.producer_output != "bytes"
        || channel.consumer_input != "content"
        || channel.maximum_item_bytes > crate::execution::files::MAX_BYTES
    {
        return Err(CoreError::InvalidAction(
            "File stream endpoints must be independent and use the bounded bytes-to-content contract".into(),
        ));
    }

    let selected = selected_node_ids.iter().cloned().collect::<BTreeSet<_>>();
    if selected.len() != selected_node_ids.len()
        || selected != BTreeSet::from([source_node.id.clone(), sink_node.id.clone()])
    {
        return Err(CoreError::InvalidAction(
            "A file stream must dispatch its producer and consumer as one ready cohort".into(),
        ));
    }

    let (source_capability_id, source_system_id, source_fingerprint, source_bindings) =
        match &source_node.kind {
            ProcedureNodeKind::CapabilityCall {
                capability_id,
                system_id,
                system_fingerprint,
                input_bindings,
            } => (
                capability_id,
                *system_id,
                system_fingerprint,
                input_bindings,
            ),
            _ => {
                return Err(CoreError::InvalidAction(
                    "File stream producer must be a capability call".into(),
                ));
            }
        };
    let (sink_capability_id, sink_system_id, sink_fingerprint, sink_bindings) =
        match &sink_node.kind {
            ProcedureNodeKind::CapabilityCall {
                capability_id,
                system_id,
                system_fingerprint,
                input_bindings,
            } => (
                capability_id,
                *system_id,
                system_fingerprint,
                input_bindings,
            ),
            _ => {
                return Err(CoreError::InvalidAction(
                    "File stream consumer must be a capability call".into(),
                ));
            }
        };
    if source_system_id != sink_system_id || source_fingerprint != sink_fingerprint {
        return Err(CoreError::VerificationFailed(
            "A local file stream must remain within one current system identity".into(),
        ));
    }

    let system = systems
        .iter()
        .find(|system| system.id == source_system_id)
        .filter(|system| system.fingerprint == *source_fingerprint)
        .ok_or_else(|| {
            CoreError::ExecutorUnavailable("File stream target system is no longer current".into())
        })?;
    let assessment_by_id = assessments
        .iter()
        .map(|assessment| (assessment.descriptor.id.as_str(), assessment))
        .collect::<BTreeMap<_, _>>();
    if assessment_by_id.len() != assessments.len() {
        return Err(CoreError::VerificationFailed(
            "Current capability identities are ambiguous".into(),
        ));
    }
    let source_assessment = assessment_by_id
        .get(source_capability_id.as_str())
        .ok_or_else(|| CoreError::ExecutorUnavailable("File reader capability is stale".into()))?;
    let sink_assessment = assessment_by_id
        .get(sink_capability_id.as_str())
        .ok_or_else(|| CoreError::ExecutorUnavailable("File writer capability is stale".into()))?;
    let source = &source_assessment.descriptor;
    let sink = &sink_assessment.descriptor;
    for assessment in [source_assessment, sink_assessment] {
        let descriptor = &assessment.descriptor;
        descriptor.validate()?;
        let first_party_file = assessment.evidence_state
            == CapabilityEvidenceState::SageCodeRegistered
            && matches!(
                descriptor.executor_id.as_deref(),
                Some("read_file" | "write_file")
            );
        if (assessment.evidence_state != CapabilityEvidenceState::ReversiblyExperimented
            && !first_party_file)
            || descriptor.system_id != source_system_id
            || descriptor.system_fingerprint != *source_fingerprint
            || descriptor
                .evidence_ids
                .iter()
                .chain(&descriptor.preconditions.observed_state_fact_ids)
                .any(|evidence| !current_evidence_ids.contains(evidence))
        {
            return Err(CoreError::PermissionRequired(
                "File stream capabilities require current, experimented evidence".into(),
            ));
        }
    }

    let read_inputs = BTreeMap::from([("max_bytes", PortType::Number), ("path", PortType::Text)]);
    let write_inputs = BTreeMap::from([
        ("content", PortType::Bytes),
        ("overwrite", PortType::Boolean),
        ("path", PortType::Text),
    ]);
    if source.executor_id.as_deref() != Some("read_file")
        || source.effects != BTreeSet::from([Effect::Read])
        || source.input_ports.len() != read_inputs.len()
        || source.output_ports.len() != 1
        || source.output_ports[0].name != "bytes"
        || source.output_ports[0].value_type != PortType::Bytes
        || source.output_ports[0].max_bytes > crate::execution::files::MAX_BYTES
        || sink.executor_id.as_deref() != Some("write_file")
        || sink.effects != BTreeSet::from([Effect::Create, Effect::Modify])
        || sink.input_ports.len() != write_inputs.len()
        || !sink.output_ports.is_empty()
        || source_bindings.len() != read_inputs.len()
        || sink_bindings.len() != write_inputs.len()
        || source_bindings
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>()
            != read_inputs.keys().copied().collect()
        || sink_bindings
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>()
            != write_inputs.keys().copied().collect()
        || !matches!(sink_bindings.get("content"), Some(ValueBinding::Stream { channel_id }) if channel_id == &channel.id)
    {
        return Err(CoreError::PermissionRequired(
            "Procedure stream does not match the sealed native file read/write signatures".into(),
        ));
    }
    for descriptor in [source, sink] {
        let expected = if descriptor.executor_id.as_deref() == Some("read_file") {
            &read_inputs
        } else {
            &write_inputs
        };
        if descriptor.input_ports.len() != expected.len()
            || descriptor
                .input_ports
                .iter()
                .any(|port| expected.get(port.name.as_str()) != Some(&port.value_type))
        {
            return Err(CoreError::VerificationFailed(
                "Native file capability input types differ from the registered operation".into(),
            ));
        }
    }

    let capabilities = assessments
        .iter()
        .map(|assessment| assessment.descriptor.clone())
        .collect::<Vec<_>>();
    let source_inputs =
        crate::agency::resolve_call_inputs(source_node, procedure, runtime, &capabilities)
            .ok_or_else(|| {
                CoreError::PermissionRequired(
                    "File stream source inputs are not fully resolved".into(),
                )
            })?;
    let sink_inputs =
        crate::agency::resolve_call_inputs(sink_node, procedure, runtime, &capabilities)
            .ok_or_else(|| {
                CoreError::PermissionRequired(
                    "File stream sink inputs are not fully resolved".into(),
                )
            })?;
    let read_path = match source_inputs.get("path") {
        Some(ResolvedProcedureInput::Value {
            value: ProcedureValue::Text(value),
            target_port,
            ..
        }) if source.input_ports.iter().find(|port| port.name == "path") == Some(target_port) => {
            std::path::PathBuf::from(value)
        }
        _ => {
            return Err(CoreError::InvalidAction(
                "File stream source path must be an exact text input".into(),
            ));
        }
    };
    let requested_max_bytes = match source_inputs.get("max_bytes") {
        Some(ResolvedProcedureInput::Value {
            value: ProcedureValue::Number(value),
            target_port,
            ..
        }) if source
            .input_ports
            .iter()
            .find(|port| port.name == "max_bytes")
            == Some(target_port)
            && value.is_finite()
            && *value >= 1.0
            && *value <= crate::execution::files::MAX_BYTES as f64
            && value.fract() == 0.0 =>
        {
            *value as u64
        }
        _ => {
            return Err(CoreError::InvalidAction(
                "File stream byte limit must be a positive bounded integer".into(),
            ));
        }
    };
    let write_path = match sink_inputs.get("path") {
        Some(ResolvedProcedureInput::Value {
            value: ProcedureValue::Text(value),
            target_port,
            ..
        }) if sink.input_ports.iter().find(|port| port.name == "path") == Some(target_port) => {
            std::path::PathBuf::from(value)
        }
        _ => {
            return Err(CoreError::InvalidAction(
                "File stream destination path must be an exact text input".into(),
            ));
        }
    };
    let overwrite = match sink_inputs.get("overwrite") {
        Some(ResolvedProcedureInput::Value {
            value: ProcedureValue::Boolean(value),
            target_port,
            ..
        }) if sink
            .input_ports
            .iter()
            .find(|port| port.name == "overwrite")
            == Some(target_port) =>
        {
            *value
        }
        _ => {
            return Err(CoreError::InvalidAction(
                "File stream overwrite must be an exact Boolean input".into(),
            ));
        }
    };
    if read_path == write_path {
        return Err(CoreError::PolicyDenied(
            "A streamed file copy cannot overwrite its source".into(),
        ));
    }
    let maximum_bytes = source.output_ports[0]
        .max_bytes
        .min(
            sink.input_ports
                .iter()
                .find(|port| port.name == "content")
                .unwrap()
                .max_bytes,
        )
        .min(crate::execution::files::MAX_BYTES);
    if maximum_bytes == 0
        || channel.maximum_item_bytes > maximum_bytes
        || requested_max_bytes < maximum_bytes
    {
        return Err(CoreError::InvalidAction(
            "File stream channel exceeds the requested or current file capability byte bound"
                .into(),
        ));
    }
    let read_limit = requested_max_bytes;

    let action_ids = [source_node, sink_node]
        .into_iter()
        .map(|node| {
            (
                node.id.clone(),
                existing_action_ids
                    .get(&node.id)
                    .copied()
                    .unwrap_or_else(Uuid::new_v4),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut source_metadata = BTreeMap::from([
        ("procedure_id".into(), procedure.id.clone()),
        ("procedure_node_id".into(), source_node.id.clone()),
        ("procedure_stream_node".into(), "true".into()),
        (
            "procedure_stream_output".into(),
            channel.producer_output.clone(),
        ),
        ("procedure_stream_channel_id".into(), channel.id.clone()),
        (
            "procedure_stream_consumer_node".into(),
            sink_node.id.clone(),
        ),
        (
            "procedure_stream_max_bytes".into(),
            maximum_bytes.to_string(),
        ),
    ]);
    source_metadata.insert(
        "procedure_stream_item_bytes".into(),
        channel.maximum_item_bytes.to_string(),
    );
    let sink_metadata = BTreeMap::from([
        ("procedure_id".into(), procedure.id.clone()),
        ("procedure_node_id".into(), sink_node.id.clone()),
        ("procedure_stream_node".into(), "true".into()),
        (
            "procedure_stream_input".into(),
            channel.consumer_input.clone(),
        ),
        ("procedure_stream_channel_id".into(), channel.id.clone()),
        (
            "procedure_stream_producer_node".into(),
            source_node.id.clone(),
        ),
        (
            "procedure_stream_max_bytes".into(),
            maximum_bytes.to_string(),
        ),
    ]);
    let source_action = ActionProposal {
        id: action_ids[&source_node.id],
        task_id,
        action: Action::ReadFile {
            path: read_path.clone(),
            max_bytes: read_limit,
        },
        expected_outcome: ExpectedOutcome::FileReadMatchesStream {
            path: read_path.clone(),
            channel_id: channel.id.clone(),
            producer_node: source_node.id.clone(),
            output_port: channel.producer_output.clone(),
            consumer_node: sink_node.id.clone(),
            maximum_bytes,
        },
        target_resource: read_path.to_string_lossy().into_owned(),
        provenance: Provenance {
            source: ProvenanceSource::SageCore,
            trust: TrustClass::TrustedComponent,
            source_id: Some(format!("procedure:{}", procedure.id)),
            parent_ids: vec![
                format!("capability:{source_capability_id}"),
                format!("node:{}", source_node.id),
            ],
        },
        metadata: source_metadata,
    };
    let sink_action = ActionProposal {
        id: action_ids[&sink_node.id],
        task_id,
        action: Action::WriteFile {
            path: write_path.clone(),
            content: String::new(),
            overwrite,
        },
        expected_outcome: ExpectedOutcome::FileMatchesStream {
            path: write_path.clone(),
            channel_id: channel.id.clone(),
            producer_node: source_node.id.clone(),
            maximum_bytes,
        },
        target_resource: write_path.to_string_lossy().into_owned(),
        provenance: Provenance {
            source: ProvenanceSource::SageCore,
            trust: TrustClass::TrustedComponent,
            source_id: Some(format!("procedure:{}", procedure.id)),
            parent_ids: vec![
                format!("capability:{sink_capability_id}"),
                format!("node:{}", sink_node.id),
            ],
        },
        metadata: sink_metadata,
    };
    let graph = ActionGraph {
        goal: request.trim().to_owned(),
        nodes: vec![
            crate::domain::ActionNode {
                proposal: source_action,
                depends_on: BTreeSet::new(),
            },
            crate::domain::ActionNode {
                proposal: sink_action,
                depends_on: BTreeSet::new(),
            },
        ],
    };
    graph.validate(task_id).map_err(CoreError::InvalidAction)?;
    let _ = system;
    Ok(graph)
}

fn native_file_system_fingerprint() -> String {
    format!(
        "{:x}",
        sha2::Sha256::digest(format!(
            "sage-native-file-executor-v1\0{}\0{}",
            std::env::consts::OS,
            env!("CARGO_PKG_VERSION")
        ))
    )
}

fn registered_native_file_capabilities(
    system_id: Uuid,
    system_fingerprint: &str,
    evidence_id: Uuid,
    now: chrono::DateTime<Utc>,
) -> Vec<crate::world_model::CapabilityDescriptor> {
    use crate::contracts::{Effect, Sensitivity};
    use crate::world_model::{CapabilityDescriptor, DataPort, PortType, Preconditions};

    let port = |name: &str, value_type, max_bytes| DataPort {
        name: name.into(),
        value_type,
        max_bytes,
        privacy: Sensitivity::Private,
    };
    let base = |id: &str, label: &str, inputs, outputs, effects| CapabilityDescriptor {
        schema_version: 1,
        id: id.into(),
        system_id,
        system_fingerprint: system_fingerprint.into(),
        interface_control_id: None,
        interface_probe_kind: None,
        label: label.into(),
        input_ports: inputs,
        output_ports: outputs,
        preconditions: Preconditions {
            observed_state_fact_ids: vec![evidence_id],
            description: "Sage's versioned native file executor is registered for this platform"
                .into(),
        },
        effects,
        verification: "Fresh exact file identity, size, and content digest".into(),
        restoration: None,
        cancellation:
            "Stop prevents new dispatch and tracks any started file operation until settled".into(),
        executor_id: None,
        evidence_ids: vec![evidence_id],
        updated_at: now,
    };
    let mut read = base(
        "sage.local.read_file",
        "Read a bounded local file",
        vec![
            port("path", PortType::Text, 4096),
            port("max_bytes", PortType::Number, 8),
        ],
        vec![port(
            "bytes",
            PortType::Bytes,
            crate::execution::files::MAX_BYTES,
        )],
        BTreeSet::from([Effect::Read]),
    );
    read.executor_id = Some("read_file".into());
    let mut write = base(
        "sage.local.write_file",
        "Write a bounded local file",
        vec![
            port("path", PortType::Text, 4096),
            port(
                "content",
                PortType::Bytes,
                crate::execution::files::MAX_BYTES,
            ),
            port("overwrite", PortType::Boolean, 1),
        ],
        Vec::new(),
        BTreeSet::from([Effect::Create, Effect::Modify]),
    );
    write.executor_id = Some("write_file".into());
    vec![read, write]
}

fn register_native_file_capabilities(
    store: &LocalStore,
) -> CoreResult<(
    crate::world_model::SystemDescriptor,
    Vec<crate::world_model::CapabilityAssessment>,
)> {
    use crate::contracts::Sensitivity;
    use crate::world_model::{
        CapabilityEvidenceState, EvidenceOrigin, FactValue, ObservationEnvelope, ObservedFact,
        SystemDescriptor, SystemKind,
    };

    let now = Utc::now();
    let fingerprint = native_file_system_fingerprint();
    let system = store.observe_system(SystemDescriptor {
        id: Uuid::nil(),
        kind: SystemKind::Device,
        key: "sage.local-filesystem".into(),
        label: "Sage local filesystem".into(),
        fingerprint: fingerprint.clone(),
        revision: 0,
        updated_at: now,
    })?;
    let evidence_id = Uuid::new_v4();
    store.record_world_observation(&ObservationEnvelope {
        id: evidence_id,
        system_id: system.id,
        session_id: None,
        worker_session: None,
        system_fingerprint: fingerprint.clone(),
        origin: EvidenceOrigin::SageCode,
        privacy: Sensitivity::Private,
        observed_at: now,
        facts: vec![
            ObservedFact {
                name: "sage.executor.registered".into(),
                subject: Some("read_file".into()),
                value: FactValue::Identifier("read_file".into()),
            },
            ObservedFact {
                name: "sage.executor.registered".into(),
                subject: Some("write_file".into()),
                value: FactValue::Identifier("write_file".into()),
            },
        ],
    })?;
    for descriptor in registered_native_file_capabilities(system.id, &fingerprint, evidence_id, now)
    {
        store.record_capability_candidate(&descriptor)?;
    }
    let assessments = store.capability_assessments(system.id)?;
    if assessments.len() != 2
        || assessments.iter().any(|assessment| {
            assessment.evidence_state != CapabilityEvidenceState::SageCodeRegistered
        })
    {
        return Err(CoreError::VerificationFailed(
            "Sage's native file capabilities did not retain their exact first-party registration evidence".into(),
        ));
    }
    Ok((system, assessments))
}

fn native_file_copy_procedure(
    system: &crate::world_model::SystemDescriptor,
    source_path: &str,
    destination_path: &str,
    overwrite: bool,
    procedure_id: String,
    assessments: &[crate::world_model::CapabilityAssessment],
) -> CoreResult<crate::agency::ProcedureIr> {
    use crate::agency::{
        CompletionCondition, ProcedureIr, ProcedureNode, ProcedureNodeKind, ProcedureValue,
        StreamBackpressure, StreamChannel, ValueBinding,
    };

    let descriptors = assessments
        .iter()
        .map(|assessment| {
            (
                assessment.descriptor.executor_id.as_deref(),
                &assessment.descriptor,
            )
        })
        .collect::<BTreeMap<_, _>>();
    let read = descriptors.get(&Some("read_file")).ok_or_else(|| {
        CoreError::ExecutorUnavailable("Registered local file reader is missing".into())
    })?;
    let write = descriptors.get(&Some("write_file")).ok_or_else(|| {
        CoreError::ExecutorUnavailable("Registered local file writer is missing".into())
    })?;
    let read_path_port = read
        .input_ports
        .iter()
        .find(|port| port.name == "path")
        .ok_or_else(|| CoreError::VerificationFailed("Local reader path port is missing".into()))?;
    let read_limit_port = read
        .input_ports
        .iter()
        .find(|port| port.name == "max_bytes")
        .ok_or_else(|| {
            CoreError::VerificationFailed("Local reader limit port is missing".into())
        })?;
    let bytes_port = read
        .output_ports
        .iter()
        .find(|port| port.name == "bytes")
        .ok_or_else(|| {
            CoreError::VerificationFailed("Local reader Bytes port is missing".into())
        })?;
    let write_path_port = write
        .input_ports
        .iter()
        .find(|port| port.name == "path")
        .ok_or_else(|| CoreError::VerificationFailed("Local writer path port is missing".into()))?;
    let write_overwrite_port = write
        .input_ports
        .iter()
        .find(|port| port.name == "overwrite")
        .ok_or_else(|| {
            CoreError::VerificationFailed("Local writer overwrite port is missing".into())
        })?;
    let procedure = ProcedureIr {
        schema_version: 2,
        id: procedure_id,
        nodes: vec![
            ProcedureNode {
                id: "source".into(),
                depends_on: BTreeSet::new(),
                outputs: BTreeMap::from([(bytes_port.name.clone(), bytes_port.clone())]),
                kind: ProcedureNodeKind::CapabilityCall {
                    capability_id: read.id.clone(),
                    system_id: system.id,
                    system_fingerprint: system.fingerprint.clone(),
                    input_bindings: BTreeMap::from([
                        (
                            "path".into(),
                            ValueBinding::Literal {
                                value: ProcedureValue::Text(source_path.into()),
                                port: read_path_port.clone(),
                            },
                        ),
                        (
                            "max_bytes".into(),
                            ValueBinding::Literal {
                                value: ProcedureValue::Number(
                                    crate::execution::files::MAX_BYTES as f64,
                                ),
                                port: read_limit_port.clone(),
                            },
                        ),
                    ]),
                },
                controller_binding: None,
            },
            ProcedureNode {
                id: "destination".into(),
                depends_on: BTreeSet::new(),
                outputs: BTreeMap::new(),
                kind: ProcedureNodeKind::CapabilityCall {
                    capability_id: write.id.clone(),
                    system_id: system.id,
                    system_fingerprint: system.fingerprint.clone(),
                    input_bindings: BTreeMap::from([
                        (
                            "path".into(),
                            ValueBinding::Literal {
                                value: ProcedureValue::Text(destination_path.into()),
                                port: write_path_port.clone(),
                            },
                        ),
                        (
                            "content".into(),
                            ValueBinding::Stream {
                                channel_id: "source-to-destination".into(),
                            },
                        ),
                        (
                            "overwrite".into(),
                            ValueBinding::Literal {
                                value: ProcedureValue::Boolean(overwrite),
                                port: write_overwrite_port.clone(),
                            },
                        ),
                    ]),
                },
                controller_binding: None,
            },
        ],
        streams: vec![StreamChannel {
            id: "source-to-destination".into(),
            producer_node: "source".into(),
            producer_output: "bytes".into(),
            consumer_node: "destination".into(),
            consumer_input: "content".into(),
            capacity_items: 2,
            maximum_item_bytes: 64 * 1024,
            backpressure: StreamBackpressure::BlockProducer,
        }],
        completion: vec![CompletionCondition::AllNodesSucceeded],
    };
    procedure.validate()?;
    Ok(procedure)
}

fn normalize_file_stream_targets(
    mut procedure: crate::agency::ProcedureIr,
    assessments: &[crate::world_model::CapabilityAssessment],
    resolver: &ResourceResolver,
) -> CoreResult<crate::agency::ProcedureIr> {
    use crate::agency::{ProcedureNodeKind, ProcedureValue, ValueBinding};

    if procedure.streams.len() != 1 || procedure.nodes.len() != 2 {
        return Ok(procedure);
    }
    let channel = &procedure.streams[0];
    let Some(source_index) = procedure
        .nodes
        .iter()
        .position(|node| node.id == channel.producer_node)
    else {
        return Err(CoreError::InvalidAction(
            "File stream source node is missing".into(),
        ));
    };
    let Some(destination_index) = procedure
        .nodes
        .iter()
        .position(|node| node.id == channel.consumer_node)
    else {
        return Err(CoreError::InvalidAction(
            "File stream destination node is missing".into(),
        ));
    };
    let source_node = procedure.nodes[source_index].clone();
    let destination_node = procedure.nodes[destination_index].clone();
    let capability_by_id = assessments
        .iter()
        .map(|assessment| (assessment.descriptor.id.as_str(), &assessment.descriptor))
        .collect::<BTreeMap<_, _>>();
    fn capability_id(node: &crate::agency::ProcedureNode) -> Option<&str> {
        match &node.kind {
            ProcedureNodeKind::CapabilityCall { capability_id, .. } => Some(capability_id.as_str()),
            _ => None,
        }
    }
    let (Some(source_capability), Some(destination_capability)) = (
        capability_id(&source_node).and_then(|id| capability_by_id.get(id)),
        capability_id(&destination_node).and_then(|id| capability_by_id.get(id)),
    ) else {
        return Ok(procedure);
    };
    if source_capability.executor_id.as_deref() != Some("read_file")
        || destination_capability.executor_id.as_deref() != Some("write_file")
    {
        return Ok(procedure);
    }

    let resolve_path =
        |node: &crate::agency::ProcedureNode, action: Action| -> CoreResult<std::path::PathBuf> {
            let proposal = ActionProposal {
                id: Uuid::new_v4(),
                task_id: Uuid::new_v4(),
                target_resource: "file stream target resolution".into(),
                action,
                expected_outcome: ExpectedOutcome::UserAnswered,
                provenance: Provenance::user(),
                metadata: BTreeMap::new(),
            };
            let resolved = resolver.prepare_proposal(&proposal)?;
            match resolved.action {
                Action::ReadFile { path, .. } | Action::WriteFile { path, .. } => Ok(path),
                _ => Err(CoreError::VerificationFailed(format!(
                    "File stream node {} resolved to another action type",
                    node.id
                ))),
            }
        };
    let source_path = match &source_node.kind {
        ProcedureNodeKind::CapabilityCall { input_bindings, .. } => {
            match input_bindings.get("path") {
                Some(ValueBinding::Literal {
                    value: ProcedureValue::Text(path),
                    port,
                }) if port.name == "path" => path.clone(),
                _ => {
                    return Err(CoreError::InvalidAction(
                        "File stream source path must be a typed literal".into(),
                    ));
                }
            }
        }
        _ => return Ok(procedure),
    };
    let destination_path = match &destination_node.kind {
        ProcedureNodeKind::CapabilityCall { input_bindings, .. } => {
            match input_bindings.get("path") {
                Some(ValueBinding::Literal {
                    value: ProcedureValue::Text(path),
                    port,
                }) if port.name == "path" => path.clone(),
                _ => {
                    return Err(CoreError::InvalidAction(
                        "File stream destination path must be a typed literal".into(),
                    ));
                }
            }
        }
        _ => return Ok(procedure),
    };
    let source_limit = match &source_node.kind {
        ProcedureNodeKind::CapabilityCall { input_bindings, .. } => {
            match input_bindings.get("max_bytes") {
                Some(ValueBinding::Literal {
                    value: ProcedureValue::Number(limit),
                    port,
                }) if port.name == "max_bytes"
                    && limit.is_finite()
                    && *limit >= 1.0
                    && *limit <= crate::execution::files::MAX_BYTES as f64
                    && limit.fract() == 0.0 =>
                {
                    *limit as u64
                }
                _ => {
                    return Err(CoreError::InvalidAction(
                        "File stream byte limit must be a positive bounded integer".into(),
                    ));
                }
            }
        }
        _ => return Ok(procedure),
    };
    let overwrite = match &destination_node.kind {
        ProcedureNodeKind::CapabilityCall { input_bindings, .. } => {
            match input_bindings.get("overwrite") {
                Some(ValueBinding::Literal {
                    value: ProcedureValue::Boolean(overwrite),
                    port,
                }) if port.name == "overwrite" => *overwrite,
                _ => {
                    return Err(CoreError::InvalidAction(
                        "File stream overwrite must be an exact Boolean input".into(),
                    ));
                }
            }
        }
        _ => return Ok(procedure),
    };
    let resolved_source = resolve_path(
        &source_node,
        Action::ReadFile {
            path: source_path.into(),
            max_bytes: source_limit,
        },
    )?;
    let resolved_destination = resolve_path(
        &destination_node,
        Action::WriteFile {
            path: destination_path.into(),
            content: String::new(),
            overwrite: false,
        },
    )?;
    if resolved_source == resolved_destination {
        return Err(CoreError::PolicyDenied(
            "A streamed file copy cannot overwrite its source".into(),
        ));
    }
    let source = crate::execution::files::PinnedPath::open(&resolved_source)?;
    let source_identity = source
        .snapshot_identity()?
        .ok_or_else(|| CoreError::InvalidAction("The source file no longer exists".into()))?;
    if source_identity.directory {
        return Err(CoreError::InvalidAction(
            "A streamed file copy requires a regular source file".into(),
        ));
    }
    if source_identity.size > source_limit {
        return Err(CoreError::InvalidAction(format!(
            "The source file exceeds the authorized stream limit of {source_limit} bytes"
        )));
    }
    let destination = crate::execution::files::PinnedPath::open(&resolved_destination)?;
    if let Some(destination_identity) = destination.snapshot_identity()? {
        if destination_identity.directory {
            return Err(CoreError::InvalidAction(
                "A streamed file copy requires a file destination".into(),
            ));
        }
        if !overwrite {
            return Err(CoreError::InvalidAction(
                "The destination already exists; enable replacement to continue".into(),
            ));
        }
    }
    let replace_path =
        |node: &mut crate::agency::ProcedureNode, resolved: std::path::PathBuf| -> CoreResult<()> {
            let path = resolved.to_str().ok_or_else(|| {
                CoreError::InvalidAction("Resolved file stream path is not valid Unicode".into())
            })?;
            let ProcedureNodeKind::CapabilityCall { input_bindings, .. } = &mut node.kind else {
                return Err(CoreError::InvalidAction(
                    "File stream endpoint must be a capability call".into(),
                ));
            };
            let Some(ValueBinding::Literal { value, .. }) = input_bindings.get_mut("path") else {
                return Err(CoreError::InvalidAction(
                    "File stream path binding changed during target resolution".into(),
                ));
            };
            *value = ProcedureValue::Text(path.to_owned());
            Ok(())
        };
    replace_path(&mut procedure.nodes[source_index], resolved_source)?;
    replace_path(
        &mut procedure.nodes[destination_index],
        resolved_destination,
    )?;
    procedure.validate()?;
    Ok(procedure)
}

/// Turn a freshly revalidated reviewed controller into the same bounded
/// procedure representation used by goal synthesis. The returned capability
/// assessments are invocation-local views: their semantic control IDs and
/// precondition evidence are rebound to this exact passive observation. They
/// do not alter stored capabilities or grant execution authority.
struct ReviewedControllerRunContext<'a> {
    controller_id: &'a str,
    controller_revision: u64,
    controller: &'a crate::agency::ControllerIr,
    rebinding: &'a crate::agency::ControllerRebinding,
    observation: &'a crate::world_model::ObservationEnvelope,
    assessments: &'a [crate::world_model::CapabilityAssessment],
}

fn prepare_reviewed_controller_run(
    context: ReviewedControllerRunContext<'_>,
    task_id: Uuid,
    now: chrono::DateTime<Utc>,
) -> CoreResult<(
    crate::agency::ProcedureIr,
    Vec<crate::world_model::CapabilityAssessment>,
)> {
    use crate::agency::{
        CompletionCondition, ControllerPrimitive, ProcedureIr, ProcedureNode, ProcedureNodeKind,
    };
    use crate::contracts::Effect;
    use crate::world_model::CapabilityEvidenceState;

    let ReviewedControllerRunContext {
        controller_id,
        controller_revision,
        controller,
        rebinding,
        observation,
        assessments,
    } = context;
    controller.validate()?;
    if controller.steps.is_empty()
        || controller.steps.len() > 32
        || observation.system_id != controller.system_id
        || observation.system_fingerprint != controller.system_fingerprint
        || rebinding.control_ids_by_step.len() != controller.steps.len()
    {
        return Err(CoreError::ExecutorUnavailable(
            "Reviewed controller exceeds the current task-runner bounds or target identity".into(),
        ));
    }
    let observed_fingerprint = observation
        .facts
        .iter()
        .find(|fact| fact.subject.is_none() && fact.name == "application.interface_fingerprint")
        .and_then(|fact| match &fact.value {
            crate::world_model::FactValue::Identifier(value) => Some(value.as_str()),
            _ => None,
        });
    if observed_fingerprint != Some(rebinding.observed_interface_fingerprint.as_str()) {
        return Err(CoreError::VerificationFailed(
            "Controller rebind does not match its exact fresh interface observation".into(),
        ));
    }

    let assessments_by_id = assessments
        .iter()
        .map(|assessment| (assessment.descriptor.id.as_str(), assessment))
        .collect::<BTreeMap<_, _>>();
    if assessments_by_id.len() != assessments.len() {
        return Err(CoreError::VerificationFailed(
            "Current controller capability identities are ambiguous".into(),
        ));
    }
    let safe_probes = crate::world_model::safe_probe_candidates(observation);
    let mut rebound_assessments =
        BTreeMap::<String, crate::world_model::CapabilityAssessment>::new();
    let mut nodes = Vec::with_capacity(controller.steps.len());

    for step in &controller.steps {
        if step.primitive != ControllerPrimitive::InvokeRegisteredCapability
            || !step.preconditions.is_empty()
        {
            return Err(CoreError::ExecutorUnavailable(
                "This task runner supports reviewed registered-capability steps without separate controller conditions".into(),
            ));
        }
        let capability_id = step.capability_id.as_ref().ok_or_else(|| {
            CoreError::VerificationFailed(
                "Reviewed controller step has no registered capability identity".into(),
            )
        })?;
        let assessment = assessments_by_id
            .get(capability_id.as_str())
            .ok_or_else(|| {
                CoreError::ExecutorUnavailable(
                    "Reviewed controller capability is no longer current".into(),
                )
            })?;
        let descriptor = &assessment.descriptor;
        if assessment.evidence_state != CapabilityEvidenceState::ReversiblyExperimented
            || descriptor.system_id != controller.system_id
            || descriptor.system_fingerprint != controller.system_fingerprint
            || descriptor.interface_control_id.as_deref() != Some(step.anchor.id.as_str())
            || descriptor
                .label
                .strip_prefix("Set ")
                .is_none_or(|label| label != step.anchor.accessible_name)
            || descriptor.effects != BTreeSet::from([Effect::ControlApplication])
            || descriptor.executor_id.as_deref() != Some("set_application_control")
        {
            return Err(CoreError::PermissionRequired(
                "Reviewed controller no longer matches its reversibly tested application capability".into(),
            ));
        }
        let probe_kind = descriptor.interface_probe_kind.ok_or_else(|| {
            CoreError::PermissionRequired(
                "Reviewed controller capability is not a bounded reversible control".into(),
            )
        })?;
        let rebound_control_id = rebinding.control_ids_by_step.get(&step.id).ok_or_else(|| {
            CoreError::VerificationFailed(
                "Reviewed controller step was not rebound to the current interface".into(),
            )
        })?;
        let control_facts = observation
            .facts
            .iter()
            .filter(|fact| fact.subject.as_deref() == Some(rebound_control_id.as_str()))
            .collect::<Vec<_>>();
        let roles = control_facts
            .iter()
            .filter(|fact| fact.name == "control.role")
            .filter_map(|fact| match &fact.value {
                crate::world_model::FactValue::Text(value) => Some(value.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let labels = control_facts
            .iter()
            .filter(|fact| fact.name == "control.label")
            .filter_map(|fact| match &fact.value {
                crate::world_model::FactValue::Text(value) => Some(value.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let enabled = control_facts
            .iter()
            .filter(|fact| fact.name == "control.enabled")
            .filter_map(|fact| match &fact.value {
                crate::world_model::FactValue::Boolean(value) => Some(*value),
                _ => None,
            })
            .collect::<Vec<_>>();
        if roles.as_slice() != [step.anchor.role.as_str()]
            || labels.as_slice() != [step.anchor.accessible_name.as_str()]
            || enabled.as_slice() != [true]
        {
            return Err(CoreError::VerificationFailed(
                "Fresh controller binding does not match one enabled control with the reviewed role and name".into(),
            ));
        }
        if !step.anchor.ancestor_names.is_empty() {
            let paths = control_facts
                .iter()
                .filter(|fact| fact.name == "application.control.ancestors")
                .filter_map(|fact| match &fact.value {
                    crate::world_model::FactValue::Text(value) => Some(value.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let [path] = paths.as_slice() else {
                return Err(CoreError::VerificationFailed(
                    "Fresh controller binding omitted or duplicated its reviewed ancestor path"
                        .into(),
                ));
            };
            let path = if path.starts_with('[') {
                serde_json::from_str::<Vec<String>>(path).map_err(|_| {
                    CoreError::VerificationFailed(
                        "Fresh controller binding has malformed ancestor evidence".into(),
                    )
                })?
            } else {
                path.split(" > ").map(str::to_owned).collect()
            };
            if path != step.anchor.ancestor_names {
                return Err(CoreError::VerificationFailed(
                    "Fresh controller binding changed its reviewed ancestor path".into(),
                ));
            }
        }
        if safe_probes.get(rebound_control_id) != Some(&probe_kind) {
            return Err(CoreError::PermissionRequired(
                "The current semantic control no longer qualifies for its reviewed reversible effect".into(),
            ));
        }

        let mut rebound = (*assessment).clone();
        rebound.descriptor.interface_control_id = Some(rebound_control_id.clone());
        rebound.descriptor.preconditions.observed_state_fact_ids = vec![observation.id];
        if !rebound.descriptor.evidence_ids.contains(&observation.id) {
            rebound.descriptor.evidence_ids.push(observation.id);
        }
        rebound.descriptor.updated_at = now;
        rebound.descriptor.validate()?;
        if let Some(existing) = rebound_assessments.get(capability_id) {
            if existing.descriptor.interface_control_id != rebound.descriptor.interface_control_id {
                return Err(CoreError::VerificationFailed(
                    "One capability was rebound to conflicting controller controls".into(),
                ));
            }
        } else {
            rebound_assessments.insert(capability_id.clone(), rebound);
        }

        nodes.push(ProcedureNode {
            controller_binding: Some(crate::agency::ControllerStepExecutionBinding {
                controller_id: controller_id.to_owned(),
                controller_revision,
                control_id: rebound_control_id.clone(),
            }),
            id: step.id.clone(),
            depends_on: step.depends_on.clone(),
            outputs: step.outputs.clone(),
            kind: ProcedureNodeKind::CapabilityCall {
                capability_id: capability_id.clone(),
                system_id: controller.system_id,
                system_fingerprint: controller.system_fingerprint.clone(),
                input_bindings: step.input_bindings.clone(),
            },
        });
    }

    let procedure = ProcedureIr {
        schema_version: 3,
        id: format!("controller-{controller_id}-run-{task_id}"),
        nodes,
        streams: Vec::new(),
        completion: vec![CompletionCondition::AllNodesSucceeded],
    };
    procedure.validate()?;
    let rebound_assessments = rebound_assessments.into_values().collect::<Vec<_>>();
    controller.validate_against(&assessments_for_controller(controller, assessments)?)?;
    procedure.validate_against(
        &rebound_assessments
            .iter()
            .map(|assessment| assessment.descriptor.clone())
            .collect::<Vec<_>>(),
    )?;
    Ok((procedure, rebound_assessments))
}

fn assessments_for_controller(
    controller: &crate::agency::ControllerIr,
    assessments: &[crate::world_model::CapabilityAssessment],
) -> CoreResult<Vec<crate::world_model::CapabilityAssessment>> {
    let by_id = assessments
        .iter()
        .map(|assessment| (assessment.descriptor.id.as_str(), assessment))
        .collect::<BTreeMap<_, _>>();
    let mut selected = BTreeMap::new();
    for step in &controller.steps {
        let Some(capability_id) = step.capability_id.as_deref() else {
            continue;
        };
        let assessment = by_id.get(capability_id).ok_or_else(|| {
            CoreError::ExecutorUnavailable(
                "Reviewed controller capability is no longer current".into(),
            )
        })?;
        selected.insert(capability_id, (*assessment).clone());
    }
    Ok(selected.into_values().collect())
}

fn validate_procedure_action_binding(
    task: &crate::domain::Task,
    procedure: &crate::agency::ProcedureIr,
) -> CoreResult<()> {
    use crate::agency::ProcedureNodeKind;

    if task.actions.is_empty() || task.actions.len() > procedure.nodes.len() {
        return Err(CoreError::VerificationFailed(
            "Procedure task graph has an invalid node count".into(),
        ));
    }
    let nodes = procedure
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect::<BTreeMap<_, _>>();
    let mut action_ids = BTreeMap::new();
    for (action_id, state) in &task.actions {
        let node_id = state
            .proposal
            .metadata
            .get("procedure_node_id")
            .ok_or_else(|| {
                CoreError::VerificationFailed(
                    format!(
                        "Procedure task action {action_id} is missing its node binding (metadata keys: {})",
                        state
                            .proposal
                            .metadata
                            .keys()
                            .map(String::as_str)
                            .collect::<Vec<_>>()
                            .join(",")
                    ),
                )
            })?;
        if state.proposal.metadata.get("procedure_id") != Some(&procedure.id)
            || !nodes.contains_key(node_id.as_str())
            || action_ids.insert(node_id.as_str(), *action_id).is_some()
        {
            return Err(CoreError::VerificationFailed(
                "Procedure task action has a duplicate or mismatched node binding".into(),
            ));
        }
    }
    for (node_id, action_id) in &action_ids {
        let node = nodes.get(node_id).ok_or_else(|| {
            CoreError::VerificationFailed("Procedure task action names an unknown node".into())
        })?;
        let action = &task.actions[action_id];
        let node_has_stream = procedure.streams.iter().any(|channel| {
            channel.producer_node.as_str() == *node_id || channel.consumer_node.as_str() == *node_id
        });
        match (
            node_has_stream,
            action
                .proposal
                .metadata
                .get("procedure_stream_node")
                .map(String::as_str),
        ) {
            (true, Some("true")) | (false, None) => {}
            _ => {
                return Err(CoreError::VerificationFailed(
                    "Procedure action stream binding differs from its declared channels".into(),
                ));
            }
        }
        let ProcedureNodeKind::CapabilityCall { capability_id, .. } = &node.kind else {
            return Err(CoreError::ExecutorUnavailable(
                "Only capability-call procedures can bind to the ordinary task graph".into(),
            ));
        };
        let action_matches_node = if node_has_stream {
            native_file_stream_action_binding_matches(node_id, node, action, procedure)
        } else {
            matches!(
                &action.proposal.action,
                Action::SetApplicationControl { capability_id: action_capability, .. }
                    if action_capability == capability_id
            )
        };
        if !action_matches_node {
            return Err(CoreError::VerificationFailed(
                "Accepted procedure action differs from its capability node".into(),
            ));
        }
        let expected_dependencies = node
            .depends_on
            .iter()
            .map(|dependency| action_ids.get(dependency.as_str()).copied())
            .collect::<Option<BTreeSet<_>>>()
            .ok_or_else(|| {
                CoreError::VerificationFailed(
                    "A procedure action was accepted before its dependencies had task actions"
                        .into(),
                )
            })?;
        if task.dependencies.get(action_id) != Some(&expected_dependencies) {
            return Err(CoreError::VerificationFailed(
                "Accepted task dependencies differ from the procedure".into(),
            ));
        }
    }
    Ok(())
}

fn native_file_stream_action_binding_matches(
    node_id: &str,
    node: &crate::agency::ProcedureNode,
    action: &crate::domain::ActionState,
    procedure: &crate::agency::ProcedureIr,
) -> bool {
    use crate::agency::{ProcedureNodeKind, ProcedureValue, ValueBinding};
    use crate::domain::ExpectedOutcome;
    use crate::world_model::PortType;

    let ProcedureNodeKind::CapabilityCall {
        capability_id,
        input_bindings,
        ..
    } = &node.kind
    else {
        return false;
    };
    let metadata = &action.proposal.metadata;
    let bound_text = |name: &str| -> Option<&str> {
        match input_bindings.get(name)? {
            ValueBinding::Literal {
                value: ProcedureValue::Text(value),
                port,
            } if port.name == name && port.value_type == PortType::Text => Some(value),
            _ => None,
        }
    };
    let channel = procedure
        .streams
        .iter()
        .find(|channel| channel.producer_node == node_id || channel.consumer_node == node_id);
    let Some(channel) = channel else {
        return false;
    };
    if metadata.get("procedure_stream_channel_id") != Some(&channel.id)
        || metadata.get("procedure_stream_max_bytes").is_none()
    {
        return false;
    }
    let maximum_bytes = metadata
        .get("procedure_stream_max_bytes")
        .and_then(|value| value.parse::<u64>().ok());
    let Some(maximum_bytes) = maximum_bytes else {
        return false;
    };

    if channel.producer_node == node_id {
        let Some(source_path) = bound_text("path") else {
            return false;
        };
        let requested_max_bytes = match input_bindings.get("max_bytes") {
            Some(ValueBinding::Literal {
                value: ProcedureValue::Number(value),
                port,
            }) if port.name == "max_bytes" && port.value_type == PortType::Number => *value as u64,
            _ => return false,
        };
        let Action::ReadFile { path, max_bytes } = &action.proposal.action else {
            return false;
        };
        capability_id == "sage.local.read_file"
            && path == std::path::Path::new(source_path)
            && *max_bytes == requested_max_bytes
            && metadata.get("procedure_stream_output") == Some(&channel.producer_output)
            && metadata.get("procedure_stream_consumer_node") == Some(&channel.consumer_node)
            && matches!(
                &action.proposal.expected_outcome,
                ExpectedOutcome::FileReadMatchesStream {
                    path: expected_path,
                    channel_id,
                    producer_node,
                    output_port,
                    consumer_node,
                    maximum_bytes: outcome_maximum_bytes,
                } if expected_path == path
                    && channel_id == &channel.id
                    && producer_node == &channel.producer_node
                    && output_port == &channel.producer_output
                    && consumer_node == &channel.consumer_node
                    && *outcome_maximum_bytes == maximum_bytes
            )
    } else {
        let Some(destination_path) = bound_text("path") else {
            return false;
        };
        let overwrite = match input_bindings.get("overwrite") {
            Some(ValueBinding::Literal {
                value: ProcedureValue::Boolean(value),
                port,
            }) if port.name == "overwrite" && port.value_type == PortType::Boolean => *value,
            _ => return false,
        };
        let Action::WriteFile {
            path,
            content,
            overwrite: action_overwrite,
        } = &action.proposal.action
        else {
            return false;
        };
        capability_id == "sage.local.write_file"
            && path == std::path::Path::new(destination_path)
            && content.is_empty()
            && overwrite == *action_overwrite
            && metadata.get("procedure_stream_input") == Some(&channel.consumer_input)
            && metadata.get("procedure_stream_producer_node") == Some(&channel.producer_node)
            && matches!(
                &action.proposal.expected_outcome,
                ExpectedOutcome::FileMatchesStream {
                    path: expected_path,
                    channel_id,
                    producer_node,
                    maximum_bytes: outcome_maximum_bytes,
                } if expected_path == path
                    && channel_id == &channel.id
                    && producer_node == &channel.producer_node
                    && *outcome_maximum_bytes == maximum_bytes
            )
    }
}

fn prepare_application_controls(
    controls: Vec<ApplicationDiscoveryControl>,
) -> CoreResult<PreparedApplicationControls> {
    const MAX_CONTROLS: usize = 48;
    const ROLES: &[&str] = &[
        "button",
        "checkbox",
        "disclosure_triangle",
        "link",
        "menu_button",
        "menu_item",
        "popup_button",
        "radio_button",
        "slider",
        "switch",
        "tab",
    ];
    if controls.len() > MAX_CONTROLS {
        return Err(CoreError::VerificationFailed(
            "Native discovery exceeded its visible-control limit".into(),
        ));
    }
    let input_count = controls.len();
    let mut accepted = Vec::with_capacity(input_count);
    for control in controls {
        let Some(label) = safe_application_label(&control.label, 256) else {
            continue;
        };
        if control.id.len() != 64
            || !control
                .id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || !ROLES.contains(&control.role.as_str())
            || control.ancestors.len() > 4
        {
            continue;
        }
        let ancestors = control
            .ancestors
            .iter()
            .map(|ancestor| safe_application_label(ancestor, 64))
            .collect::<Option<Vec<_>>>();
        // An ancestor can contain document-specific text even when the
        // control itself is stable. Keep the control but omit that path.
        let ancestors = ancestors
            .filter(|values| {
                control
                    .ancestors
                    .iter()
                    .zip(values)
                    .all(|(raw, safe)| raw.trim() == safe)
            })
            .unwrap_or_default();
        accepted.push(ValidatedApplicationControl {
            semantic: ApplicationSemanticControl {
                id: control.id,
                role: control.role,
                label,
                enabled: control.enabled,
                ancestors,
            },
            value: control.value,
            step: control.step,
            minimum: control.minimum,
            maximum: control.maximum,
        });
    }
    accepted.sort_by(|left, right| left.semantic.id.cmp(&right.semantic.id));
    let mut counts = BTreeMap::<String, usize>::new();
    for control in &accepted {
        *counts.entry(control.semantic.id.clone()).or_default() += 1;
    }
    accepted.retain(|control| counts.get(&control.semantic.id) == Some(&1));
    let mut skipped_controls = input_count.saturating_sub(accepted.len());
    let mut truncated = false;
    loop {
        let semantic = accepted
            .iter()
            .map(|control| control.semantic.clone())
            .collect::<Vec<_>>();
        let interface_fingerprint =
            format!("{:x}", sha2::Sha256::digest(serde_json::to_vec(&semantic)?));
        let facts = application_control_facts(&accepted)?;
        if serde_json::to_vec(&facts)?.len() <= 30 * 1024 || accepted.is_empty() {
            return Ok(PreparedApplicationControls {
                controls: accepted,
                semantic_controls: semantic,
                facts,
                interface_fingerprint,
                skipped_controls,
                truncated,
            });
        }
        accepted.pop();
        skipped_controls = skipped_controls.saturating_add(1);
        truncated = true;
    }
}

fn application_control_facts(
    controls: &[ValidatedApplicationControl],
) -> CoreResult<Vec<crate::world_model::ObservedFact>> {
    let mut facts = Vec::with_capacity(controls.len() * 8);
    for accepted in controls {
        let control = &accepted.semantic;
        let subject = Some(control.id.clone());
        facts.push(crate::world_model::ObservedFact {
            name: "control.enabled".into(),
            subject: subject.clone(),
            value: crate::world_model::FactValue::Boolean(control.enabled),
        });
        facts.push(crate::world_model::ObservedFact {
            name: "control.label".into(),
            subject: subject.clone(),
            value: crate::world_model::FactValue::Text(control.label.clone()),
        });
        facts.push(crate::world_model::ObservedFact {
            name: "control.role".into(),
            subject: subject.clone(),
            value: crate::world_model::FactValue::Text(control.role.clone()),
        });
        if !control.ancestors.is_empty() {
            facts.push(crate::world_model::ObservedFact {
                name: "application.control.ancestors".into(),
                subject: subject.clone(),
                value: crate::world_model::FactValue::Text(serde_json::to_string(
                    &control.ancestors,
                )?),
            });
        }
        let value = match control.role.as_str() {
            "slider" => accepted
                .value
                .as_ref()
                .and_then(serde_json::Value::as_f64)
                .filter(|value| value.is_finite())
                .map(crate::world_model::FactValue::Number),
            "switch" | "checkbox" => accepted
                .value
                .as_ref()
                .and_then(|value| {
                    value.as_bool().or_else(|| match value.as_i64() {
                        Some(0) => Some(false),
                        Some(1) => Some(true),
                        _ => None,
                    })
                })
                .map(crate::world_model::FactValue::Boolean),
            _ => None,
        };
        if let Some(value) = value {
            facts.push(crate::world_model::ObservedFact {
                name: "control.value".into(),
                subject: subject.clone(),
                value,
            });
        }
        if control.role == "slider" {
            if let Some(step) = accepted
                .step
                .filter(|value| value.is_finite() && *value > 0.0)
            {
                facts.push(crate::world_model::ObservedFact {
                    name: "control.step".into(),
                    subject: subject.clone(),
                    value: crate::world_model::FactValue::Number(step),
                });
            }
            for (name, value) in [
                ("control.minimum", accepted.minimum),
                ("control.maximum", accepted.maximum),
            ] {
                if let Some(value) = value.filter(|value| value.is_finite()) {
                    facts.push(crate::world_model::ObservedFact {
                        name: name.into(),
                        subject: subject.clone(),
                        value: crate::world_model::FactValue::Number(value),
                    });
                }
            }
        }
    }
    facts.sort_by(|left, right| (&left.name, &left.subject).cmp(&(&right.name, &right.subject)));
    Ok(facts)
}

fn safe_application_label(value: &str, maximum_bytes: usize) -> Option<String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > maximum_bytes
        || value.chars().any(char::is_control)
        || redact_for_persistence(value) != value
    {
        return None;
    }
    Some(value.to_owned())
}

fn safe_browser_label(value: &str, maximum_bytes: usize) -> Option<String> {
    let value = value.trim();
    let digit_count = value.chars().filter(char::is_ascii_digit).count();
    let lower = value.to_ascii_lowercase();
    if value.is_empty()
        || value.len() > maximum_bytes
        || value.chars().any(char::is_control)
        || value.contains('@')
        || value.contains("://")
        || lower.starts_with("www.")
        || [
            "password",
            "passcode",
            "api key",
            "apikey",
            "authorization",
            "bearer",
            "secret",
            "token",
            "credit card",
            "card number",
        ]
        .iter()
        .any(|sensitive| lower.contains(sensitive))
        || digit_count >= 7
        || redact_for_persistence(value) != value
    {
        return None;
    }
    Some(value.to_owned())
}

fn prepare_browser_discovery(
    target: crate::browser_target::BrowserTarget,
    controls: Vec<BrowserDiscoveryControl>,
    truncated: bool,
    observed_at: chrono::DateTime<Utc>,
) -> CoreResult<PreparedBrowserDiscovery> {
    target.validate()?;
    if controls.len() > 28 {
        return Err(CoreError::VerificationFailed(
            "Browser discovery exceeded its control limit".into(),
        ));
    }

    let valid_roles = [
        "button",
        "link",
        "checkbox",
        "switch",
        "slider",
        "combobox",
        "listbox",
        "textbox",
        "searchbox",
        "menuitem",
        "menuitemcheckbox",
        "menuitemradio",
        "radio",
        "tab",
    ];
    let valid_kinds = [
        "button", "link", "checkbox", "switch", "slider", "select", "textbox", "menuitem", "radio",
        "tab",
    ];
    let mut occurrence_counts = BTreeMap::<String, u32>::new();
    let mut semantic_controls = Vec::new();
    let input_control_count = controls.len();
    for control in controls {
        if control.ancestors.len() > 2 {
            return Err(CoreError::VerificationFailed(
                "Browser discovery returned too many semantic ancestors".into(),
            ));
        }
        if !valid_roles.contains(&control.role.as_str())
            || !valid_kinds.contains(&control.kind.as_str())
            || control.role.len() > 48
            || control.kind.len() > 32
        {
            continue;
        }
        let Some(label) = safe_browser_label(&control.label, 160) else {
            continue;
        };
        let ancestors = control
            .ancestors
            .iter()
            .filter_map(|ancestor| safe_browser_label(ancestor, 64))
            .collect::<Vec<_>>();
        let anchor = serde_json::to_string(&(&control.role, &control.kind, &label, &ancestors))?;
        let occurrence = occurrence_counts.entry(anchor.clone()).or_default();
        let control_id = format!(
            "{:x}",
            sha2::Sha256::digest(serde_json::to_vec(&(anchor, *occurrence))?)
        );
        *occurrence = occurrence.saturating_add(1);
        semantic_controls.push(BrowserSemanticControl {
            id: control_id,
            role: control.role,
            kind: control.kind,
            label,
            enabled: control.enabled,
            ancestors,
        });
    }
    semantic_controls.sort_by(|left, right| left.id.cmp(&right.id));
    let interface_fingerprint = format!(
        "{:x}",
        sha2::Sha256::digest(serde_json::to_vec(&semantic_controls)?)
    );
    let target_fingerprint = format!(
        "{:x}",
        sha2::Sha256::digest(serde_json::to_vec(&(&target, &interface_fingerprint))?)
    );
    let document_identity = format!(
        "{:x}",
        sha2::Sha256::digest(serde_json::to_vec(&(
            target.tab_id,
            target.window_id,
            target.frame_id,
            &target.document_id,
            target.navigation_generation,
        ))?)
    );
    let system = crate::world_model::SystemDescriptor {
        id: Uuid::nil(),
        kind: crate::world_model::SystemKind::BrowserOrigin,
        key: target.origin.clone(),
        label: target.origin.clone(),
        fingerprint: target_fingerprint.clone(),
        revision: 0,
        updated_at: observed_at,
    };
    let mut facts = vec![
        crate::world_model::ObservedFact {
            name: "browser.document_identity".into(),
            subject: None,
            value: crate::world_model::FactValue::Identifier(document_identity),
        },
        crate::world_model::ObservedFact {
            name: "browser.interface_fingerprint".into(),
            subject: None,
            value: crate::world_model::FactValue::Identifier(interface_fingerprint.clone()),
        },
        crate::world_model::ObservedFact {
            name: "browser.origin".into(),
            subject: None,
            value: crate::world_model::FactValue::Identifier(target.origin),
        },
    ];
    for control in &semantic_controls {
        let subject = Some(control.id.clone());
        facts.push(crate::world_model::ObservedFact {
            name: "browser.control.enabled".into(),
            subject: subject.clone(),
            value: crate::world_model::FactValue::Boolean(control.enabled),
        });
        facts.push(crate::world_model::ObservedFact {
            name: "browser.control.kind".into(),
            subject: subject.clone(),
            value: crate::world_model::FactValue::Text(control.kind.clone()),
        });
        facts.push(crate::world_model::ObservedFact {
            name: "browser.control.label".into(),
            subject: subject.clone(),
            value: crate::world_model::FactValue::Text(control.label.clone()),
        });
        facts.push(crate::world_model::ObservedFact {
            name: "browser.control.role".into(),
            subject: subject.clone(),
            value: crate::world_model::FactValue::Text(control.role.clone()),
        });
        if !control.ancestors.is_empty() {
            facts.push(crate::world_model::ObservedFact {
                name: "browser.control.ancestors".into(),
                subject,
                value: crate::world_model::FactValue::Text(control.ancestors.join(" > ")),
            });
        }
    }
    facts.sort_by(|left, right| (&left.name, &left.subject).cmp(&(&right.name, &right.subject)));
    let observation = crate::world_model::ObservationEnvelope {
        id: Uuid::new_v4(),
        system_id: Uuid::nil(),
        session_id: None,
        worker_session: None,
        system_fingerprint: target_fingerprint,
        origin: crate::world_model::EvidenceOrigin::Browser,
        privacy: crate::contracts::Sensitivity::Private,
        observed_at,
        facts,
    };
    Ok(PreparedBrowserDiscovery {
        system,
        observation,
        interface_fingerprint,
        observed_controls: semantic_controls.len(),
        skipped_controls: input_control_count.saturating_sub(semantic_controls.len()),
        truncated,
    })
}

fn probe_observations(
    lease: &crate::world_model::ProbeLease,
    kind: crate::world_model::ProbeKind,
    readbacks: Vec<AdapterReadback>,
) -> CoreResult<(
    [crate::world_model::ObservationEnvelope; 3],
    crate::world_model::ProbeEvidence,
)> {
    if readbacks.len() != 3 {
        return Err(CoreError::VerificationFailed(
            "Probe did not return exactly three readbacks".into(),
        ));
    }
    let observations: Vec<_> = readbacks
        .into_iter()
        .map(|readback| {
            let value = match (kind, readback.value) {
                (
                    crate::world_model::ProbeKind::RestoreSliderValue,
                    serde_json::Value::Number(number),
                ) => number
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .map(crate::world_model::FactValue::Number),
                (
                    crate::world_model::ProbeKind::RestoreToggleState,
                    serde_json::Value::Bool(value),
                ) => Some(crate::world_model::FactValue::Boolean(value)),
                _ => None,
            }
            .ok_or_else(|| {
                CoreError::VerificationFailed(
                    "Native readback type differs from the approved probe".into(),
                )
            })?;
            let observed_at = chrono::DateTime::parse_from_rfc3339(&readback.observed_at)
                .map_err(|_| {
                    CoreError::VerificationFailed("Native readback timestamp is invalid".into())
                })?
                .to_utc();
            Ok(crate::world_model::ObservationEnvelope {
                id: Uuid::new_v4(),
                system_id: lease.system_id,
                session_id: Some(lease.session_id),
                worker_session: Some(lease.worker_session.clone()),
                system_fingerprint: lease.system_fingerprint.clone(),
                origin: crate::world_model::EvidenceOrigin::OperatingSystem,
                privacy: crate::contracts::Sensitivity::Private,
                observed_at,
                facts: vec![crate::world_model::ObservedFact {
                    name: "control.value".into(),
                    subject: Some(lease.control_id.clone()),
                    value,
                }],
            })
        })
        .collect::<CoreResult<_>>()?;
    let observations: [crate::world_model::ObservationEnvelope; 3] =
        observations.try_into().map_err(|_| {
            CoreError::VerificationFailed("Probe did not return three readbacks".into())
        })?;
    let evidence = crate::world_model::ProbeEvidence {
        before_observation: observations[0].id,
        changed_observation: observations[1].id,
        restored_observation: observations[2].id,
    };
    Ok((observations, evidence))
}

struct StreamedRun {
    task_id: Uuid,
    prefix_action: Action,
    release: tokio::sync::watch::Sender<bool>,
}

/// Ephemeral, task-owned procedure channels. These are never persisted or
/// transferred; only validated node endpoints can be taken, once, by their
/// matching procedure action.
struct ProcedureStreamRun {
    procedure_id: String,
    endpoints: crate::procedure_stream::ProcedureStreamEndpoints,
    cancellation: crate::procedure_stream::ProcedureStreamCancellation,
}

#[derive(Clone)]
struct ProcedureDispatchSubmission {
    prepared: crate::contracts::PreparedAction,
    grant: crate::capability::CapabilityGrant,
    implementation: String,
}

#[derive(Clone)]
enum ProcedureDispatchFailure {
    Cancelled,
    ApprovalRejected(String),
    PolicyDenied(String),
    PermissionRequired(String),
    CapabilityRejected(String),
    ExecutorUnavailable(String),
    VerificationFailed(String),
    Storage(String),
    SecretStore(String),
    InvalidAction(String),
    Other(String),
}

impl ProcedureDispatchFailure {
    fn from_error(error: &CoreError) -> Self {
        match error {
            CoreError::Cancelled => Self::Cancelled,
            CoreError::ApprovalRejected(message) => Self::ApprovalRejected(message.clone()),
            CoreError::PolicyDenied(message) => Self::PolicyDenied(message.clone()),
            CoreError::PermissionRequired(message) => Self::PermissionRequired(message.clone()),
            CoreError::CapabilityRejected(message) => Self::CapabilityRejected(message.clone()),
            CoreError::ExecutorUnavailable(message) => Self::ExecutorUnavailable(message.clone()),
            CoreError::VerificationFailed(message) => Self::VerificationFailed(message.clone()),
            CoreError::Storage(message) => Self::Storage(message.clone()),
            CoreError::SecretStore(message) => Self::SecretStore(message.clone()),
            CoreError::InvalidAction(message) => Self::InvalidAction(message.clone()),
            other => Self::Other(other.to_string()),
        }
    }

    fn into_error(self) -> CoreError {
        match self {
            Self::Cancelled => CoreError::Cancelled,
            Self::ApprovalRejected(message) => CoreError::ApprovalRejected(message),
            Self::PolicyDenied(message) => CoreError::PolicyDenied(message),
            Self::PermissionRequired(message) => CoreError::PermissionRequired(message),
            Self::CapabilityRejected(message) => CoreError::CapabilityRejected(message),
            Self::ExecutorUnavailable(message) => CoreError::ExecutorUnavailable(message),
            Self::VerificationFailed(message) => CoreError::VerificationFailed(message),
            Self::Storage(message) => CoreError::Storage(message),
            Self::SecretStore(message) => CoreError::SecretStore(message),
            Self::InvalidAction(message) => CoreError::InvalidAction(message),
            Self::Other(message) => CoreError::ExecutionFailed(message),
        }
    }
}

#[derive(Clone)]
struct ProcedureDispatchOutcome {
    failure: Option<ProcedureDispatchFailure>,
}

impl ProcedureDispatchOutcome {
    fn from_result(result: &CoreResult<()>) -> Self {
        Self {
            failure: result
                .as_ref()
                .err()
                .map(ProcedureDispatchFailure::from_error),
        }
    }

    fn result(self) -> CoreResult<()> {
        self.failure
            .map_or(Ok(()), |failure| Err(failure.into_error()))
    }
}

enum ProcedureDispatchWaveState {
    Collecting(BTreeMap<Uuid, ProcedureDispatchSubmission>),
    Committing,
    Finished,
}

struct ProcedureDispatchWave {
    task_id: Uuid,
    members: BTreeSet<Uuid>,
    state: std::sync::Mutex<ProcedureDispatchWaveState>,
    completed: tokio::sync::watch::Sender<Option<ProcedureDispatchOutcome>>,
}

impl ProcedureDispatchWave {
    fn new(task_id: Uuid, members: BTreeSet<Uuid>) -> Self {
        let (completed, _) = tokio::sync::watch::channel(None);
        Self {
            task_id,
            members,
            state: std::sync::Mutex::new(ProcedureDispatchWaveState::Collecting(BTreeMap::new())),
            completed,
        }
    }

    fn abort(&self, error: &CoreError) -> (bool, Vec<Uuid>) {
        let mut state = self.state.lock().expect("procedure dispatch wave poisoned");
        match &*state {
            ProcedureDispatchWaveState::Collecting(submissions) => {
                let submitted = submissions.keys().copied().collect();
                let outcome = ProcedureDispatchOutcome {
                    failure: Some(ProcedureDispatchFailure::from_error(error)),
                };
                *state = ProcedureDispatchWaveState::Finished;
                self.completed.send_replace(Some(outcome));
                (true, submitted)
            }
            ProcedureDispatchWaveState::Committing | ProcedureDispatchWaveState::Finished => {
                (false, Vec::new())
            }
        }
    }

    async fn submit(
        self: &Arc<Self>,
        core: &SageCore,
        action_id: Uuid,
        submission: ProcedureDispatchSubmission,
    ) -> CoreResult<()> {
        if submission.prepared.intent.proposal.task_id != self.task_id
            || submission.prepared.intent.proposal.id != action_id
            || !self.members.contains(&action_id)
        {
            core.capabilities.revoke_grant(submission.grant.id).await;
            return Err(CoreError::VerificationFailed(
                "Procedure dispatch submission does not belong to its registered cohort".into(),
            ));
        }

        let mut duplicate = false;
        let mut duplicate_invalidates_wave = false;
        let mut ready = None;
        let mut revoke = Vec::new();
        {
            let mut state = self.state.lock().expect("procedure dispatch wave poisoned");
            match &mut *state {
                ProcedureDispatchWaveState::Collecting(submissions) => {
                    if let std::collections::btree_map::Entry::Vacant(entry) =
                        submissions.entry(action_id)
                    {
                        entry.insert(submission.clone());
                        if submissions.len() == self.members.len() {
                            ready = Some(submissions.clone());
                            *state = ProcedureDispatchWaveState::Committing;
                        }
                    } else {
                        duplicate = true;
                        duplicate_invalidates_wave = true;
                        revoke.extend(submissions.keys().copied());
                    }
                }
                ProcedureDispatchWaveState::Committing | ProcedureDispatchWaveState::Finished => {
                    duplicate = true;
                }
            }
            if duplicate && duplicate_invalidates_wave {
                let outcome = ProcedureDispatchOutcome {
                    failure: Some(ProcedureDispatchFailure::VerificationFailed(
                        "Procedure action submitted its dispatch receipt twice".into(),
                    )),
                };
                *state = ProcedureDispatchWaveState::Finished;
                self.completed.send_replace(Some(outcome.clone()));
            }
        }

        if duplicate {
            for submitted_id in revoke {
                core.capabilities
                    .revoke_action(self.task_id, submitted_id)
                    .await;
            }
            core.capabilities.revoke_grant(submission.grant.id).await;
            return Err(CoreError::VerificationFailed(
                "Procedure action submitted its dispatch receipt twice".into(),
            ));
        }

        if let Some(submissions) = ready {
            let result = core
                .commit_procedure_dispatch_wave(self.task_id, &submissions)
                .await;
            let outcome = ProcedureDispatchOutcome::from_result(&result);
            if outcome.failure.is_some() {
                for (submitted_id, _) in submissions {
                    core.capabilities
                        .revoke_action(self.task_id, submitted_id)
                        .await;
                }
            }
            {
                let mut state = self.state.lock().expect("procedure dispatch wave poisoned");
                *state = ProcedureDispatchWaveState::Finished;
                self.completed.send_replace(Some(outcome.clone()));
            }
            result?;
        }

        let mut completed = self.completed.subscribe();
        loop {
            let outcome = { completed.borrow_and_update().clone() };
            if let Some(outcome) = outcome {
                if outcome.failure.is_some() {
                    core.capabilities
                        .revoke_action(self.task_id, action_id)
                        .await;
                }
                return outcome.result();
            }
            completed.changed().await.map_err(|_| {
                CoreError::VerificationFailed(
                    "Procedure dispatch wave closed without a durable result".into(),
                )
            })?;
        }
    }

    fn completion_receiver(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<ProcedureDispatchOutcome>> {
        self.completed.subscribe()
    }
}

type ProcedureDispatchWaveRegistry =
    Arc<std::sync::Mutex<HashMap<Uuid, Arc<ProcedureDispatchWave>>>>;

struct ProcedureDispatchWaveLease {
    registry: ProcedureDispatchWaveRegistry,
    wave: Arc<ProcedureDispatchWave>,
}

impl Drop for ProcedureDispatchWaveLease {
    fn drop(&mut self) {
        self.wave.abort(&CoreError::Cancelled);
        let mut registry = self
            .registry
            .lock()
            .expect("procedure dispatch wave registry poisoned");
        registry.retain(|action_id, wave| {
            !self.wave.members.contains(action_id) || !Arc::ptr_eq(wave, &self.wave)
        });
    }
}

enum ApprovalWait {
    Resolution(Result<ApprovalResolution, oneshot::error::RecvError>),
    ProcedureWaveFailed,
    ModelConfigurationChanged,
}

async fn wait_for_procedure_dispatch_wave(
    receiver: &mut tokio::sync::watch::Receiver<Option<ProcedureDispatchOutcome>>,
) {
    loop {
        let completed = { receiver.borrow_and_update().is_some() };
        if completed || receiver.changed().await.is_err() {
            return;
        }
    }
}

enum RunAuthority {
    Interactive {
        command: Option<crate::commands::SubmissionKey>,
    },
    Scheduled {
        expires_at: chrono::DateTime<Utc>,
    },
    Continued {
        previous: Box<Task>,
        owner: crate::runtime::RunSignal,
    },
}

struct RunSubmission {
    request: String,
    conversation_id: Option<Uuid>,
    task_id: Option<Uuid>,
    graph: Option<crate::domain::ActionGraph>,
    procedure: Option<crate::agency::ProcedureIr>,
    resources: Vec<crate::contracts::ResourceScope>,
    authority: RunAuthority,
    skill_lineages: Vec<(String, String, Vec<String>)>,
    streamed_prefix: Option<(Uuid, Action)>,
    model_check_revision: Option<u64>,
    folder_check: bool,
}

pub struct SageCore {
    config: CoreConfig,
    model: Arc<crate::model_configuration::ModelConfiguration>,
    secret_store: Arc<dyn SecretStore>,
    store: LocalStore,
    events: EventHub,
    tasks: RwLock<HashMap<Uuid, Task>>,
    pending_approvals: Mutex<HashMap<Uuid, PendingApproval>>,
    pending_questions: Mutex<HashMap<Uuid, PendingQuestion>>,
    control_changed: Notify,
    global_stop_generation: std::sync::atomic::AtomicU64,
    global_stop_in_progress: std::sync::atomic::AtomicBool,
    runtime: crate::runtime::RunRegistry,
    policy: PolicyEngine,
    capabilities: CapabilityBroker,
    compiler: ActionCompiler,
    availability: ExecutorAvailability,
    broker: ExecutionBroker,
    resolver: ResourceResolver,
    files: Arc<crate::execution::files::FileBroker>,
    documents: Arc<crate::document_cache::DocumentCache>,
    audio: Arc<crate::system_audio::AudioService>,
    observer: Arc<dyn Observer>,
    verifier: Verifier,
    pub adapters: Arc<AdapterBridge>,
    submission_lock: Mutex<()>,
    storage_unlock: Arc<Mutex<()>>,
    storage_hydrated: std::sync::atomic::AtomicBool,
    scheduler_lane: Mutex<()>,
    effect_ownership: crate::effect_ownership::EffectArbiter,
    execution_timings: std::sync::Mutex<crate::scheduling::Timings>,
    timing_persistence: crate::scheduling::TimingPersistence,
    pub(crate) application_preparations: std::sync::Mutex<crate::preparation::Applications>,
    streamed_runs: std::sync::Mutex<HashMap<Uuid, StreamedRun>>,
    procedure_streams: std::sync::Mutex<HashMap<Uuid, ProcedureStreamRun>>,
    procedure_dispatch_waves: ProcedureDispatchWaveRegistry,
    peer_identity: crate::peer_identity::PeerIdentityVault,
    pub(crate) companion_sessions: crate::companion_sessions::CompanionSessions,
    peer_discovery: crate::peer_discovery::PeerDiscoveryRuntime,
    peer_pairing_accept: tokio::sync::Mutex<()>,
    peer_dispatch_journal: tokio::sync::Mutex<Option<Arc<Mutex<sage_peer::PeerDispatchJournal>>>>,
    pending_peer_pairings: Mutex<HashMap<Uuid, PendingPeerPairing>>,
}

async fn revalidate_upnp_renderer(
    command: &sage_protocol::sage::ipc::v2::WorldModelCommand,
) -> CoreResult<sage_upnp_av::RendererCandidate> {
    if !command.json.is_empty() || !command.id.is_empty() {
        return Err(CoreError::InvalidAction(
            "Renderer observation must use its typed identity field".into(),
        ));
    }
    let requested = command
        .upnp_renderer_observation_target
        .as_ref()
        .ok_or_else(|| {
            CoreError::InvalidAction(
                "Renderer observation omitted its typed discovery identity".into(),
            )
        })?;
    if requested.unique_device_name.is_empty()
        || requested.unique_device_name.len() > 256
        || requested.description_sha256.len() != 64
        || !requested
            .description_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(CoreError::InvalidAction(
            "Renderer observation identity is malformed".into(),
        ));
    }
    let candidates = sage_upnp_av::discover_media_renderers(std::time::Duration::from_secs(2))
        .await
        .map_err(|error| {
            CoreError::ExecutorUnavailable(format!(
                "Private-LAN renderer revalidation failed: {error:#}"
            ))
        })?;
    candidates
        .into_iter()
        .find(|candidate| {
            candidate.unique_device_name() == requested.unique_device_name
                && candidate
                    .description_sha256()
                    .eq_ignore_ascii_case(&requested.description_sha256)
        })
        .ok_or_else(|| {
            CoreError::VerificationFailed(
                "The renderer changed or left the network. Discover it again before reading its state.".into(),
            )
        })
}

fn persist_renderer_protocol_info(
    store: &LocalStore,
    unique_device_name: &str,
    friendly_name: &str,
    description_sha256: &str,
    protocol_info: &sage_upnp_av::ProtocolInfoObservation,
) -> CoreResult<(Uuid, Uuid)> {
    if protocol_info.unique_device_name != unique_device_name
        || protocol_info.description_sha256 != description_sha256
        || protocol_info.sink.len() > 16
    {
        return Err(CoreError::VerificationFailed(
            "Renderer protocol evidence does not match its bounded discovery target".into(),
        ));
    }

    let now = protocol_info.observed_at;
    let identity_digest = format!("{:x}", sha2::Sha256::digest(unique_device_name.as_bytes()));
    let mut label = redact_for_persistence(friendly_name);
    if label.is_empty() || label.len() > 256 {
        label = format!("UPnP renderer {}", &identity_digest[..12]);
    }
    let system = store.observe_system(crate::world_model::SystemDescriptor {
        id: Uuid::nil(),
        kind: crate::world_model::SystemKind::Device,
        key: format!("upnp:renderer:{identity_digest}"),
        label,
        fingerprint: protocol_info.description_sha256.clone(),
        revision: 0,
        updated_at: now,
    })?;

    let mut facts = vec![crate::world_model::ObservedFact {
        name: "device.protocol_info.sink_count".into(),
        subject: None,
        value: crate::world_model::FactValue::Number(protocol_info.sink.len() as f64),
    }];
    for (index, entry) in protocol_info.sink.iter().enumerate() {
        let subject = Some(format!("sink-{index:02}"));
        for (name, value) in [
            ("device.protocol_info.sink.protocol", &entry.protocol),
            ("device.protocol_info.sink.network", &entry.network),
            (
                "device.protocol_info.sink.content_format",
                &entry.content_format,
            ),
            (
                "device.protocol_info.sink.additional_info",
                &entry.additional_info,
            ),
        ] {
            facts.push(crate::world_model::ObservedFact {
                name: name.into(),
                subject: subject.clone(),
                value: crate::world_model::FactValue::Text(value.clone()),
            });
        }
    }
    facts.sort_by(|left, right| (&left.name, &left.subject).cmp(&(&right.name, &right.subject)));
    let observation_id = Uuid::new_v4();
    store.record_world_observation(&crate::world_model::ObservationEnvelope {
        id: observation_id,
        system_id: system.id,
        session_id: None,
        worker_session: None,
        system_fingerprint: system.fingerprint,
        origin: crate::world_model::EvidenceOrigin::DeviceAdvertisement,
        privacy: crate::contracts::Sensitivity::Private,
        observed_at: now,
        facts,
    })?;
    Ok((system.id, observation_id))
}

impl std::fmt::Debug for SageCore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SageCore")
            .field("config", &self.config)
            .field("model", &self.model.descriptor().id)
            .finish_non_exhaustive()
    }
}

impl SageCore {
    pub fn new(config: CoreConfig, model: Arc<dyn ModelProvider>) -> CoreResult<Arc<Self>> {
        #[cfg(test)]
        let secrets = Arc::new(crate::secrets::testing::MemorySecretStore::default());
        #[cfg(not(test))]
        let secrets = Arc::new(FileSecretStore::open(&config.data_dir)?);
        Self::new_with_secret_store(config, model, secrets)
    }

    /// Returns a cancellation handle bound to the current execution generation
    /// for a task. It grants no execution authority and is intended for bounded
    /// adapters such as the peer-compute worker.
    pub fn peer_compute_cancellation(
        &self,
        task_id: Uuid,
    ) -> CoreResult<crate::peer_compute::PeerComputeCancellation> {
        Ok(self.runtime.current(task_id)?.peer_compute_cancellation())
    }

    pub fn new_with_secret_store(
        config: CoreConfig,
        model: Arc<dyn ModelProvider>,
        secret_store: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<Self>> {
        std::fs::create_dir_all(&config.data_dir)?;
        std::fs::create_dir_all(&config.recovery_dir)?;
        #[cfg(not(test))]
        let store = LocalStore::deferred(&config.database_path)?;
        #[cfg(test)]
        let store =
            LocalStore::open_encrypted(&config.database_path, &SecretBytes::new(vec![17; 32]))?;
        store.migrate_knowledge()?;
        store.migrate_workflows()?;
        store.migrate_world_model()?;
        let tasks = store
            .load_tasks(true)?
            .into_iter()
            .map(|task| (task.id, task))
            .collect();
        let runtime = crate::runtime::RunRegistry::default();
        let capabilities = CapabilityBroker::with_runtime(runtime.clone());
        let mut broker = ExecutionBroker::new(capabilities.clone());
        let adapters = Arc::new(AdapterBridge::new(store.clone()));
        let files = Arc::new(crate::execution::files::FileBroker::default());
        let documents = Arc::new(crate::document_cache::DocumentCache::default());
        let audio = Arc::new(crate::system_audio::AudioService::default());
        let model = crate::model_configuration::ModelConfiguration::new(
            store.clone(),
            secret_store.clone(),
            model,
        )?;
        let mut resolver = ResourceResolver::platform_default(config.data_dir.clone())?;
        resolver.protect_paths(&config.protected_paths)?;
        let peer_identity = crate::peer_identity::PeerIdentityVault::new(secret_store.clone());
        broker.register(Arc::new(
            NativeExecutor::new(
                config.recovery_dir.clone(),
                adapters.clone(),
                files.clone(),
                store.clone(),
            )
            .with_document_cache(documents.clone())
            .with_audio(audio.clone())
            .with_models(model.clone())
            .with_peer_identity(peer_identity.clone())
            .with_schedule_resolver(resolver.clone()),
        ));
        broker.register(Arc::new(BrowserExecutor(adapters.clone())));
        // Installing a binary cannot enable a domain. VM execution and signed
        // privileged handlers need independently qualified feature manifests.
        let availability = ExecutorAvailability {
            browser_dom: false,
            accessibility: false,
            ..ExecutorAvailability::default()
        };

        let storage_hydrated = std::sync::atomic::AtomicBool::new(!store.is_locked());
        let mut execution_timings = crate::scheduling::Timings::default();
        execution_timings.restore(store.load_execution_timings()?);
        let timing_persistence = crate::scheduling::TimingPersistence::new(store.clone());
        let companion_sessions = crate::companion_sessions::CompanionSessions::new(config.data_dir.clone());
        Ok(Arc::new(Self {
            config,
            model: model.clone(),
            secret_store,
            store: store.clone(),
            events: EventHub::default(),
            tasks: RwLock::new(tasks),
            pending_approvals: Mutex::new(HashMap::new()),
            pending_questions: Mutex::new(HashMap::new()),
            control_changed: Notify::new(),
            global_stop_generation: std::sync::atomic::AtomicU64::new(0),
            global_stop_in_progress: std::sync::atomic::AtomicBool::new(false),
            runtime,
            policy: PolicyEngine,
            capabilities,
            compiler: ActionCompiler,
            availability,
            broker,
            resolver,
            files,
            documents,
            observer: Arc::new(crate::memory_control::MemoryObserver {
                store: store.clone(),
                inner: Arc::new(crate::device_control::DevicePreferencesObserver {
                    store: store.clone(),
                    inner: Arc::new(crate::schedule_control::ScheduleObserver {
                        store: store.clone(),
                        inner: Arc::new(crate::model_control::ModelSettingsObserver {
                            models: model.clone(),
                            inner: Arc::new(crate::conversation_control::ConversationObserver {
                                store: store.clone(),
                                inner: Arc::new(crate::system_audio::AudioObserver {
                                    audio: audio.clone(),
                                    inner: Arc::new(PlatformObserver(adapters.clone())),
                                }),
                            }),
                        }),
                    }),
                }),
            }),
            audio,
            verifier: Verifier,
            adapters,
            submission_lock: Mutex::new(()),
            storage_unlock: Arc::new(Mutex::new(())),
            storage_hydrated,
            scheduler_lane: Mutex::new(()),
            effect_ownership: crate::effect_ownership::EffectArbiter::default(),
            execution_timings: std::sync::Mutex::new(execution_timings),
            timing_persistence,
            application_preparations: Default::default(),
            streamed_runs: Default::default(),
            procedure_streams: Default::default(),
            procedure_dispatch_waves: Arc::new(Default::default()),
            peer_identity,
            companion_sessions,
            peer_discovery: crate::peer_discovery::PeerDiscoveryRuntime::default(),
            peer_pairing_accept: tokio::sync::Mutex::new(()),
            peer_dispatch_journal: tokio::sync::Mutex::new(None),
            pending_peer_pairings: Mutex::new(HashMap::new()),
        }))
    }

    /// Load Sage's stable peer signing identity for an explicit pairing flow.
    /// The seed remains in the configured operating-system secret store; the
    /// synchronous key-store call runs on the blocking pool.
    pub async fn local_peer_identity(&self) -> CoreResult<sage_peer::DeviceIdentity> {
        let vault = self.peer_identity.clone();
        tokio::task::spawn_blocking(move || vault.load_or_create())
            .await
            .map_err(|_| CoreError::SecretStore("peer identity worker exited".into()))?
    }

    /// Perform a user-requested, bounded signed LAN discovery scan. Results
    /// are untrusted candidates; this operation never establishes peer trust.
    pub async fn discover_peer_candidates(
        &self,
        interface: Option<std::net::Ipv4Addr>,
        duration: Duration,
    ) -> CoreResult<crate::peer_discovery::PeerDiscoverySnapshot> {
        if !(crate::peer_discovery::PEER_DISCOVERY_MIN_SCAN
            ..=crate::peer_discovery::PEER_DISCOVERY_MAX_SCAN)
            .contains(&duration)
        {
            return Err(CoreError::InvalidAction(
                "Peer discovery scan must be between 100 ms and 5 seconds".into(),
            ));
        }
        self.peer_discovery
            .scan(interface, duration, || self.local_peer_identity())
            .await
    }

    /// Accept one pairing attempt on Core's retained, interface-bound peer
    /// listener. Discovery only initializes the endpoint; this method returns
    /// a trusted stream only after the existing signed QR protocol and the
    /// caller's local identity/code confirmation both succeed.
    pub async fn accept_discovered_peer_pairing<F, Fut>(
        &self,
        io_timeout: Duration,
        confirm_peer: F,
    ) -> CoreResult<sage_peer::PairedPeerStream<tokio::net::TcpStream>>
    where
        F: FnOnce(sage_peer::PublicPeerIdentity, String) -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let _accept_owner = self
            .peer_pairing_accept
            .try_lock()
            .map_err(|_| CoreError::Busy("A Sage peer pairing accept is already active".into()))?;
        let listener = self.peer_discovery.pairing_listener().await?;
        self.accept_peer_pairing_inner(&listener, io_timeout, confirm_peer)
            .await
    }

    /// Re-announce Core's already initialized listener with a fresh, short
    /// discovery TTL while a local pairing invitation remains visible.
    pub async fn announce_peer_pairing_endpoint(&self) -> CoreResult<()> {
        self.peer_discovery.announce().await
    }

    /// Resolve a peer ID only through a current signed candidate in Core's
    /// bounded volatile cache. This returns an untrusted TCP stream; QR
    /// transcript confirmation must still run before persisting any trust.
    pub async fn connect_discovered_peer_candidate(
        &self,
        peer_id: [u8; 32],
        connect_timeout: Duration,
    ) -> CoreResult<tokio::net::TcpStream> {
        self.peer_discovery
            .connect_peer(sage_peer::PeerId::from_bytes(peer_id), connect_timeout)
            .await
    }

    /// Open Core's single durable peer-dispatch fence after protected storage
    /// is unlocked. The OS-stored integrity key never leaves the key vault;
    /// this cached exclusive journal is shared by peer workers in this Core.
    pub async fn open_peer_dispatch_journal(
        &self,
    ) -> CoreResult<Arc<Mutex<sage_peer::PeerDispatchJournal>>> {
        if self.store.is_locked() {
            return Err(CoreError::PermissionRequired(
                "Protected storage must be unlocked before peer compute".into(),
            ));
        }

        let mut journal_slot = self.peer_dispatch_journal.lock().await;
        if let Some(journal) = journal_slot.as_ref() {
            return Ok(Arc::clone(journal));
        }

        let vault = self.peer_identity.clone();
        let path = self.config.recovery_dir.join("peer-dispatch.journal");
        let journal = tokio::task::spawn_blocking(move || vault.open_dispatch_journal(path))
            .await
            .map_err(|_| CoreError::Storage("peer journal worker exited".into()))??;
        let journal = Arc::new(Mutex::new(journal));
        *journal_slot = Some(Arc::clone(&journal));
        Ok(journal)
    }

    /// Create a bounded, expiring QR invitation. The pending ephemeral state
    /// remains in Core memory and cannot be replayed after completion or expiry.
    pub async fn create_peer_pairing_invitation(&self) -> CoreResult<PeerPairingInvitation> {
        let now = peer_unix_time_seconds()?;
        {
            let mut pending = self.pending_peer_pairings.lock().await;
            pending.retain(|_, entry| entry.expires_at_unix_seconds > now);
            if pending.len() >= MAX_PENDING_PEER_PAIRINGS {
                return Err(CoreError::Busy(
                    "Too many peer-pairing invitations are already pending".into(),
                ));
            }
        }

        let identity = self.local_peer_identity().await?;
        let (qr, pending_state) =
            sage_peer::create_pairing_invitation(&identity, now, PEER_PAIRING_INVITATION_LIFETIME)
                .map_err(|error| CoreError::Protocol(format!("Peer invitation failed: {error}")))?;
        let id = Uuid::from_bytes(qr.pairing_id());
        let expires_at_unix_seconds = qr.expires_at_unix_seconds();
        let qr_payload = qr.to_payload();

        let mut pending = self.pending_peer_pairings.lock().await;
        pending.retain(|_, entry| entry.expires_at_unix_seconds > now);
        if pending.len() >= MAX_PENDING_PEER_PAIRINGS {
            return Err(CoreError::Busy(
                "Too many peer-pairing invitations are already pending".into(),
            ));
        }
        pending.insert(
            id,
            PendingPeerPairing {
                pending: pending_state,
                expires_at_unix_seconds,
            },
        );
        Ok(PeerPairingInvitation {
            id,
            qr_payload: Zeroizing::new(qr_payload),
            expires_at_unix_seconds,
        })
    }

    /// Revoke an unused local pairing invitation and erase its ephemeral key
    /// material. Paired trust is unaffected; this only closes the pending QR.
    pub async fn cancel_peer_pairing_invitation(&self, invitation_id: Uuid) -> bool {
        self.pending_peer_pairings
            .lock()
            .await
            .remove(&invitation_id)
            .is_some()
    }

    /// Complete the QR owner side over an already-connected stream. The
    /// callback must wait for explicit local comparison and approval of the
    /// verified peer identity and authentication code.
    pub async fn complete_peer_pairing<S, F, Fut>(
        &self,
        invitation_id: Uuid,
        stream: S,
        io_timeout: Duration,
        confirm_peer: F,
    ) -> CoreResult<sage_peer::PairedPeerStream<S>>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        F: FnOnce(sage_peer::PublicPeerIdentity, String) -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        self.complete_peer_pairing_with_selector(
            invitation_id,
            stream,
            io_timeout,
            None,
            confirm_peer,
        )
        .await
    }

    async fn complete_peer_pairing_with_selector<S, F, Fut>(
        &self,
        invitation_id: Uuid,
        stream: S,
        io_timeout: Duration,
        selected_pairing_id: Option<[u8; 16]>,
        confirm_peer: F,
    ) -> CoreResult<sage_peer::PairedPeerStream<S>>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        F: FnOnce(sage_peer::PublicPeerIdentity, String) -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        if selected_pairing_id.is_some_and(|selected| Uuid::from_bytes(selected) != invitation_id) {
            return Err(CoreError::InvalidAction(
                "Peer connection selected a different pairing invitation".into(),
            ));
        }
        let pending_state = {
            let mut pending = self.pending_peer_pairings.lock().await;
            pending.remove(&invitation_id).ok_or_else(|| {
                CoreError::InvalidAction("Peer invitation is missing or already used".into())
            })?
        };
        if pending_state.expires_at_unix_seconds <= peer_unix_time_seconds()? {
            return Err(CoreError::Timeout("Peer invitation expired".into()));
        }
        let identity = self.local_peer_identity().await?;
        let paired = match selected_pairing_id {
            Some(selected_pairing_id) => {
                sage_peer::pair_as_initiator_after_selector(
                    stream,
                    selected_pairing_id,
                    pending_state.pending,
                    &identity,
                    io_timeout,
                    confirm_peer,
                )
                .await
            }
            None => {
                sage_peer::pair_as_initiator(
                    stream,
                    pending_state.pending,
                    &identity,
                    io_timeout,
                    confirm_peer,
                )
                .await
            }
        }
        .map_err(peer_pairing_error)?;
        self.persist_peer_trust(&paired.outcome).await?;
        Ok(paired)
    }

    /// Accept one already-admitted TCP connection and route its fixed selector
    /// to the exact pending QR invitation before beginning authenticated
    /// pairing. The listener remains caller-owned so native interface policy
    /// and listener lifetime stay explicit.
    pub async fn accept_peer_pairing<F, Fut>(
        &self,
        listener: &tokio::net::TcpListener,
        io_timeout: Duration,
        confirm_peer: F,
    ) -> CoreResult<sage_peer::PairedPeerStream<tokio::net::TcpStream>>
    where
        F: FnOnce(sage_peer::PublicPeerIdentity, String) -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let _accept_owner = self
            .peer_pairing_accept
            .try_lock()
            .map_err(|_| CoreError::Busy("A Sage peer pairing accept is already active".into()))?;
        self.accept_peer_pairing_inner(listener, io_timeout, confirm_peer)
            .await
    }

    async fn accept_peer_pairing_inner<F, Fut>(
        &self,
        listener: &tokio::net::TcpListener,
        io_timeout: Duration,
        confirm_peer: F,
    ) -> CoreResult<sage_peer::PairedPeerStream<tokio::net::TcpStream>>
    where
        F: FnOnce(sage_peer::PublicPeerIdentity, String) -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        if !(Duration::from_millis(1)..=Duration::from_secs(60)).contains(&io_timeout) {
            return Err(CoreError::InvalidAction(
                "Peer-pairing timeout is outside its supported bound".into(),
            ));
        }
        let (mut stream, _) = timeout(io_timeout, listener.accept())
            .await
            .map_err(|_| CoreError::Timeout("Peer-pairing accept timed out".into()))?
            .map_err(|error| CoreError::Protocol(format!("Peer-pairing accept failed: {error}")))?;
        use tokio::io::AsyncReadExt as _;
        let selector = timeout(io_timeout, async {
            let mut selector = [0_u8; 20];
            stream.read_exact(&mut selector).await?;
            Ok::<_, std::io::Error>(selector)
        })
        .await
        .map_err(|_| CoreError::Timeout("Peer-pairing selector timed out".into()))?
        .map_err(|error| CoreError::Protocol(format!("Peer-pairing selector failed: {error}")))?;
        let pairing_id = sage_peer::pairing_id_from_selector(&selector).map_err(|error| {
            CoreError::Protocol(format!("Peer-pairing selector is invalid: {error}"))
        })?;
        self.complete_peer_pairing_with_selector(
            Uuid::from_bytes(pairing_id),
            stream,
            io_timeout,
            Some(pairing_id),
            confirm_peer,
        )
        .await
    }

    /// Complete the scanned-device side from a QR payload over an already-
    /// connected stream. Both callbacks must require explicit local approval.
    pub async fn complete_peer_pairing_from_qr<S, F, Fut, G, FutG>(
        &self,
        stream: S,
        qr_payload: &str,
        io_timeout: Duration,
        confirm_inviter: F,
        confirm_code: G,
    ) -> CoreResult<sage_peer::PairedPeerStream<S>>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        F: FnOnce(sage_peer::PublicPeerIdentity) -> Fut,
        Fut: std::future::Future<Output = bool>,
        G: FnOnce(sage_peer::PublicPeerIdentity, String) -> FutG,
        FutG: std::future::Future<Output = bool>,
    {
        let qr = sage_peer::PairingQr::from_payload(qr_payload)
            .map_err(|error| CoreError::Protocol(format!("Peer QR is invalid: {error}")))?;
        let identity = self.local_peer_identity().await?;
        let paired = sage_peer::pair_as_responder(
            stream,
            qr,
            &identity,
            io_timeout,
            confirm_inviter,
            confirm_code,
        )
        .await
        .map_err(peer_pairing_error)?;
        self.persist_peer_trust(&paired.outcome).await?;
        Ok(paired)
    }

    async fn persist_peer_trust(&self, outcome: &sage_peer::PairingOutcome) -> CoreResult<()> {
        if outcome.local_peer_id == outcome.trusted_peer.peer_id() {
            return Err(CoreError::AuthenticationFailed);
        }
        let vault = self.peer_identity.clone();
        let identity = outcome.trusted_peer;
        let root_key = outcome.trust_material.copy_for_key_store();
        tokio::task::spawn_blocking(move || vault.store_peer_trust(identity, root_key))
            .await
            .map_err(|_| CoreError::SecretStore("peer trust worker exited".into()))?
    }

    pub async fn paired_peer_identity(
        &self,
        peer_id: sage_peer::PeerId,
    ) -> CoreResult<Option<sage_peer::PublicPeerIdentity>> {
        let vault = self.peer_identity.clone();
        tokio::task::spawn_blocking(move || vault.load_peer_identity(peer_id))
            .await
            .map_err(|_| CoreError::SecretStore("paired-peer lookup worker exited".into()))?
    }

    pub async fn device_directory_command(&self, command:sage_protocol::sage::ipc::v2::DeviceDirectoryCommand) -> CoreResult<crate::companion_devices::DeviceDirectory> {
        use sage_protocol::sage::ipc::v2::device_directory_command::Operation;
        match command.operation {
            Some(Operation::List(true))=>self.store.device_directory(),
            Some(Operation::Save(save))=>{
                if save.profile_json.is_empty() || save.profile_json.len()>4096 {
                    return Err(CoreError::InvalidAction("Device profile exceeds its input bound".into()));
                }
                let profile:crate::companion_devices::DeviceProfileInput=serde_json::from_slice(&save.profile_json)?;
                profile.validate()?;
                if let crate::companion_devices::ShareRoute::Companion{peer_id}=&profile.route {
                    let peer_id=crate::companion_devices::parse_peer_id(peer_id)?;
                    if self.paired_peer_identity(peer_id).await?.is_none() {
                        return Err(CoreError::PermissionRequired("Pair and confirm this device before saving a companion route. A name or address is not a paired identity.".into()));
                    }
                }
                self.store.save_device_profile(save.expected_revision,profile)
            }
            _=>Err(CoreError::Protocol("Choose list or an explicit device preference update".into())),
        }
    }

    /// Remove the locally stored identity and pairing root for this peer.
    /// Existing network sessions are owned by their caller and must be closed
    /// separately; this method prevents future lookups from recovering trust.
    pub async fn forget_paired_peer(&self, peer_id: sage_peer::PeerId) -> CoreResult<()> {
        self.companion_sessions.stop_peer(peer_id);
        let vault = self.peer_identity.clone();
        tokio::task::spawn_blocking(move || vault.delete_peer_trust(peer_id))
            .await
            .map_err(|_| CoreError::SecretStore("paired-peer removal worker exited".into()))?
    }

    pub(crate) fn companion_generation(&self) -> u64 {
        self.global_stop_generation.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn check_companion_admission(&self, generation: u64) -> CoreResult<()> {
        self.check_global_stop(generation)
    }

    pub(crate) async fn native_companion_file(&self, path: std::path::PathBuf) -> CoreResult<std::fs::File> {
        if path.as_os_str().len() > 4096 || path.to_str().is_none_or(|text| text.chars().any(char::is_control)) {
            return Err(CoreError::InvalidAction("Selected sharing path exceeds its bound".into()));
        }
        let resolver = self.resolver.clone();
        tokio::task::spawn_blocking(move || {
            resolver.prepare_native_selected_read(&path)?;
            crate::execution::files::PinnedPath::open(&path)?.native_transfer_handle(sage_companion::MAX_FILE_BYTES)
        }).await.map_err(|_| CoreError::ExecutionFailed("Sharing file preparation worker exited".into()))?
    }

    pub(crate) async fn native_companion_export(&self, source:std::fs::File, destination:std::path::PathBuf, bytes:u64, sha256:String, control:sage_companion::TransferControl)->CoreResult<()> {
        let resolver=self.resolver.clone();
        if destination.as_os_str().len()>4096 || destination.to_str().is_none_or(|path|path.chars().any(char::is_control)) {return Err(CoreError::InvalidAction("Selected save path exceeds its bound".into()));}
        tokio::task::spawn_blocking(move||{
            let parent=destination.parent().ok_or_else(||CoreError::InvalidAction("Choose a destination folder".into()))?;
            resolver.validate_scope_root(parent)?;
            crate::execution::files::PinnedPath::open(&destination)?.native_transfer_copy_from(source,bytes,&sha256,&control)
        }).await.map_err(|_|CoreError::ExecutionFailed("Sharing export worker exited before its result was confirmed".into()))?
    }

    pub async fn unlock_storage(self: &Arc<Self>) -> CoreResult<()> {
        self.unlock_storage_with_timeout(STORAGE_UNLOCK_RESPONSE_TIMEOUT)
            .await
    }

    async fn unlock_storage_with_timeout(self: &Arc<Self>, deadline: Duration) -> CoreResult<()> {
        timeout(deadline, self.unlock_storage_owned()).await.map_err(|_| {
            CoreError::Timeout("Local storage is taking longer than expected. Refresh to check the accepted request; it can finish in the background.".into())
        })?
    }

    async fn unlock_storage_owned(self: &Arc<Self>) -> CoreResult<()> {
        let guard = self.storage_unlock.clone().lock_owned().await;
        if self
            .storage_hydrated
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(());
        }
        let core = self.clone();
        // The accepted unlock owns the lane through cache hydration even if
        // its UI disconnects. At most one credential job exists; no blocking
        // credential call occupies an async executor or the intent/control lane.
        tokio::spawn(async move {
            let _guard = guard;
            let store = core.store.clone();
            let secrets = core.secret_store.clone();
            let models = core.model.clone();
            let (tasks, timings) = tokio::task::spawn_blocking(move || {
                store.unlock(secrets.as_ref())?;
                // Malformed model settings disable model use, while scoped
                // deterministic tasks and protected history remain usable.
                let _ = models.restore();
                Ok::<_, CoreError>((store.load_tasks(true)?, store.load_execution_timings()?))
            })
            .await
            .map_err(|_| CoreError::SecretStore("Protected storage worker exited".into()))??;
            *core.tasks.write().await = tasks.into_iter().map(|task| (task.id, task)).collect();
            core.execution_timings
                .lock()
                .expect("timings poisoned")
                .restore(timings);
            core.storage_hydrated
                .store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        })
        .await
        .map_err(|_| CoreError::SecretStore("Protected storage hydration exited".into()))?
    }

    pub fn events(&self) -> &EventHub {
        &self.events
    }

    async fn checkpoint_audit(&self) -> CoreResult<()> {
        let store = self.store.clone();
        let secrets = self.secret_store.clone();
        tokio::task::spawn_blocking(move || store.checkpoint_audit(secrets.as_ref()))
            .await
            .map_err(|_| CoreError::SecretStore("Audit checkpoint worker exited".into()))?
    }

    pub fn model_configuration(&self) -> &Arc<crate::model_configuration::ModelConfiguration> {
        &self.model
    }

    /// Content-free counters for local diagnostics and latency measurements.
    pub fn document_cache_stats(&self) -> crate::document_cache::DocumentCacheStats {
        self.documents.stats()
    }

    /// Build an advisory skill-branch proposal only for a typed, explicit
    /// current-reference request. This path uses no planner and stores no
    /// captured reference; choosing a proposal only fills the composer.
    pub(crate) async fn contextual_routine_suggestion(
        &self,
        request: &str,
    ) -> CoreResult<Option<crate::learning::ContextualRoutineSuggestion>> {
        if !crate::context::should_capture_live_reference(request, false, false) {
            return Ok(None);
        }
        let store = self.store.clone();
        let families = tokio::task::spawn_blocking(move || store.routine_families())
            .await
            .map_err(|_| CoreError::Storage("Routine suggestion lookup worker exited".into()))??;
        if families.is_empty() {
            return Ok(None);
        }
        let kind = crate::context::live_reference_kind(request);
        let include_page_text = crate::context::requests_page_text(request);
        let observed = self.adapters.reference(include_page_text, kind, None).await;
        let reference = crate::context::bind_live_reference_kind(
            crate::context::select_live_reference(observed),
            kind,
        );
        Ok(crate::learning::contextual_branch_suggestion(
            request, &reference, &families,
        ))
    }

    pub(crate) async fn worker_received_cancellation(
        &self,
        request_id: String,
        binding: crate::execution::bridge::EffectBinding,
    ) -> CoreResult<()> {
        self.project_worker_receipt(
            binding.task_id,
            &crate::receipts::ReceiptKey {
                request_id,
                kind: crate::receipts::ReceiptKind::CancelAcknowledged,
            },
        )
        .await
    }

    pub(crate) async fn record_late_adapter_result(
        &self,
        late: crate::execution::bridge::LateAdapterResult,
    ) -> CoreResult<()> {
        let Some(binding) = late.binding else {
            self.settle_late_probe_result(&late)?;
            return Ok(());
        };
        self.project_worker_receipt(
            binding.task_id,
            &crate::receipts::ReceiptKey {
                request_id: late.response.request_id,
                kind: if late.never_sent {
                    crate::receipts::ReceiptKind::NeverSent
                } else {
                    crate::receipts::ReceiptKind::Response
                },
            },
        )
        .await
    }

    fn settle_late_probe_result(
        &self,
        late: &crate::execution::bridge::LateAdapterResult,
    ) -> CoreResult<()> {
        if late.never_sent || !late.response.success {
            return Ok(());
        }
        let Ok(lease_id) = Uuid::parse_str(&late.response.request_id) else {
            return Ok(());
        };
        let Some(lease) = self.store.dispatched_probe_lease(lease_id)? else {
            return Ok(());
        };
        if late.session != lease.worker_session {
            return Err(CoreError::VerificationFailed(
                "Late probe receipt came from a different authenticated worker".into(),
            ));
        }
        let target = crate::application_target::ApplicationTarget::from_wire(
            late.response.application_target.as_ref().ok_or_else(|| {
                CoreError::VerificationFailed(
                    "Late probe receipt omitted its signed application identity".into(),
                )
            })?,
        )?;
        if target.code_digest != lease.system_fingerprint
            || late.response.observed_process_id != lease.expected_process_id
        {
            return Err(CoreError::VerificationFailed(
                "Late probe receipt belongs to a different application identity".into(),
            ));
        }
        let mut value: serde_json::Value = serde_json::from_str(&late.response.json)?;
        let object = value.as_object_mut().ok_or_else(|| {
            CoreError::Protocol("Late native probe receipt has an invalid result schema".into())
        })?;
        object.insert("application_target".into(), serde_json::to_value(target)?);
        object.insert(
            "observed_process_id".into(),
            json!(late.response.observed_process_id),
        );
        let response: AdapterProbeResponse = serde_json::from_value(value)?;
        if response.application_target.code_digest != lease.system_fingerprint
            || response.observed_process_id != late.response.observed_process_id
            || response.control_id != lease.control_id
            || !response.restoration_verified
        {
            return Err(CoreError::VerificationFailed(
                "Late probe receipt did not verify the exact approved control and restoration"
                    .into(),
            ));
        }
        let session = self
            .store
            .learning_session(lease.session_id)?
            .ok_or_else(|| CoreError::PermissionRequired("Probe session was removed".into()))?;
        if session.worker_session != lease.worker_session
            || session.permitted_probes.get(&lease.control_id) != Some(&lease.kind)
        {
            return Err(CoreError::VerificationFailed(
                "Late probe receipt no longer matches its exact approval".into(),
            ));
        }
        let (observations, evidence) =
            probe_observations(&lease, lease.kind, response.observations)?;
        self.store
            .record_probe_observations(lease.id, &observations, Utc::now())?;
        self.store.complete_probe(lease.id, &evidence, Utc::now())
    }

    async fn project_worker_receipt(
        &self,
        task_id: Uuid,
        key: &crate::receipts::ReceiptKey,
    ) -> CoreResult<()> {
        let mut tasks = self.tasks.write().await;
        let task = tasks
            .get(&task_id)
            .cloned()
            .ok_or_else(|| CoreError::TaskNotFound(task_id.to_string()))?;
        if let Some((task, event)) = self.store.commit_worker_receipt_projection(task, key)? {
            tasks.insert(task_id, task);
            self.events.publish(event);
        }
        Ok(())
    }

    async fn reconcile_task_worker_receipts(&self, task_id: Uuid) -> CoreResult<()> {
        loop {
            let pending = self.store.pending_worker_receipts(Some(task_id))?;
            if pending.is_empty() {
                return Ok(());
            }
            for (_, key) in pending {
                self.project_worker_receipt(task_id, &key).await?;
            }
        }
    }

    pub async fn snapshot(&self, include_completed: bool) -> StateSnapshot {
        let mut tasks: Vec<_> = self
            .tasks
            .read()
            .await
            .values()
            .filter(|task| include_completed || !task.status.is_terminal())
            .cloned()
            .collect();
        for task in &mut tasks {
            self.runtime.project_pending_stop(task);
        }
        tasks.sort_by_key(|task| std::cmp::Reverse(task.updated_at));
        StateSnapshot {
            tasks,
            browser_tab_opening_connected: self
                .adapters
                .supports_feature("browser", "browser_tab_opening_v2")
                .await,
            core_version: env!("CARGO_PKG_VERSION").into(),
            storage_locked: self.store.is_locked(),
            pending_approvals: self
                .pending_approvals
                .lock()
                .await
                .values()
                .filter(|p| p.expires_at > Utc::now() && !self.runtime.is_stopped(p.task_id))
                .map(|p| p.record.clone())
                .collect(),
            pending_questions: self
                .pending_questions
                .lock()
                .await
                .values()
                .filter(|p| p.record.expires_at > Utc::now() && !self.runtime.is_stopped(p.task_id))
                .map(|p| p.record.clone())
                .collect(),
            protocol_version: sage_protocol::PROTOCOL_VERSION,
            knowledge: self.knowledge_snapshot(None).ok(),
        }
    }

    pub async fn submit_task(self: &Arc<Self>, request: impl Into<String>) -> CoreResult<Uuid> {
        self.submit_in_conversation(request.into(), None, false, None)
            .await
    }

    async fn learned_application_control_graph(
        &self,
        request: &str,
        task_id: Uuid,
    ) -> CoreResult<Option<ActionGraph>> {
        if crate::intent::parse_control_assignment(request).is_none() {
            return Ok(None);
        }
        if !self
            .adapters
            .supports_feature("native", "application_control_v1")
            .await
        {
            return Ok(None);
        }

        let store = self.store.clone();
        let discovered = tokio::task::spawn_blocking(move || {
            let mut discovered = Vec::new();
            for system in store.observed_systems()? {
                if system.kind != crate::world_model::SystemKind::Application {
                    continue;
                }
                for assessment in store.capability_assessments(system.id)? {
                    discovered.push((system.clone(), assessment));
                }
            }
            Ok::<_, CoreError>(discovered)
        })
        .await
        .map_err(|_| CoreError::Storage("Learned-control intent lookup worker exited".into()))??;
        build_learned_application_control_graph(request, task_id, discovered)
    }

    pub async fn submit_in_conversation(
        self: &Arc<Self>,
        request: String,
        conversation_id: Option<Uuid>,
        background: bool,
        graph: Option<crate::domain::ActionGraph>,
    ) -> CoreResult<Uuid> {
        self.submit_scoped(request, conversation_id, background, graph, Vec::new())
            .await
    }

    pub async fn submit_scoped(
        self: &Arc<Self>,
        request: String,
        conversation_id: Option<Uuid>,
        background: bool,
        graph: Option<crate::domain::ActionGraph>,
        resources: Vec<crate::contracts::ResourceScope>,
    ) -> CoreResult<Uuid> {
        if background {
            return Err(CoreError::PermissionRequired(
                "Background work must originate from an exact durable schedule authorization"
                    .into(),
            ));
        }
        self.submit_run(RunSubmission {
            request,
            conversation_id,
            task_id: None,
            graph,
            procedure: None,
            resources,
            authority: RunAuthority::Interactive { command: None },
            skill_lineages: Vec::new(),
            streamed_prefix: None,
            model_check_revision: None,
            folder_check: false,
        })
        .await
    }

    pub(crate) async fn submit_receipted(
        self: &Arc<Self>,
        request: String,
        conversation_id: Option<Uuid>,
        resources: Vec<crate::contracts::ResourceScope>,
        command: crate::commands::SubmissionKey,
    ) -> CoreResult<Uuid> {
        self.submit_run(RunSubmission {
            request,
            conversation_id,
            task_id: None,
            graph: None,
            procedure: None,
            resources,
            authority: RunAuthority::Interactive {
                command: Some(command),
            },
            skill_lineages: Vec::new(),
            streamed_prefix: None,
            model_check_revision: None,
            folder_check: false,
        })
        .await
    }

    pub(crate) async fn submit_model_check_receipted(
        self: &Arc<Self>,
        expected_revision: u64,
        command: crate::commands::SubmissionKey,
    ) -> CoreResult<Uuid> {
        self.submit_run(RunSubmission {
            request: crate::setup::MODEL_CHECK_TITLE.into(),
            conversation_id: None,
            task_id: None,
            graph: None,
            procedure: None,
            resources: Vec::new(),
            authority: RunAuthority::Interactive {
                command: Some(command),
            },
            skill_lineages: Vec::new(),
            streamed_prefix: None,
            model_check_revision: Some(expected_revision),
            folder_check: false,
        })
        .await
    }

    fn require_model_check_revision(&self, expected: u64) -> CoreResult<()> {
        let view = self.model.view()?;
        if view.locked || view.revision != expected || self.model.descriptor().id == "unconfigured"
        {
            return Err(CoreError::Model(
                "Choose a model connection and refresh its settings before running the check."
                    .into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn submit_folder_check_receipted(
        self: &Arc<Self>,
        resources: Vec<crate::contracts::ResourceScope>,
        command: crate::commands::SubmissionKey,
    ) -> CoreResult<Uuid> {
        self.submit_run(RunSubmission {
            request: crate::setup::FOLDER_CHECK_TITLE.into(),
            conversation_id: None,
            task_id: None,
            graph: None,
            procedure: None,
            resources,
            authority: RunAuthority::Interactive {
                command: Some(command),
            },
            skill_lineages: Vec::new(),
            streamed_prefix: None,
            model_check_revision: None,
            folder_check: true,
        })
        .await
    }

    pub(crate) async fn submit_streamed_prefix_receipted(
        self: &Arc<Self>,
        request: String,
        conversation_id: Option<Uuid>,
        resources: Vec<crate::contracts::ResourceScope>,
        command: crate::commands::SubmissionKey,
        stream_id: Uuid,
    ) -> CoreResult<Uuid> {
        let intent = crate::intent::compile(&request, &resources).ok_or_else(|| {
            CoreError::InvalidAction("A streamed prefix must be one complete local action".into())
        })?;
        if intent.steps.len() != 1 {
            return Err(CoreError::PermissionRequired(
                "Only one locally understood step can start during speech".into(),
            ));
        }
        let action = intent.steps[0].action.clone();
        match &action {
            Action::OpenApplication { .. } | Action::OpenUserFolder { .. }
                if !cfg!(target_os = "macos") =>
            {
                return Err(CoreError::ExecutorUnavailable(
                    "Starting app steps during speech is currently available on macOS only".into(),
                ));
            }
            Action::ReadFile { path, .. } => {
                self.prepare_streamed_file_read(path, &resources).await?;
            }
            Action::OpenApplication { .. } => {}
            _ => {
                return Err(CoreError::PermissionRequired(
                    "Only app opening and scoped file reads can start during speech".into(),
                ));
            }
        }
        self.submit_run(RunSubmission {
            request,
            conversation_id,
            task_id: None,
            graph: None,
            procedure: None,
            resources,
            authority: RunAuthority::Interactive {
                command: Some(command),
            },
            skill_lineages: Vec::new(),
            streamed_prefix: Some((stream_id, action)),
            model_check_revision: None,
            folder_check: false,
        })
        .await
    }

    pub(crate) async fn prepare_streamed_file_read(
        &self,
        path: &std::path::Path,
        scopes: &[crate::contracts::ResourceScope],
    ) -> CoreResult<()> {
        let resolver = self.resolver.clone();
        let path = path.to_path_buf();
        let scopes = scopes.to_vec();
        crate::execution::io::bounded_read(move |_| resolver.prepare_scoped_read(&path, &scopes))
            .await
    }

    pub(crate) async fn finalize_streamed_prefix_receipted(
        &self,
        stream_id: Uuid,
        request: String,
        mut resources: Vec<crate::contracts::ResourceScope>,
        command: crate::commands::SubmissionKey,
    ) -> CoreResult<Uuid> {
        let task_id = self
            .streamed_runs
            .lock()
            .expect("streamed runs poisoned")
            .get(&stream_id)
            .map(|run| run.task_id)
            .ok_or_else(|| {
                CoreError::InvalidAction("The prepared voice run is no longer active".into())
            })?;
        let Some(intent) = crate::intent::compile(&request, &resources) else {
            self.signal_stream_control(stream_id, TaskStatus::Paused);
            return Err(CoreError::InvalidAction(
                "The completed voice request is outside the local streaming grammar. The prepared app step may already have run and is held for review. Stop this run before sending a changed request.".into(),
            ));
        };
        for scope in &mut resources {
            let resolver = self.resolver.clone();
            let root = scope.root.clone();
            scope.root = match crate::execution::io::bounded_read(move |_| {
                resolver.validate_scope_root(&root)
            })
            .await
            {
                Ok(root) => root,
                Err(error) => {
                    self.signal_stream_control(stream_id, TaskStatus::Paused);
                    return Err(error);
                }
            };
            if scope.effects.is_empty()
                || scope.effects.iter().any(|effect| {
                    !matches!(
                        effect,
                        crate::contracts::Effect::Read | crate::contracts::Effect::Create
                    )
                })
            {
                self.signal_stream_control(stream_id, TaskStatus::Paused);
                return Err(CoreError::PermissionRequired(
                    "Unsupported streamed voice scope".into(),
                ));
            }
        }
        if !self
            .try_revise_intent(task_id, &request, &resources, &command)
            .await?
        {
            self.signal_stream_control(stream_id, TaskStatus::Paused);
            return Err(CoreError::PermissionRequired(
                "The prepared step could not be safely reconciled with the completed voice request. It remains held for review.".into(),
            ));
        }
        let still_same_task = self
            .streamed_runs
            .lock()
            .expect("streamed runs poisoned")
            .get(&stream_id)
            .is_some_and(|run| run.task_id == task_id);
        if !still_same_task || intent.steps.is_empty() {
            return Err(CoreError::Cancelled);
        }
        self.release_stream(stream_id, task_id);
        Ok(task_id)
    }

    pub(crate) fn stream_prefix_is_current(&self, stream_id: Uuid, text: &str) -> bool {
        let expected = self
            .streamed_runs
            .lock()
            .expect("streamed runs poisoned")
            .get(&stream_id)
            .map(|run| run.prefix_action.clone());
        let Some(expected) = expected else {
            return true;
        };
        crate::intent::preparation(text, &[])
            .and_then(|intent| intent.steps.first().map(|step| step.action.clone()))
            .is_some_and(|action| action == expected)
    }

    pub(crate) fn has_streamed_run(&self, stream_id: Uuid) -> bool {
        self.streamed_runs
            .lock()
            .expect("streamed runs poisoned")
            .contains_key(&stream_id)
    }

    pub(crate) fn hold_stream_for_revision(&self, stream_id: Uuid) -> bool {
        let runs = self.streamed_runs.lock().expect("streamed runs poisoned");
        let Some(run) = runs.get(&stream_id) else {
            return false;
        };
        self.signal_hold(run.task_id)
    }

    pub(crate) fn signal_stream_control(&self, stream_id: Uuid, status: TaskStatus) -> bool {
        let runs = self.streamed_runs.lock().expect("streamed runs poisoned");
        let Some(run) = runs.get(&stream_id) else {
            return false;
        };
        let task_id = run.task_id;
        match status {
            TaskStatus::Cancelled => {
                self.signal_stop(task_id);
            }
            TaskStatus::Paused => {
                self.signal_hold(task_id);
            }
            _ => return false,
        }
        run.release.send_replace(true);
        true
    }

    pub(crate) async fn control_streamed_task(
        self: &Arc<Self>,
        stream_id: Uuid,
        status: TaskStatus,
    ) -> CoreResult<()> {
        let task_id = self
            .streamed_runs
            .lock()
            .expect("streamed runs poisoned")
            .get(&stream_id)
            .map(|run| run.task_id);
        let Some(task_id) = task_id else {
            // Admission-time Stop can finish cleanup before this queued save
            // reaches its lane; the terminal state has already been persisted.
            return Ok(());
        };
        self.control_task(task_id, status).await
    }

    fn release_stream(&self, stream_id: Uuid, task_id: Uuid) {
        let mut runs = self.streamed_runs.lock().expect("streamed runs poisoned");
        if runs
            .get(&stream_id)
            .is_some_and(|run| run.task_id == task_id)
            && let Some(run) = runs.remove(&stream_id)
        {
            run.release.send_replace(true);
        }
    }

    fn release_streamed_task(&self, task_id: Uuid) {
        let stream_id = self
            .streamed_runs
            .lock()
            .expect("streamed runs poisoned")
            .iter()
            .find_map(|(stream_id, run)| (run.task_id == task_id).then_some(*stream_id));
        if let Some(stream_id) = stream_id {
            self.release_stream(stream_id, task_id);
        }
    }

    pub(crate) async fn supersede_receipted(
        self: &Arc<Self>,
        previous_id: Uuid,
        request: String,
        conversation_id: Option<Uuid>,
        mut resources: Vec<crate::contracts::ResourceScope>,
        command: crate::commands::SubmissionKey,
    ) -> CoreResult<Uuid> {
        // A retry of an accepted correction must not stop the replacement or
        // repeat its effects. The command digest includes the superseded ID.
        if let Some(id) = self.store.accepted_submission(&command)? {
            return Ok(id);
        }
        let previous = self.get_task(previous_id).await?;
        if conversation_id.is_none() || previous.conversation_id != conversation_id {
            return Err(CoreError::InvalidAction(
                "A correction must belong to the same conversation".into(),
            ));
        }
        if request.trim().is_empty() || request.len() > 64 * 1024 || resources.len() > 32 {
            return Err(CoreError::InvalidAction(
                "Invalid replacement request".into(),
            ));
        }
        if resources.is_empty() {
            resources = previous
                .contract
                .as_ref()
                .map(|contract| contract.resources.clone())
                .unwrap_or_default();
        }
        self.signal_hold(previous_id);
        // Freeze further dispatch before potentially slow filesystem checks.
        // An accepted retry returned above without changing the current hold.
        for scope in &mut resources {
            let resolver = self.resolver.clone();
            let root = scope.root.clone();
            scope.root =
                crate::execution::io::bounded_read(move |_| resolver.validate_scope_root(&root))
                    .await?;
            if scope.effects.is_empty()
                || scope.effects.iter().any(|effect| {
                    !matches!(
                        effect,
                        crate::contracts::Effect::Read | crate::contracts::Effect::Create
                    )
                })
            {
                return Err(CoreError::PermissionRequired(
                    "Unsupported correction scope".into(),
                ));
            }
        }
        if self
            .try_revise_intent(previous_id, &request, &resources, &command)
            .await?
        {
            self.release_streamed_task(previous_id);
            return Ok(previous_id);
        }
        self.stop_task(previous_id).await?;
        // This awaits durable Stop admission, not completion of OS effects.
        // Independent new work can start while old adapter cancellation settles.
        self.submit_receipted(request, conversation_id, resources, command)
            .await
    }

    async fn try_revise_intent(
        &self,
        task_id: Uuid,
        request: &str,
        resources: &[crate::contracts::ResourceScope],
        key: &crate::commands::SubmissionKey,
    ) -> CoreResult<bool> {
        let Some(intent) = crate::intent::compile(request, resources) else {
            return Ok(false);
        };
        let _submission = self.submission_lock.lock().await;
        if let Some(id) = self.store.accepted_submission(key)? {
            return Ok(id == task_id);
        }
        let mut tasks = self.tasks.write().await;
        let current = tasks.get(&task_id).ok_or(CoreError::Cancelled)?;
        if current.intent.is_none()
            || !current.status.is_active()
            || !self.runtime.is_active(task_id)
            || current
                .contract
                .as_ref()
                .is_none_or(|contract| contract.resources != resources)
        {
            return Ok(false);
        }
        self.signal_hold(task_id);
        if self.runtime.is_stopped(task_id) {
            return Err(CoreError::Cancelled);
        }
        let mut revision = crate::reconciliation::prepare(
            current,
            &intent,
            redact_for_persistence(request.trim()),
        )?;
        let events = self.store.accept_revision(current, &mut revision, key)?;
        // No await between durable acceptance and synchronous revocation: an
        // already issued grant sees retirement before the run can be resumed.
        self.runtime.retire_actions(task_id, &revision.retired);
        let retired = revision.retired;
        tasks.insert(task_id, revision.task);
        drop(tasks);
        for event in events {
            self.events.publish(event);
        }
        self.pending_approvals
            .lock()
            .await
            .retain(|_, p| p.task_id != task_id || !retired.contains(&p.action_id));
        self.pending_questions
            .lock()
            .await
            .retain(|_, p| p.task_id != task_id || !retired.contains(&p.action_id));
        self.runtime.hold(task_id, false);
        self.control_changed.notify_waiters();
        Ok(true)
    }

    pub(crate) async fn intent_available(&self, intent: &crate::intent::CompiledIntent) -> bool {
        let available = self.available_tools().await;
        intent
            .steps
            .iter()
            .all(|step| available.iter().any(|tool| tool.name == step.action.kind()))
    }

    fn register_procedure_dispatch_wave(
        &self,
        task_id: Uuid,
        action_ids: &[Uuid],
    ) -> CoreResult<ProcedureDispatchWaveLease> {
        let members = action_ids.iter().copied().collect::<BTreeSet<_>>();
        if !(2..=16).contains(&members.len()) || members.len() != action_ids.len() {
            return Err(CoreError::InvalidAction(
                "Procedure stream cohort must contain two to sixteen unique actions".into(),
            ));
        }
        let wave = Arc::new(ProcedureDispatchWave::new(task_id, members.clone()));
        let mut registry = self
            .procedure_dispatch_waves
            .lock()
            .expect("procedure dispatch wave registry poisoned");
        if members
            .iter()
            .any(|action_id| registry.contains_key(action_id))
        {
            return Err(CoreError::VerificationFailed(
                "Procedure action is already registered in a dispatch cohort".into(),
            ));
        }
        for action_id in members {
            registry.insert(action_id, wave.clone());
        }
        Ok(ProcedureDispatchWaveLease {
            registry: self.procedure_dispatch_waves.clone(),
            wave,
        })
    }

    fn procedure_dispatch_wave_for_action(
        &self,
        action_id: Uuid,
    ) -> Option<Arc<ProcedureDispatchWave>> {
        self.procedure_dispatch_waves
            .lock()
            .expect("procedure dispatch wave registry poisoned")
            .get(&action_id)
            .cloned()
    }

    async fn abort_procedure_dispatch_wave(&self, action_id: Uuid, error: &CoreError) {
        let Some(wave) = self.procedure_dispatch_wave_for_action(action_id) else {
            return;
        };
        let (aborted, submitted) = wave.abort(error);
        if aborted {
            for submitted_id in submitted {
                self.capabilities
                    .revoke_action(wave.task_id, submitted_id)
                    .await;
            }
        }
    }

    fn cancel_procedure_stream_run(&self, task_id: Uuid) {
        if let Some(streams) = self
            .procedure_streams
            .lock()
            .expect("procedure streams poisoned")
            .get(&task_id)
        {
            streams.cancellation.cancel();
        }
    }

    fn create_procedure_stream_run(
        &self,
        checkpoint: &crate::agency::ProcedureCheckpoint,
    ) -> CoreResult<Option<ProcedureStreamRun>> {
        if checkpoint.procedure.streams.is_empty() {
            return Ok(None);
        }
        let (_, assessments, _) = self.current_procedure_context(checkpoint)?;
        let capabilities = assessments
            .into_iter()
            .map(|assessment| assessment.descriptor)
            .collect::<Vec<_>>();
        let mut pool = crate::procedure_stream::ProcedureStreamPool::new(
            &checkpoint.procedure,
            &capabilities,
            checkpoint.task_id,
        )?;
        let (cancellation, receiver) = crate::procedure_stream::ProcedureStreamCancellation::new();
        let endpoints = pool.open_all(receiver)?;
        Ok(Some(ProcedureStreamRun {
            procedure_id: checkpoint.procedure.id.clone(),
            endpoints,
            cancellation,
        }))
    }

    fn take_procedure_node_streams(
        &self,
        task_id: Uuid,
        proposal: &ActionProposal,
    ) -> CoreResult<Option<crate::procedure_stream::ProcedureNodeStreams>> {
        const STREAM_NODE_METADATA: &str = "procedure_stream_node";
        let Some(procedure_id) = proposal.metadata.get("procedure_id") else {
            if proposal.metadata.contains_key(STREAM_NODE_METADATA) {
                return Err(CoreError::VerificationFailed(
                    "Stream action is missing its procedure identity".into(),
                ));
            }
            return Ok(None);
        };
        let Some(node_id) = proposal.metadata.get("procedure_node_id") else {
            if proposal.metadata.contains_key(STREAM_NODE_METADATA) {
                return Err(CoreError::VerificationFailed(
                    "Stream action is missing its node identity".into(),
                ));
            }
            return Ok(None);
        };
        match proposal
            .metadata
            .get(STREAM_NODE_METADATA)
            .map(String::as_str)
        {
            None => Ok(None),
            Some("true") => {
                let mut streams = self
                    .procedure_streams
                    .lock()
                    .expect("procedure streams poisoned");
                let run = streams.get_mut(&task_id).ok_or_else(|| {
                    CoreError::PermissionRequired(
                        "Procedure stream endpoints are unavailable for this execution attempt"
                            .into(),
                    )
                })?;
                if run.procedure_id != *procedure_id {
                    return Err(CoreError::VerificationFailed(
                        "Procedure stream belongs to another procedure".into(),
                    ));
                }
                run.endpoints.take_node(node_id).map(Some).ok_or_else(|| {
                    CoreError::VerificationFailed(
                        "Procedure node stream endpoints are missing or already consumed".into(),
                    )
                })
            }
            Some(_) => Err(CoreError::VerificationFailed(
                "Procedure stream marker is malformed".into(),
            )),
        }
    }

    fn restore_procedure_stream_run(&self, task_id: Uuid) -> CoreResult<()> {
        let Some(checkpoint) = self.store.load_procedure_checkpoint(task_id)? else {
            return Ok(());
        };
        if checkpoint.procedure.streams.is_empty() {
            return Ok(());
        }
        let stream_nodes = checkpoint
            .procedure
            .streams
            .iter()
            .flat_map(|channel| {
                [
                    channel.producer_node.as_str(),
                    channel.consumer_node.as_str(),
                ]
            })
            .collect::<BTreeSet<_>>();
        if stream_nodes.iter().any(|node_id| {
            matches!(
                checkpoint.runtime.node_states().get(*node_id),
                Some(
                    crate::agency::ProcedureNodeState::Running
                        | crate::agency::ProcedureNodeState::Uncertain
                )
            )
        }) {
            return Err(CoreError::PermissionRequired(
                "An interrupted procedure stream has unsettled endpoints and cannot be replayed"
                    .into(),
            ));
        }
        let run = self
            .create_procedure_stream_run(&checkpoint)?
            .ok_or_else(|| {
                CoreError::VerificationFailed(
                    "Procedure stream restoration produced no endpoints".into(),
                )
            })?;
        let mut streams = self
            .procedure_streams
            .lock()
            .expect("procedure streams poisoned");
        if streams.insert(task_id, run).is_some() {
            return Err(CoreError::VerificationFailed(
                "Procedure stream runtime already exists for this task".into(),
            ));
        }
        Ok(())
    }

    async fn submit_run(self: &Arc<Self>, submission: RunSubmission) -> CoreResult<Uuid> {
        let stop_generation = self.global_stop_generation.load(std::sync::atomic::Ordering::Acquire);
        self.check_global_stop(stop_generation)?;
        let RunSubmission {
            request,
            conversation_id,
            task_id: requested_task_id,
            graph,
            procedure,
            mut resources,
            authority,
            skill_lineages,
            streamed_prefix,
            model_check_revision,
            folder_check,
        } = submission;
        let (background_expiry, continuation, command) = match authority {
            RunAuthority::Interactive { command } => (None, None, command),
            RunAuthority::Scheduled { expires_at } => (Some(expires_at), None, None),
            RunAuthority::Continued { previous, owner } => (None, Some((*previous, owner)), None),
        };
        self.unlock_storage().await?;
        let _submission = self.submission_lock.lock().await;
        self.check_global_stop(stop_generation)?;
        if (model_check_revision.is_some() || folder_check)
            && let Some(command) = &command
            && self.store.setup_submission_cancelled(command)?
        {
            return Err(CoreError::Cancelled);
        }
        // A receipt lookup precedes scope and conversation checks: the accepted
        // run remains the same even after its resources or status have changed.
        if let Some(ref command) = command
            && let Some(task_id) = self.store.accepted_submission(command)?
        {
            return Ok(task_id);
        }
        let model_check = if let Some(revision) = model_check_revision {
            if folder_check
                || graph.is_some()
                || procedure.is_some()
                || !resources.is_empty()
                || background_expiry.is_some()
                || continuation.is_some()
                || streamed_prefix.is_some()
                || conversation_id.is_some()
                || !skill_lineages.is_empty()
            {
                return Err(CoreError::InvalidAction(
                    "A model check must be an isolated interactive request".into(),
                ));
            }
            self.require_model_check_revision(revision)?;
            let provider = self.model.pin().await?;
            provider.ensure_current()?;
            self.require_model_check_revision(revision)?;
            Some(crate::setup::ModelConnectionCheck {
                revision,
                provider_sha256: crate::setup::provider_fingerprint(provider.provider.as_ref())?,
            })
        } else {
            None
        };
        if let Some((stream_id, _)) = &streamed_prefix {
            let runs = self.streamed_runs.lock().expect("streamed runs poisoned");
            if runs.contains_key(stream_id) {
                return Err(CoreError::Protocol(
                    "This voice stream already has a prepared run".into(),
                ));
            }
            if runs.len() >= 16 {
                return Err(CoreError::Busy(
                    "The active voice-stream capacity has been reached".into(),
                ));
            }
        }
        for (family_id, family_digest, sources) in &skill_lineages {
            if !self
                .store
                .routine_family_matches(family_id, family_digest, sources)?
            {
                return Err(CoreError::ApprovalRejected(
                    "The source routine branches changed or were forgotten. Review a fresh shared-prefix draft."
                        .into(),
                ));
            }
        }
        if resources.len() > 32 {
            return Err(CoreError::InvalidAction("Too many task folders".into()));
        }
        for resource in &mut resources {
            resource.root = self.resolver.validate_scope_root(&resource.root)?;
            if resource.effects.is_empty()
                || resource.effects.iter().any(|e| {
                    !matches!(
                        e,
                        crate::contracts::Effect::Read | crate::contracts::Effect::Create
                    )
                })
            {
                return Err(CoreError::PermissionRequired(
                    "Only reading and creation can be scoped to a folder".into(),
                ));
            }
        }
        if folder_check
            && (resources.len() != 1
                || resources[0].effects != BTreeSet::from([crate::contracts::Effect::Read])
                || graph.is_some()
                || procedure.is_some()
                || continuation.is_some()
                || background_expiry.is_some()
                || conversation_id.is_some()
                || streamed_prefix.is_some()
                || !skill_lineages.is_empty())
        {
            return Err(CoreError::InvalidAction(
                "A folder check needs one isolated read-only folder".into(),
            ));
        }
        let request = redact_for_persistence(request.trim());
        if request.is_empty() {
            return Err(CoreError::InvalidAction(
                "task request must not be empty".into(),
            ));
        }
        if request.len() > 64 * 1024 {
            return Err(CoreError::InvalidAction(
                "task request exceeds the 64-kilobyte limit".into(),
            ));
        }
        if let Some(id) = conversation_id
            && self
                .tasks
                .read()
                .await
                .values()
                .any(|t| t.conversation_id == Some(id) && t.status.is_active())
        {
            return Err(CoreError::InvalidAction(
                "This conversation already has unfinished work.".into(),
            ));
        }
        let conversation = self.store.ensure_conversation(conversation_id, &request)?;
        let mut task = Task::new(request.clone());
        task.model_connection_check = model_check;
        task.setup_folder_check = folder_check;
        if let Some(task_id) = requested_task_id {
            if task_id.is_nil() {
                return Err(CoreError::InvalidAction(
                    "Task identity cannot be empty".into(),
                ));
            }
            task.id = task_id;
        }
        task.synthesized_skill_sources = skill_lineages
            .iter()
            .flat_map(|(_, _, sources)| sources.iter().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        task.synthesized_skill_lineages = skill_lineages.clone();
        let mut contract = crate::contracts::RunContract::local(task.id);
        contract.max_repairs = self.config.maximum_replans.min(2);
        contract.resources = resources;
        if let Some(expiry) = background_expiry {
            contract.expires_at = contract.expires_at.min(expiry);
            contract.validate(task.id)?;
        }
        task.contract = Some(contract);
        if task.is_setup_check() {
            let contract = task.contract.as_mut().expect("new check contract");
            contract.max_steps = 1;
            contract.max_repairs = 0;
            contract.expires_at = Utc::now() + chrono::Duration::minutes(5);
        }
        task.conversation_id = Some(conversation.id);
        task.message_id = Some(Uuid::new_v4());
        task.background = background_expiry.is_some();
        if let Some((previous, _)) = &continuation {
            task.reviewed_skill_bindings = previous.reviewed_skill_bindings.clone();
            self.store.validate_skill_bindings(&task.reviewed_skill_bindings)?;
            task.continuation_of = Some(previous.id);
            task.control_scope_id = Some(previous.control_scope());
            // Copy evidence, never old actions, approvals or capabilities. The
            // explicit native Continue action authorizes this same-scope handoff.
            task.tool_results = previous
                .tool_results
                .iter()
                .rev()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            for result in &mut task.tool_results {
                result
                    .label
                    .source_ids
                    .insert(format!("run:{}", previous.id));
                result.label.scope_id = task.id;
            }
        }
        if folder_check {
            let path = task.contract.as_ref().expect("new contract").resources[0]
                .root
                .clone();
            task.install_plan(ActionGraph {
                goal: crate::setup::FOLDER_CHECK_TITLE.into(),
                nodes: vec![crate::domain::ActionNode {
                    proposal: crate::domain::ActionProposal {
                        id: Uuid::new_v4(),
                        task_id: task.id,
                        action: Action::ListDirectory {
                            path,
                            page_size: 16,
                            cursor: None,
                        },
                        expected_outcome: crate::domain::ExpectedOutcome::ExternalSuccess {
                            marker: "awaiting-broker-binding".into(),
                        },
                        target_resource: "broker-resolved".into(),
                        provenance: crate::domain::Provenance::user(),
                        metadata: BTreeMap::new(),
                    },
                    depends_on: BTreeSet::new(),
                }],
            })
            .map_err(CoreError::InvalidAction)?;
        } else if let Some(graph) = graph {
            task.reviewed_skill_bindings = crate::skills::graph_bindings(&graph)?;
            self.store.validate_skill_bindings(&task.reviewed_skill_bindings)?;
            let graph = if procedure.is_some() {
                // Procedure action IDs and node bindings are compiled against
                // this exact fresh task. Generic skill instantiation clears
                // metadata by design, so applying it here would sever the
                // procedure checkpoint from its actions.
                graph
            } else {
                crate::workflows::instantiate(&graph, task.id)?
            };
            task.install_plan(graph).map_err(CoreError::InvalidAction)?;
        } else if task.model_connection_check.is_none()
            && continuation.is_none()
            && background_expiry.is_none()
            && let Some(intent) = crate::intent::compile(
                &request,
                &task.contract.as_ref().expect("new contract").resources,
            )
        {
            // A local grammar removes the model round trip, not the broker's
            // policy, scoped file checks, prepared-target checks or verification.
            // The exact direct browser-open request is its own one-shot approval.
            let (mut graph, binding) = intent.bind(task.id, request.clone());
            if streamed_prefix.is_some() {
                // A partial voice transcript is not the completed user
                // request. Keep the app-launch approval until speech finalizes.
                for node in &mut graph.nodes {
                    node.proposal
                        .metadata
                        .insert("streamed_prefix".into(), "1".into());
                }
            }
            task.install_plan(graph).map_err(CoreError::InvalidAction)?;
            task.intent = Some(binding);
        } else if task.model_connection_check.is_none()
            && continuation.is_none()
            && background_expiry.is_none()
            && streamed_prefix.is_none()
            && let Some(intent) = crate::intent::native_playback_request(&request)
        {
            // Open the requested native app, but retain the missing playback
            // capability as an explicit incomplete outcome. Never ask a model
            // to replace a native app request with a website.
            let mut graph = intent.graph(task.id, request.clone());
            for node in &mut graph.nodes {
                node.proposal
                    .metadata
                    .insert("unsupported_native_playback".into(), "1".into());
            }
            task.install_plan(graph).map_err(CoreError::InvalidAction)?;
        } else if task.model_connection_check.is_none()
            && continuation.is_none()
            && background_expiry.is_none()
            && let Some(graph) = self
                .learned_application_control_graph(&request, task.id)
                .await?
        {
            task.install_plan(graph).map_err(CoreError::InvalidAction)?;
        } else if task.model_connection_check.is_none()
            && continuation.is_none()
            && background_expiry.is_none()
            && let Some((routine, procedure)) = self.store.compiled_routine(&request)?
        {
            let mut graph = procedure.graph(task.id, request.clone());
            for node in &mut graph.nodes {
                node.proposal.provenance =
                    crate::domain::Provenance::model(vec![format!("reviewed_routine:{routine}")]);
            }
            task.install_plan(graph).map_err(CoreError::InvalidAction)?;
            task.compiled_routine = Some(routine);
        }
        let procedure_checkpoint = if let Some(procedure) = procedure {
            if !task.workflow_run {
                return Err(CoreError::InvalidAction(
                    "An executable procedure requires a compiled task graph".into(),
                ));
            }
            validate_procedure_action_binding(&task, &procedure)?;
            Some(crate::agency::ProcedureCheckpoint {
                task_id: task.id,
                revision: 0,
                runtime: crate::agency::ProcedureRuntimeState::new_for_task(&procedure, task.id)?,
                procedure,
                updated_at: Utc::now(),
            })
        } else {
            None
        };
        let procedure_stream_run = procedure_checkpoint
            .as_ref()
            .map(|checkpoint| self.create_procedure_stream_run(checkpoint))
            .transpose()?
            .flatten();
        let task_id = task.id;
        if procedure_stream_run.is_some()
            && self
                .procedure_streams
                .lock()
                .expect("procedure streams poisoned")
                .contains_key(&task_id)
        {
            return Err(CoreError::VerificationFailed(
                "Procedure stream runtime already exists for this task".into(),
            ));
        }
        let message = Message {
            id: task.message_id.unwrap(),
            conversation_id: conversation.id,
            task_id: Some(task_id),
            role: "user".into(),
            content: request,
            provenance: crate::domain::Provenance::user(),
            created_at: task.created_at,
        };
        let started = CoreEvent::new(Some(task_id), CoreEventKind::TaskStarted);
        let (stream_release, stream_receiver) = streamed_prefix
            .as_ref()
            .map(|_| tokio::sync::watch::channel(false))
            .map_or((None, None), |(sender, receiver)| {
                (Some(sender), Some(receiver))
            });
        self.check_global_stop(stop_generation)?;
        let lease = if let Some((previous, owner)) = &continuation {
            self.runtime.continue_run(previous.id, owner, task_id)?
        } else {
            self.runtime.begin(task_id)?
        };
        // Acquire the cache before the durable acceptance: once commit succeeds
        // there is no await at which its execution owner could be dropped.
        let mut tasks = self.tasks.write().await;
        self.check_global_stop(stop_generation)?;
        let continued = if let Some((mut previous, _)) = continuation {
            let event =
                self.store
                    .accept_continuation(&mut task, &message, &started, &mut previous)?;
            tasks.insert(previous.id, previous);
            Some(event)
        } else {
            if let Some(checkpoint) = procedure_checkpoint.as_ref() {
                self.store.accept_task_with_procedure(
                    &mut task,
                    &message,
                    &started,
                    command.as_ref(),
                    checkpoint,
                )?;
            } else {
                self.store
                    .accept_task(&mut task, &message, &started, command.as_ref())?;
            }
            None
        };
        lease.mark_accepted();
        tasks.insert(task_id, task);
        drop(tasks);
        if let Some(event) = continued {
            self.events.publish(event);
        }
        self.events.publish(started);

        if let (Some((stream_id, prefix_action)), Some(release)) = (streamed_prefix, stream_release)
        {
            self.streamed_runs
                .lock()
                .expect("streamed runs poisoned")
                .insert(
                    stream_id,
                    StreamedRun {
                        task_id,
                        prefix_action,
                        release,
                    },
                );
        }
        if let Some(stream_run) = procedure_stream_run {
            self.procedure_streams
                .lock()
                .expect("procedure streams poisoned")
                .insert(task_id, stream_run);
        }

        let core = Arc::clone(self);
        tokio::spawn(core.run_owned(task_id, lease, false, stream_receiver));
        Ok(task_id)
    }

    pub async fn control_task(
        self: &Arc<Self>,
        task_id: Uuid,
        status: TaskStatus,
    ) -> CoreResult<()> {
        if status == TaskStatus::Cancelled {
            return self.stop_task(task_id).await;
        }
        if status == TaskStatus::Running {
            if self.global_stop_in_progress.load(std::sync::atomic::Ordering::Acquire) {
                return Err(CoreError::Cancelled);
            }
            let store = self.store.clone();
            crate::execution::io::bounded_read(move |_| {
                if let Some((checkpoint, _)) = store.load_task_checkpoint(task_id)?
                    && (checkpoint.execution_owner.generation != 1
                        || checkpoint.state != crate::agency::CheckpointState::Settled
                        || !checkpoint.dispatched_effects_settled
                        || !checkpoint.pending_obligations.is_empty())
                {
                    return Err(CoreError::PermissionRequired(
                        "This task remains paused until this device rechecks its resources and obtains fresh permissions".into(),
                    ));
                }
                Ok(())
            })
            .await?;
        }
        if status == TaskStatus::Paused {
            self.signal_hold(task_id);
        }
        if status == TaskStatus::Running
            && self.get_task(task_id).await?.status == TaskStatus::Interrupted
        {
            return self.resume_interrupted(task_id).await;
        }
        self.update_task(task_id, |task| {
            match status {
                TaskStatus::Paused if task.status.is_active() => {
                    task.status = TaskStatus::Paused;
                }
                TaskStatus::Running
                    if task.status == TaskStatus::Paused
                        || (task.status.is_active() && self.runtime.is_held(task_id)) =>
                {
                    task.status = TaskStatus::Running;
                }
                _ => {
                    return Err(CoreError::InvalidAction(format!(
                        "cannot change task from {:?} to {:?}",
                        task.status, status
                    )));
                }
            }
            task.touch();
            Ok(())
        })
        .await?;
        if status == TaskStatus::Running {
            self.runtime.hold(task_id, false);
        }
        self.control_changed.notify_waiters();
        self.publish(CoreEvent::new(
            Some(task_id),
            CoreEventKind::TaskStatusChanged {
                status,
                summary: match status {
                    TaskStatus::Cancelled => {
                        "Stop requested. Completed or in-flight effects remain in the task record."
                    }
                    TaskStatus::Paused => "Task paused.",
                    _ => "Task resumed.",
                }
                .into(),
            },
        ))
    }

    pub async fn resolve_approval(
        &self,
        approval_id: Uuid,
        task_id: Uuid,
        action_id: Uuid,
        digest: &str,
        resolution: ApprovalResolution,
    ) -> CoreResult<()> {
        if self.runtime.is_stopped(task_id) {
            return Err(CoreError::Cancelled);
        }
        let mut pending = self.pending_approvals.lock().await;
        let matches = pending.get(&approval_id).is_some_and(|approval| {
            approval.expires_at > Utc::now()
                && approval.task_id == task_id
                && approval.action_id == action_id
                && approval.digest == digest
                && (resolution == ApprovalResolution::Denied
                    || !approval.requires_native_authentication
                    || matches!(
                        resolution,
                        ApprovalResolution::Approved {
                            native_authentication_satisfied: true
                        }
                    ))
        });
        if !matches {
            return Err(CoreError::ApprovalRejected(
                "approval is stale, mismatched, or missing required native authentication".into(),
            ));
        }
        let record =
            crate::decisions::DecisionRecord::Approval(pending[&approval_id].record.clone());
        let outcome = match resolution {
            ApprovalResolution::Approved { .. } => crate::decisions::DecisionResolution::Approved,
            ApprovalResolution::Denied => crate::decisions::DecisionResolution::Denied,
        };
        let event = self
            .store
            .resolve_decision(&record, &outcome)?
            .ok_or_else(|| {
                CoreError::ApprovalRejected("This decision has already closed".into())
            })?;
        self.events.publish(event);
        let approval = pending
            .remove(&approval_id)
            .ok_or_else(|| CoreError::ApprovalRejected("approval no longer exists".into()))?;
        approval
            .sender
            .send(resolution)
            .map_err(|_| CoreError::ApprovalRejected("task no longer accepts this approval".into()))
    }

    pub async fn answer_question(
        &self,
        question_id: Uuid,
        task_id: Uuid,
        action_id: Uuid,
        answer: String,
    ) -> CoreResult<()> {
        if self.runtime.is_stopped(task_id) {
            return Err(CoreError::Cancelled);
        }
        if answer.trim().is_empty() || answer.len() > 16 * 1024 {
            return Err(CoreError::InvalidAction(
                "answer must contain between 1 and 16384 characters".into(),
            ));
        }
        let mut pending = self.pending_questions.lock().await;
        let matches = pending.get(&question_id).is_some_and(|question| {
            question.task_id == task_id
                && question.action_id == action_id
                && question.record.expires_at > Utc::now()
        });
        if !matches {
            return Err(CoreError::InvalidAction(
                "question is stale or belongs to another action".into(),
            ));
        }
        let answer = redact_for_persistence(&answer);
        let record =
            crate::decisions::DecisionRecord::Question(pending[&question_id].record.clone());
        let event = self
            .store
            .resolve_decision(
                &record,
                &crate::decisions::DecisionResolution::Answered(answer.clone()),
            )?
            .ok_or_else(|| CoreError::InvalidAction("This question has already closed".into()))?;
        self.events.publish(event);
        let question = pending
            .remove(&question_id)
            .ok_or_else(|| CoreError::InvalidAction("question no longer exists".into()))?;
        question
            .sender
            .send(answer)
            .map_err(|_| CoreError::InvalidAction("task no longer accepts this answer".into()))
    }

    pub async fn undo_last_action(&self, task_id: Uuid, action_id: Uuid) -> CoreResult<()> {
        // Keep Resume/Continue admission outside the entire compensation window.
        let _submission = self.submission_lock.lock().await;
        let _effect_exclusion = self.effect_ownership.acquire_exclusive().await;
        let scope = self.get_task(task_id).await?.control_scope();
        let members: Vec<_> = self
            .tasks
            .read()
            .await
            .values()
            .filter(|task| task.control_scope() == scope)
            .map(|task| (task.id, task.status))
            .collect();
        if members.iter().any(|(id, status)| {
            status.is_active()
                || self.runtime.is_active(*id)
                || self.adapters.has_outstanding_effects(*id)
        }) {
            return Err(CoreError::PermissionRequired(
                "Wait for this task, its continuations and their worker results before Undo".into(),
            ));
        }
        if members.iter().any(|(id, _)| self.runtime.is_stopped(*id)) {
            return Err(CoreError::PermissionRequired(
                "Retry Stop to save its state before Undo".into(),
            ));
        }
        self.reconcile_task_worker_receipts(task_id).await?;
        if self.get_task(task_id).await?.status.is_active() {
            return Err(CoreError::PermissionRequired(
                "Stop the task before undoing its changes".into(),
            ));
        }
        let mut tasks = self.tasks.write().await;
        let task = tasks
            .get_mut(&task_id)
            .ok_or_else(|| CoreError::TaskNotFound(task_id.to_string()))?;
        let _retention = self
            .store
            .retention_lock
            .lock()
            .map_err(|_| CoreError::Storage("Retention lock poisoned".into()))?;
        crate::undo::run_requested(
            &self.store,
            task,
            action_id,
            self.secret_store.as_ref(),
            |event| {
                self.events.publish(event);
            },
        )
    }

    pub fn update_permission(&self, permission: &str, granted: bool) -> CoreResult<()> {
        let permission = permission.trim();
        if permission.is_empty() || permission.len() > 128 {
            return Err(CoreError::InvalidAction(
                "permission name must contain between 1 and 128 characters".into(),
            ));
        }
        self.store.set_permission(permission, granted)?;
        self.publish(CoreEvent::new(
            None,
            CoreEventKind::PermissionChanged {
                permission: permission.into(),
                granted,
            },
        ))
    }

    pub(crate) fn signal_stop(&self, task_id: Uuid) -> bool {
        // Signal before acquiring a task-cache, database or credential lock.
        let signalled = self.runtime.stop(task_id);
        let mut scope_tasks = self.runtime.scope_tasks(task_id);
        scope_tasks.push(task_id);
        let scope_tasks = scope_tasks.into_iter().collect::<BTreeSet<_>>();
        let streams = self
            .procedure_streams
            .lock()
            .expect("procedure streams poisoned");
        for stream_task in scope_tasks {
            if let Some(streams) = streams.get(&stream_task) {
                streams.cancellation.cancel();
            }
        }
        self.control_changed.notify_waiters();
        signalled
    }

    pub(crate) fn signal_hold(&self, task_id: Uuid) -> bool {
        let held = self.runtime.hold(task_id, true);
        self.control_changed.notify_waiters();
        held
    }

    fn check_global_stop(&self, generation: u64) -> CoreResult<()> {
        if self
            .global_stop_in_progress
            .load(std::sync::atomic::Ordering::Acquire)
            || generation
                != self
                    .global_stop_generation
                    .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(CoreError::Cancelled);
        }
        Ok(())
    }

    /// Immediate cancellation is independent of storage, the task cache and
    /// ordinary command queues. A saturated queue leaves admission closed until
    /// the same control is retried and its durable stop has been confirmed.
    pub(crate) fn signal_stop_all(&self) {
        self.global_stop_in_progress
            .store(true, std::sync::atomic::Ordering::Release);
        self.global_stop_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.companion_sessions.stop_all();
        for task_id in self.runtime.stop_all() {
            self.signal_stop(task_id);
        }
        self.control_changed.notify_waiters();
    }

    pub async fn stop_all_tasks(&self) -> CoreResult<()> {
        self.signal_stop_all();
        // Match scheduler -> submission lock order, then fence submissions
        // which were still preparing when the immediate signal was received.
        let _scheduler = self.scheduler_lane.lock().await;
        let _submission = self.submission_lock.lock().await;
        self.signal_stop_all();
        let tasks = self
            .tasks
            .read()
            .await
            .values()
            .filter(|task| task.status.is_active())
            .map(|task| (task.id, task.control_scope()))
            .collect::<Vec<_>>();
        let affected = tasks.iter().map(|(id, _)| *id).collect::<BTreeSet<_>>();
        for id in &affected {
            self.signal_stop(*id);
            self.capabilities.revoke_task(*id).await;
        }
        self.pending_approvals
            .lock()
            .await
            .retain(|_, pending| !affected.contains(&pending.task_id));
        self.pending_questions
            .lock()
            .await
            .retain(|_, pending| !affected.contains(&pending.task_id));
        self.store
            .stop_control_scopes(&tasks.iter().map(|(_, scope)| *scope).collect())?;
        let mut failure = None;
        for (id, _) in tasks {
            if let Err(error) = self.persist_stopped_run(id).await {
                failure.get_or_insert(error);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        self.global_stop_in_progress
            .store(false, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    async fn stop_task(&self, task_id: Uuid) -> CoreResult<()> {
        self.signal_stop(task_id);
        let requested = self.get_task(task_id).await?;
        let scope = requested.control_scope();
        self.signal_stop(scope);
        let mut affected: std::collections::BTreeSet<_> =
            self.runtime.scope_tasks(scope).into_iter().collect();
        affected.insert(task_id);
        affected.extend(
            self.tasks
                .read()
                .await
                .values()
                .filter(|task| {
                    task.control_scope() == scope
                        && !task.status.is_terminal()
                        && task.continued_by.is_none()
                })
                .map(|task| task.id),
        );
        // Revoke every currently accepted member before any storage operation.
        for id in &affected {
            self.capabilities.revoke_task(*id).await;
        }
        self.pending_approvals
            .lock()
            .await
            .retain(|_, pending| !affected.contains(&pending.task_id));
        self.pending_questions
            .lock()
            .await
            .retain(|_, pending| !affected.contains(&pending.task_id));
        let mut first_error = None;
        for id in affected {
            match self.persist_stopped_run(id).await {
                Ok(_) => {}
                Err(error) => {
                    self.events.publish(CoreEvent::new(Some(id), CoreEventKind::Error {
                        code: "stop_state_pending".into(), message: "Stop was signalled, but saving its state is pending. In-flight effects may need review.".into(), recoverable: false,
                    }));
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), |error| {
            Err(CoreError::Storage(format!(
                "Stop was signalled; saving its state failed: {error}"
            )))
        })
    }

    async fn persist_stopped_run(&self, task_id: Uuid) -> CoreResult<TaskStatus> {
        // Save scope intent first: startup can recover cancellation even when
        // the aggregate projection transaction cannot commit.
        let scope = self.get_task(task_id).await?.control_scope();
        self.store.stop_control_scope(scope)?;
        self.finalize_task(task_id, crate::finalization::Finish::Stop)
            .await
    }

    async fn finalize_task(
        &self,
        task_id: Uuid,
        mut finish: crate::finalization::Finish,
    ) -> CoreResult<TaskStatus> {
        finish = finish.redacted();
        self.capabilities.revoke_task(task_id).await;
        self.pending_approvals
            .lock()
            .await
            .retain(|_, pending| pending.task_id != task_id);
        self.pending_questions
            .lock()
            .await
            .retain(|_, pending| pending.task_id != task_id);
        let mut tasks = self.tasks.write().await;
        let task = tasks
            .get(&task_id)
            .cloned()
            .ok_or_else(|| CoreError::TaskNotFound(task_id.to_string()))?;
        if self.runtime.is_stopped(task_id) {
            finish = crate::finalization::Finish::Stop;
        }
        let stopping = matches!(&finish, crate::finalization::Finish::Stop);
        if stopping {
            self.store.stop_control_scope(task.control_scope())?;
        }
        let attempt = task.execution_attempt;
        let (task, events) = match self.store.finalize_run(task, finish.clone()) {
            Ok(result) => result,
            Err(error) => {
                self.runtime.retain_finish(task_id, attempt, finish);
                self.events.publish(CoreEvent::new(Some(task_id), CoreEventKind::Error {
                    code: "finalization_pending".into(), message: "The run ended, but its final record could not be saved. Retry Resume after storage is available.".into(), recoverable: false,
                }));
                return Err(error);
            }
        };
        let status = task.status;
        tasks.insert(task_id, task);
        self.runtime.finish_saved(task_id);
        if stopping {
            self.runtime.persisted_stop(task_id);
        }
        for event in events {
            self.events.publish(event);
        }
        drop(tasks);
        if let Err(error) = self.checkpoint_audit().await {
            self.events.publish(CoreEvent::new(
                Some(task_id),
                CoreEventKind::Error {
                    code: "finalization_checkpoint_pending".into(),
                    message: "The result was saved, but its audit checkpoint needs attention."
                        .into(),
                    recoverable: false,
                },
            ));
            return Err(error);
        }
        Ok(status)
    }

    async fn run_owned(
        self: Arc<Self>,
        task_id: Uuid,
        lease: crate::runtime::RunLease,
        recovery: bool,
        mut streamed_gate: Option<tokio::sync::watch::Receiver<bool>>,
    ) {
        let mut recovering = recovery;
        let outcome = {
            let operation = async {
                if recovery {
                    self.prepare_recovery(task_id).await?;
                    self.restore_procedure_stream_run(task_id)?;
                    self.capabilities.reopen_run(task_id).await?;
                }
                recovering = false;
                self.run_task(task_id, &mut streamed_gate).await
            };
            tokio::select! { biased;
                _ = lease.signal.cancelled() => Err(CoreError::Cancelled),
                outcome = operation => outcome,
            }
        }; // The operation future is dropped before cleanup and lease release.
        if let Err(error) = outcome {
            self.capabilities.revoke_task(task_id).await;
            if lease.signal.is_stopped() {
                self.pending_approvals
                    .lock()
                    .await
                    .retain(|_, pending| pending.task_id != task_id);
                self.pending_questions
                    .lock()
                    .await
                    .retain(|_, pending| pending.task_id != task_id);
                match self.persist_stopped_run(task_id).await {
                    Ok(_) => {}
                    Err(_) => self.events.publish(CoreEvent::new(
                        Some(task_id),
                        CoreEventKind::Error {
                            code: "stop_state_pending".into(),
                            message: "The active run stopped, but saving its state is pending."
                                .into(),
                            recoverable: false,
                        },
                    )),
                }
            } else if recovering {
                let _ = self
                    .set_task_status(
                        task_id,
                        TaskStatus::Interrupted,
                        &format!("Recovery requires review: {error}"),
                    )
                    .await;
            } else {
                let _ = self.fail_task(task_id, error.to_string()).await;
            }
        }
        self.remove_streamed_run(task_id);
        self.remove_procedure_stream_run(task_id);
        drop(lease);
    }

    fn remove_procedure_stream_run(&self, task_id: Uuid) {
        if let Some(streams) = self
            .procedure_streams
            .lock()
            .expect("procedure streams poisoned")
            .remove(&task_id)
        {
            streams.cancellation.cancel();
        }
    }

    fn remove_streamed_run(&self, task_id: Uuid) {
        let mut runs = self.streamed_runs.lock().expect("streamed runs poisoned");
        let stream_ids = runs
            .iter()
            .filter_map(|(id, run)| (run.task_id == task_id).then_some(*id))
            .collect::<Vec<_>>();
        for stream_id in stream_ids {
            if let Some(run) = runs.remove(&stream_id) {
                run.release.send_replace(true);
            }
        }
    }

    async fn run_task(
        self: &Arc<Self>,
        task_id: Uuid,
        streamed_gate: &mut Option<tokio::sync::watch::Receiver<bool>>,
    ) -> CoreResult<()> {
        self.wait_until_runnable(task_id).await?;
        let initial = self.get_task(task_id).await?;
        let workflow = initial.workflow_run;
        let reference_requested = !initial.is_setup_check()
            && crate::context::should_capture_live_reference(
                &initial.request,
                workflow,
                initial.background,
            )
            && self.model.descriptor().id != "unconfigured";
        let reference_kind = crate::context::live_reference_kind(&initial.request);
        let include_page_text =
            reference_requested && crate::context::requests_page_text(&initial.request);
        let mut reference_loaded = initial.reference_captured;
        let mut reference_observation: Option<crate::context::ContextObservation> = None;
        // Free-form memory and settings requests need the normal typed planner
        // path. A sentence prefix cannot decide which store to mutate or finish
        // a larger request before its actual settings/actions are verified.
        // Explicit native Memory commands retain their existing control path.
        if !initial.is_setup_check()
            && initial.model_connection_check.is_none()
            && !initial.workflow_run
            && initial.continuation_of.is_none()
            && initial.actions.is_empty()
            && initial.tool_results.is_empty()
            && let Some(answer) = crate::direct_answers::answer(&initial.request)
        {
            // This answer was computed by the bounded local grammar, not a
            // model's unexecuted imperative. "Show the current date" requires
            // no UI action and must not trip the model completion guard.
            return self
                .finalize_task(task_id, crate::finalization::Finish::Answer(answer))
                .await
                .map(|_| ());
        }
        if !initial.is_setup_check()
            && initial.model_connection_check.is_none()
            && !initial.workflow_run
            && initial.continuation_of.is_none()
            && initial.actions.is_empty()
            && initial.tool_results.is_empty()
            && crate::application_context::requests_current_application(&initial.request)
        {
            if initial.background || initial.recovery_attempt || initial.reference_captured {
                return Err(CoreError::PermissionRequired(
                    "Submit a fresh foreground request to identify the current application".into(),
                ));
            }
            self.update_task(task_id, |task| {
                task.reference_captured = true;
                task.touch();
                Ok(())
            }).await?;
            let observation = self.adapters.request(
                "native", crate::application_context::OPERATION, json!({}),
            ).await?;
            let current = crate::application_context::ApplicationContext::from_observation(
                observation, chrono::Utc::now().timestamp_millis(),
            )?;
            return self.finish_answer(task_id, current.answer()).await;
        }
        let mut repairs = 0;
        loop {
            self.wait_until_runnable(task_id).await?;
            let task = self.get_task(task_id).await?;
            if self.store.task_data_is_retired(task_id)? {
                return self.finalize_task(task_id, crate::finalization::Finish::Answer(
                    "The memory management run ended. Submit a new request for any remaining work.".into()
                )).await.map(|_| ());
            }
            let contract = task.contract.as_ref().ok_or_else(|| {
                CoreError::PermissionRequired("This pre-v2 task needs a new authorized run".into())
            })?;
            contract.validate(task_id)?;
            if !task.ready_actions().is_empty() {
                let mut needs_repair = false;
                for (action_id, outcome) in self.execute_ready_actions(task_id).await? {
                    // An expired review can close the run while an action is
                    // settling. It requires explicit recovery, not a replan.
                    self.wait_until_runnable(task_id).await?;
                    if !self.get_task(task_id).await?.action_is_current(action_id) {
                        continue;
                    }
                    match outcome {
                        Ok(()) => {}
                        Err(failure)
                            if !workflow
                                && failure.recoverable
                                && repairs
                                    < contract.max_repairs.min(self.config.maximum_replans) =>
                        {
                            repairs += 1;
                            needs_repair = true;
                            self.update_task(task_id, |task| {
                                if let Some(state) = task.actions.get_mut(&action_id) {
                                    state.status = ActionStatus::Skipped;
                                }
                                task.skip_pending_dependents(action_id);
                                if !task
                                    .tool_results
                                    .iter()
                                    .any(|result| result.action_id == action_id)
                                {
                                    task.tool_results.push(crate::contracts::ToolResult {
                                        action_id,
                                        tool: "planning_error".into(),
                                        verdict: crate::contracts::Verdict::Failed,
                                        summary: failure.error.to_string(),
                                        output: failure.observation,
                                        label: crate::contracts::DataLabel::private(
                                            task_id,
                                            action_id.to_string(),
                                        ),
                                        observed_at: Utc::now(),
                                    });
                                }
                                Ok(())
                            })
                            .await?;
                        }
                        Err(failure) => return Err(failure.error),
                    }
                }
                if !needs_repair {
                    repairs = 0;
                }
                // Completed reads may unlock successors while other reads are
                // still in flight. Planning waits for all admitted work to settle.
                if !needs_repair || !self.get_task(task_id).await?.ready_actions().is_empty() {
                    continue;
                }
            } else {
                self.wait_for_streamed_prefix(task_id, streamed_gate)
                    .await?;
                self.wait_until_runnable(task_id).await?;
                let current = self.get_task(task_id).await?;
                if workflow && current.is_complete() {
                    if current.actions.values().any(|state| {
                        state
                            .proposal
                            .metadata
                            .contains_key("unsupported_native_playback")
                    }) {
                        return self.finalize_task(task_id, crate::finalization::Finish::Incomplete(
                            "The requested music app is open. Sage cannot start a specific track in the native app yet. Sage did not start or verify the requested track.".into(),
                        )).await.map(|_| ());
                    }
                    if !self.procedure_completion_satisfied(&current)? {
                        return Err(CoreError::ExecutorUnavailable(
                            "The goal procedure stopped before every required step had fresh verified completion; review the current system and submit a new goal to continue".into(),
                        ));
                    }
                    if self.succeed_task(task_id).await? {
                        return Ok(());
                    }
                    continue;
                }
                // A streamed-prefix release may have appended ready work
                // while this run waited for speech to finish. Re-enter the
                // scheduler before asking the planner for another turn.
                if workflow && !current.ready_actions().is_empty() {
                    continue;
                }
                if current.is_complete()
                    && let Some(selection) = current.tool_results.iter().rev().find(|result| {
                        matches!(result.tool.as_str(),"select_model_connection"|"create_schedule")
                            && result.verdict == crate::contracts::Verdict::Confirmed
                    })
                {
                    return self
                        .finalize_task(task_id, crate::finalization::Finish::Answer(selection.summary.clone()))
                        .await
                        .map(|_| ());
                }
            }
            if self.store.task_data_is_retired(task_id)? {
                continue;
            }
            self.set_task_status(task_id, TaskStatus::Planning, "Preparing the next response")
                .await?;
            let task = self.get_task(task_id).await?;
            let observations = if reference_requested {
                if !reference_loaded {
                    reference_loaded = true;
                    self.update_task(task_id, |task| {
                        task.reference_captured = true;
                        task.touch();
                        Ok(())
                    })
                    .await?;
                    self.publish(CoreEvent::new(
                        Some(task_id),
                        CoreEventKind::ReferenceContext {
                            summary:
                                "Checking only the current selection or page named in your request."
                                    .into(),
                        },
                    ))?;
                    if task.recovery_attempt {
                        reference_observation = Some(crate::context::bind_live_reference_kind(
                            crate::context::unavailable_reference(true),
                            reference_kind,
                        ));
                    } else {
                        let highlight_query =
                            crate::context::screen_guidance_query(&initial.request);
                        let observed = self
                            .adapters
                            .reference(
                                include_page_text,
                                reference_kind,
                                highlight_query.as_deref(),
                            )
                            .await;
                        reference_observation = Some(crate::context::bind_live_reference_kind(
                            crate::context::select_live_reference(observed),
                            reference_kind,
                        ));
                    }
                    if let Some(observation) = &reference_observation {
                        self.publish(CoreEvent::new(
                            Some(task_id),
                            CoreEventKind::ReferenceContext {
                                summary: crate::context::reference_summary(observation),
                            },
                        ))?;
                    }
                } else if reference_observation.is_none() {
                    // A resumed process has only the durable consumed marker,
                    // never the selected text. Do not silently bind a new app.
                    reference_observation = Some(crate::context::bind_live_reference_kind(
                        crate::context::unavailable_reference(true),
                        reference_kind,
                    ));
                    self.publish(CoreEvent::new(
                        Some(task_id),
                        CoreEventKind::ReferenceContext {
                            summary: crate::context::reference_summary(
                                reference_observation.as_ref().expect("just initialized"),
                            ),
                        },
                    ))?;
                } else if let Some(previous) = reference_observation.clone()
                    && previous
                        .state
                        .get("available")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true)
                    && previous
                        .state
                        .get("target_changed")
                        .and_then(serde_json::Value::as_bool)
                        != Some(true)
                {
                    let refreshed = crate::context::refresh_live_reference(
                        &previous,
                        self.adapters
                            .reference(include_page_text, reference_kind, None)
                            .await,
                        reference_kind,
                    );
                    let target_changed = refreshed
                        .state
                        .get("target_changed")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true);
                    reference_observation = Some(refreshed);
                    if target_changed {
                        self.publish(CoreEvent::new(
                            Some(task_id),
                            CoreEventKind::ReferenceContext {
                                summary: crate::context::reference_summary(
                                    reference_observation.as_ref().expect("just refreshed"),
                                ),
                            },
                        ))?;
                    }
                }
                let observation = reference_observation
                    .as_ref()
                    .expect("explicit reference state is initialized");
                if (Utc::now().timestamp_millis() - observation.observed_at_unix_ms).abs()
                    > crate::context::REFERENCE_CONTEXT_TTL_MS
                    && observation
                        .state
                        .get("expired")
                        .and_then(serde_json::Value::as_bool)
                        != Some(true)
                {
                    reference_observation = Some(crate::context::bind_live_reference_kind(
                        crate::context::unavailable_reference(true),
                        reference_kind,
                    ));
                    self.publish(CoreEvent::new(
                        Some(task_id),
                        CoreEventKind::ReferenceContext {
                            summary: crate::context::reference_summary(
                                reference_observation.as_ref().expect("just initialized"),
                            ),
                        },
                    ))?;
                }
                vec![
                    reference_observation
                        .as_ref()
                        .expect("explicit reference state is initialized")
                        .clone(),
                ]
            } else {
                Vec::new()
            };
            let mut planning = if task.model_connection_check.is_some() {
                crate::setup::model_context(&task)?
            } else {
                crate::context::build_context(
                    &self.store,
                    &task,
                    if task.actions.len() >= contract.max_steps as usize {
                        Vec::new()
                    } else {
                        self.available_tools().await
                    },
                    observations,
                )?
            };
            let pending_model = self.model.pin();
            tokio::pin!(pending_model);
            let model = loop {
                let changed = self.control_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.get_task(task_id).await?.status == TaskStatus::Cancelled {
                    return Err(CoreError::Cancelled);
                }
                tokio::select! {
                    biased;
                    _ = &mut changed => {},
                    result = &mut pending_model => break result?,
                }
            };
            let destination = model.provider.data_destination()?;
            let tool_catalog = if task.model_connection_check.is_none() {
                crate::tool_discovery::apply(&mut planning,task.tool_selection.as_ref(),
                    task.tool_selection_rounds,task.tool_results.len()>task.tool_selection_result_count,
                    model.provider.tool_schema_limit())?
            } else { None };
            if let Some(feedback)=&task.planner_argument_feedback {
                feedback.validate()?;
                planning.untrusted_context.push(crate::model::UntrustedContext {
                    source:"planner_argument_feedback".into(),content:serde_json::to_string(feedback)?,
                });
                planning.trusted_constraints.push(crate::model_arguments::CORRECTION_GUIDANCE.into());
            }
            let offered_tools=planning.available_tools.iter().map(|tool|tool.name.clone()).collect::<BTreeSet<_>>();
            let requires_argument_proposal=planning.current_state["planning_phase"].as_str()==Some(crate::tool_discovery::ARGUMENT_PHASE);
            if let Some(check) = &task.model_connection_check {
                self.require_model_check_revision(check.revision)?;
                if crate::setup::provider_fingerprint(model.provider.as_ref())?
                    != check.provider_sha256
                {
                    return Err(crate::model_configuration::model_changed());
                }
            }
            let context = TurnContext {
                planning,
                previous_calls: crate::model::previous_tool_calls(&task)?,
                results: task
                    .tool_results
                    .iter()
                    .rev()
                    .take(8)
                    .cloned()
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect(),
                destination: destination.clone(),
            };
            let release_payload = model.provider.data_release_payload(&context)?;
            if let Some(destination) = &destination {
                self.approve_data_release(&task, destination, &context, &release_payload, &model)
                    .await?;
            }
            self.wait_until_runnable(task_id).await?;
            model.ensure_current()?;
            let (updates, mut prefixes) = tokio::sync::mpsc::channel(8);
            let response = model.provider.next_turn_stream_with_release_payload(
                context,
                updates,
                release_payload,
            );
            tokio::pin!(response);
            let turn = loop {
                let changed = self.control_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.get_task(task_id).await?.status == TaskStatus::Cancelled {
                    return Err(CoreError::Cancelled);
                }
                tokio::select! {
                    biased;
                    _ = model.revoked() => return Err(crate::model_configuration::model_changed()),
                    result=&mut response => break result, _=&mut changed => {},
                    Some(prefix)=prefixes.recv()=>if task.model_connection_check.is_none() { self.events.publish(CoreEvent::new(Some(task_id),CoreEventKind::ModelResponse{text:redact_for_persistence(&prefix),finished:false})); },
                }
            };
            self.wait_until_runnable(task_id).await?;
            model.ensure_current()?;
            let turn=match turn {
                Ok(turn)=>turn,
                Err(CoreError::ModelArguments(feedback)) if task.model_connection_check.is_none()
                    && task.model_argument_retries<crate::model_arguments::MAX_ARGUMENT_RETRIES
                    && offered_tools.contains(&feedback.tool)=> {
                    feedback.validate()?;
                    self.update_task(task_id,|task| {
                        if task.status.is_terminal() || self.runtime.is_stopped(task_id) {return Err(CoreError::Cancelled)}
                        if task.model_argument_retries>=crate::model_arguments::MAX_ARGUMENT_RETRIES {
                            return Err(CoreError::ModelArguments(feedback));
                        }
                        task.model_argument_retries+=1;
                        task.planner_argument_feedback=Some(feedback);
                        task.touch();Ok(())
                    }).await?;
                    continue;
                }
                Err(error)=>return Err(error),
            };
            if task.planner_argument_feedback.is_some() {
                self.update_task(task_id,|task|{task.planner_argument_feedback=None;task.touch();Ok(())}).await?;
            }
            if tool_catalog.is_some() {
                if requires_argument_proposal && matches!(turn,ModelTurn::Answer(_)) {
                    return Err(CoreError::Model("The selected model returned prose instead of an argument proposal or clarification. No action was dispatched.".into()));
                }
                let offered=match &turn {
                    ModelTurn::Actions(graph)=>graph.nodes.iter().all(|node|offered_tools.contains(node.proposal.action.kind())),
                    ModelTurn::Skills(plan)=>offered_tools.contains(if plan.preview {"preview_skills"} else {"run_skill"}),
                    ModelTurn::SkillDraft(_)=>offered_tools.contains("draft_skill"),
                    _=>true,
                };
                if !offered {return Err(CoreError::Model("Planner proposed an operation whose schema was not offered in this turn".into()))}
            }
            if let Some(check) = &task.model_connection_check {
                self.require_model_check_revision(check.revision)?;
                if crate::setup::provider_fingerprint(model.provider.as_ref())?
                    != check.provider_sha256
                {
                    return Err(crate::model_configuration::model_changed());
                }
            }
            let turn = match turn {
                ModelTurn::ToolSelection(selection) => {
                    let selection = tool_catalog.as_ref().ok_or_else(|| CoreError::Model(
                        "Tool schema selection is unavailable for this planning turn".into()))?.accept(selection)?;
                    self.update_task(task_id, |task| {
                        if task.status.is_terminal() || self.runtime.is_stopped(task_id) { return Err(CoreError::Cancelled) }
                        if task.tool_selection_rounds >= crate::tool_discovery::MAX_SELECTION_ROUNDS
                            || task.tool_selection.as_ref() == Some(&selection) {
                            return Err(CoreError::Model("Repeated or exhausted tool schema selection".into()));
                        }
                        task.tool_selection_rounds += 1;
                        task.tool_selection_result_count = task.tool_results.len();
                        task.tool_selection = Some(selection);
                        task.touch();
                        Ok(())
                    }).await?;
                    continue;
                }
                ModelTurn::Skills(plan) if task.model_connection_check.is_none() => {
                    let graph = self.store.expand_skill_plan(&plan, task_id)?;
                    if plan.preview {
                        let preview = crate::skills::preview_graph(&graph, task_id)?;
                        return self
                            .finalize_task(
                                task_id,
                                crate::finalization::Finish::Answer(format!(
                                    "Preview — no actions have run.\n\n{preview}"
                                )),
                            )
                            .await
                            .map(|_| ());
                    }
                    for node in &graph.nodes {
                        self.enforce_interaction_mode(&node.proposal.action)?;
                    }
                    ModelTurn::Actions(graph)
                }
                ModelTurn::SkillDraft(request) if task.model_connection_check.is_none() => {
                    if self.interaction_mode() == crate::interaction_mode::InteractionMode::Guide {
                        return Err(CoreError::PolicyDenied(
                            "Guide mode cannot save skill drafts".into(),
                        ));
                    }
                    let source = self.get_task(request.source_task_id).await?;
                    if source.conversation_id != task.conversation_id
                        || task.conversation_id.is_none()
                        || !self.store.skill_source_visible(
                            source.id,
                            task.conversation_id.expect("checked conversation"),
                        )?
                    {
                        return Err(CoreError::PermissionRequired(
                            "Use a verified source task from this conversation".into(),
                        ));
                    }
                    let draft = self.store.draft_parameterized_skill(&source, request)?;
                    self.store.append_audit(
                        Some(task_id),
                        None,
                        "skill_draft_created",
                        &json!({"skill_id":draft.id,"source_task_id":source.id}),
                    )?;
                    return self.finalize_task(task_id, crate::finalization::Finish::Answer(
                        format!("Saved ‘{}’ as a draft. Review its steps and parameters in Settings → Skills before enabling it.", draft.name)
                    )).await.map(|_| ());
                }
                ModelTurn::Skills(_) | ModelTurn::SkillDraft(_) => {
                    return Err(CoreError::Model(
                        "A model connection check cannot use skills".into(),
                    ));
                }
                turn => turn,
            };
            let turn = crate::model::guard_named_application_plan(&task.request, turn);
            match turn {
                ModelTurn::Answer(answer) if task.model_connection_check.is_some() => {
                    return self
                        .finish_answer(task_id, crate::setup::checked_answer(task_id, &answer)?)
                        .await;
                }
                ModelTurn::Actions(_) if task.model_connection_check.is_some() => {
                    return Err(CoreError::Model("The connection check returned tool actions instead of the requested answer. No tool was executed.".into()));
                }
                ModelTurn::Answer(answer) => return self.finish_answer(task_id, answer).await,
                ModelTurn::Skills(_) | ModelTurn::SkillDraft(_) | ModelTurn::ToolSelection(_) => unreachable!("planning metadata turns were handled above"),
                ModelTurn::Actions(graph) => {
                    let count = graph.nodes.len();
                    if task.actions.len().saturating_add(count) > contract.max_steps as usize {
                        self.finalize_task(task_id, crate::finalization::Finish::Interrupted {
                            summary: "The tool budget is exhausted. Review the completed work; Continue starts a new run with up to 32 steps and the same folders. Expanded access still requires approval.".into(),
                            budget_exhausted: true,
                        }).await?;
                        return Ok(());
                    }
                    self.update_task(task_id, |task| {
                        for (id, digest) in crate::skills::graph_bindings(&graph)? {
                            if task.reviewed_skill_bindings.insert(id, digest.clone()).is_some_and(|old| old != digest) {
                                return Err(CoreError::ApprovalRejected("A skill changed during this task".into()));
                            }
                        }
                        task.append_plan(graph).map_err(CoreError::InvalidAction)
                    })
                    .await?;
                    self.publish(CoreEvent::new(
                        Some(task_id),
                        CoreEventKind::PlanGenerated {
                            action_count: count,
                        },
                    ))?;
                }
            }
        }
    }

    async fn wait_for_streamed_prefix(
        &self,
        task_id: Uuid,
        streamed_gate: &mut Option<tokio::sync::watch::Receiver<bool>>,
    ) -> CoreResult<()> {
        let Some(receiver) = streamed_gate.as_mut() else {
            return Ok(());
        };
        loop {
            if self.runtime.is_stopped(task_id) {
                return Err(CoreError::Cancelled);
            }
            if *receiver.borrow_and_update() {
                *streamed_gate = None;
                return Ok(());
            }
            receiver.changed().await.map_err(|_| CoreError::Cancelled)?;
        }
    }

    async fn approve_data_release(
        &self,
        task: &Task,
        destination: &str,
        context: &TurnContext,
        payload: &[u8],
        model: &crate::model_configuration::ModelLease,
    ) -> CoreResult<()> {
        use sha2::{Digest, Sha256};
        model.ensure_current()?;
        let sources = context
            .planning
            .untrusted_context
            .iter()
            .filter(|c| !c.content.is_empty())
            .map(|c| c.source.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let explanation = format!(
            "Send this request and selected context to {destination}? Sources: {sources}; {} verified tool results; {} bytes. This endpoint may process data outside this device.\n\nExact data selected for release:\n{}",
            context.results.len(),
            payload.len(),
            String::from_utf8_lossy(payload)
        );
        let proposal = crate::domain::ActionProposal {
            id: Uuid::new_v4(),
            task_id: task.id,
            action: Action::AskUser {
                question: explanation.clone(),
            },
            expected_outcome: crate::domain::ExpectedOutcome::UserAnswered,
            target_resource: destination.into(),
            provenance: crate::domain::Provenance::user(),
            metadata: std::collections::BTreeMap::from([(
                "payload_sha256".into(),
                format!("{:x}", Sha256::digest(payload)),
            )]),
        };
        self.await_approval_bound_to_model(
            &proposal,
            RiskLevel::Consequential,
            explanation,
            crate::policy::approval_digest(&proposal)?,
            Some(model),
        )
        .await
    }

    async fn finish_answer(&self, task_id: Uuid, answer: String) -> CoreResult<()> {
        self.wait_until_runnable(task_id).await?;
        let task = self.get_task(task_id).await?;
        let repeated_request =
            crate::model::reject_action_request_echo(&task.request, &answer).is_err();
        let safe_deferral = crate::model::normalize_safe_action_deferral(&answer);
        if task.actions.is_empty()
            && (repeated_request
                || (task.continuation_of.is_none()
                    && crate::intent::request_requires_execution(&task.request)
                    && safe_deferral.is_none()))
        {
            let explanation = if repeated_request {
                "No operation was completed. The model repeated the request instead of providing an answer or executable plan."
            } else {
                "The request required an operation, but the model produced no executable action plan. No operation was completed."
            };
            return self
                .finalize_task(
                    task_id,
                    crate::finalization::Finish::Failure(explanation.into()),
                )
                .await
                .map(|_| ());
        }
        if let Some(safe_deferral) = safe_deferral
            && task.actions.is_empty()
            && task.continuation_of.is_none()
        {
            return self
                .finalize_task(task_id, crate::finalization::Finish::Failure(safe_deferral))
                .await
                .map(|_| ());
        }
        let answer = if repeated_request {
            crate::domain::ExecutionFacts::for_task(&task).summary()
        } else {
            answer
        };
        self.finalize_task(task_id, crate::finalization::Finish::Answer(answer))
            .await
            .map(|_| ())
    }

    fn ready_procedure_stream_cohorts(
        &self,
        task: &Task,
        ready: &[Uuid],
    ) -> CoreResult<(BTreeSet<Uuid>, Vec<Vec<Uuid>>)> {
        let Some(procedure_id) = task
            .actions
            .values()
            .find_map(|state| state.proposal.metadata.get("procedure_id"))
        else {
            return Ok((BTreeSet::new(), Vec::new()));
        };
        let checkpoint = self
            .store
            .load_procedure_checkpoint(task.id)?
            .ok_or_else(|| {
                CoreError::VerificationFailed(
                    "Procedure stream scheduler has no durable checkpoint".into(),
                )
            })?;
        if checkpoint.procedure.id != *procedure_id {
            return Err(CoreError::VerificationFailed(
                "Procedure stream scheduler loaded another procedure".into(),
            ));
        }
        if checkpoint.procedure.streams.is_empty() {
            return Ok((BTreeSet::new(), Vec::new()));
        }

        let mut action_by_node = BTreeMap::<String, Uuid>::new();
        for (action_id, state) in &task.actions {
            if state.proposal.metadata.get("procedure_id") != Some(procedure_id) {
                return Err(CoreError::VerificationFailed(
                    "Procedure task mixes stream actions from another procedure".into(),
                ));
            }
            let node_id = state
                .proposal
                .metadata
                .get("procedure_node_id")
                .ok_or_else(|| {
                    CoreError::VerificationFailed(
                        "Procedure stream action has no node identity".into(),
                    )
                })?;
            if action_by_node.insert(node_id.clone(), *action_id).is_some() {
                return Err(CoreError::VerificationFailed(
                    "Procedure stream node has multiple task actions".into(),
                ));
            }
        }

        let mut adjacency = BTreeMap::<String, BTreeSet<String>>::new();
        for channel in &checkpoint.procedure.streams {
            adjacency
                .entry(channel.producer_node.clone())
                .or_default()
                .insert(channel.consumer_node.clone());
            adjacency
                .entry(channel.consumer_node.clone())
                .or_default()
                .insert(channel.producer_node.clone());
        }
        let mut unvisited = adjacency.keys().cloned().collect::<BTreeSet<_>>();
        let ready_ids = ready.iter().copied().collect::<BTreeSet<_>>();
        let mut stream_action_ids = BTreeSet::new();
        let mut ready_cohorts = Vec::new();
        while let Some(first) = unvisited.pop_first() {
            let mut pending = vec![first.clone()];
            let mut nodes = BTreeSet::new();
            while let Some(node) = pending.pop() {
                if !nodes.insert(node.clone()) {
                    continue;
                }
                if let Some(neighbors) = adjacency.get(&node) {
                    for neighbor in neighbors {
                        unvisited.remove(neighbor);
                        if !nodes.contains(neighbor) {
                            pending.push(neighbor.clone());
                        }
                    }
                }
            }
            if nodes.len() > 16 {
                return Err(CoreError::InvalidAction(
                    "Connected procedure stream cohorts are limited to sixteen calls".into(),
                ));
            }
            let cohort_actions = nodes
                .iter()
                .filter_map(|node_id| action_by_node.get(node_id).copied())
                .collect::<BTreeSet<_>>();
            stream_action_ids.extend(cohort_actions.iter().copied());
            let is_complete_ready_cohort = cohort_actions.len() == nodes.len()
                && cohort_actions
                    .iter()
                    .all(|action_id| ready_ids.contains(action_id));
            if is_complete_ready_cohort {
                ready_cohorts.push(cohort_actions.into_iter().collect());
            } else if cohort_actions
                .iter()
                .any(|action_id| ready_ids.contains(action_id))
            {
                return Err(CoreError::PermissionRequired(
                    "A ready procedure stream endpoint has no complete ready peer cohort".into(),
                ));
            }
        }
        Ok((stream_action_ids, ready_cohorts))
    }

    async fn execute_ready_actions(
        &self,
        task_id: Uuid,
    ) -> CoreResult<Vec<(Uuid, Result<(), StepFailure>)>> {
        let mut active = crate::scheduling::InFlight::new();
        let mut parallel_read_limit = None;
        let mut outcomes = Vec::new();
        let mut failed = false;
        let mut serial = false;
        let mut _wave_registrations = Vec::new();
        loop {
            let changed = self.control_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let current = self.get_task(task_id).await?;
            let runnable = current.ready_actions();
            // An admitted but unpolled successor can be rewired by a
            // correction. Drop that future until its new dependencies finish.
            active.retain(|id| {
                current.action_is_current(id)
                    && current.actions.get(&id).is_some_and(|state| {
                        state.status != ActionStatus::Pending || runnable.contains(&id)
                    })
            });
            if serial
                && !active
                    .ids()
                    .any(|id| !crate::scheduling::parallel_read(&current, id))
            {
                serial = false;
            }
            if !failed && !serial {
                let task = current;
                let ready = self
                    .execution_timings
                    .lock()
                    .expect("timings poisoned")
                    .ready(&task);
                let ready_reads = ready
                    .iter()
                    .filter(|id| crate::scheduling::parallel_read(&task, **id))
                    .count();
                let active_reads = active
                    .ids()
                    .filter(|id| crate::scheduling::parallel_read(&task, *id))
                    .count();
                if parallel_read_limit.is_none() && ready_reads + active_reads > 1 {
                    // The native probe reads host/process memory counters. Keep
                    // that work off the async executor, and sample only for a
                    // wave that can actually use more than one scoped read.
                    let available = tokio::task::spawn_blocking(sage_host_memory::available_bytes)
                        .await
                        .ok()
                        .and_then(Result::ok);
                    parallel_read_limit = Some(crate::scheduling::parallel_read_limit(available));
                }
                let read_limit =
                    parallel_read_limit.unwrap_or(crate::scheduling::MAX_PARALLEL_READS);
                let (stream_action_ids, stream_cohorts) =
                    self.ready_procedure_stream_cohorts(&task, &ready)?;
                let mut stream_cohort_started = false;
                if active.len() == 0
                    && let Some(cohort) = stream_cohorts.into_iter().next()
                {
                    _wave_registrations
                        .push(self.register_procedure_dispatch_wave(task_id, &cohort)?);
                    for id in cohort {
                        active.push(id, self.execute_action(task_id, id));
                    }
                    stream_cohort_started = true;
                }
                if !stream_cohort_started {
                    for id in ready {
                        if stream_action_ids.contains(&id) || active.contains(id) {
                            continue;
                        }
                        let parallel = crate::scheduling::parallel_read(&task, id);
                        if !parallel && active.len() != 0 {
                            continue;
                        }
                        if parallel && active.len() >= read_limit {
                            break;
                        }
                        if active.len() == crate::scheduling::MAX_PARALLEL_READS {
                            break;
                        }
                        active.push(id, self.execute_action(task_id, id));
                        if !parallel {
                            serial = true;
                            break;
                        }
                    }
                }
            }
            let completed = tokio::select! { biased;
                _ = &mut changed => continue,
                result = active.next() => result,
            };
            let Some((id, result)) = completed else {
                break;
            };
            failed |= result.is_err();
            outcomes.push((id, result));
            // Settle already admitted work on error. Mutations and approval
            // requests are admitted alone, preserving their exact effect gate.
            if active.len() == 0 && (failed || serial) {
                break;
            }
        }
        Ok(outcomes)
    }

    async fn execute_action(&self, task_id: Uuid, action_id: Uuid) -> Result<(), StepFailure> {
        let _prepared = self.files.preparation_guard(action_id);
        let result = self.execute_action_inner(task_id, action_id).await;
        if let Err(error) = &result {
            let is_stream_action = self.procedure_dispatch_wave_for_action(action_id).is_some();
            self.abort_procedure_dispatch_wave(action_id, error).await;
            if is_stream_action {
                self.cancel_procedure_stream_run(task_id);
            }
            self.capabilities.revoke_action(task_id, action_id).await;
        }
        self.files.discard(action_id);
        let Err(error) = result else {
            return Ok(());
        };
        let mut tasks = self.tasks.write().await;
        let Some(task) = tasks.get(&task_id).cloned() else {
            return Err(StepFailure {
                recoverable: false,
                observation: json!({"error":error.to_string()}),
                error,
            });
        };
        if !task.action_is_current(action_id) {
            return Ok(());
        }
        let confirmed = task
            .actions
            .get(&action_id)
            .is_some_and(|action| action.status == ActionStatus::Succeeded)
            && task
                .tool_results
                .iter()
                .rev()
                .find(|result| result.action_id == action_id)
                .is_some_and(|result| result.verdict == crate::contracts::Verdict::Confirmed);
        if confirmed {
            return Err(StepFailure {
                recoverable: false,
                observation: json!({"verified":true,"error":error.to_string()}),
                error,
            });
        }
        let committed = self
            .store
            .commit_interrupted_action(task, action_id, &error.to_string());
        let may_have_executed = match committed {
            Ok((task, event, may_have_executed)) => {
                tasks.insert(task_id, task);
                drop(tasks);
                self.events.publish(event);
                may_have_executed
            }
            Err(persistence) => {
                // A failed state commit must never turn into a model retry.
                return Err(StepFailure {
                    recoverable: false,
                    observation: json!({"error":error.to_string(),"state_error":persistence.to_string()}),
                    error: persistence,
                });
            }
        };
        Err(StepFailure {
            recoverable: !may_have_executed
                && !matches!(
                    error,
                    CoreError::ApprovalRejected(_)
                        | CoreError::PolicyDenied(_)
                        | CoreError::Cancelled
                        | CoreError::Storage(_)
                        | CoreError::SecretStore(_)
                ),
            observation: json!({"error":error.to_string()}),
            error,
        })
    }

    async fn execute_action_inner(&self, task_id: Uuid, action_id: Uuid) -> CoreResult<()> {
        if self
            .get_task(task_id)
            .await?
            .model_connection_check
            .is_some()
        {
            return Err(CoreError::PolicyDenied(
                "Model connection checks cannot execute tools".into(),
            ));
        }
        self.update_action(task_id, action_id, |state| {
            state.status = ActionStatus::Compiling;
            state.attempts += 1;
            Ok(())
        })
        .await?;
        let task = self.get_task(task_id).await?;
        let raw = task
            .actions
            .get(&action_id)
            .ok_or_else(|| CoreError::InvalidAction("action disappeared".into()))?
            .proposal
            .clone();
        self.validate_routine_binding(&task)?;
        let raw = if crate::plan_bindings::has_input(&raw) {
            let store = self.store.clone();
            let binding_task = task.clone();
            crate::execution::io::bounded_read(move |_| {
                crate::plan_bindings::materialize(&binding_task, &raw, &store)
            })
            .await?
        } else {
            raw
        };
        let resolver = self.resolver.clone();
        let mut proposal =
            crate::execution::io::bounded_read(move |_| resolver.prepare_proposal(&raw)).await?;
        self.enforce_interaction_mode(&proposal.action)?;
        if let Action::OpenBrowserTab { application, .. } = &proposal.action
            && task.dependencies.get(&action_id).is_some_and(|dependencies| {
                dependencies.iter().any(|id| {
                    task.actions.get(id).is_some_and(|state| {
                        state.status == ActionStatus::Succeeded
                            && matches!(&state.proposal.action, Action::OpenApplication { application: launched } if launched == application)
                    })
                })
            })
        {
            // The MV3 companion's reconnect alarm can take 30 seconds after
            // Sage restarts. Wait for that connection before the first URL
            // dispatch; never retry an action or switch executors.
            if !self
                .adapters
                .supports_feature("browser", "browser_tab_opening_v2")
                .await
            {
                self.update_action(task_id, action_id, |state| {
                    state.summary = Some("Waiting for the Chrome companion to reconnect".into());
                    Ok(())
                })
                .await?;
                self.adapters
                    .wait_for_feature(
                        "browser",
                        "browser_tab_opening_v2",
                        std::time::Duration::from_secs(35),
                    )
                    .await;
            }
        }
        let availability = self.current_availability().await;
        self.compiler.compile(proposal.clone(), &availability)?;
        if matches!(proposal.action, Action::CreateSchedule { .. }) {
            proposal = crate::schedule_control::prepare_async(self.resolver.clone(), proposal, task.created_at).await?;
        }
        if crate::model_control::is_control(&proposal.action) {
            crate::model_control::prepare(&self.model, &mut proposal)?;
        }
        if crate::memory_control::is_control(&proposal.action) {
            proposal = crate::memory_control::prepare(self.store.clone(), task.clone(), proposal).await?;
        }
        if crate::device_control::is_control(&proposal.action) {
            proposal = crate::device_control::prepare(self.store.clone(), self.peer_identity.clone(), proposal).await?;
        }
        if crate::conversation_control::is_control(&proposal.action) {
            self.store.prepare_conversation_control(&mut proposal)?;
        }
        if matches!(proposal.action, Action::ChangeSetting { .. }) {
            self.audio.prepare(&mut proposal).await?;
        }
        if proposal.action.domain() == crate::domain::ExecutionDomain::Browser
            && !matches!(proposal.action, Action::OpenBrowserTab { .. })
        {
            let target: crate::browser_target::BrowserTarget = serde_json::from_value(
                self.adapters
                    .request("browser", "binding", json!({}))
                    .await?,
            )?;
            target.validate()?;
            if matches!(
                &proposal.action,
                Action::SetBrowserControl { .. }
                    | Action::InspectBrowserPage {}
                    | Action::SearchBrowserPage { .. }
                    | Action::FindBrowserText { .. }
                    | Action::FillBrowserField { .. }
                    | Action::SelectBrowserOption { .. }
                    | Action::FollowBrowserLink { .. }
                    | Action::ActivateBrowserControl { .. }
                    | Action::ScrollBrowserPage { .. }
                    | Action::BrowserTabControl { .. }
            ) {
                proposal.target_resource = target.origin.clone();
            }
            proposal
                .metadata
                .insert("browser_target".into(), serde_json::to_string(&target)?);
            if let Action::SearchBrowserPage { selector, query } = &proposal.action {
                let resolved = self
                    .adapters
                    .request(
                        "browser",
                        "prepare_search",
                        json!({"browser_target":target,"selector":selector,"query":query}),
                    )
                    .await?;
                let resolved_target: crate::browser_target::BrowserTarget =
                    serde_json::from_value(resolved["browser_target"].clone())?;
                if resolved_target != target {
                    return Err(CoreError::InvalidAction(
                        "The paired document changed during search preparation".into(),
                    ));
                }
                for (field, key) in [
                    ("url", "browser_search_url"),
                    ("query_key", "browser_search_key"),
                ] {
                    let value = resolved[field].as_str().ok_or_else(|| {
                        CoreError::InvalidAction(
                            "The page did not expose a supported GET search form".into(),
                        )
                    })?;
                    proposal.metadata.insert(key.into(), value.into());
                }
                crate::browser_target::search_destination(&proposal)?;
            }
            if let Action::ActivateBrowserControl {
                expected_visible, ..
            } = &proposal.action
            {
                let prepared = self
                    .adapters
                    .request(
                        "browser",
                        "prepare_activation",
                        json!({"browser_target":target,"action":proposal.action}),
                    )
                    .await?;
                let prepared_target: crate::browser_target::BrowserTarget =
                    serde_json::from_value(prepared["browser_target"].clone())?;
                let anchor: crate::browser_target::BrowserActivationAnchor =
                    serde_json::from_value(prepared["activation_anchor"].clone())?;
                if prepared_target != target {
                    return Err(CoreError::CapabilityRejected(
                        "Paired document changed during activation preparation".into(),
                    ));
                }
                anchor.validate(*expected_visible)?;
                proposal.metadata.insert(
                    "browser_activation_anchor".into(),
                    serde_json::to_string(&anchor)?,
                );
            }
            if let Action::FollowBrowserLink { selector } = &proposal.action {
                let resolved = self
                    .adapters
                    .request(
                        "browser",
                        "prepare_link",
                        json!({"browser_target":target,"selector":selector}),
                    )
                    .await?;
                let resolved_target: crate::browser_target::BrowserTarget =
                    serde_json::from_value(resolved["browser_target"].clone())?;
                let destination = resolved["url"].as_str().ok_or_else(|| {
                    CoreError::InvalidAction("Browser did not resolve the selected link".into())
                })?;
                let parsed = url::Url::parse(destination).map_err(|_| {
                    CoreError::InvalidAction("Browser link destination is invalid".into())
                })?;
                if resolved_target != target
                    || destination.len() > 4096
                    || destination == target.url.as_str()
                    || parsed.origin().ascii_serialization() != target.origin
                    || !matches!(parsed.scheme(), "http" | "https")
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || parsed.query().is_some()
                    || parsed.fragment().is_some()
                    || parsed.as_str() != destination
                {
                    return Err(CoreError::PolicyDenied(
                        "The selected link is not a stable same-origin destination".into(),
                    ));
                }
                proposal
                    .metadata
                    .insert("browser_link_url".into(), destination.into());
            }
            if matches!(proposal.action, Action::ScrollBrowserPage { .. }) {
                let prepared = self
                    .adapters
                    .request(
                        "browser",
                        "prepare_scroll",
                        json!({"browser_target":target}),
                    )
                    .await?;
                let prepared_target: crate::browser_target::BrowserTarget =
                    serde_json::from_value(prepared["browser_target"].clone())?;
                let start_y = prepared["scroll_y"].as_f64().ok_or_else(|| {
                    CoreError::InvalidAction("Browser omitted its scroll position".into())
                })?;
                if prepared_target != target
                    || !start_y.is_finite()
                    || !(0.0..=10_000_000.0).contains(&start_y)
                {
                    return Err(CoreError::PolicyDenied(
                        "The paired browser document or scroll position is invalid".into(),
                    ));
                }
                proposal
                    .metadata
                    .insert("browser_scroll_start_y".into(), start_y.to_string());
            }
            if let Action::BrowserTabControl { operation } = &proposal.action {
                let prepared = self
                    .adapters
                    .request(
                        "browser",
                        "prepare_tab_control",
                        json!({"browser_target":target,"operation":operation}),
                    )
                    .await?;
                let prepared_target: crate::browser_target::BrowserTarget =
                    serde_json::from_value(prepared["browser_target"].clone())?;
                let before: crate::domain::BrowserTabState =
                    serde_json::from_value(prepared["state"].clone())?;
                let after = operation.expected_state(&before).ok_or_else(|| {
                    CoreError::InvalidAction(
                        "Current browser tab state cannot safely perform this control".into(),
                    )
                })?;
                if prepared_target != target {
                    return Err(CoreError::CapabilityRejected(
                        "Paired tab changed during tab-control preparation".into(),
                    ));
                }
                proposal.metadata.insert(
                    "browser_tab_control_before".into(),
                    serde_json::to_string(&before)?,
                );
                proposal.metadata.insert(
                    "browser_tab_control_after".into(),
                    serde_json::to_string(&after)?,
                );
            }
        }
        if let Action::OpenBrowserTab {
            application,
            url,
            new_window,
        } = proposal.action.clone()
        {
            let native_session = self.adapters.session_id("native").await.ok_or_else(|| {
                CoreError::ExecutorUnavailable("The native Sage client disconnected".into())
            })?;
            let target = self.prepared_application(&application).await?;
            if self.adapters.session_id("native").await.as_ref() != Some(&native_session) {
                return Err(CoreError::ExecutorUnavailable(
                    "The native Sage client changed during browser preparation".into(),
                ));
            }
            let browser_session = self.adapters.session_id("browser").await.ok_or_else(|| {
                CoreError::ExecutorUnavailable(
                    "Connect the Sage Chrome companion before opening a browser tab. No URL was sent.".into(),
                )
            })?;
            if !self
                .adapters
                .supports_feature("browser", "browser_tab_opening_v2")
                .await
            {
                return Err(CoreError::ExecutorUnavailable(
                    "The connected Sage Chrome companion lacks verified new-tab support. No URL was sent.".into(),
                ));
            }
            proposal.action = Action::OpenBrowserTab {
                application: target.identifier.clone(),
                url: url.clone(),
                new_window,
            };
            proposal.target_resource = crate::browser_launch::resource_origin(&url)?;
            proposal
                .metadata
                .insert("application_target".into(), serde_json::to_string(&target)?);
            proposal
                .metadata
                .insert("browser_open_native_session".into(), native_session);
            proposal
                .metadata
                .insert("browser_open_session".into(), browser_session);
        } else if let Action::CloseApplication { application } = &proposal.action {
            let target = self.prepared_application(application).await?;
            let session = self.adapters.session_id("native").await.ok_or_else(||
                CoreError::ExecutorUnavailable("Native adapter is unavailable".into()))?;
            let response = self.adapters.request_in_session("native", &session,
                "prepare_application_close", json!({"application_target":target})).await?;
            let observed: crate::application_target::ApplicationTarget =
                serde_json::from_value(response["application_target"].clone())?;
            let anchor: crate::application_target::ApplicationCloseAnchor =
                serde_json::from_value(response["anchor"].clone())?;
            anchor.validate()?;
            if observed != target || response["observed_process_id"].as_u64() != Some(u64::from(anchor.process_id)) {
                return Err(CoreError::VerificationFailed("Application changed during close preparation".into()));
            }
            proposal.action = Action::CloseApplication { application:target.identifier.clone() };
            proposal.target_resource = target.identifier.clone();
            proposal.metadata.insert("application_target".into(), serde_json::to_string(&target)?);
            proposal.metadata.insert("application_close_anchor".into(), serde_json::to_string(&anchor)?);
            proposal.metadata.insert("application_close_session".into(), session);
        } else if let Action::OpenApplication { application }
        | Action::InspectApplication { application } = &proposal.action
        {
            let inspection = matches!(proposal.action, Action::InspectApplication { .. });
            let target = self.prepared_application(application).await?;
            proposal.action = if inspection {
                Action::InspectApplication {
                    application: target.identifier.clone(),
                }
            } else {
                Action::OpenApplication {
                    application: target.identifier.clone(),
                }
            };
            proposal.target_resource = target.identifier.clone();
            // Always replace model-supplied metadata with the native observation.
            proposal
                .metadata
                .insert("application_target".into(), serde_json::to_string(&target)?);
        } else if let Action::OpenUserFolder {
            application,
            folder,
        } = &proposal.action
        {
            let target = self.prepared_application(application).await?;
            proposal.action = Action::OpenUserFolder {
                application: target.identifier.clone(),
                folder: *folder,
            };
            proposal.target_resource = target.identifier.clone();
            proposal
                .metadata
                .insert("application_target".into(), serde_json::to_string(&target)?);
        } else if matches!(proposal.action, Action::SetApplicationControl { .. }) {
            self.prepare_application_control(&mut proposal, None)
                .await?;
        } else if matches!(proposal.action, Action::EditApplication { .. }) {
            self.prepare_application_edit(&mut proposal, None).await?;
        } else if matches!(proposal.action, Action::ControlApplicationWindow { .. }) {
            self.prepare_application_window(&mut proposal, None).await?;
        } else if matches!(proposal.action, Action::TypeText { .. }) {
            self.prepare_application_text_entry(&mut proposal, None)
                .await?;
        } else if matches!(
            proposal.action,
            Action::ActivateApplicationControl { .. } | Action::SetApplicationToggle { .. }
        ) {
            self.prepare_application_interaction(&mut proposal, None)
                .await?;
        }
        if !matches!(proposal.action, Action::SearchFiles { .. }) {
            crate::verification::bind_required_outcome(&mut proposal)?;
        }
        self.files.prepare(&mut proposal).await?;
        let prepared = crate::contracts::PreparedAction::new(
            &proposal,
            task.tool_results
                .iter()
                .map(|result| result.action_id)
                .collect(),
        )?;
        self.commit_task_transition(task_id, |task| {
            self.store.commit_prepared_action(task, &prepared)
        })
        .await?;

        let decision = self.policy.evaluate(
            &proposal,
            &PolicyContext {
                task_request: task.request.clone(),
                has_fresh_native_authentication: false,
                is_recovery_attempt: task.recovery_attempt,
            },
        )?;
        // Routine opening and non-sensitive saved-device metadata are task
        // scope, including model proposals. Device reads cannot write, pair,
        // contact a recipient or authorize a future transfer.
        // The signed target, bounded destination, one-use grant and independent
        // readback below remain mandatory. Partial voice input is not scope.
        let scoped = ((crate::policy::routine_opening(&proposal.action)
            || crate::device_control::is_read(&proposal.action))
            && !proposal.metadata.contains_key("streamed_prefix"))
            || task
                .contract
                .as_ref()
                .is_some_and(|scope| scope.covers(&proposal.action));
        let mut approved = false;
        match decision {
            PolicyDecision::Deny { reason, .. } => {
                self.publish(CoreEvent::new(
                    Some(task_id),
                    CoreEventKind::PolicyDenied {
                        action_id,
                        reason: reason.clone(),
                    },
                ))?;
                return Err(CoreError::PolicyDenied(reason));
            }
            PolicyDecision::RequireApproval {
                risk,
                explanation,
                digest,
            } => {
                if crate::policy::requires_explicit_user_approval(&proposal.action, scoped, risk) {
                    let explanation = format!("{explanation}\n\n{}", prepared.preview);
                    self.await_approval(&proposal, risk, explanation, digest)
                        .await?;
                    approved = true;
                }
            }
            PolicyDecision::Allow { .. } => {}
        }

        let contract = task
            .contract
            .as_ref()
            .ok_or_else(|| CoreError::PermissionRequired("Missing task scope".into()))?;
        contract.validate(task_id)?;
        crate::authorization::authorize(
            scoped || matches!(proposal.action, Action::AskUser { .. }),
            approved,
            crate::policy::classify(&proposal.action) >= RiskLevel::Destructive,
            false,
            false,
        )?;

        if let Action::AskUser { question } = &proposal.action {
            self.commit_dispatch(task_id, &prepared, None, "native-user-interaction")
                .await?;
            let receipt = self.await_question(&proposal, question.clone()).await?;
            return self
                .observe_and_verify(task_id, action_id, &proposal, &receipt)
                .await;
        }

        // Approval may have waited several minutes. Cancellation and resources
        // must be checked again before issuing a new single-use grant.
        self.wait_until_runnable(task_id).await?;
        let _effect_lease = self.effect_ownership.acquire_action(&prepared).await?;
        // Keep creation, fresh observation and its saved verification ahead of
        // any firing or native schedule-management operation.
        let _schedule_creation = if matches!(proposal.action, Action::CreateSchedule { .. }) {
            Some(self.scheduler_lane.lock().await)
        } else { None };
        self.wait_until_runnable(task_id).await?;
        contract.validate(task_id)?;
        self.validate_routine_binding(&task)?;
        if crate::plan_bindings::has_input(&proposal) {
            let binding_task = self.get_task(task_id).await?;
            let bound = proposal.clone();
            let store = self.store.clone();
            let rebound = crate::execution::io::bounded_read(move |_| {
                crate::plan_bindings::materialize(&binding_task, &bound, &store)
            })
            .await?;
            if rebound != proposal {
                return Err(CoreError::ApprovalRejected(
                    "The verified plan inputs changed while awaiting approval.".into(),
                ));
            }
        }
        let resolver = self.resolver.clone();
        let proposed = proposal.clone();
        let mut refreshed =
            crate::execution::io::bounded_read(move |_| resolver.prepare_proposal(&proposed))
                .await?;
        if matches!(refreshed.action, Action::OpenBrowserTab { .. }) {
            if proposal.metadata.get("browser_open_session")
                != self.adapters.session_id("browser").await.as_ref()
                || proposal.metadata.get("browser_open_native_session")
                    != self.adapters.session_id("native").await.as_ref()
            {
                return Err(CoreError::ApprovalRejected(
                    "The Sage browser or native client changed while awaiting approval".into(),
                ));
            }
            if let Action::OpenBrowserTab {
                application, url, ..
            } = &refreshed.action
            {
                let target =
                    crate::application_target::ApplicationTarget::from_proposal(&proposal)?;
                if target.identifier != *application {
                    return Err(CoreError::ApprovalRejected(
                        "The signed Chrome identity changed while awaiting approval".into(),
                    ));
                }
                refreshed.target_resource = crate::browser_launch::resource_origin(url)?;
                refreshed
                    .metadata
                    .insert("application_target".into(), serde_json::to_string(&target)?);
                refreshed.metadata.insert(
                    "browser_open_native_session".into(),
                    proposal.metadata["browser_open_native_session"].clone(),
                );
                refreshed.metadata.insert(
                    "browser_open_session".into(),
                    proposal.metadata["browser_open_session"].clone(),
                );
            }
        } else if refreshed.action.domain() == crate::domain::ExecutionDomain::Browser {
            let expected: crate::browser_target::BrowserTarget =
                serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(
                    || CoreError::ApprovalRejected("Approved browser identity is missing".into()),
                )?)?;
            expected.validate()?;
            let current: crate::browser_target::BrowserTarget = serde_json::from_value(
                self.adapters
                    .request("browser", "binding", json!({}))
                    .await?,
            )?;
            current.validate()?;
            if current != expected {
                return Err(CoreError::ApprovalRejected(
                    "The paired browser document changed while awaiting approval".into(),
                ));
            }
            // The filesystem resolver has no live browser identity and uses a
            // placeholder for these actions. Restore only the freshly checked
            // approved origin before comparing the complete proposal.
            if !matches!(refreshed.action, Action::NavigateUrl { .. }) {
                refreshed.target_resource = current.origin;
            }
        } else if matches!(refreshed.action, Action::CreateSchedule { .. }) {
            refreshed = crate::schedule_control::prepare_async(self.resolver.clone(), refreshed, task.created_at).await?;
        } else if crate::model_control::is_control(&refreshed.action) {
            crate::model_control::prepare(&self.model, &mut refreshed)?;
        } else if crate::memory_control::is_control(&refreshed.action) {
            refreshed = crate::memory_control::prepare(self.store.clone(), task.clone(), refreshed).await?;
        } else if crate::device_control::is_control(&refreshed.action) {
            refreshed = crate::device_control::prepare(self.store.clone(), self.peer_identity.clone(), refreshed).await?;
        } else if crate::conversation_control::is_control(&refreshed.action) {
            self.store.prepare_conversation_control(&mut refreshed)?;
        } else if matches!(refreshed.action, Action::ChangeSetting { .. }) {
            self.audio.refresh(&proposal).await?;
        } else if matches!(refreshed.action, Action::SetApplicationControl { .. }) {
            self.prepare_application_control(&mut refreshed, Some(&proposal))
                .await?;
        } else if matches!(refreshed.action, Action::EditApplication { .. }) {
            self.prepare_application_edit(&mut refreshed, Some(&proposal))
                .await?;
        } else if matches!(refreshed.action, Action::ControlApplicationWindow { .. }) {
            self.prepare_application_window(&mut refreshed, Some(&proposal))
                .await?;
        } else if matches!(refreshed.action, Action::TypeText { .. }) {
            self.prepare_application_text_entry(&mut refreshed, Some(&proposal))
                .await?;
        } else if matches!(
            refreshed.action,
            Action::ActivateApplicationControl { .. } | Action::SetApplicationToggle { .. }
        ) {
            self.prepare_application_interaction(&mut refreshed, Some(&proposal))
                .await?;
        }
        if refreshed != proposal {
            return Err(CoreError::ApprovalRejected(
                "Resource changed while awaiting approval.".into(),
            ));
        }
        self.enforce_interaction_mode(&refreshed.action)?;
        let availability = self.current_availability().await;
        let compiled = self.compiler.compile(proposal.clone(), &availability)?;
        let implementation = self.broker.select(&compiled)?.clone();
        let expects_streams = proposal
            .metadata
            .get("procedure_stream_node")
            .is_some_and(|value| value == "true");
        if expects_streams
            && !self
                .broker
                .supports_procedure_streams(implementation.executor)
        {
            return Err(CoreError::ExecutorUnavailable(
                "No registered executor is qualified for this procedure stream".into(),
            ));
        }
        if matches!(proposal.action, Action::ForgetMemory { .. } | Action::UpdateMemory { .. }) {
            self.cancel_context_readers(Some(task_id)).await?;
            self.wait_until_runnable(task_id).await?;
        }
        let stream_endpoints = self.take_procedure_node_streams(task_id, &proposal)?;
        if expects_streams != stream_endpoints.is_some() {
            return Err(CoreError::VerificationFailed(
                "Procedure stream metadata and runtime endpoints disagree".into(),
            ));
        }
        let grant = self
            .capabilities
            .issue(&prepared, implementation.executor)
            .await?;
        let domain = if implementation.executor == crate::domain::ExecutionDomain::Browser {
            "browser"
        } else {
            "native"
        };
        let grant = if let Some(session) = self.adapters.session_id(domain).await {
            self.capabilities.bind_worker(grant.id, session).await?
        } else {
            grant
        };
        self.commit_dispatch(task_id, &prepared, Some(&grant), &implementation.operation)
            .await?;
        self.store
            .update_working_memory(&self.get_task(task_id).await?)?;
        self.checkpoint_audit().await?;
        let execution =
            self.broker
                .execute_with_streams(&compiled, &implementation, &grant, stream_endpoints);
        tokio::pin!(execution);
        let executor_started = std::time::Instant::now();
        let execution_result = loop {
            let changed = self.control_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.get_task(task_id).await?.status == TaskStatus::Cancelled {
                return Err(CoreError::Cancelled);
            }
            tokio::select! { result=&mut execution => break result, _=&mut changed => {} }
        };
        let elapsed_micros = executor_started.elapsed().as_micros().clamp(1, 60_000_000) as u64;
        let succeeded = execution_result.is_ok();
        self.execution_timings
            .lock()
            .expect("timings poisoned")
            .record(proposal.action.kind(), elapsed_micros, succeeded);
        self.timing_persistence
            .submit(crate::scheduling::TimingMeasurement {
                operation: proposal.action.kind().to_owned(),
                elapsed_micros,
                succeeded,
            });
        let receipt = execution_result?;
        if let Some(rollback) = &receipt.rollback {
            self.store.save_rollback(task_id, rollback)?;
            self.update_task(task_id, |task| {
                task.rollback_available = true;
                task.rollback_action_id = Some(rollback.action_id);
                task.touch();
                Ok(())
            })
            .await?;
        }
        self.observe_and_verify(task_id, action_id, &proposal, &receipt)
            .await
    }

    fn validate_routine_binding(&self, task: &Task) -> CoreResult<()> {
        self.store.validate_skill_bindings(&task.reviewed_skill_bindings)?;
        if let Some(expected) = &task.compiled_routine
            && self
                .store
                .compiled_routine(&task.request)?
                .is_none_or(|(id, _)| id != *expected)
        {
            return Err(CoreError::PermissionRequired("The saved routine was disabled, forgotten or changed. Review a fresh request before continuing.".into()));
        }
        Ok(())
    }

    async fn observe_and_verify(
        &self,
        task_id: Uuid,
        action_id: Uuid,
        proposal: &crate::domain::ActionProposal,
        receipt: &ExecutionReceipt,
    ) -> CoreResult<()> {
        self.update_action(task_id, action_id, |state| {
            state.status = ActionStatus::Verifying;
            Ok(())
        })
        .await?;
        let observation = self.observer.observe(proposal, receipt).await?;
        self.publish(CoreEvent::new(
            Some(task_id),
            CoreEventKind::ObservationReceived {
                action_id,
                summary: observation.summary.clone(),
            },
        ))?;
        if let Err(error) = self
            .verifier
            .verify(&proposal.expected_outcome, &observation)
        {
            self.publish(CoreEvent::new(
                Some(task_id),
                CoreEventKind::VerificationFailed {
                    action_id,
                    reason: error.to_string(),
                },
            ))?;
            return Err(error);
        }
        self.commit_observation(
            task_id,
            proposal,
            receipt,
            &observation,
            crate::transitions::VerificationMode::Execution,
        )
        .await
    }

    async fn commit_task_transition(
        &self,
        task_id: Uuid,
        transition: impl FnOnce(Task) -> CoreResult<(Task, CoreEvent)>,
    ) -> CoreResult<()> {
        let mut tasks = self.tasks.write().await;
        let current = tasks
            .get(&task_id)
            .cloned()
            .ok_or_else(|| CoreError::TaskNotFound(task_id.to_string()))?;
        let (task, event) = transition(current)?;
        tasks.insert(task_id, task);
        drop(tasks);
        self.events.publish(event);
        Ok(())
    }

    fn procedure_checkpoint_for_action(
        &self,
        task_id: Uuid,
        proposal: &ActionProposal,
        allow_retired: bool,
    ) -> CoreResult<Option<crate::agency::ProcedureCheckpoint>> {
        let binding = match (
            proposal.metadata.get("procedure_id"),
            proposal.metadata.get("procedure_node_id"),
        ) {
            (None, None) => return Ok(None),
            (Some(procedure_id), Some(node_id)) => (procedure_id, node_id),
            _ => {
                return Err(CoreError::VerificationFailed(
                    "Procedure action has an incomplete identity binding".into(),
                ));
            }
        };
        let Some(checkpoint) = self.store.load_procedure_checkpoint(task_id)? else {
            if allow_retired && self.store.task_data_is_retired(task_id)? {
                return Ok(None);
            }
            return Err(CoreError::VerificationFailed(
                "Procedure action has no durable checkpoint".into(),
            ));
        };
        if checkpoint.task_id != task_id
            || checkpoint.procedure.id != *binding.0
            || !checkpoint
                .procedure
                .nodes
                .iter()
                .any(|node| node.id == *binding.1)
        {
            return Err(CoreError::VerificationFailed(
                "Procedure action does not match its durable checkpoint".into(),
            ));
        }
        Ok(Some(checkpoint))
    }

    fn current_procedure_context(
        &self,
        checkpoint: &crate::agency::ProcedureCheckpoint,
    ) -> CoreResult<(
        Vec<crate::world_model::SystemDescriptor>,
        Vec<crate::world_model::CapabilityAssessment>,
        BTreeSet<Uuid>,
    )> {
        let mut system_fingerprints = BTreeMap::<Uuid, String>::new();
        for node in &checkpoint.procedure.nodes {
            let crate::agency::ProcedureNodeKind::CapabilityCall {
                system_id,
                system_fingerprint,
                ..
            } = &node.kind
            else {
                continue;
            };
            if system_fingerprints
                .insert(*system_id, system_fingerprint.clone())
                .is_some_and(|prior| prior != *system_fingerprint)
            {
                return Err(CoreError::VerificationFailed(
                    "Procedure nodes disagree about the current target fingerprint".into(),
                ));
            }
        }
        if system_fingerprints.is_empty() {
            return Err(CoreError::ExecutorUnavailable(
                "Procedure contains no supported capability calls".into(),
            ));
        }
        let observed = self
            .store
            .observed_systems()?
            .into_iter()
            .map(|system| (system.id, system))
            .collect::<BTreeMap<_, _>>();
        let mut systems = Vec::with_capacity(system_fingerprints.len());
        let mut assessments_by_id = BTreeMap::new();
        let mut evidence_ids = checkpoint.runtime.verification_evidence_ids();
        for (system_id, fingerprint) in system_fingerprints {
            let system = observed.get(&system_id).ok_or_else(|| {
                CoreError::ExecutorUnavailable(
                    "Procedure target system is no longer present in discovery".into(),
                )
            })?;
            if system.fingerprint != fingerprint {
                return Err(CoreError::VerificationFailed(
                    "Procedure target interface changed during execution".into(),
                ));
            }
            evidence_ids.extend(
                self.store
                    .current_world_evidence_ids(system_id, &fingerprint)?,
            );
            systems.push(system.clone());
            for assessment in self.store.capability_assessments(system_id)? {
                if assessment.descriptor.system_fingerprint != fingerprint
                    || assessments_by_id
                        .insert(assessment.descriptor.id.clone(), assessment)
                        .is_some()
                {
                    return Err(CoreError::VerificationFailed(
                        "Current procedure capability identities are stale or ambiguous".into(),
                    ));
                }
            }
        }
        Ok((
            systems,
            assessments_by_id.into_values().collect(),
            evidence_ids,
        ))
    }

    fn compile_next_procedure_wave(
        &self,
        checkpoint: &crate::agency::ProcedureCheckpoint,
        task: &Task,
    ) -> CoreResult<Option<ActionGraph>> {
        if checkpoint.task_id != task.id {
            return Err(CoreError::VerificationFailed(
                "Procedure continuation checkpoint belongs to another task".into(),
            ));
        }
        let (systems, assessments, current_evidence_ids) =
            self.current_procedure_context(checkpoint)?;
        let mut runtime = checkpoint.runtime.clone();
        let advance = crate::agency::advance_procedure(
            &checkpoint.procedure,
            &assessments,
            &current_evidence_ids,
            &mut runtime,
            &BTreeMap::new(),
            4,
        )?;
        let mut existing_action_ids = BTreeMap::new();
        for (action_id, action) in &task.actions {
            let procedure_id = action.proposal.metadata.get("procedure_id");
            let node_id = action.proposal.metadata.get("procedure_node_id");
            if procedure_id != Some(&checkpoint.procedure.id) {
                return Err(CoreError::VerificationFailed(
                    "Procedure task contains an action from another execution route".into(),
                ));
            }
            let node_id = node_id.ok_or_else(|| {
                CoreError::VerificationFailed(
                    "Procedure task action is missing its node identity".into(),
                )
            })?;
            if existing_action_ids
                .insert(node_id.clone(), *action_id)
                .is_some()
            {
                return Err(CoreError::VerificationFailed(
                    "Procedure task contains duplicate node actions".into(),
                ));
            }
        }
        let selected_node_ids = advance
            .proposal_wave
            .iter()
            .map(|proposal| proposal.node_id.clone())
            .filter(|node_id| !existing_action_ids.contains_key(node_id))
            .collect::<Vec<_>>();
        if selected_node_ids.is_empty() {
            return Ok(None);
        }
        let graph = compile_application_control_procedure(
            &checkpoint.procedure,
            &task.request,
            task.id,
            ProcedureCompilationContext {
                systems: &systems,
                assessments: &assessments,
                current_evidence_ids: &current_evidence_ids,
                runtime: &runtime,
                selected_node_ids: &selected_node_ids,
                existing_action_ids: &existing_action_ids,
            },
        )?;
        Ok(Some(graph))
    }

    fn procedure_completion_satisfied(&self, task: &Task) -> CoreResult<bool> {
        let procedure_id = task
            .actions
            .values()
            .find_map(|action| action.proposal.metadata.get("procedure_id"));
        let Some(procedure_id) = procedure_id else {
            return Ok(true);
        };
        if task
            .actions
            .values()
            .any(|action| action.proposal.metadata.get("procedure_id") != Some(procedure_id))
        {
            return Ok(false);
        }
        let Some(checkpoint) = self.store.load_procedure_checkpoint(task.id)? else {
            return Ok(false);
        };
        if checkpoint.procedure.id != *procedure_id {
            return Ok(false);
        }
        checkpoint
            .runtime
            .completion_satisfied(&checkpoint.procedure)
    }

    fn prepare_procedure_dispatch_checkpoint(
        &self,
        task_id: Uuid,
        proposal: &ActionProposal,
    ) -> CoreResult<Option<crate::agency::ProcedureCheckpoint>> {
        let Some(mut checkpoint) =
            self.procedure_checkpoint_for_action(task_id, proposal, false)?
        else {
            return Ok(None);
        };
        let node_id = proposal
            .metadata
            .get("procedure_node_id")
            .expect("procedure binding was checked");
        let (assessments, current_evidence_ids) =
            self.current_procedure_dispatch_evidence(&checkpoint)?;
        checkpoint.runtime.record_dispatched(
            &checkpoint.procedure,
            &assessments,
            &current_evidence_ids,
            node_id,
            proposal.id,
        )?;
        Ok(Some(checkpoint))
    }

    fn prepare_procedure_dispatch_wave_checkpoint(
        &self,
        task_id: Uuid,
        proposals: &[ActionProposal],
    ) -> CoreResult<crate::agency::ProcedureCheckpoint> {
        if !(2..=16).contains(&proposals.len()) {
            return Err(CoreError::InvalidAction(
                "Procedure dispatch wave must contain two to sixteen actions".into(),
            ));
        }
        let first = proposals.first().expect("wave length was validated");
        let mut checkpoint = self
            .procedure_checkpoint_for_action(task_id, first, false)?
            .ok_or_else(|| {
                CoreError::VerificationFailed(
                    "Stream dispatch has no durable procedure checkpoint".into(),
                )
            })?;
        let mut receipts = BTreeMap::new();
        for proposal in proposals {
            if proposal.task_id != task_id
                || proposal.metadata.get("procedure_id") != Some(&checkpoint.procedure.id)
                || proposal
                    .metadata
                    .get("procedure_stream_node")
                    .map(String::as_str)
                    != Some("true")
            {
                return Err(CoreError::VerificationFailed(
                    "Procedure dispatch wave mixes task, procedure, or stream identities".into(),
                ));
            }
            let node_id = proposal.metadata.get("procedure_node_id").ok_or_else(|| {
                CoreError::VerificationFailed("Procedure wave action has no node identity".into())
            })?;
            if receipts.insert(node_id.clone(), proposal.id).is_some() {
                return Err(CoreError::VerificationFailed(
                    "Procedure dispatch wave repeats a node identity".into(),
                ));
            }
        }
        let (assessments, current_evidence_ids) =
            self.current_procedure_dispatch_evidence(&checkpoint)?;
        checkpoint.runtime.record_dispatched_wave(
            &checkpoint.procedure,
            &assessments,
            &current_evidence_ids,
            receipts,
        )?;
        Ok(checkpoint)
    }

    fn current_procedure_dispatch_evidence(
        &self,
        checkpoint: &crate::agency::ProcedureCheckpoint,
    ) -> CoreResult<(
        Vec<crate::world_model::CapabilityAssessment>,
        BTreeSet<Uuid>,
    )> {
        let mut systems = BTreeMap::<Uuid, String>::new();
        for node in &checkpoint.procedure.nodes {
            let crate::agency::ProcedureNodeKind::CapabilityCall {
                system_id,
                system_fingerprint,
                ..
            } = &node.kind
            else {
                continue;
            };
            if systems
                .insert(*system_id, system_fingerprint.clone())
                .is_some_and(|prior| prior != *system_fingerprint)
            {
                return Err(CoreError::VerificationFailed(
                    "Procedure nodes disagree about the current target fingerprint".into(),
                ));
            }
        }
        let mut assessments_by_id = BTreeMap::new();
        let mut current_evidence_ids = checkpoint.runtime.verification_evidence_ids();
        for (system_id, fingerprint) in systems {
            current_evidence_ids.extend(
                self.store
                    .current_world_evidence_ids(system_id, &fingerprint)?,
            );
            for assessment in self.store.capability_assessments(system_id)? {
                if assessment.descriptor.system_fingerprint != fingerprint
                    || assessments_by_id
                        .insert(assessment.descriptor.id.clone(), assessment)
                        .is_some()
                {
                    return Err(CoreError::VerificationFailed(
                        "Current procedure capability identities are stale or ambiguous".into(),
                    ));
                }
            }
        }
        let assessments = assessments_by_id.into_values().collect::<Vec<_>>();
        Ok((assessments, current_evidence_ids))
    }

    async fn commit_dispatch(
        &self,
        task_id: Uuid,
        prepared: &crate::contracts::PreparedAction,
        grant: Option<&crate::capability::CapabilityGrant>,
        implementation: &str,
    ) -> CoreResult<()> {
        if prepared
            .intent
            .proposal
            .metadata
            .get("procedure_stream_node")
            .is_some_and(|value| value == "true")
        {
            let wave = self
                .procedure_dispatch_wave_for_action(prepared.intent.proposal.id)
                .ok_or_else(|| {
                    CoreError::PermissionRequired(
                        "Stream action is not part of a registered dispatch cohort".into(),
                    )
                })?;
            let grant = grant.ok_or_else(|| {
                CoreError::CapabilityRejected(
                    "Stream dispatch requires its own one-use capability".into(),
                )
            })?;
            return wave
                .submit(
                    self,
                    prepared.intent.proposal.id,
                    ProcedureDispatchSubmission {
                        prepared: prepared.clone(),
                        grant: grant.clone(),
                        implementation: implementation.to_owned(),
                    },
                )
                .await;
        }
        loop {
            self.wait_until_runnable(task_id).await?;
            let mut tasks = self.tasks.write().await;
            let current = tasks
                .get(&task_id)
                .cloned()
                .ok_or_else(|| CoreError::TaskNotFound(task_id.to_string()))?;
            if current.status == TaskStatus::Paused {
                continue;
            }
            let checkpoint =
                self.prepare_procedure_dispatch_checkpoint(task_id, &prepared.intent.proposal)?;
            let (task, event) = self.store.commit_dispatched_action_with_procedure(
                current,
                prepared,
                grant,
                implementation,
                checkpoint,
            )?;
            tasks.insert(task_id, task);
            drop(tasks);
            self.events.publish(event);
            return Ok(());
        }
    }

    async fn commit_procedure_dispatch_wave(
        &self,
        task_id: Uuid,
        submissions: &BTreeMap<Uuid, ProcedureDispatchSubmission>,
    ) -> CoreResult<()> {
        if !(2..=16).contains(&submissions.len()) {
            return Err(CoreError::InvalidAction(
                "Procedure dispatch wave has an invalid number of actions".into(),
            ));
        }
        let proposals = submissions
            .values()
            .map(|submission| submission.prepared.intent.proposal.clone())
            .collect::<Vec<_>>();
        let dispatch_intents = submissions
            .values()
            .map(|submission| {
                (
                    &submission.prepared,
                    &submission.grant,
                    submission.implementation.as_str(),
                )
            })
            .collect::<Vec<_>>();
        loop {
            self.wait_until_runnable(task_id).await?;
            let mut tasks = self.tasks.write().await;
            let current = tasks
                .get(&task_id)
                .cloned()
                .ok_or_else(|| CoreError::TaskNotFound(task_id.to_string()))?;
            if current.status == TaskStatus::Paused {
                continue;
            }
            if self.runtime.is_stopped(task_id) {
                return Err(CoreError::Cancelled);
            }
            let checkpoint =
                self.prepare_procedure_dispatch_wave_checkpoint(task_id, &proposals)?;
            let (task, events) =
                self.store
                    .commit_dispatched_action_wave(current, &dispatch_intents, checkpoint)?;
            tasks.insert(task_id, task);
            drop(tasks);
            for event in events {
                self.events.publish(event);
            }
            return Ok(());
        }
    }

    async fn commit_observation(
        &self,
        task_id: Uuid,
        proposal: &crate::domain::ActionProposal,
        receipt: &ExecutionReceipt,
        observation: &crate::observation::Observation,
        mode: crate::transitions::VerificationMode,
    ) -> CoreResult<()> {
        let mut tasks = self.tasks.write().await;
        let current = tasks
            .get(&task_id)
            .ok_or_else(|| CoreError::TaskNotFound(task_id.to_string()))?;
        let mut change = crate::transitions::VerifiedAction::from_observation(
            current,
            proposal,
            receipt,
            observation,
            mode,
        )?;
        let mut checkpoint = self.procedure_checkpoint_for_action(task_id, proposal, true)?;
        if let Some(checkpoint) = checkpoint.as_mut() {
            change.advance_procedure_checkpoint(checkpoint)?;
            if !checkpoint
                .runtime
                .completion_satisfied(&checkpoint.procedure)?
                && let Ok(Some(graph)) = self.compile_next_procedure_wave(checkpoint, &change.task)
            {
                change
                    .task
                    .append_plan_with_exact_dependencies(graph)
                    .map_err(CoreError::InvalidAction)?;
                validate_procedure_action_binding(&change.task, &checkpoint.procedure)?;
            }
        }
        let (task, event) = self
            .store
            .commit_verified_action_with_procedure(change, checkpoint)?;
        tasks.insert(task_id, task);
        drop(tasks);
        // Publish only after both the broker receipt and procedure projection
        // commit, so observers never see a partial success transition.
        self.events.publish(event);
        self.checkpoint_audit().await
    }

    async fn open_decision(&self, record: &crate::decisions::DecisionRecord) -> CoreResult<()> {
        if self.runtime.is_stopped(record.task_id()) {
            return Err(CoreError::Cancelled);
        }
        let mut tasks = self.tasks.write().await;
        let mut task = tasks
            .get(&record.task_id())
            .cloned()
            .ok_or_else(|| CoreError::TaskNotFound(record.task_id().to_string()))?;
        if !task.action_is_current(record.action_id()) {
            return Err(CoreError::Cancelled);
        }
        if !task.status.is_active() {
            return Err(CoreError::Cancelled);
        }
        task.status = record.task_status();
        if matches!(record, crate::decisions::DecisionRecord::Approval(_))
            && let Some(action) = task.actions.get_mut(&record.action_id())
        {
            action.status = ActionStatus::WaitingForApproval;
        }
        task.touch();
        let event = record.opened();
        self.store.open_decision(&mut task, record, &event)?;
        tasks.insert(task.id, task);
        self.events.publish(event);
        Ok(())
    }

    fn close_decision(
        &self,
        record: &crate::decisions::DecisionRecord,
        resolution: crate::decisions::DecisionResolution,
    ) -> CoreResult<()> {
        if let Some(event) = self.store.resolve_decision(record, &resolution)? {
            self.events.publish(event);
        }
        Ok(())
    }

    async fn await_approval(
        &self,
        proposal: &crate::domain::ActionProposal,
        risk: RiskLevel,
        explanation: String,
        digest: String,
    ) -> CoreResult<()> {
        self.await_approval_bound_to_model(proposal, risk, explanation, digest, None)
            .await
    }

    async fn await_approval_bound_to_model(
        &self,
        proposal: &crate::domain::ActionProposal,
        risk: RiskLevel,
        explanation: String,
        digest: String,
        model: Option<&crate::model_configuration::ModelLease>,
    ) -> CoreResult<()> {
        use crate::decisions::{DecisionRecord, DecisionResolution};
        let approval_id = Uuid::new_v4();
        let expires_at = Utc::now() + ChronoDuration::seconds(APPROVAL_TIMEOUT.as_secs() as i64);
        let requires_native_authentication = risk >= RiskLevel::Privileged;
        let record = crate::contracts::ApprovalRecord {
            approval_id,
            task_id: proposal.task_id,
            action_id: proposal.id,
            digest: digest.clone(),
            explanation,
            resource: proposal.target_resource.clone(),
            risk,
            expires_at,
            reversible: proposal.action.reversible_hint(),
            requires_native_authentication,
        };
        let (sender, receiver) = oneshot::channel();
        self.pending_approvals.lock().await.insert(
            approval_id,
            PendingApproval {
                task_id: proposal.task_id,
                action_id: proposal.id,
                digest,
                requires_native_authentication,
                expires_at,
                record: record.clone(),
                sender,
            },
        );
        let decision = DecisionRecord::Approval(record);
        if let Err(error) = self.open_decision(&decision).await {
            self.pending_approvals.lock().await.remove(&approval_id);
            return Err(error);
        }
        let mut wave_completion = self
            .procedure_dispatch_wave_for_action(proposal.id)
            .map(|wave| wave.completion_receiver());
        let waited = timeout(APPROVAL_TIMEOUT, async {
            let model_changed = async {
                match model {
                    Some(model) => model.revoked().await,
                    None => std::future::pending().await,
                }
            };
            if let Some(wave_completion) = wave_completion.as_mut() {
                tokio::select! {
                    biased;
                    _ = model_changed => ApprovalWait::ModelConfigurationChanged,
                    resolution = receiver => ApprovalWait::Resolution(resolution),
                    _ = wait_for_procedure_dispatch_wave(wave_completion) => {
                        ApprovalWait::ProcedureWaveFailed
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    _ = model_changed => ApprovalWait::ModelConfigurationChanged,
                    resolution = receiver => ApprovalWait::Resolution(resolution),
                }
            }
        })
        .await;
        self.pending_approvals.lock().await.remove(&approval_id);
        if self.runtime.action_retired(proposal.task_id, proposal.id) {
            return Err(CoreError::Cancelled);
        }
        let resolution = match waited {
            Ok(ApprovalWait::ModelConfigurationChanged) => {
                self.close_decision(&decision, DecisionResolution::Cancelled)?;
                self.capabilities.revoke_task(proposal.task_id).await;
                return Err(crate::model_configuration::model_changed());
            }
            Ok(ApprovalWait::Resolution(Ok(value))) => value,
            Ok(ApprovalWait::ProcedureWaveFailed) => {
                self.close_decision(&decision, DecisionResolution::Cancelled)?;
                return Err(CoreError::PermissionRequired(
                    "A connected stream action could not be prepared; review and resume the procedure".into(),
                ));
            }
            Ok(ApprovalWait::Resolution(Err(_))) => {
                self.close_decision(&decision, DecisionResolution::Cancelled)?;
                self.capabilities.revoke_task(proposal.task_id).await;
                return Err(CoreError::ApprovalRejected("Approval was cancelled".into()));
            }
            Err(_) => {
                self.close_decision(&decision, DecisionResolution::Expired)?;
                self.capabilities.revoke_task(proposal.task_id).await;
                self.set_task_status(
                    proposal.task_id,
                    TaskStatus::Interrupted,
                    "Approval expired. Resume to review fresh authorization.",
                )
                .await?;
                return Err(CoreError::PermissionRequired(
                    "Resume this task to review a fresh approval".into(),
                ));
            }
        };
        let approved = matches!(resolution, ApprovalResolution::Approved { .. });
        self.publish(CoreEvent::new(
            Some(proposal.task_id),
            CoreEventKind::ApprovalResolved {
                action_id: proposal.id,
                approved,
            },
        ))?;
        if !approved {
            return Err(CoreError::ApprovalRejected("user denied the action".into()));
        }
        self.update_task(proposal.task_id, |task| {
            if task.status == TaskStatus::Cancelled {
                return Err(CoreError::Cancelled);
            }
            task.status = TaskStatus::Running;
            if let Some(action) = task.actions.get_mut(&proposal.id) {
                action.status = ActionStatus::Compiling;
            }
            task.touch();
            Ok(())
        })
        .await
    }

    async fn await_question(
        &self,
        proposal: &crate::domain::ActionProposal,
        question: String,
    ) -> CoreResult<ExecutionReceipt> {
        use crate::decisions::{DecisionRecord, DecisionResolution, QuestionRecord};
        let question_id = Uuid::new_v4();
        let expires_at = Utc::now() + ChronoDuration::seconds(QUESTION_TIMEOUT.as_secs() as i64);
        let record = QuestionRecord {
            question_id,
            task_id: proposal.task_id,
            action_id: proposal.id,
            question,
            expires_at,
        };
        let (sender, receiver) = oneshot::channel();
        self.pending_questions.lock().await.insert(
            question_id,
            PendingQuestion {
                task_id: proposal.task_id,
                action_id: proposal.id,
                record: record.clone(),
                sender,
            },
        );
        let decision = DecisionRecord::Question(record);
        if let Err(error) = self.open_decision(&decision).await {
            self.pending_questions.lock().await.remove(&question_id);
            return Err(error);
        }
        let waited = timeout(QUESTION_TIMEOUT, receiver).await;
        self.pending_questions.lock().await.remove(&question_id);
        let answer = match waited {
            Ok(Ok(answer)) => answer,
            other => {
                self.close_decision(
                    &decision,
                    if other.is_err() {
                        DecisionResolution::Expired
                    } else {
                        DecisionResolution::Cancelled
                    },
                )?;
                if other.is_err() {
                    self.set_task_status(
                        proposal.task_id,
                        TaskStatus::Interrupted,
                        "The question expired. Resume to answer a fresh question.",
                    )
                    .await?;
                    return Err(CoreError::Timeout("question expired".into()));
                }
                return Err(CoreError::Cancelled);
            }
        };
        self.update_task(proposal.task_id, |task| {
            if task.status == TaskStatus::Cancelled {
                return Err(CoreError::Cancelled);
            }
            task.status = TaskStatus::Running;
            task.touch();
            Ok(())
        })
        .await?;
        Ok(ExecutionReceipt {
            executor: "native-user-interaction".into(),
            summary: "received user response".into(),
            transient_data: json!({ "user_answered": true, "answer": answer }),
            rollback: None,
        })
    }

    async fn wait_until_runnable(&self, task_id: Uuid) -> CoreResult<()> {
        loop {
            if self.runtime.is_stopped(task_id) {
                return Err(CoreError::Cancelled);
            }
            let changed = self.control_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.runtime.is_held(task_id) && !self.runtime.is_stopped(task_id) {
                changed.await;
                continue;
            }
            match self.get_task(task_id).await?.status {
                TaskStatus::Cancelled => return Err(CoreError::Cancelled),
                TaskStatus::Interrupted => {
                    return Err(CoreError::PermissionRequired(
                        "This task needs recovery review".into(),
                    ));
                }
                TaskStatus::Paused => changed.await,
                _ => return Ok(()),
            }
        }
    }

    async fn succeed_task(&self, task_id: Uuid) -> CoreResult<bool> {
        self.wait_until_runnable(task_id).await?;
        let _submission = self.submission_lock.lock().await;
        let task = self.get_task(task_id).await?;
        if !task.is_complete() || self.runtime.is_held(task_id) {
            return Ok(false);
        }
        let answer =
            task.tool_results
                .iter()
                .filter(|result| task.action_is_current(result.action_id))
                .map(|r| {
                    if task.actions.get(&r.action_id).is_some_and(|action| {
                        action.proposal.metadata.contains_key("intent_compiler")
                    }) {
                        if let Some(text) = r.output.get("text").and_then(serde_json::Value::as_str)
                        {
                            return format!("{}\n\n{}", r.summary, text);
                        }
                        if r.tool == "list_directory"
                            && let Ok(page) = serde_json::from_value::<
                                crate::execution::directory::DirectoryPage,
                            >(r.output.clone())
                        {
                            return format!(
                                "{}\n\n{}",
                                r.summary,
                                page.entries
                                    .iter()
                                    .map(|entry| entry.name.as_str())
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            );
                        }
                    }
                    r.summary.clone()
                })
                .collect::<Vec<_>>()
                .join("\n");
        self.finalize_task(task_id, crate::finalization::Finish::Answer(answer))
            .await?;
        Ok(true)
    }

    async fn fail_task(&self, task_id: Uuid, error: String) -> CoreResult<()> {
        self.finalize_task(task_id, crate::finalization::Finish::Failure(error))
            .await
            .map(|_| ())
    }

    async fn set_task_status(
        &self,
        task_id: Uuid,
        status: TaskStatus,
        summary: &str,
    ) -> CoreResult<()> {
        if status == TaskStatus::Interrupted {
            return self
                .finalize_task(
                    task_id,
                    crate::finalization::Finish::Interrupted {
                        summary: summary.into(),
                        budget_exhausted: false,
                    },
                )
                .await
                .map(|_| ());
        }
        self.update_task(task_id, |task| {
            if task.status == TaskStatus::Cancelled && status != TaskStatus::Cancelled {
                return Err(CoreError::Cancelled);
            }
            if task.status == TaskStatus::Interrupted && status == TaskStatus::Planning {
                return Err(CoreError::PermissionRequired("Resume this task to review fresh authorization before planning".into()));
            }
            task.status = status;
            task.touch();
            Ok(())
        })
        .await?;
        self.publish(CoreEvent::new(
            Some(task_id),
            CoreEventKind::TaskStatusChanged {
                status,
                summary: summary.into(),
            },
        ))
    }

    async fn get_task(&self, task_id: Uuid) -> CoreResult<Task> {
        let mut task = self
            .tasks
            .read()
            .await
            .get(&task_id)
            .cloned()
            .ok_or_else(|| CoreError::TaskNotFound(task_id.to_string()))?;
        self.runtime.project_pending_stop(&mut task);
        Ok(task)
    }

    async fn update_task(
        &self,
        task_id: Uuid,
        operation: impl FnOnce(&mut Task) -> CoreResult<()>,
    ) -> CoreResult<()> {
        // Persist in the same order as in-memory transitions. A concurrent
        // cancellation must never be overwritten by an older dispatch snapshot.
        let mut tasks = self.tasks.write().await;
        let mut task = tasks
            .get(&task_id)
            .cloned()
            .ok_or_else(|| CoreError::TaskNotFound(task_id.to_string()))?;
        operation(&mut task)?;
        self.store.save_task(&mut task)?;
        tasks.insert(task_id, task);
        Ok(())
    }

    async fn update_action(
        &self,
        task_id: Uuid,
        action_id: Uuid,
        operation: impl FnOnce(&mut crate::domain::ActionState) -> CoreResult<()>,
    ) -> CoreResult<()> {
        self.update_task(task_id, |task| {
            if !task.action_is_current(action_id) {
                return Err(CoreError::Cancelled);
            }
            let action = task
                .actions
                .get_mut(&action_id)
                .ok_or_else(|| CoreError::InvalidAction("action not found".into()))?;
            operation(action)?;
            task.touch();
            Ok(())
        })
        .await
    }

    pub fn knowledge_snapshot(&self, conversation: Option<Uuid>) -> CoreResult<KnowledgeSnapshot> {
        let conversations = self.store.conversations()?;
        let selected = conversation.or_else(|| conversations.first().map(|c| c.id));
        Ok(KnowledgeSnapshot {
            conversations,
            messages: selected
                .map(|id| self.store.messages(id, 100))
                .transpose()?
                .unwrap_or_default(),
            memories: self.store.memories(None, false, 500)?,
            memory_enabled: self.store.memory_enabled()?,
            interaction_mode: self.interaction_mode().as_str().into(),
        })
    }

    async fn cancel_context_readers(&self, except: Option<Uuid>) -> CoreResult<()> {
        // Fence accepted parses before stopping readers so a late result
        // cannot restore derived data after a forget/disable operation.
        self.documents.clear();
        let active = self
            .tasks
            .read()
            .await
            .values()
            .filter(|t| Some(t.id) != except && t.status.is_active())
            .map(|t| t.id)
            .collect::<Vec<_>>();
        for task_id in &active {
            self.runtime.stop(*task_id);
        }
        self.control_changed.notify_waiters();
        for task_id in active {
            self.persist_stopped_run(task_id).await?;
            self.pending_approvals
                .lock()
                .await
                .retain(|_, p| p.task_id != task_id);
            self.pending_questions
                .lock()
                .await
                .retain(|_, p| p.task_id != task_id);
        }
        self.control_changed.notify_waiters();
        Ok(())
    }

    pub async fn knowledge_command(
        self: &Arc<Self>,
        command: sage_protocol::sage::ipc::v2::KnowledgeCommand,
    ) -> CoreResult<KnowledgeSnapshot> {
        let id = || {
            Uuid::parse_str(&command.id)
                .map_err(|_| CoreError::InvalidAction("Invalid record ID".into()))
        };
        if matches!(command.operation.as_str(), "delete" | "edit" | "disable")
            || (command.operation == "configure" && !command.enabled)
        {
            self.cancel_context_readers(None).await?;
        }
        match command.operation.as_str() {
            "list" => {}
            "remember" => {
                self.store.remember(&command.content, Uuid::new_v4())?;
            }
            "edit" => {
                let mut record = self
                    .store
                    .memories(None, false, 500)?
                    .into_iter()
                    .find(|m| Some(m.id) == id().ok())
                    .ok_or_else(|| CoreError::InvalidAction("Memory not found".into()))?;
                record.content = command.content.clone();
                self.store.save_memory(record)?;
            }
            "delete" => self.store.delete_memory(id()?)?,
            "enable" | "disable" => self
                .store
                .set_memory_record_enabled(id()?, command.operation == "enable")?,
            "configure" => {
                self.store
                    .save_setting("memory.enabled", &command.enabled)?;
            }
            "interaction_mode" => {
                let mode = crate::interaction_mode::InteractionMode::parse(&command.content)
                    .ok_or_else(|| {
                        CoreError::InvalidAction(
                            "Interaction mode must be guide, assist, or autonomous".into(),
                        )
                    })?;
                self.store.save_setting(
                    crate::interaction_mode::InteractionMode::SETTING_KEY,
                    &mode.as_str(),
                )?;
            }
            "conversation" => {
                if command.archived
                    && self
                        .tasks
                        .read()
                        .await
                        .values()
                        .any(|t| t.conversation_id == id().ok() && t.status.is_active())
                {
                    return Err(CoreError::InvalidAction(
                        "Stop active work before deleting this conversation.".into(),
                    ));
                }
                if command.archived {
                    self.documents.clear();
                }
                self.store.update_conversation(
                    id()?,
                    &command.content,
                    command.pinned,
                    command.archived,
                )?;
            }
            _ => {
                return Err(CoreError::InvalidAction(
                    "Unknown knowledge operation".into(),
                ));
            }
        }
        let conversation = if command.conversation_id.is_empty() {
            None
        } else {
            Some(
                Uuid::parse_str(&command.conversation_id)
                    .map_err(|_| CoreError::InvalidAction("Invalid conversation ID".into()))?,
            )
        };
        self.knowledge_snapshot(conversation)
    }

    pub fn workflow_snapshot(&self) -> CoreResult<serde_json::Value> {
        let routine_families = self.store.routine_families()?;
        let skills = self
            .store
            .skills()?
            .iter()
            .map(|skill| {
                let mut value = serde_json::to_value(skill)?;
                let source_paused = !skill.synthesized_from.is_empty()
                    && !self.store.skill_sources_current(skill)?;
                value["source_paused"] = json!(source_paused);
                value["enabled"] = json!(skill.is_reviewed() && !source_paused);
                value["review_digest_candidate"] = json!(skill.digest()?);
                value["preview"] = json!(skill.preview()?);
                value["parameters"] = json!(crate::skills::parameter_view(skill));
                let candidates = crate::skills::parameter_candidates(skill)?;
                let editable = skill.template.as_ref().is_none_or(|template| {
                    template.bindings.iter().all(|binding| candidates.iter().any(|candidate| candidate.matches(binding)))
                });
                value["parameter_candidates"] = json!(candidates);
                value["parameter_editing_complete"] = json!(editable);
                value["skill_revision"] = json!(skill.template.as_ref().map(|template| template.revision).unwrap_or(1));
                value["parent_skill_id"] = json!(skill.template.as_ref().and_then(|template| template.parent.as_ref()).map(|parent| parent.id));
                Ok(value)
            })
            .collect::<CoreResult<Vec<_>>>()?;
        let mut workflow_paused = BTreeMap::new();
        let workflows = self
            .store
            .workflows()?
            .iter()
            .map(|workflow| {
                let paused = workflow.skill_ids.iter().try_fold(false, |paused, id| {
                    let Some(skill) = self.store.skill(*id)? else {
                        return Ok::<bool, CoreError>(true);
                    };
                    Ok(paused
                        || (!skill.synthesized_from.is_empty()
                            && !self.store.skill_sources_current(&skill)?))
                })?;
                workflow_paused.insert(workflow.id, paused);
                let mut value = serde_json::to_value(workflow)?;
                value["source_paused"] = json!(paused);
                value["enabled"] = json!(workflow.enabled && !paused);
                Ok(value)
            })
            .collect::<CoreResult<Vec<_>>>()?;
        let schedules = self
            .store
            .schedules()?
            .into_iter()
            .map(|schedule| {
                let paused = schedule
                    .workflow_id
                    .and_then(|id| workflow_paused.get(&id).copied())
                    .unwrap_or(false);
                let mut value = serde_json::to_value(schedule)?;
                value["source_paused"] = json!(paused);
                if paused {
                    value["enabled"] = json!(false);
                }
                Ok(value)
            })
            .collect::<CoreResult<Vec<_>>>()?;
        Ok(
            json!({"skills":skills,"workflows":workflows,"schedules":schedules,"routine_learning_enabled":self.store.routine_learning_enabled()?,"routines":self.store.routines()?,"routine_families":routine_families}),
        )
    }

    /// Resolve a learned application control from the current, signed
    /// foreground interface. The model may select a stored capability id and
    /// supply its typed value, but the stored probe receipt and current OS
    /// observation decide whether this sealed executor is still usable.
    async fn prepare_application_control(
        &self,
        proposal: &mut crate::domain::ActionProposal,
        expected_preparation: Option<&crate::domain::ActionProposal>,
    ) -> CoreResult<()> {
        let Action::SetApplicationControl {
            application,
            system_id,
            system_fingerprint,
            capability_id,
            control_id,
            value,
        } = proposal.action.clone()
        else {
            return Ok(());
        };
        crate::features::validate(&proposal.action)?;
        let controller_binding = match (
            proposal.metadata.get("controller_id"),
            proposal.metadata.get("controller_revision"),
            proposal.metadata.get("controller_step_id"),
        ) {
            (None, None, None) => None,
            (Some(controller_id), Some(revision), Some(step_id)) => Some((
                controller_id.clone(),
                revision.parse::<u64>().map_err(|_| {
                    CoreError::VerificationFailed(
                        "Controller action has an invalid reviewed revision".into(),
                    )
                })?,
                step_id.clone(),
            )),
            _ => {
                return Err(CoreError::VerificationFailed(
                    "Controller action metadata is incomplete".into(),
                ));
            }
        };

        let store = self.store.clone();
        let lookup_binding = controller_binding.clone();
        let lookup_system_fingerprint = system_fingerprint.clone();
        let lookup_capability_id = capability_id.clone();
        let (system, assessment, controller_anchor) = tokio::task::spawn_blocking(move || {
            let system = store
                .observed_systems()?
                .into_iter()
                .find(|system| system.id == system_id)
                .ok_or_else(|| {
                    CoreError::PermissionRequired(
                        "The learned application is no longer in Sage's current discovery graph"
                            .into(),
                    )
                })?;
            let assessment = store
                .capability_assessments(system_id)?
                .into_iter()
                .find(|assessment| assessment.descriptor.id == capability_id)
                .ok_or_else(|| {
                    CoreError::PermissionRequired(
                        "The selected application capability is not a stored Sage discovery".into(),
                    )
                })?;
            let controller_anchor = if let Some((controller_id, revision, step_id)) = lookup_binding
            {
                let record = store.load_controller(&controller_id)?.ok_or_else(|| {
                    CoreError::PermissionRequired(
                        "The reviewed controller for this task is no longer available".into(),
                    )
                })?;
                if record.status != crate::agency::ControllerStatus::Reviewed
                    || record.revision != revision
                    || record.controller.system_id != system_id
                    || record.controller.system_fingerprint != lookup_system_fingerprint
                {
                    return Err(CoreError::PermissionRequired(
                        "The reviewed controller changed or was disabled before this action".into(),
                    ));
                }
                let step = record
                    .controller
                    .steps
                    .iter()
                    .find(|step| step.id == step_id)
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Controller action names an unknown reviewed step".into(),
                        )
                    })?;
                if step.primitive != crate::agency::ControllerPrimitive::InvokeRegisteredCapability
                    || step.capability_id.as_deref() != Some(lookup_capability_id.as_str())
                    || assessment.descriptor.interface_control_id.as_deref()
                        != Some(step.anchor.id.as_str())
                    || assessment
                        .descriptor
                        .label
                        .strip_prefix("Set ")
                        .is_none_or(|label| label != step.anchor.accessible_name)
                {
                    return Err(CoreError::VerificationFailed(
                        "Controller step no longer matches its stored learned capability".into(),
                    ));
                }
                Some(step.anchor.clone())
            } else {
                None
            };
            Ok::<_, CoreError>((system, assessment, controller_anchor))
        })
        .await
        .map_err(|_| CoreError::Storage("Learned-control lookup worker exited".into()))??;
        if system.kind != crate::world_model::SystemKind::Application
            || system.key != application
            || system.fingerprint != system_fingerprint
        {
            return Err(CoreError::VerificationFailed(
                "The learned control belongs to a different application identity".into(),
            ));
        }
        let mut descriptor = assessment.descriptor;
        if assessment.evidence_state
            != crate::world_model::CapabilityEvidenceState::ReversiblyExperimented
            || descriptor.executor_id.as_deref() != Some("set_application_control")
            || descriptor.system_id != system_id
            || descriptor.system_fingerprint != system_fingerprint
            || (descriptor.interface_control_id.as_deref() != Some(control_id.as_str())
                && controller_anchor.as_ref().is_none_or(|anchor| {
                    descriptor.interface_control_id.as_deref() != Some(anchor.id.as_str())
                }))
            || descriptor.interface_probe_kind.is_none()
            || descriptor.input_ports.len() != 1
            || descriptor.input_ports[0].name != "value"
            || descriptor.output_ports.len() != 1
            || descriptor.output_ports[0].name != "observed_value"
        {
            return Err(CoreError::PermissionRequired(
                "This control has not completed a current, restored Sage learning probe".into(),
            ));
        }
        let (expected_role, expected_port) = match descriptor.interface_probe_kind {
            Some(crate::world_model::ProbeKind::RestoreSliderValue) => {
                ("slider", crate::world_model::PortType::Number)
            }
            Some(crate::world_model::ProbeKind::RestoreToggleState) => {
                ("toggle", crate::world_model::PortType::Boolean)
            }
            None => unreachable!("checked above"),
        };
        if descriptor.input_ports[0].value_type != expected_port
            || descriptor.output_ports[0].value_type != expected_port
        {
            return Err(CoreError::VerificationFailed(
                "The learned control's typed ports no longer match its sealed executor".into(),
            ));
        }

        let session = self.adapters.session_id("native").await.ok_or_else(|| {
            CoreError::ExecutorUnavailable(
                "Connect Sage's Mac adapter before using a learned application control".into(),
            )
        })?;
        let response = self
            .adapters
            .request_in_session("native", &session, "discover_interface", json!({}))
            .await?;
        if self.adapters.session_id("native").await.as_deref() != Some(&session) {
            return Err(CoreError::ExecutorUnavailable(
                "The native adapter changed during learned-control preparation".into(),
            ));
        }
        let response: ApplicationDiscoveryResponse = serde_json::from_value(response)?;
        response.application_target.validate()?;
        if response.observed_process_id == 0
            || response.bundle_identifier != application
            || response.application_target.identifier != application
            || response.application_target.code_digest != system_fingerprint
        {
            return Err(CoreError::VerificationFailed(
                "The current foreground application differs from the learned signed target".into(),
            ));
        }
        let controls = prepare_application_controls(response.controls)?;
        let interface_fingerprint = controls.interface_fingerprint.clone();
        let matching = controls
            .controls
            .iter()
            .filter(|control| control.semantic.id == control_id)
            .collect::<Vec<_>>();
        let [control] = matching.as_slice() else {
            return Err(CoreError::VerificationFailed(
                "The learned control is missing or ambiguous in the current foreground interface"
                    .into(),
            ));
        };
        let original_label = descriptor.label.strip_prefix("Set ").ok_or_else(|| {
            CoreError::VerificationFailed("Stored control label is invalid".into())
        })?;
        if !control.semantic.enabled
            || (control.semantic.role != expected_role
                && !(expected_role == "toggle"
                    && matches!(control.semantic.role.as_str(), "checkbox" | "switch")))
            || control.semantic.label != original_label
            || controller_anchor.as_ref().is_some_and(|anchor| {
                control.semantic.role != anchor.role
                    || control.semantic.label != anchor.accessible_name
                    || (!anchor.ancestor_names.is_empty()
                        && control.semantic.ancestors != anchor.ancestor_names)
            })
        {
            return Err(CoreError::VerificationFailed(
                "The learned control's label, role, or enabled state changed".into(),
            ));
        }
        match (&value, descriptor.interface_probe_kind) {
            (
                crate::domain::ApplicationControlValue::Boolean(_),
                Some(crate::world_model::ProbeKind::RestoreToggleState),
            ) => {}
            (
                crate::domain::ApplicationControlValue::Number(requested),
                Some(crate::world_model::ProbeKind::RestoreSliderValue),
            ) => {
                let (Some(minimum), Some(maximum), Some(step)) =
                    (control.minimum, control.maximum, control.step)
                else {
                    return Err(CoreError::VerificationFailed(
                        "The current slider does not expose a bounded value range".into(),
                    ));
                };
                let grid = (*requested - minimum) / step;
                if !requested.is_finite()
                    || !minimum.is_finite()
                    || !maximum.is_finite()
                    || !step.is_finite()
                    || step <= 0.0
                    || step > 1.0
                    || minimum >= maximum
                    || *requested < minimum
                    || *requested > maximum
                    || !grid.is_finite()
                    || (grid - grid.round()).abs() > 1e-7 * grid.abs().max(1.0)
                {
                    return Err(CoreError::InvalidAction(
                        "The requested slider value is outside its current range or step grid"
                            .into(),
                    ));
                }
            }
            _ => {
                return Err(CoreError::InvalidAction(
                    "The requested value type does not match the learned control".into(),
                ));
            }
        }

        let now = Utc::now();
        let mut facts = vec![
            crate::world_model::ObservedFact {
                name: "application.accessibility_available".into(),
                subject: None,
                value: crate::world_model::FactValue::Boolean(response.accessibility_available),
            },
            crate::world_model::ObservedFact {
                name: "application.bundle_identifier".into(),
                subject: None,
                value: crate::world_model::FactValue::Identifier(application.clone()),
            },
        ];
        facts.extend(controls.facts.iter().cloned());
        facts.push(crate::world_model::ObservedFact {
            name: "application.interface_fingerprint".into(),
            subject: None,
            value: crate::world_model::FactValue::Identifier(interface_fingerprint.clone()),
        });
        facts
            .sort_by(|left, right| (&left.name, &left.subject).cmp(&(&right.name, &right.subject)));
        let observation = crate::world_model::ObservationEnvelope {
            id: Uuid::new_v4(),
            system_id,
            session_id: None,
            worker_session: None,
            system_fingerprint: system_fingerprint.clone(),
            origin: crate::world_model::EvidenceOrigin::OperatingSystem,
            privacy: crate::contracts::Sensitivity::Private,
            observed_at: now,
            facts,
        };
        let candidates = crate::world_model::safe_probe_candidates(&observation);
        if candidates.get(&control_id) != descriptor.interface_probe_kind.as_ref() {
            return Err(CoreError::PermissionRequired(
                "The current control no longer qualifies for its reversible, low-risk evidence class".into(),
            ));
        }
        let anchor = serde_json::to_string(&control.semantic)?;
        let target = response.application_target;
        let expected_metadata = BTreeMap::from([
            ("application_target".into(), serde_json::to_string(&target)?),
            (
                "application_interface_fingerprint".into(),
                interface_fingerprint,
            ),
            ("application_control_anchor".into(), anchor),
            ("capability_label".into(), descriptor.label.clone()),
        ]);
        if let Some(previous) = expected_preparation
            && expected_metadata
                .iter()
                .any(|(key, value)| previous.metadata.get(key) != Some(value))
        {
            return Err(CoreError::ApprovalRejected(
                "The signed app, learned control, or interface changed while approval was pending"
                    .into(),
            ));
        }
        descriptor.preconditions.observed_state_fact_ids = vec![observation.id];
        descriptor.evidence_ids = vec![observation.id];
        descriptor.updated_at = now;
        let store = self.store.clone();
        let binding = controller_binding.clone();
        let observed_control_id = control_id.clone();
        tokio::task::spawn_blocking(move || {
            store.record_world_observation(&observation)?;
            if let Some((controller_id, revision, step_id)) = binding {
                let revalidated = store.revalidate_stored_controller(
                    &controller_id,
                    observation.id,
                    Utc::now(),
                )?;
                if revalidated.record.revision != revision
                    || revalidated.record.status != crate::agency::ControllerStatus::Reviewed
                    || revalidated.rebinding.control_ids_by_step.get(&step_id)
                        != Some(&observed_control_id)
                {
                    return Err(CoreError::VerificationFailed(
                        "Controller action no longer matches the unique fresh semantic rebind"
                            .into(),
                    ));
                }
                Ok(())
            } else {
                store.record_capability_candidate(&descriptor)
            }
        })
        .await
        .map_err(|_| CoreError::Storage("Learned-control evidence worker exited".into()))??;
        if expected_preparation.is_none() {
            proposal.metadata.extend(expected_metadata);
        }
        Ok(())
    }

    async fn prepare_application_interaction(
        &self,
        proposal: &mut crate::domain::ActionProposal,
        previous: Option<&crate::domain::ActionProposal>,
    ) -> CoreResult<()> {
        let (application, selector, expected, desired, toggle) = match proposal.action.clone() {
            Action::ActivateApplicationControl {
                application,
                selector,
                expected_selector,
                expected_visible,
            } => (
                application,
                selector,
                Some(expected_selector),
                expected_visible,
                false,
            ),
            Action::SetApplicationToggle {
                application,
                selector,
                value,
            } => (application, selector, None, value, true),
            _ => return Ok(()),
        };
        crate::features::validate(&proposal.action)?;
        let kind = if toggle { "toggle" } else { "activation" };
        let feature = format!("application_{kind}_v1");
        let session_key = format!("application_{kind}_session");
        let anchor_key = format!("application_{kind}_anchor");
        let session = self.adapters.session_id("native").await.ok_or_else(|| {
            CoreError::ExecutorUnavailable(
                "Connect the native adapter before controlling applications".into(),
            )
        })?;
        if previous.is_some_and(|previous| previous.metadata.get(&session_key) != Some(&session)) {
            return Err(CoreError::ApprovalRejected(
                "The native control session changed while approval was pending".into(),
            ));
        }
        if !self.adapters.supports_feature("native", &feature).await {
            return Err(CoreError::ExecutorUnavailable(
                "The native adapter does not support this prepared control operation".into(),
            ));
        }
        let target = self.prepared_application(&application).await?;
        let prior = previous
            .map(|previous| {
                if toggle {
                    serde_json::to_value(
                        crate::application_target::ApplicationToggleAnchor::from_proposal(
                            previous,
                        )?,
                    )
                    .map_err(CoreError::from)
                } else {
                    serde_json::to_value(
                        crate::application_target::ApplicationActivationAnchor::from_proposal(
                            previous,
                        )?,
                    )
                    .map_err(CoreError::from)
                }
            })
            .transpose()?;
        let mut payload =
            json!({ "application_target":target, "selector":selector, "prior_anchor":prior });
        if toggle {
            payload["value"] = json!(desired);
        } else {
            payload["expected_selector"] = json!(expected);
            payload["expected_visible"] = json!(desired);
        }
        let operation = format!(
            "{}_application_{kind}",
            if prior.is_some() {
                "refresh"
            } else {
                "prepare"
            }
        );
        let response = self
            .adapters
            .request_in_session("native", &session, &operation, payload)
            .await?;
        if self.adapters.session_id("native").await.as_deref() != Some(session.as_str()) {
            return Err(CoreError::ExecutorUnavailable(
                "The native adapter changed during control preparation".into(),
            ));
        }
        let observed: crate::application_target::ApplicationTarget =
            serde_json::from_value(response["application_target"].clone())?;
        observed.validate()?;
        let anchor = response[format!("{kind}_anchor")].clone();
        let process_id = if toggle {
            let parsed: crate::application_target::ApplicationToggleAnchor =
                serde_json::from_value(anchor.clone())?;
            parsed.validate(desired)?;
            parsed.process_id
        } else {
            let parsed: crate::application_target::ApplicationActivationAnchor =
                serde_json::from_value(anchor.clone())?;
            parsed.validate(desired)?;
            parsed.process_id
        };
        if observed != target
            || response["observed_process_id"].as_u64() != Some(u64::from(process_id))
            || prior.as_ref().is_some_and(|prior| prior != &anchor)
        {
            return Err(CoreError::ApprovalRejected(
                "The signed application, window or control changed during preparation".into(),
            ));
        }
        match &mut proposal.action {
            Action::ActivateApplicationControl { application, .. }
            | Action::SetApplicationToggle { application, .. } => {
                *application = target.identifier.clone()
            }
            _ => unreachable!(),
        }
        proposal.target_resource = target.identifier.clone();
        let metadata = BTreeMap::from([
            ("application_target".into(), serde_json::to_string(&target)?),
            (anchor_key, serde_json::to_string(&anchor)?),
            (session_key, session),
        ]);
        if previous.is_some_and(|previous| {
            metadata
                .iter()
                .any(|(key, value)| previous.metadata.get(key) != Some(value))
        }) {
            return Err(CoreError::ApprovalRejected(
                "The signed app or native control changed while awaiting approval".into(),
            ));
        }
        proposal.metadata.extend(metadata);
        Ok(())
    }

    async fn prepare_application_window(
        &self,
        proposal: &mut crate::domain::ActionProposal,
        previous: Option<&crate::domain::ActionProposal>,
    ) -> CoreResult<()> {
        let Action::ControlApplicationWindow {
            application,
            operation,
            window_title,
        } = &proposal.action
        else {
            return Err(CoreError::InvalidAction("Not a window operation".into()));
        };
        let (operation, window_title) = (*operation, window_title.clone());
        if !self
            .adapters
            .supports_feature("native", "application_window_control_v1")
            .await
        {
            return Err(CoreError::ExecutorUnavailable(
                "Native window control is unavailable".into(),
            ));
        }
        let session = self.adapters.session_id("native").await.ok_or_else(|| {
            CoreError::ExecutorUnavailable("Native client is disconnected".into())
        })?;
        let requires_foreground = previous
            .map(|previous| {
                previous
                    .metadata
                    .get("application_window_scope")
                    .map(String::as_str)
                    == Some("current")
            })
            .unwrap_or(application.is_none());
        let target = if let Some(previous) = previous {
            if previous.metadata.get("application_window_session") != Some(&session) {
                return Err(CoreError::ApprovalRejected(
                    "Native window session changed".into(),
                ));
            }
            crate::application_target::ApplicationTarget::from_proposal(previous)?
        } else if let Some(application) = application {
            self.prepared_application(application).await?
        } else {
            let value = self
                .adapters
                .request_in_session(
                    "native",
                    &session,
                    "foreground_application_identity",
                    json!({}),
                )
                .await?;
            serde_json::from_value(value["application_target"].clone())?
        };
        target.validate()?;
        let prior = previous
            .map(crate::application_window::WindowAnchor::from_proposal)
            .transpose()?;
        let response=self.adapters.request_in_session("native",&session,if previous.is_some(){"refresh_application_window"}else{"prepare_application_window"},
            json!({"application_target":target,"operation":operation,"window_title":window_title,"requires_foreground":requires_foreground,"anchor":prior})).await?;
        let observed: crate::application_target::ApplicationTarget =
            serde_json::from_value(response["application_target"].clone())?;
        let anchor: crate::application_window::WindowAnchor =
            serde_json::from_value(response["anchor"].clone())?;
        anchor.validate()?;
        if observed != target
            || anchor.operation != operation
            || anchor.requires_foreground != requires_foreground
            || window_title
                .as_ref()
                .is_some_and(|title| title != &anchor.window_title)
            || response["observed_process_id"].as_u64() != Some(u64::from(anchor.process_id))
            || prior.as_ref().is_some_and(|prior| prior != &anchor)
        {
            return Err(CoreError::ApprovalRejected(
                "The prepared window or native process changed".into(),
            ));
        }
        proposal.action = Action::ControlApplicationWindow {
            application: Some(target.identifier.clone()),
            operation,
            window_title,
        };
        proposal.target_resource = target.identifier.clone();
        let metadata = BTreeMap::from([
            ("application_target".into(), serde_json::to_string(&target)?),
            (
                "application_window_anchor".into(),
                serde_json::to_string(&anchor)?,
            ),
            ("application_window_session".into(), session),
            (
                "application_window_scope".into(),
                if requires_foreground {
                    "current".into()
                } else {
                    "named".into()
                },
            ),
        ]);
        if previous.is_some_and(|previous| {
            metadata
                .iter()
                .any(|(key, value)| previous.metadata.get(key) != Some(value))
        }) {
            return Err(CoreError::ApprovalRejected(
                "The approved window binding changed".into(),
            ));
        }
        proposal.metadata.extend(metadata);
        Ok(())
    }

    async fn prepare_application_edit(
        &self,
        proposal: &mut crate::domain::ActionProposal,
        previous: Option<&crate::domain::ActionProposal>,
    ) -> CoreResult<()> {
        let Action::EditApplication {
            application,
            operation,
        } = &proposal.action
        else {
            return Err(CoreError::InvalidAction(
                "Not a native editing operation".into(),
            ));
        };
        let operation = *operation;
        if !self
            .adapters
            .supports_feature("native", "application_editing_v1")
            .await
        {
            return Err(CoreError::ExecutorUnavailable(
                "The native client does not support standard editing".into(),
            ));
        }
        let session = self.adapters.session_id("native").await.ok_or_else(|| {
            CoreError::ExecutorUnavailable("The native client is disconnected".into())
        })?;
        let target = if let Some(previous) = previous {
            if previous.metadata.get("application_edit_session") != Some(&session) {
                return Err(CoreError::ApprovalRejected(
                    "Native editing session changed while awaiting approval".into(),
                ));
            }
            crate::application_target::ApplicationTarget::from_proposal(previous)?
        } else if let Some(application) = application {
            self.prepared_application(application).await?
        } else {
            let value = self
                .adapters
                .request_in_session(
                    "native",
                    &session,
                    "foreground_application_identity",
                    json!({}),
                )
                .await?;
            serde_json::from_value(value["application_target"].clone())?
        };
        target.validate()?;
        let prior = previous
            .map(crate::application_edit::EditingAnchor::from_proposal)
            .transpose()?;
        let response = self
            .adapters
            .request_in_session(
                "native",
                &session,
                if previous.is_some() {
                    "refresh_application_edit"
                } else {
                    "prepare_application_edit"
                },
                json!({"application_target":target,"operation":operation,"anchor":prior}),
            )
            .await?;
        let observed: crate::application_target::ApplicationTarget =
            serde_json::from_value(response["application_target"].clone())?;
        let anchor: crate::application_edit::EditingAnchor =
            serde_json::from_value(response["anchor"].clone())?;
        anchor.validate()?;
        if observed != target
            || anchor.operation != operation
            || response["observed_process_id"].as_u64() != Some(u64::from(anchor.process_id))
            || prior.as_ref().is_some_and(|prior| prior != &anchor)
        {
            return Err(CoreError::ApprovalRejected(
                "The editing target or prepared state changed".into(),
            ));
        }
        proposal.action = Action::EditApplication {
            application: Some(target.identifier.clone()),
            operation,
        };
        proposal.target_resource = target.identifier.clone();
        let metadata = BTreeMap::from([
            ("application_target".into(), serde_json::to_string(&target)?),
            (
                "application_edit_anchor".into(),
                serde_json::to_string(&anchor)?,
            ),
            ("application_edit_session".into(), session),
        ]);
        if previous.is_some_and(|previous| {
            metadata
                .iter()
                .any(|(key, value)| previous.metadata.get(key) != Some(value))
        }) {
            return Err(CoreError::ApprovalRejected(
                "The native edit changed while awaiting approval".into(),
            ));
        }
        proposal.metadata.extend(metadata);
        Ok(())
    }

    /// Bind native text entry to the exact focused, non-secure AX field and
    /// the value/selection observed before approval. The adapter returns only
    /// hashes and semantic identity; existing field contents never enter Core.
    async fn prepare_application_text_entry(
        &self,
        proposal: &mut crate::domain::ActionProposal,
        expected_preparation: Option<&crate::domain::ActionProposal>,
    ) -> CoreResult<()> {
        let Action::TypeText {
            application,
            selector,
            text,
            sensitive,
        } = proposal.action.clone()
        else {
            return Ok(());
        };
        crate::features::validate(&proposal.action)?;
        if sensitive {
            return Err(CoreError::PolicyDenied(
                "Sensitive native text entry is unavailable".into(),
            ));
        }
        let session = self.adapters.session_id("native").await.ok_or_else(|| {
            CoreError::ExecutorUnavailable("Connect Sage's Mac adapter before typing text".into())
        })?;
        if expected_preparation.is_some_and(|previous| {
            previous.metadata.get("application_text_entry_session") != Some(&session)
        }) {
            return Err(CoreError::ApprovalRejected(
                "The native text-entry session changed while approval was pending".into(),
            ));
        }
        if !self
            .adapters
            .supports_feature("native", "application_text_entry_v1")
            .await
        {
            return Err(CoreError::ExecutorUnavailable(
                "The connected Mac adapter does not support focused text entry".into(),
            ));
        }
        let target = self.prepared_application(&application).await?;
        let prior_anchor = match expected_preparation {
            Some(previous) => Some(serde_json::from_str::<
                crate::application_target::ApplicationTextEntryAnchor,
            >(
                previous
                    .metadata
                    .get("application_text_entry_anchor")
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Prior focused text-field binding is unavailable".into(),
                        )
                    })?,
            )?),
            None => None,
        };
        if let Some(anchor) = &prior_anchor {
            anchor.validate()?;
        }
        let operation = if prior_anchor.is_some() {
            "refresh_application_text_entry"
        } else {
            "prepare_application_text_entry"
        };
        let response = self
            .adapters
            .request_in_session(
                "native",
                &session,
                operation,
                json!({
                    "application_target": target,
                    "selector": selector,
                    "text": text,
                    "prior_anchor": prior_anchor,
                }),
            )
            .await?;
        if self.adapters.session_id("native").await.as_deref() != Some(&session) {
            return Err(CoreError::ExecutorUnavailable(
                "The native adapter changed during text-entry preparation".into(),
            ));
        }
        let observed_target: crate::application_target::ApplicationTarget =
            serde_json::from_value(response.get("application_target").cloned().ok_or_else(
                || CoreError::VerificationFailed("Adapter omitted signed app identity".into()),
            )?)?;
        let observed_process_id = response
            .get("observed_process_id")
            .and_then(serde_json::Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                CoreError::VerificationFailed("Adapter omitted the focused app process".into())
            })?;
        let anchor: crate::application_target::ApplicationTextEntryAnchor = serde_json::from_value(
            response.get("text_entry_anchor").cloned().ok_or_else(|| {
                CoreError::VerificationFailed(
                    "Adapter omitted the focused text-field binding".into(),
                )
            })?,
        )?;
        observed_target.validate()?;
        anchor.validate()?;
        if observed_target != target
            || observed_target.code_digest != target.code_digest
            || anchor.process_id != observed_process_id
            || anchor.expected_selection_location
                != anchor.selection_location + text.encode_utf16().count() as u64
            || selector.as_ref().is_some_and(|selector| {
                selector.role.as_deref() != Some(anchor.role.as_str())
                    || selector.label.as_deref() != Some(anchor.label.as_str())
            })
        {
            return Err(CoreError::VerificationFailed(
                "The focused field differs from the requested signed application target".into(),
            ));
        }
        proposal.action = Action::TypeText {
            application: target.identifier.clone(),
            selector,
            text,
            sensitive: false,
        };
        proposal.target_resource = target.identifier.clone();
        let expected_metadata = BTreeMap::from([
            ("application_target".into(), serde_json::to_string(&target)?),
            ("application_text_entry_session".into(), session),
            (
                "application_text_entry_anchor".into(),
                serde_json::to_string(&anchor)?,
            ),
        ]);
        if let Some(previous) = expected_preparation
            && expected_metadata
                .iter()
                .any(|(key, value)| previous.metadata.get(key) != Some(value))
        {
            return Err(CoreError::ApprovalRejected(
                "The signed app, focused field, value or cursor changed while approval was pending"
                    .into(),
            ));
        }
        proposal.metadata.extend(expected_metadata);
        Ok(())
    }

    async fn submit_stream_procedure(
        self: &Arc<Self>,
        mut procedure: crate::agency::ProcedureIr,
        task_request: &str,
        command_key: crate::commands::SubmissionKey,
    ) -> CoreResult<(Uuid, crate::agency::ProcedureIr)> {
        if procedure.streams.is_empty() {
            return Err(CoreError::InvalidAction(
                "Stream execution requires at least one declared live channel".into(),
            ));
        }
        procedure.validate()?;
        let system_ids = procedure
            .nodes
            .iter()
            .filter_map(|node| match &node.kind {
                crate::agency::ProcedureNodeKind::CapabilityCall { system_id, .. } => {
                    Some(*system_id)
                }
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        if system_ids.is_empty() {
            return Err(CoreError::InvalidAction(
                "Stream procedure has no capability targets".into(),
            ));
        }
        let systems = self
            .store
            .observed_systems()?
            .into_iter()
            .filter(|system| system_ids.contains(&system.id))
            .collect::<Vec<_>>();
        if systems.len() != system_ids.len() {
            return Err(CoreError::ExecutorUnavailable(
                "A stream procedure target is no longer present in Sage's discovery graph".into(),
            ));
        }
        let mut assessments_by_id = BTreeMap::new();
        let mut current_evidence_ids = BTreeSet::new();
        for system in &systems {
            current_evidence_ids.extend(
                self.store
                    .current_world_evidence_ids(system.id, &system.fingerprint)?,
            );
            let assessments = self.store.capability_assessments(system.id)?;
            current_evidence_ids.extend(assessments.iter().flat_map(|assessment| {
                assessment
                    .descriptor
                    .evidence_ids
                    .iter()
                    .chain(&assessment.descriptor.preconditions.observed_state_fact_ids)
                    .copied()
            }));
            for assessment in assessments {
                if assessments_by_id
                    .insert(assessment.descriptor.id.clone(), assessment)
                    .is_some()
                {
                    return Err(CoreError::VerificationFailed(
                        "Current stream capability identities are ambiguous".into(),
                    ));
                }
            }
        }
        let assessments = assessments_by_id.into_values().collect::<Vec<_>>();
        let descriptors = assessments
            .iter()
            .map(|assessment| assessment.descriptor.clone())
            .collect::<Vec<_>>();
        let resolver = self.resolver.clone();
        let normalization_assessments = assessments.clone();
        procedure = tokio::task::spawn_blocking(move || {
            normalize_file_stream_targets(procedure, &normalization_assessments, &resolver)
        })
        .await
        .map_err(|_| CoreError::Storage("File stream target resolution worker exited".into()))??;
        procedure.validate_against(&descriptors)?;
        let task_id = Uuid::new_v4();
        let mut procedure_runtime =
            crate::agency::ProcedureRuntimeState::new_for_task(&procedure, task_id)?;
        let first_wave = crate::agency::advance_procedure(
            &procedure,
            &assessments,
            &current_evidence_ids,
            &mut procedure_runtime,
            &BTreeMap::new(),
            4,
        )?;
        let first_node_ids = first_wave
            .proposal_wave
            .iter()
            .map(|proposal| proposal.node_id.clone())
            .collect::<Vec<_>>();
        if first_node_ids.is_empty() {
            return Err(CoreError::ExecutorUnavailable(
                "The stream procedure has no currently executable ready cohort".into(),
            ));
        }
        let graph = compile_application_control_procedure(
            &procedure,
            task_request,
            task_id,
            ProcedureCompilationContext {
                systems: &systems,
                assessments: &assessments,
                current_evidence_ids: &current_evidence_ids,
                runtime: &procedure_runtime,
                selected_node_ids: &first_node_ids,
                existing_action_ids: &BTreeMap::new(),
            },
        )?;
        let task_id = self
            .submit_run(RunSubmission {
                request: task_request.to_owned(),
                conversation_id: None,
                task_id: Some(task_id),
                graph: Some(graph),
                procedure: Some(procedure.clone()),
                resources: Vec::new(),
                authority: RunAuthority::Interactive {
                    command: Some(command_key),
                },
                skill_lineages: Vec::new(),
                streamed_prefix: None,
                model_check_revision: None,
                folder_check: false,
            })
            .await?;
        Ok((task_id, procedure))
    }

    pub async fn world_model_command(
        self: &Arc<Self>,
        command: sage_protocol::sage::ipc::v2::WorldModelCommand,
    ) -> CoreResult<serde_json::Value> {
        use crate::world_model::LearningSessionState;

        let parse_id = || {
            Uuid::parse_str(&command.id)
                .map_err(|_| CoreError::InvalidAction("Invalid world-model record ID".into()))
        };
        match command.operation.as_str() {
            "cancel_setup_check" => {
                let key = crate::commands::SubmissionKey::for_setup_cancellation(&command)?;
                self.unlock_storage().await?;
                let task_id = {
                    let _admission = self.submission_lock.lock().await;
                    self.store.cancel_setup_submission(&key)?
                };
                if let Some(task_id) = task_id {
                    self.stop_task(task_id).await?;
                }
                Ok(json!({"setup_check_cancelled": {
                    "id": key.id, "submission_digest": key.digest,
                    "task_id": task_id, "stop_recorded": true
                }}))
            }
            "check_setup_accessibility" | "check_setup_browser" => {
                if !command.json.is_empty() || command.upnp_renderer_observation_target.is_some() {
                    return Err(CoreError::InvalidAction(
                        "A setup observation cannot carry context or execution instructions".into(),
                    ));
                }
                let check_id = parse_id()?;
                if check_id.is_nil() {
                    return Err(CoreError::InvalidAction(
                        "Invalid setup check identity".into(),
                    ));
                }
                self.check_setup_adapter(check_id, command.operation == "check_setup_browser")
                    .await
            }
            "discover_current_application" => {
                let session = self.adapters.session_id("native").await.ok_or_else(|| {
                    CoreError::ExecutorUnavailable(
                        "A connected native adapter is required for application discovery".into(),
                    )
                })?;
                let response = self
                    .adapters
                    .request_in_session("native", &session, "discover_interface", json!({}))
                    .await?;
                if self.adapters.session_id("native").await.as_deref() != Some(&session) {
                    return Err(CoreError::ExecutorUnavailable(
                        "The native adapter changed during application discovery".into(),
                    ));
                }
                let response: ApplicationDiscoveryResponse = serde_json::from_value(response)?;
                response.application_target.validate()?;
                if response.observed_process_id == 0
                    || response.bundle_identifier != response.application_target.identifier
                    || response.application_name.len() > 256
                    || response.active_window.len() > 256
                {
                    return Err(CoreError::VerificationFailed(
                        "Native discovery returned an invalid or oversized interface identity"
                            .into(),
                    ));
                }
                let controls = prepare_application_controls(response.controls)?;

                let now = Utc::now();
                let system = self
                    .store
                    .observe_system(crate::world_model::SystemDescriptor {
                        id: Uuid::nil(),
                        kind: crate::world_model::SystemKind::Application,
                        key: response.bundle_identifier.clone(),
                        label: if response.application_name.trim().is_empty() {
                            response.bundle_identifier.clone()
                        } else {
                            redact_for_persistence(&response.application_name)
                        },
                        fingerprint: response.application_target.code_digest.clone(),
                        revision: 0,
                        updated_at: now,
                    })?;

                let mut facts = vec![
                    crate::world_model::ObservedFact {
                        name: "application.accessibility_available".into(),
                        subject: None,
                        value: crate::world_model::FactValue::Boolean(
                            response.accessibility_available,
                        ),
                    },
                    crate::world_model::ObservedFact {
                        name: "application.bundle_identifier".into(),
                        subject: None,
                        value: crate::world_model::FactValue::Identifier(
                            response.bundle_identifier.clone(),
                        ),
                    },
                ];
                facts.extend(controls.facts.iter().cloned());
                facts.sort_by(|left, right| {
                    (&left.name, &left.subject).cmp(&(&right.name, &right.subject))
                });
                let interface_digest = controls.interface_fingerprint.clone();
                facts.push(crate::world_model::ObservedFact {
                    name: "application.interface_fingerprint".into(),
                    subject: None,
                    value: crate::world_model::FactValue::Identifier(interface_digest.clone()),
                });
                facts.sort_by(|left, right| {
                    (&left.name, &left.subject).cmp(&(&right.name, &right.subject))
                });
                let observation = crate::world_model::ObservationEnvelope {
                    id: Uuid::new_v4(),
                    system_id: system.id,
                    session_id: None,
                    worker_session: None,
                    system_fingerprint: system.fingerprint.clone(),
                    origin: crate::world_model::EvidenceOrigin::OperatingSystem,
                    privacy: crate::contracts::Sensitivity::Private,
                    observed_at: now,
                    facts,
                };
                let candidates = crate::world_model::safe_probe_candidates(&observation);
                self.store.record_world_observation(&observation)?;
                for (control_id, probe_kind) in &candidates {
                    let capability = crate::world_model::passive_control_capability(
                        &observation,
                        control_id,
                        *probe_kind,
                    )?;
                    self.store.record_capability_candidate(&capability)?;
                }
                let stored_capabilities = self.store.capability_candidates(system.id)?.len();
                let candidate_details: Vec<_> = controls
                    .semantic_controls
                    .iter()
                    .filter_map(|control| {
                        let kind = candidates.get(&control.id)?;
                        Some(json!({
                            "id": control.id,
                            "kind": match kind {
                                crate::world_model::ProbeKind::RestoreSliderValue => "restore_slider_value",
                                crate::world_model::ProbeKind::RestoreToggleState => "restore_toggle_state",
                            },
                            "role": control.role,
                            "label": control.label,
                        }))
                    })
                    .collect();
                let controller_drafts =
                    controller_draft_summaries(&self.store, system.id, &system.label)?;
                Ok(json!({
                    "system": system,
                    "application_target": response.application_target,
                    "observation_id": observation.id,
                    "interface_fingerprint": interface_digest,
                    "accessibility_available": response.accessibility_available,
                    "observed_controls": controls.semantic_controls.len(),
                    "skipped_controls": controls.skipped_controls,
                    "discovery_truncated": response.truncated || controls.truncated,
                    "safe_learning_candidates": candidates,
                    "safe_learning_candidate_details": candidate_details,
                    "passive_capability_hypotheses": stored_capabilities,
                    "controller_drafts": controller_drafts,
                    "active_window_observed": !response.active_window.is_empty()
                }))
            }
            "discover_paired_browser" => {
                let session = self.adapters.session_id("browser").await.ok_or_else(|| {
                    CoreError::ExecutorUnavailable(
                        "Pair one foreground browser tab before discovering its interface".into(),
                    )
                })?;
                let response = self
                    .adapters
                    .request_in_session("browser", &session, "discover_interface", json!({}))
                    .await?;
                if self.adapters.session_id("browser").await.as_deref() != Some(&session) {
                    return Err(CoreError::ExecutorUnavailable(
                        "The paired browser session changed during interface discovery".into(),
                    ));
                }
                if serde_json::to_vec(&response)?.len() > 64 * 1024 {
                    return Err(CoreError::VerificationFailed(
                        "Browser discovery response exceeded its size limit".into(),
                    ));
                }
                let response: BrowserDiscoveryResponse = serde_json::from_value(response)?;
                if !response.available {
                    let message = match response.reason.as_deref() {
                        Some("paired_tab_not_active") => {
                            "The paired browser tab must be in the foreground to discover controls"
                        }
                        Some("active_tab_changed_during_observation") => {
                            "The active browser tab changed during discovery; no observation was stored"
                        }
                        Some("document_changed_during_observation") => {
                            "The browser document changed during discovery; no observation was stored"
                        }
                        _ => "The paired browser could not provide a stable foreground observation",
                    };
                    return Err(CoreError::VerificationFailed(message.into()));
                }
                let target = response.browser_target.ok_or_else(|| {
                    CoreError::VerificationFailed(
                        "Browser discovery omitted its bound document identity".into(),
                    )
                })?;
                let mut prepared = prepare_browser_discovery(
                    target,
                    response.controls,
                    response.truncated,
                    Utc::now(),
                )?;
                let system = self.store.observe_system(prepared.system)?;
                prepared.observation.system_id = system.id;
                self.store.record_world_observation(&prepared.observation)?;
                Ok(json!({
                    "system": system,
                    "observation_id": prepared.observation.id,
                    "interface_fingerprint": prepared.interface_fingerprint,
                    "observed_controls": prepared.observed_controls,
                    "skipped_controls": prepared.skipped_controls,
                    "truncated": prepared.truncated,
                    "passive_capability_hypotheses": 0,
                    "execution_available": false,
                    "learning_available": false
                }))
            }
            "discover_upnp_media_renderers" => {
                let candidates =
                    sage_upnp_av::discover_media_renderers(std::time::Duration::from_secs(2))
                        .await
                        .map_err(|error| {
                            CoreError::ExecutorUnavailable(format!(
                                "Private-LAN renderer discovery failed: {error:#}"
                            ))
                        })?;
                Ok(json!({
                    "renderer_candidates": candidates,
                    "execution_available": false,
                    "pairing_required": true,
                    "trust_established": false,
                    "discovery_scope": "private_lan_ipv4"
                }))
            }
            "observe_upnp_transport" => {
                let candidate = revalidate_upnp_renderer(&command).await?;
                let observation =
                    sage_upnp_av::observe_transport(&candidate)
                        .await
                        .map_err(|error| {
                            CoreError::ExecutorUnavailable(format!(
                                "Private-LAN renderer state observation failed: {error:#}"
                            ))
                        })?;
                Ok(json!({
                    "transport_observation": observation,
                    "trust_established": false,
                    "mutation_available": false,
                    "target_revalidated": true
                }))
            }
            "observe_upnp_protocol_info" => {
                let candidate = revalidate_upnp_renderer(&command).await?;
                let observation = sage_upnp_av::observe_protocol_info(&candidate)
                    .await
                    .map_err(|error| {
                        CoreError::ExecutorUnavailable(format!(
                            "Private-LAN renderer protocol observation failed: {error:#}"
                        ))
                    })?;
                let (system_id, world_observation_id) = persist_renderer_protocol_info(
                    &self.store,
                    candidate.unique_device_name(),
                    candidate.friendly_name(),
                    candidate.description_sha256(),
                    &observation,
                )?;
                Ok(json!({
                    "protocol_info_observation": observation,
                    "world_model_system_id": system_id,
                    "world_observation_id": world_observation_id,
                    "trust_established": false,
                    "mutation_available": false,
                    "target_revalidated": true,
                    "compatibility_proven": false
                }))
            }
            "list" => Ok(json!({ "systems": self.store.observed_systems()? })),
            "record_relation" => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct RelationRequest {
                    from_system: Uuid,
                    kind: crate::world_model::WorldRelationKind,
                    to_system: Uuid,
                    evidence_id: Uuid,
                }

                if command.json.len() > 8 * 1024 {
                    return Err(CoreError::InvalidAction(
                        "World relation request exceeds its size bound".into(),
                    ));
                }
                let request: RelationRequest = serde_json::from_str(&command.json)?;
                let relation = crate::world_model::WorldRelation {
                    id: parse_id()?,
                    from_system: request.from_system,
                    kind: request.kind,
                    to_system: request.to_system,
                    evidence_id: request.evidence_id,
                };
                self.store.record_world_relation(&relation)?;
                Ok(json!({
                    "relation": relation,
                    "relations": self.store.world_relations(request.from_system)?
                }))
            }
            "system" => {
                let system_id = parse_id()?;
                let system = self
                    .store
                    .observed_systems()?
                    .into_iter()
                    .find(|system| system.id == system_id)
                    .ok_or_else(|| CoreError::InvalidAction("System was not found".into()))?;
                let controller_drafts =
                    controller_draft_summaries(&self.store, system.id, &system.label)?;
                Ok(json!({
                    "system": system,
                    "observations": self.store.observations_for_system(system_id, None)?,
                    "capabilities": self.store.capability_assessments(system_id)?,
                    "relations": self.store.world_relations(system_id)?,
                    "learning_sessions": self.store.learning_sessions(system_id)?,
                    "controller_drafts": controller_drafts
                }))
            }
            "synthesize_goal" => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct GoalSynthesisRequest {
                    system_id: Uuid,
                    goal_capability_id: String,
                    goal_output: String,
                    seeds: Vec<crate::agency::GoalInputSeed>,
                }

                if command.json.len() > 64 * 1024 {
                    return Err(CoreError::InvalidAction(
                        "Goal synthesis request exceeds its size bound".into(),
                    ));
                }
                let request: GoalSynthesisRequest = serde_json::from_str(&command.json)?;
                let systems = self
                    .store
                    .observed_systems()?
                    .into_iter()
                    .filter(|system| system.id == request.system_id)
                    .collect::<Vec<_>>();
                if systems.len() != 1 {
                    return Err(CoreError::ExecutorUnavailable(
                        "Goal target system is no longer present in Sage's discovery graph".into(),
                    ));
                }
                let assessments = self.store.capability_assessments(request.system_id)?;
                let mut current_evidence_ids = self
                    .store
                    .current_world_evidence_ids(request.system_id, &systems[0].fingerprint)?;
                current_evidence_ids.extend(assessments.iter().flat_map(|assessment| {
                    assessment
                        .descriptor
                        .evidence_ids
                        .iter()
                        .chain(&assessment.descriptor.preconditions.observed_state_fact_ids)
                        .copied()
                }));
                let registered_executors = crate::features::manifests()
                    .into_iter()
                    .filter(|manifest| manifest.enabled)
                    .map(|manifest| manifest.id)
                    .collect::<BTreeSet<_>>();
                let proposal = crate::agency::synthesize_goal_procedure(
                    &request.goal_capability_id,
                    &request.goal_output,
                    request.seeds,
                    &assessments,
                    &registered_executors,
                    &current_evidence_ids,
                )?;
                let descriptors = assessments
                    .iter()
                    .map(|assessment| assessment.descriptor.clone())
                    .collect::<Vec<_>>();
                let schedule = crate::agency::schedule_procedure(
                    &proposal,
                    &descriptors,
                    &BTreeMap::new(),
                    4,
                )?;
                let mut runtime_state = crate::agency::ProcedureRuntimeState::new(&proposal)?;
                let initial_runtime_advance = crate::agency::advance_procedure(
                    &proposal,
                    &assessments,
                    &current_evidence_ids,
                    &mut runtime_state,
                    &BTreeMap::new(),
                    4,
                )?;
                Ok(json!({
                    "proposal": proposal,
                    "schedule": schedule,
                    "initial_runtime_advance": initial_runtime_advance,
                    "execution_available": false,
                    "requires_fresh_authority_and_runtime_review": true,
                }))
            }
            "run_stream_procedure" => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct StreamProcedureRequest {
                    procedure: crate::agency::ProcedureIr,
                    request: String,
                }

                if command.json.len() > 64 * 1024 {
                    return Err(CoreError::InvalidAction(
                        "Stream procedure request exceeds its size bound".into(),
                    ));
                }
                let command_key = crate::commands::SubmissionKey::for_world_model(
                    &command.id,
                    &command.operation,
                    &command.json,
                )?;
                if let Some(task_id) = self.store.accepted_submission(&command_key)? {
                    return Ok(json!({
                        "task_id": task_id,
                        "deduplicated": true,
                        "task_submitted": true,
                        "requires_fresh_authority_and_verification": true,
                    }));
                }
                let request: StreamProcedureRequest = serde_json::from_str(&command.json)?;
                let task_request = request.request.trim();
                if task_request.is_empty() || task_request.len() > 4096 {
                    return Err(CoreError::InvalidAction(
                        "Stream procedure requires a bounded, non-empty user request".into(),
                    ));
                }
                if request.procedure.streams.is_empty() {
                    return Err(CoreError::InvalidAction(
                        "This operation accepts only ProcedureIR with at least one live stream"
                            .into(),
                    ));
                }
                let (task_id, procedure) = self
                    .submit_stream_procedure(request.procedure, task_request, command_key)
                    .await?;
                Ok(json!({
                    "task_id": task_id,
                    "deduplicated": false,
                    "procedure": procedure,
                    "task_submitted": true,
                    "requires_fresh_authority_and_verification": true,
                }))
            }
            "run_file_stream_copy" => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct FileStreamCopyRequest {
                    source_path: String,
                    destination_path: String,
                    overwrite: bool,
                    request: String,
                }

                if command.json.len() > 16 * 1024 {
                    return Err(CoreError::InvalidAction(
                        "File stream copy request exceeds its size bound".into(),
                    ));
                }
                let command_key = crate::commands::SubmissionKey::for_world_model(
                    &command.id,
                    &command.operation,
                    &command.json,
                )?;
                if let Some(task_id) = self.store.accepted_submission(&command_key)? {
                    return Ok(json!({
                        "task_id": task_id,
                        "deduplicated": true,
                        "task_submitted": true,
                        "maximum_bytes": crate::execution::files::MAX_BYTES,
                        "requires_fresh_authority_and_verification": true,
                    }));
                }
                let request: FileStreamCopyRequest = serde_json::from_str(&command.json)?;
                let task_request = request.request.trim();
                if task_request.is_empty()
                    || task_request.len() > 4096
                    || request.source_path.trim().is_empty()
                    || request.destination_path.trim().is_empty()
                    || request.source_path.len() > 4096
                    || request.destination_path.len() > 4096
                    || request.source_path.chars().any(char::is_control)
                    || request.destination_path.chars().any(char::is_control)
                    || request.source_path.contains('\0')
                    || request.destination_path.contains('\0')
                {
                    return Err(CoreError::InvalidAction(
                        "File stream copy requires bounded exact paths and a user request".into(),
                    ));
                }
                let store = self.store.clone();
                let (system, assessments) =
                    tokio::task::spawn_blocking(move || register_native_file_capabilities(&store))
                        .await
                        .map_err(|_| {
                            CoreError::Storage(
                                "Native file capability registration worker exited".into(),
                            )
                        })??;
                let procedure = native_file_copy_procedure(
                    &system,
                    &request.source_path,
                    &request.destination_path,
                    request.overwrite,
                    format!("native-file-copy-{}", command_key.id.simple()),
                    &assessments,
                )?;
                let (task_id, procedure) = self
                    .submit_stream_procedure(procedure, task_request, command_key)
                    .await?;
                Ok(json!({
                    "task_id": task_id,
                    "deduplicated": false,
                    "procedure": procedure,
                    "maximum_bytes": crate::execution::files::MAX_BYTES,
                    "task_submitted": true,
                    "requires_fresh_authority_and_verification": true,
                }))
            }
            "run_goal" => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct GoalExecutionRequest {
                    system_id: Uuid,
                    goal_capability_id: String,
                    goal_output: String,
                    seeds: Vec<crate::agency::GoalInputSeed>,
                    request: String,
                }

                if command.json.len() > 64 * 1024 {
                    return Err(CoreError::InvalidAction(
                        "Goal execution request exceeds its size bound".into(),
                    ));
                }
                let command_key = crate::commands::SubmissionKey::for_world_model(
                    &command.id,
                    &command.operation,
                    &command.json,
                )?;
                if let Some(task_id) = self.store.accepted_submission(&command_key)? {
                    return Ok(json!({"task_id":task_id,"deduplicated":true}));
                }
                let request: GoalExecutionRequest = serde_json::from_str(&command.json)?;
                let task_request = request.request.trim();
                if task_request.is_empty() || task_request.len() > 64 * 1024 {
                    return Err(CoreError::InvalidAction(
                        "Goal execution requires a bounded, non-empty user request".into(),
                    ));
                }
                let systems = self
                    .store
                    .observed_systems()?
                    .into_iter()
                    .filter(|system| system.id == request.system_id)
                    .collect::<Vec<_>>();
                if systems.len() != 1 {
                    return Err(CoreError::ExecutorUnavailable(
                        "Goal target system is no longer present in Sage's discovery graph".into(),
                    ));
                }
                let assessments = self.store.capability_assessments(request.system_id)?;
                let mut current_evidence_ids = self
                    .store
                    .current_world_evidence_ids(request.system_id, &systems[0].fingerprint)?;
                current_evidence_ids.extend(assessments.iter().flat_map(|assessment| {
                    assessment
                        .descriptor
                        .evidence_ids
                        .iter()
                        .chain(&assessment.descriptor.preconditions.observed_state_fact_ids)
                        .copied()
                }));
                let registered_executors = crate::features::manifests()
                    .into_iter()
                    .filter(|manifest| manifest.enabled)
                    .map(|manifest| manifest.id)
                    .collect::<BTreeSet<_>>();
                let procedure = crate::agency::synthesize_goal_procedure(
                    &request.goal_capability_id,
                    &request.goal_output,
                    request.seeds,
                    &assessments,
                    &registered_executors,
                    &current_evidence_ids,
                )?;
                let task_id = Uuid::new_v4();
                let mut procedure_runtime =
                    crate::agency::ProcedureRuntimeState::new_for_task(&procedure, task_id)?;
                let first_wave = crate::agency::advance_procedure(
                    &procedure,
                    &assessments,
                    &current_evidence_ids,
                    &mut procedure_runtime,
                    &BTreeMap::new(),
                    4,
                )?;
                if first_wave.proposal_wave.is_empty() {
                    return Err(CoreError::ExecutorUnavailable(
                        "The synthesized procedure has no currently executable first step".into(),
                    ));
                }
                let first_node_ids = first_wave
                    .proposal_wave
                    .iter()
                    .map(|proposal| proposal.node_id.clone())
                    .collect::<Vec<_>>();
                let graph = compile_application_control_procedure(
                    &procedure,
                    task_request,
                    task_id,
                    ProcedureCompilationContext {
                        systems: &systems,
                        assessments: &assessments,
                        current_evidence_ids: &current_evidence_ids,
                        runtime: &procedure_runtime,
                        selected_node_ids: &first_node_ids,
                        existing_action_ids: &BTreeMap::new(),
                    },
                )?;
                let task_id = self
                    .submit_run(RunSubmission {
                        request: task_request.to_owned(),
                        conversation_id: None,
                        task_id: Some(task_id),
                        graph: Some(graph),
                        procedure: Some(procedure.clone()),
                        resources: Vec::new(),
                        authority: RunAuthority::Interactive {
                            command: Some(command_key),
                        },
                        skill_lineages: Vec::new(),
                        streamed_prefix: None,
                        model_check_revision: None,
                        folder_check: false,
                    })
                    .await?;
                Ok(json!({
                    "task_id": task_id,
                    "deduplicated": false,
                    "proposal": procedure,
                    "task_submitted": true,
                    "requires_fresh_authority_and_verification": true,
                }))
            }
            "run_controller" => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct ControllerRunRequest {
                    controller_id: String,
                    expected_revision: u64,
                }

                if command.json.len() > 4096 {
                    return Err(CoreError::InvalidAction(
                        "Controller execution request exceeds its size bound".into(),
                    ));
                }
                let command_key = crate::commands::SubmissionKey::for_world_model(
                    &command.id,
                    &command.operation,
                    &command.json,
                )?;
                if let Some(task_id) = self.store.accepted_submission(&command_key)? {
                    return Ok(json!({
                        "task_id": task_id,
                        "deduplicated": true,
                        "task_submitted": true,
                        "requires_fresh_authority_and_verification": true,
                    }));
                }
                let request: ControllerRunRequest = serde_json::from_str(&command.json)?;
                let controller_id = request.controller_id.trim().to_owned();
                if controller_id.is_empty() || controller_id.len() > 64 {
                    return Err(CoreError::InvalidAction(
                        "Controller execution requires a bounded stored controller identity".into(),
                    ));
                }
                let expected_revision = request.expected_revision;
                let load_id = controller_id.clone();
                let store = self.store.clone();
                let saved = tokio::task::spawn_blocking(move || store.load_controller(&load_id))
                    .await
                    .map_err(|_| CoreError::Storage("Controller lookup worker exited".into()))??
                    .ok_or_else(|| {
                        CoreError::InvalidAction("Reviewed controller was not found".into())
                    })?;
                if saved.status != crate::agency::ControllerStatus::Reviewed
                    || saved.revision != expected_revision
                {
                    return Err(CoreError::PermissionRequired(
                        "Run requires the exact current reviewed controller revision".into(),
                    ));
                }
                if !self
                    .adapters
                    .supports_feature("native", "application_control_v1")
                    .await
                {
                    return Err(CoreError::ExecutorUnavailable(
                        "A connected native adapter with application-control support is required"
                            .into(),
                    ));
                }
                let native_session = self.adapters.session_id("native").await.ok_or_else(|| {
                    CoreError::ExecutorUnavailable(
                        "A connected native adapter is required to run this controller".into(),
                    )
                })?;
                let discovery = Box::pin(self.world_model_command(
                    sage_protocol::sage::ipc::v2::WorldModelCommand {
                        operation: "discover_current_application".into(),
                        ..Default::default()
                    },
                ))
                .await?;
                if self.adapters.session_id("native").await.as_deref()
                    != Some(native_session.as_str())
                {
                    return Err(CoreError::ExecutorUnavailable(
                        "The native adapter changed during controller revalidation".into(),
                    ));
                }
                let discovered_system: crate::world_model::SystemDescriptor =
                    serde_json::from_value(discovery["system"].clone())?;
                let application_target: crate::application_target::ApplicationTarget =
                    serde_json::from_value(discovery["application_target"].clone())?;
                application_target.validate()?;
                if discovered_system.id != saved.controller.system_id
                    || discovered_system.fingerprint != saved.controller.system_fingerprint
                    || application_target.identifier != discovered_system.key
                    || application_target.code_digest != discovered_system.fingerprint
                {
                    return Err(CoreError::PermissionRequired(
                        "The foreground application does not match this controller's signed target"
                            .into(),
                    ));
                }
                let observation_id = discovery["observation_id"]
                    .as_str()
                    .ok_or_else(|| {
                        CoreError::Protocol(
                            "Fresh application discovery omitted its observation identity".into(),
                        )
                    })?
                    .parse::<Uuid>()
                    .map_err(|_| {
                        CoreError::Protocol(
                            "Fresh application discovery returned an invalid observation identity"
                                .into(),
                        )
                    })?;

                let task_id = Uuid::new_v4();
                let prepare_id = controller_id.clone();
                let store = self.store.clone();
                let prepared = tokio::task::spawn_blocking(move || {
                    let revalidated = store.revalidate_stored_controller(
                        &prepare_id,
                        observation_id,
                        Utc::now(),
                    )?;
                    if revalidated.record.revision != expected_revision
                        || revalidated.record.status != crate::agency::ControllerStatus::Reviewed
                    {
                        return Err(CoreError::VerificationFailed(
                            "Controller revision changed during fresh-target validation".into(),
                        ));
                    }
                    let systems = store.observed_systems()?;
                    let current_system = systems
                        .into_iter()
                        .find(|system| system.id == revalidated.record.controller.system_id)
                        .ok_or_else(|| {
                            CoreError::ExecutorUnavailable(
                                "Controller target is no longer in Sage's discovery graph".into(),
                            )
                        })?;
                    if current_system.fingerprint
                        != revalidated.record.controller.system_fingerprint
                        || current_system.key != discovered_system.key
                    {
                        return Err(CoreError::VerificationFailed(
                            "Controller target changed after passive discovery".into(),
                        ));
                    }
                    let assessments = store.capability_assessments(current_system.id)?;
                    let now = Utc::now();
                    let (procedure, procedure_assessments) = prepare_reviewed_controller_run(
                        ReviewedControllerRunContext {
                            controller_id: &prepare_id,
                            controller_revision: expected_revision,
                            controller: &revalidated.record.controller,
                            rebinding: &revalidated.rebinding,
                            observation: &revalidated.observation,
                            assessments: &assessments,
                        },
                        task_id,
                        now,
                    )?;
                    let mut current_evidence_ids = store.current_world_evidence_ids(
                        current_system.id,
                        &current_system.fingerprint,
                    )?;
                    current_evidence_ids.insert(revalidated.observation.id);
                    current_evidence_ids.extend(procedure_assessments.iter().flat_map(
                        |assessment| {
                            assessment
                                .descriptor
                                .evidence_ids
                                .iter()
                                .chain(&assessment.descriptor.preconditions.observed_state_fact_ids)
                                .copied()
                        },
                    ));
                    Ok::<_, CoreError>((
                        current_system,
                        procedure,
                        procedure_assessments,
                        current_evidence_ids,
                    ))
                })
                .await
                .map_err(|_| CoreError::Storage("Controller preparation worker exited".into()))??;
                if self.adapters.session_id("native").await.as_deref()
                    != Some(native_session.as_str())
                {
                    return Err(CoreError::ExecutorUnavailable(
                        "The native adapter changed before controller task acceptance".into(),
                    ));
                }
                let (system, procedure, procedure_assessments, current_evidence_ids) = prepared;
                let request_text = format!("Run reviewed controller for {}", system.label);
                let mut procedure_runtime =
                    crate::agency::ProcedureRuntimeState::new_for_task(&procedure, task_id)?;
                let first_wave = crate::agency::advance_procedure(
                    &procedure,
                    &procedure_assessments,
                    &current_evidence_ids,
                    &mut procedure_runtime,
                    &BTreeMap::new(),
                    4,
                )?;
                if first_wave.proposal_wave.is_empty() {
                    return Err(CoreError::ExecutorUnavailable(
                        "The reviewed controller has no currently executable first step".into(),
                    ));
                }
                let first_node_ids = first_wave
                    .proposal_wave
                    .iter()
                    .map(|proposal| proposal.node_id.clone())
                    .collect::<Vec<_>>();
                let graph = compile_application_control_procedure(
                    &procedure,
                    &request_text,
                    task_id,
                    ProcedureCompilationContext {
                        systems: std::slice::from_ref(&system),
                        assessments: &procedure_assessments,
                        current_evidence_ids: &current_evidence_ids,
                        runtime: &procedure_runtime,
                        selected_node_ids: &first_node_ids,
                        existing_action_ids: &BTreeMap::new(),
                    },
                )?;
                let task_id = self
                    .submit_run(RunSubmission {
                        request: request_text,
                        conversation_id: None,
                        task_id: Some(task_id),
                        graph: Some(graph),
                        procedure: Some(procedure.clone()),
                        resources: Vec::new(),
                        authority: RunAuthority::Interactive {
                            command: Some(command_key),
                        },
                        skill_lineages: Vec::new(),
                        streamed_prefix: None,
                        model_check_revision: None,
                        folder_check: false,
                    })
                    .await?;
                Ok(json!({
                    "task_id": task_id,
                    "controller_id": controller_id,
                    "step_count": procedure.nodes.len(),
                    "deduplicated": false,
                    "task_submitted": true,
                    "requires_fresh_authority_and_verification": true,
                }))
            }
            "compile_controller_draft" => {
                if !command.json.is_empty() {
                    return Err(CoreError::InvalidAction(
                        "Controller draft compilation accepts only a verified task ID".into(),
                    ));
                }
                let task_id = parse_id()?;
                let record = self.store.compile_controller_draft(task_id)?;
                let system_label = self
                    .store
                    .observed_systems()?
                    .into_iter()
                    .find(|system| system.id == record.controller.system_id)
                    .map(|system| system.label)
                    .unwrap_or_else(|| "Current application".into());
                Ok(json!({
                    "controller_draft": controller_draft_detail_json(
                        &record,
                        &system_label,
                        Some(task_id),
                    ),
                    "requires_fresh_review": true,
                    "grants_execution_authority": false,
                }))
            }
            "get_controller_draft" => {
                if !command.json.is_empty() {
                    return Err(CoreError::InvalidAction(
                        "Controller inspection does not accept extra input".into(),
                    ));
                }
                let record = self.store.load_controller(&command.id)?.ok_or_else(|| {
                    CoreError::InvalidAction("Controller draft was not found".into())
                })?;
                if !matches!(
                    record.status,
                    crate::agency::ControllerStatus::Draft
                        | crate::agency::ControllerStatus::Reviewed
                ) {
                    return Err(CoreError::PermissionRequired(
                        "This controller is disabled or invalidated and cannot be reviewed".into(),
                    ));
                }
                let system_label = self
                    .store
                    .observed_systems()?
                    .into_iter()
                    .find(|system| system.id == record.controller.system_id)
                    .map(|system| system.label)
                    .unwrap_or_else(|| "Current application".into());
                Ok(json!({
                    "controller_draft": controller_draft_detail_json(
                        &record,
                        &system_label,
                        None,
                    ),
                    "grants_execution_authority": false,
                    "execution_available": false,
                }))
            }
            "review_controller_draft" => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct ReviewRequest {
                    expected_revision: u64,
                }

                if command.json.len() > 4096 {
                    return Err(CoreError::InvalidAction(
                        "Controller review request exceeds its size bound".into(),
                    ));
                }
                let request: ReviewRequest = serde_json::from_str(&command.json)?;
                let current = self.store.load_controller(&command.id)?.ok_or_else(|| {
                    CoreError::InvalidAction("Controller draft was not found".into())
                })?;
                if current.revision != request.expected_revision
                    || !matches!(
                        current.status,
                        crate::agency::ControllerStatus::Draft
                            | crate::agency::ControllerStatus::Reviewed
                    )
                {
                    return Err(CoreError::VerificationFailed(
                        "Controller draft changed or is not eligible for review".into(),
                    ));
                }
                let native_session = self.adapters.session_id("native").await.ok_or_else(|| {
                    CoreError::ExecutorUnavailable(
                        "A connected native adapter is required to review this controller".into(),
                    )
                })?;
                let discovery = Box::pin(self.world_model_command(
                    sage_protocol::sage::ipc::v2::WorldModelCommand {
                        operation: "discover_current_application".into(),
                        ..Default::default()
                    },
                ))
                .await?;
                if self.adapters.session_id("native").await.as_deref()
                    != Some(native_session.as_str())
                {
                    return Err(CoreError::ExecutorUnavailable(
                        "The native adapter changed during controller review".into(),
                    ));
                }
                let system: crate::world_model::SystemDescriptor =
                    serde_json::from_value(discovery["system"].clone())?;
                let application_target: crate::application_target::ApplicationTarget =
                    serde_json::from_value(discovery["application_target"].clone())?;
                application_target.validate()?;
                if system.id != current.controller.system_id
                    || system.fingerprint != current.controller.system_fingerprint
                    || application_target.identifier != system.key
                    || application_target.code_digest != system.fingerprint
                {
                    return Err(CoreError::PermissionRequired(
                        "The foreground application does not match this controller's exact target"
                            .into(),
                    ));
                }
                let observation_id = discovery["observation_id"]
                    .as_str()
                    .ok_or_else(|| {
                        CoreError::Protocol(
                            "Fresh application discovery omitted its observation identity".into(),
                        )
                    })?
                    .parse::<Uuid>()
                    .map_err(|_| {
                        CoreError::Protocol(
                            "Fresh application discovery returned an invalid observation identity"
                                .into(),
                        )
                    })?;
                let reviewed = self.store.review_controller(
                    &command.id,
                    request.expected_revision,
                    observation_id,
                )?;
                Ok(json!({
                    "controller_draft": controller_draft_detail_json(
                        &reviewed,
                        &system.label,
                        None,
                    ),
                    "controller_reviewed": true,
                    "fresh_rebind_verified": true,
                    "grants_execution_authority": false,
                    "execution_available": false,
                }))
            }
            "forget_system" => {
                Ok(json!({ "forgotten": self.store.forget_world_system(parse_id()?)? }))
            }
            "approve_learning_session" => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct ApprovalRequest {
                    system_id: Uuid,
                    system_fingerprint: String,
                    permitted_probes: BTreeMap<String, crate::world_model::ProbeKind>,
                    expires_in_seconds: u32,
                }
                let request: ApprovalRequest = serde_json::from_str(&command.json)?;
                if request.expires_in_seconds == 0 || request.expires_in_seconds > 600 {
                    return Err(CoreError::PermissionRequired(
                        "Learning approvals expire within ten minutes".into(),
                    ));
                }
                let worker_session = self.adapters.session_id("native").await.ok_or_else(|| {
                    CoreError::PermissionRequired(
                        "A live authenticated native application adapter is required for learning"
                            .into(),
                    )
                })?;
                let session = self.store.approve_learning_session(
                    request.system_id,
                    &request.system_fingerprint,
                    &worker_session,
                    request.permitted_probes,
                    Utc::now() + ChronoDuration::seconds(request.expires_in_seconds.into()),
                )?;
                Ok(json!({ "session": session }))
            }
            "run_learning_probe" => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct ProbeRequest {
                    control_id: String,
                }

                let session_id = parse_id()?;
                let request: ProbeRequest = serde_json::from_str(&command.json)?;
                let session = self.store.learning_session(session_id)?.ok_or_else(|| {
                    CoreError::PermissionRequired("Learning approval was not found".into())
                })?;
                let now = Utc::now();
                if session.state != crate::world_model::LearningSessionState::Active
                    || session.expires_at <= now
                {
                    return Err(CoreError::PermissionRequired(
                        "Learning approval is expired, stopped, or awaiting restoration review"
                            .into(),
                    ));
                }
                let approved_kind = session
                    .permitted_probes
                    .get(&request.control_id)
                    .copied()
                    .ok_or_else(|| {
                        CoreError::PermissionRequired(
                            "This control was not included in the approved learning session".into(),
                        )
                    })?;
                let worker_session = self.adapters.session_id("native").await.ok_or_else(|| {
                    CoreError::ExecutorUnavailable(
                        "A connected native adapter is required for learning".into(),
                    )
                })?;
                if worker_session != session.worker_session {
                    self.store.stop_learning_session(
                        session_id,
                        crate::world_model::LearningSessionState::InterruptedNeedsReview,
                    )?;
                    return Err(CoreError::PermissionRequired(
                        "The native adapter session changed after learning approval".into(),
                    ));
                }

                // Re-scan the foreground target passively. This refreshes the
                // exact semantic control facts before the single-use lease is
                // consumed and rejects changed apps or controls.
                let scan = sage_protocol::sage::ipc::v2::WorldModelCommand {
                    operation: "discover_current_application".into(),
                    ..Default::default()
                };
                let discovery = Box::pin(self.world_model_command(scan)).await?;
                let system: crate::world_model::SystemDescriptor =
                    serde_json::from_value(discovery.get("system").cloned().ok_or_else(|| {
                        CoreError::Protocol("Fresh scan omitted its target system".into())
                    })?)?;
                let application_target: crate::application_target::ApplicationTarget =
                    serde_json::from_value(
                        discovery
                            .get("application_target")
                            .cloned()
                            .ok_or_else(|| {
                                CoreError::Protocol("Fresh scan omitted its signed target".into())
                            })?,
                    )?;
                application_target.validate()?;
                let process_id = discovery
                    .get("observed_process_id")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok())
                    .filter(|value| *value > 0)
                    .ok_or_else(|| {
                        CoreError::VerificationFailed(
                            "Fresh scan omitted its process identity".into(),
                        )
                    })?;
                if system.id != session.system_id
                    || system.fingerprint != session.system_fingerprint
                    || application_target.identifier != system.key
                    || application_target.code_digest != session.system_fingerprint
                {
                    self.store.stop_learning_session(
                        session_id,
                        crate::world_model::LearningSessionState::InterruptedNeedsReview,
                    )?;
                    return Err(CoreError::PermissionRequired(
                        "The foreground application no longer matches the exact approved identity"
                            .into(),
                    ));
                }
                let fresh_candidates = discovery
                    .get("safe_learning_candidates")
                    .and_then(serde_json::Value::as_object)
                    .and_then(|candidates| candidates.get(&request.control_id))
                    .cloned()
                    .map(serde_json::from_value::<crate::world_model::ProbeKind>)
                    .transpose()?
                    .ok_or_else(|| {
                        CoreError::PermissionRequired(
                            "The approved control is no longer a fresh, safe learning candidate"
                                .into(),
                        )
                    })?;
                if fresh_candidates != approved_kind {
                    self.store.stop_learning_session(
                        session_id,
                        crate::world_model::LearningSessionState::InterruptedNeedsReview,
                    )?;
                    return Err(CoreError::PermissionRequired(
                        "The control's type or reversible behavior changed after approval".into(),
                    ));
                }

                let lease = self.store.begin_probe(
                    session_id,
                    &worker_session,
                    &session.system_fingerprint,
                    &request.control_id,
                    process_id,
                    Utc::now(),
                )?;
                let mut settlement = ProbeSettlementGuard::new(self.store.clone(), session_id);
                let response = self.adapters.request_in_session(
                    "native",
                    &worker_session,
                    "probe_control",
                    json!({"application_target":application_target,"expected_process_id":process_id,"probe_lease":lease}),
                ).await?;
                if self.adapters.session_id("native").await.as_deref()
                    != Some(worker_session.as_str())
                {
                    return Err(CoreError::ExecutorUnavailable(
                        "The native adapter changed while the reversible probe was settling".into(),
                    ));
                }
                let response: AdapterProbeResponse = serde_json::from_value(response)?;
                if response.application_target != application_target
                    || response.observed_process_id != process_id
                    || response.observed_process_id != lease.expected_process_id
                    || response.control_id != lease.control_id
                    || !response.restoration_verified
                    || response.observations.len() != 3
                {
                    return Err(CoreError::VerificationFailed(
                        "Native adapter did not verify exact restoration of the approved control"
                            .into(),
                    ));
                }
                let (observations, evidence) =
                    probe_observations(&lease, approved_kind, response.observations)?;
                self.store
                    .record_probe_observations(lease.id, &observations, Utc::now())?;
                self.store.complete_probe(lease.id, &evidence, Utc::now())?;
                settlement.settled();
                Ok(
                    json!({"probe_id":lease.id,"session_id":session_id,"control_id":lease.control_id,"restoration_verified":true,"transition_recorded":true}),
                )
            }
            "stop_learning_session" => {
                self.store
                    .stop_learning_session(parse_id()?, LearningSessionState::Revoked)?;
                Ok(json!({ "stopped": true }))
            }
            _ => Err(CoreError::InvalidAction(
                "Unknown world-model operation".into(),
            )),
        }
    }

    async fn check_setup_adapter(
        &self,
        check_id: Uuid,
        browser: bool,
    ) -> CoreResult<serde_json::Value> {
        use sha2::{Digest, Sha256};
        let domain = if browser { "browser" } else { "native" };
        let session = self.adapters.session_id(domain).await.ok_or_else(|| {
            CoreError::ExecutorUnavailable(
                if browser {
                    "Pair a browser tab with Sage before checking its connection."
                } else {
                    "Reconnect Sage before checking app access."
                }
                .into(),
            )
        })?;
        let observed = tokio::time::timeout(
            Duration::from_secs(5),
            self.adapters.request_in_session(
                domain,
                &session,
                if browser {
                    "binding"
                } else {
                    "discover_interface"
                },
                json!({}),
            ),
        )
        .await
        .map_err(|_| {
            CoreError::Timeout("The component did not answer its setup check in time.".into())
        })??;
        if self.adapters.session_id(domain).await.as_deref() != Some(&session) {
            return Err(CoreError::ExecutorUnavailable(
                "The component reconnected during its check. Try again.".into(),
            ));
        }
        let (binding, count) = if browser {
            let target: crate::browser_target::BrowserTarget = serde_json::from_value(observed)?;
            target.validate()?;
            (serde_json::to_vec(&(session, target))?, None)
        } else {
            let response: ApplicationDiscoveryResponse = serde_json::from_value(observed)?;
            response.application_target.validate()?;
            if response.observed_process_id == 0
                || response.bundle_identifier != response.application_target.identifier
                || response.application_name.len() > 256
                || response.active_window.len() > 256
                || !response.accessibility_available
                || response.truncated
            {
                return Err(CoreError::ExecutorUnavailable("App access did not return a complete accessible window. Allow Accessibility and check a supported app window.".into()));
            }
            let controls = prepare_application_controls(response.controls)?;
            if controls.truncated || controls.semantic_controls.is_empty() {
                return Err(CoreError::ExecutorUnavailable("No supported accessible controls were found in that window. Check another app window.".into()));
            }
            (
                serde_json::to_vec(&(
                    session,
                    response.application_target,
                    response.observed_process_id,
                ))?,
                Some(controls.semantic_controls.len()),
            )
        };
        let now = Utc::now().timestamp_millis();
        Ok(
            json!({"setup_check":{"id":check_id,"kind":if browser {"browser"} else {"app_controls"},
            "checked_at_unix_ms":now,"expires_at_unix_ms":now+60_000,
            "binding_sha256":format!("{:x}",Sha256::digest(binding)),"control_count":count}}),
        )
    }

    pub(crate) fn native_adapter_disconnected(&self, worker_session: &str) -> CoreResult<()> {
        self.store.stop_learning_sessions_for_worker(worker_session)
    }

    pub async fn workflow_command(
        self: &Arc<Self>,
        command: sage_protocol::sage::ipc::v2::WorkflowCommand,
    ) -> CoreResult<serde_json::Value> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct LearningConfiguration {
            enabled: bool,
        }
        // Validate management input before it can affect an in-flight task.
        // Disabling learning withdraws active learned runs; enabling it does
        // not disturb them, and malformed commands have no side effects.
        let disable_learning = if command.operation == "configure_learning" {
            Some(!serde_json::from_str::<LearningConfiguration>(&command.json)?.enabled)
        } else {
            None
        };
        if command.operation == "forget_routine"
            && !(command.id.len() == 64
                && command
                    .id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
        {
            return Err(CoreError::InvalidAction("Invalid routine ID".into()));
        }
        let _learning_guard = if matches!(
            command.operation.as_str(),
            "configure_learning"
                | "review_routine"
                | "review_skill"
                | "parameterize_skill"
                | "delete_skill"
                | "forget_routine"
                | "synthesize_skill"
                | "save_workflow"
        ) {
            Some(self.submission_lock.lock().await)
        } else {
            None
        };
        if command.operation == "delete_skill" {
            let skill_id = Uuid::parse_str(&command.id).map_err(|_| CoreError::InvalidAction("Invalid skill ID".into()))?;
            let active = self.tasks.read().await.values().filter(|task| task.status.is_active() && task.reviewed_skill_bindings.contains_key(&skill_id)).map(|task| task.id).collect::<Vec<_>>();
            for task_id in active { self.stop_task(task_id).await?; }
        }
        if let Some(disable) = disable_learning {
            self.store
                .save_setting("routine_learning.enabled", &!disable)?;
        }
        if matches!(
            command.operation.as_str(),
            "configure_learning" | "forget_routine"
        ) {
            let active: Vec<_> = self
                .tasks
                .read()
                .await
                .values()
                .filter(|task| {
                    let learned_run = task.compiled_routine.as_ref().is_some_and(|id| {
                        disable_learning == Some(true)
                            || (command.operation == "forget_routine" && *id == command.id)
                    });
                    let synthesized_run = !task.synthesized_skill_sources.is_empty()
                        && (disable_learning == Some(true)
                            || (command.operation == "forget_routine"
                                && task.synthesized_skill_sources.contains(&command.id)));
                    task.status.is_active() && (learned_run || synthesized_run)
                })
                .map(|task| task.id)
                .collect();
            for id in active {
                self.stop_task(id).await?;
            }
        }
        let _schedule_guard = if matches!(
            command.operation.as_str(),
            "save_schedule" | "delete_schedule"
        ) {
            Some(self.scheduler_lane.lock().await)
        } else {
            None
        };
        if _schedule_guard.is_some() {
            // Management changes revoke the old firing before changing its
            // authorization. Serialize this with claiming/dispatching a firing.
            let schedule_id = if command.operation == "save_schedule" {
                serde_json::from_str::<crate::workflows::Schedule>(&command.json)?
                    .id
                    .to_string()
            } else {
                command.id.clone()
            };
            if let Some(task_id) = self
                .store
                .schedule(
                    Uuid::parse_str(&schedule_id)
                        .map_err(|_| CoreError::InvalidAction("Invalid schedule ID".into()))?,
                )?
                .and_then(|s| s.last_task_id)
                && let Ok(task) = self.get_task(task_id).await
                && !task.status.is_terminal()
            {
                self.control_task(task_id, TaskStatus::Cancelled).await?;
            }
        }
        let id = || {
            Uuid::parse_str(&command.id).map_err(|_| CoreError::InvalidAction("Invalid ID".into()))
        };
        let conversation = if command.conversation_id.is_empty() {
            None
        } else {
            Some(
                Uuid::parse_str(&command.conversation_id)
                    .map_err(|_| CoreError::InvalidAction("Invalid conversation".into()))?,
            )
        };
        match command.operation.as_str() {
            "list" => {}
            "configure_learning" => {}
            "review_routine" => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Review {
                    digest: String,
                }
                let review: Review = serde_json::from_str(&command.json)?;
                self.store.review_routine(&command.id, &review.digest)?;
            }
            "forget_routine" => self.store.forget_routine(&command.id)?,
            "synthesize_skill" => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Synthesis {
                    digest: String,
                }
                let synthesis: Synthesis = serde_json::from_str(&command.json)?;
                self.store.synthesize_routine_skill(
                    &command.id,
                    &synthesis.digest,
                    &command.name,
                )?;
            }
            "capture_skill" => {
                self.store
                    .capture_skill(&self.get_task(id()?).await?, &command.name)?;
            }
            "parameterize_skill" => {
                let request = serde_json::from_str::<crate::skills::ParameterizeRequest>(&command.json)?;
                self.store.parameterize_skill(id()?, request)?;
            }
            "run_skill" | "preview_skill" => {
                let skill = self
                    .store
                    .skill(id()?)?
                    .filter(|s| s.is_reviewed())
                    .ok_or_else(|| CoreError::InvalidAction("Skill unavailable".into()))?;
                #[derive(serde::Deserialize, Default)]
                #[serde(deny_unknown_fields)]
                struct Inputs {
                    #[serde(default)]
                    arguments: BTreeMap<String, serde_json::Value>,
                    #[serde(default)]
                    digest: Option<String>,
                    #[serde(default)]
                    request_id: Option<Uuid>,
                }
                let inputs: Inputs = if command.json.is_empty() {
                    Inputs::default()
                } else {
                    serde_json::from_str(&command.json)?
                };
                let digest = skill.digest()?;
                if inputs
                    .digest
                    .as_ref()
                    .is_some_and(|expected| *expected != digest)
                {
                    return Err(CoreError::ApprovalRejected(
                        "Skill changed since its input form was opened".into(),
                    ));
                }
                let call = crate::skills::SkillCall {
                    id: skill.id,
                    digest,
                    arguments: inputs.arguments,
                };
                let preview_task = Uuid::new_v4();
                let graph = self.store.instantiate_skill(&call, preview_task)?;
                if command.operation == "preview_skill" {
                    use sha2::{Digest, Sha256};
                    let mut snapshot = self.workflow_snapshot()?;
                    snapshot["skill_preview"] = json!({"id":skill.id,"digest":call.digest,
                        "request_id":inputs.request_id,
                        "arguments_digest":format!("{:x}",Sha256::digest(serde_json::to_vec(&call.arguments)?)),
                        "text":crate::skills::preview_graph(&graph, preview_task)?});
                    return Ok(snapshot);
                }
                let lineages = if skill.synthesized_from.is_empty() {
                    Vec::new()
                } else {
                    vec![(
                        skill.synthesis_family_id.clone().unwrap_or_default(),
                        skill.synthesis_digest.clone().unwrap_or_default(),
                        skill.synthesized_from.clone(),
                    )]
                };
                self.submit_run(RunSubmission {
                    request: format!("Run skill: {}", skill.name),
                    conversation_id: conversation,
                    task_id: None,
                    graph: Some(graph),
                    procedure: None,
                    resources: Vec::new(),
                    authority: RunAuthority::Interactive { command: None },
                    skill_lineages: lineages,
                    streamed_prefix: None,
                    model_check_revision: None,
                    folder_check: false,
                })
                .await?;
            }
            "review_skill" => {
                let mut skill = self
                    .store
                    .skill(id()?)?
                    .ok_or_else(|| CoreError::InvalidAction("Skill not found".into()))?;
                if !skill.synthesized_from.is_empty()
                    && !self.store.routine_family_matches(
                        skill.synthesis_family_id.as_deref().unwrap_or_default(),
                        skill.synthesis_digest.as_deref().unwrap_or_default(),
                        &skill.synthesized_from,
                    )?
                {
                    return Err(CoreError::ApprovalRejected(
                        "The source routine branches changed or were forgotten. Review a fresh shared-prefix draft."
                            .into(),
                    ));
                }
                let review: serde_json::Value = serde_json::from_str(&command.json)?;
                let digest = skill.digest()?;
                if review["digest"].as_str() != Some(&digest) {
                    return Err(CoreError::ApprovalRejected(
                        "Skill changed since its review preview".into(),
                    ));
                }
                skill
                    .graph
                    .validate(skill.source_task_id)
                    .map_err(CoreError::InvalidAction)?;
                crate::skills::validate_template(&skill)?;
                for node in &skill.graph.nodes {
                    let mut proposal = self.resolver.prepare_proposal(&node.proposal)?;
                    crate::verification::bind_required_outcome(&mut proposal)?;
                    self.enforce_interaction_mode(&proposal.action)?;
                    self.compiler
                        .validate_template(proposal, &self.current_availability().await)?;
                }
                skill.schema_version = 2;
                skill.reviewed_digest = Some(digest);
                skill.enabled = true;
                self.store.save_skill(&skill)?;
            }
            "save_workflow" => self.store.save_workflow(&serde_json::from_str::<
                crate::workflows::Workflow,
            >(&command.json)?)?,
            "run_workflow" => {
                let workflow_id = id()?;
                let graph = self.store.workflow_graph(workflow_id, Uuid::new_v4())?;
                let skill_lineages = self.store.workflow_skill_lineages(workflow_id)?;
                self.submit_run(RunSubmission {
                    request: graph.goal.clone(),
                    conversation_id: conversation,
                    task_id: None,
                    graph: Some(graph),
                    procedure: None,
                    resources: Vec::new(),
                    authority: RunAuthority::Interactive { command: None },
                    skill_lineages,
                    streamed_prefix: None,
                    model_check_revision: None,
                    folder_check: false,
                })
                .await?;
            }
            "save_schedule" => {
                let mut schedule: crate::workflows::Schedule = serde_json::from_str(&command.json)?;
                schedule.resources = command
                    .background_resources
                    .iter()
                    .map(|scope| {
                        let effects = scope
                            .effects
                            .iter()
                            .map(|effect| {
                                match sage_protocol::sage::ipc::v2::ResourceEffect::try_from(
                                    *effect,
                                ) {
                                    Ok(sage_protocol::sage::ipc::v2::ResourceEffect::Read) => {
                                        Ok(crate::contracts::Effect::Read)
                                    }
                                    Ok(sage_protocol::sage::ipc::v2::ResourceEffect::Create) => {
                                        Ok(crate::contracts::Effect::Create)
                                    }
                                    _ => Err(CoreError::PermissionRequired(
                                        "Unsupported background effect".into(),
                                    )),
                                }
                            })
                            .collect::<CoreResult<std::collections::BTreeSet<_>>>()?;
                        if effects.is_empty() {
                            return Err(CoreError::PermissionRequired(
                                "Empty background resource grant".into(),
                            ));
                        }
                        Ok(crate::contracts::ResourceScope {
                            root: self
                                .resolver
                                .validate_scope_root(std::path::Path::new(&scope.root))?,
                            effects,
                        })
                    })
                    .collect::<CoreResult<_>>()?;
                schedule.expires_at =
                    chrono::DateTime::from_timestamp_millis(command.background_expires_at_unix_ms);
                schedule.remaining_runs = command.maximum_runs;
                if let crate::workflows::Trigger::FolderChanged { path } = &mut schedule.trigger {
                    *path = self.resolver.validate_scope_root(path)?;
                }
                schedule.request = redact_for_persistence(&schedule.request);
                if let Some(workflow) = schedule.workflow_id {
                    self.store.workflow_graph(workflow, Uuid::new_v4())?;
                }
                self.validate_trigger(&schedule)?;
                self.store
                    .ensure_conversation(Some(schedule.conversation_id), &schedule.name)?;
                if let crate::workflows::Trigger::Once { at } = schedule.trigger {
                    schedule.next_run_at = at;
                }
                if let crate::workflows::Trigger::Weekly { weekdays, hour, minute } = &schedule.trigger {
                    schedule.next_run_at = crate::workflows::next_weekly_occurrence(
                        weekdays, *hour, *minute, schedule.next_run_at.max(Utc::now()) - chrono::Duration::milliseconds(1),
                    )?;
                }
                let baseline = if self.store.folder_snapshot_needs_baseline(&schedule)? {
                    let path = match &schedule.trigger {
                        crate::workflows::Trigger::FolderChanged { path } => path.clone(),
                        _ => unreachable!("only folder triggers need a baseline"),
                    };
                    Some(
                        tokio::task::spawn_blocking(move || {
                            crate::workflows::folder_tree_fingerprint(&path)
                        })
                        .await
                        .map_err(|_| {
                            CoreError::Storage("Folder baseline worker failed.".into())
                        })??,
                    )
                } else {
                    None
                };
                self.store
                    .save_schedule_with_baseline(&schedule, baseline.as_deref())?;
            }
            "delete_skill" => self.store.delete_definition("skill", id()?)?,
            "delete_workflow" => self.store.delete_definition("workflow", id()?)?,
            "delete_schedule" => self.store.delete_definition("schedule", id()?)?,
            _ => {
                return Err(CoreError::InvalidAction(
                    "Unknown workflow operation".into(),
                ));
            }
        }
        self.store.append_audit(
            None,
            None,
            "workflow_management",
            &json!({"operation":command.operation,"id":command.id}),
        )?;
        self.workflow_snapshot()
    }

    pub(crate) async fn current_availability(&self) -> ExecutorAvailability {
        let mut availability = self.availability.clone();
        availability.accessibility = self.adapters.available("native").await;
        // A connected IPC socket never proves Accessibility permission.
        // Clients without the readiness protocol cannot advertise AX tools.
        let permission = if self
            .adapters
            .supports_feature("native", "native_readiness_v1")
            .await
        {
            self.adapters
                .request("native", "readiness", json!({}))
                .await
                .is_ok_and(|value| value["accessibility_allowed"] == true)
        } else {
            false
        };
        availability.learned_application_control = self
            .adapters
            .supports_feature("native", "application_control_v1")
            .await
            && permission;
        availability.native_text_entry = self
            .adapters
            .supports_feature("native", "application_text_entry_v1")
            .await
            && permission;
        availability.native_editing = self
            .adapters
            .supports_feature("native", "application_editing_v1")
            .await
            && permission;
        availability.native_window_control = self
            .adapters
            .supports_feature("native", "application_window_control_v1")
            .await
            && permission;
        availability.native_activation = self
            .adapters
            .supports_feature("native", "application_activation_v1")
            .await
            && permission;
        availability.native_toggle = self
            .adapters
            .supports_feature("native", "application_toggle_v1")
            .await
            && permission;
        availability.browser_tab_opening = self.adapters.available("browser").await
            && self
                .adapters
                .supports_feature("browser", "browser_tab_opening_v2")
                .await;
        availability.native_inspection = permission
            && self
                .adapters
                .supports_feature("native", "application_inspection_v1")
                .await;
        availability.browser_dom = self.adapters.available("browser").await;
        availability
    }

    async fn available_tools(&self) -> Vec<ToolDescriptor> {
        let availability = self.current_availability().await;
        let close_available = availability.accessibility
            && self.adapters.supports_feature("native", "application_close_v1").await;
        let interaction_mode = self.interaction_mode();
        default_tools()
            .into_iter()
            .filter(|tool| interaction_mode.permits_tool(&tool.name))
            .filter(|tool| match tool.executor.as_str() {
                "browser" if tool.name == "open_browser_tab" => availability.browser_tab_opening,
                "browser" => availability.browser_dom,
                "native" if tool.name == "open_application" => availability.accessibility,
                "native" if tool.name == "close_application" => close_available,
                "native" if tool.name == "inspect_application" => availability.native_inspection,
                "native" if tool.name == "set_application_control" => {
                    availability.accessibility && availability.learned_application_control
                }
                "native" if tool.name == "type_text" => {
                    availability.accessibility && availability.native_text_entry
                }
                "native" if tool.name == "edit_application" => {
                    availability.accessibility && availability.native_editing
                }
                "native" if tool.name == "control_application_window" => {
                    availability.accessibility && availability.native_window_control
                }
                "native" if tool.name == "set_application_toggle" => {
                    availability.accessibility && availability.native_toggle
                }
                "native" if tool.name == "activate_application_control" => {
                    availability.accessibility && availability.native_activation
                }
                _ => true,
            })
            .collect()
    }

    fn interaction_mode(&self) -> crate::interaction_mode::InteractionMode {
        match self
            .store
            .load_setting::<String>(crate::interaction_mode::InteractionMode::SETTING_KEY)
        {
            Ok(Some(value)) => crate::interaction_mode::InteractionMode::parse(&value)
                .unwrap_or(crate::interaction_mode::InteractionMode::Guide),
            Ok(None) => crate::interaction_mode::InteractionMode::default(),
            Err(_) => crate::interaction_mode::InteractionMode::Guide,
        }
    }

    fn enforce_interaction_mode(&self, action: &Action) -> CoreResult<()> {
        let mode = self.interaction_mode();
        if mode.permits_action(action) {
            return Ok(());
        }
        Err(CoreError::PermissionRequired(
            "Guide mode is read-only. Switch to Assist to let Sage perform this operation; normal approvals still apply.".into(),
        ))
    }

    async fn resume_interrupted(self: &Arc<Self>, task_id: Uuid) -> CoreResult<()> {
        let stop_generation = self.global_stop_generation.load(std::sync::atomic::Ordering::Acquire);
        let _submission = self.submission_lock.lock().await;
        self.check_global_stop(stop_generation)?;
        if self.runtime.is_active(task_id) {
            return Err(CoreError::Busy(
                "The previous execution is still stopping; wait before resuming".into(),
            ));
        }
        if self.runtime.is_stopped(task_id) {
            return Err(CoreError::Cancelled);
        }
        if let Some((attempt, finish)) = self.runtime.pending_finish(task_id) {
            if self.get_task(task_id).await?.execution_attempt != attempt {
                return Err(CoreError::InvalidAction(
                    "The pending result belongs to an earlier execution attempt".into(),
                ));
            }
            if self.finalize_task(task_id, finish).await? != TaskStatus::Interrupted {
                return Ok(());
            }
        }
        if self.adapters.has_outstanding_effects(task_id) {
            return Err(CoreError::PermissionRequired("A worker has not finished responding to this task. Wait for its result before reconciling or continuing.".into()));
        }
        self.reconcile_task_worker_receipts(task_id).await?;
        let task = self.get_task(task_id).await?;
        if task.status != TaskStatus::Interrupted {
            return Err(CoreError::InvalidAction(
                "This task is no longer waiting for recovery".into(),
            ));
        }
        if task.continued_by.is_some() {
            return Err(CoreError::InvalidAction(
                "This task already continued. Use its latest continuation.".into(),
            ));
        }
        if self.store.control_scope_stopped(task.control_scope())? {
            return Err(CoreError::Cancelled);
        }
        if self.store.scope_has_undo(task.control_scope())? {
            return Err(CoreError::PermissionRequired(
                "This work has an Undo record. Check its result, then start a new request to continue from the current state.".into(),
            ));
        }
        self.check_global_stop(stop_generation)?;
        let lease = self.runtime.begin_scoped(task_id, task.control_scope())?;
        lease.mark_accepted();
        if task.budget_exhausted || task.actions.len() >= 32 {
            if task.actions.values().any(|action| {
                !matches!(
                    action.status,
                    ActionStatus::Succeeded | ActionStatus::Skipped
                )
            }) {
                return Err(CoreError::PermissionRequired(
                    "Reconcile unfinished effects before starting a continuation".into(),
                ));
            }
            let contract = task.contract.as_ref().ok_or_else(|| {
                CoreError::PermissionRequired("Pre-v2 work needs a new task scope".into())
            })?;
            let resources = contract.resources.clone();
            let skill_lineages = task.synthesized_skill_lineages.clone();
            drop(_submission);
            let result = self
                .submit_run(RunSubmission {
                    request: task.request.clone(),
                    conversation_id: task.conversation_id,
                    task_id: None,
                    graph: None,
                    procedure: None,
                    resources,
                    authority: RunAuthority::Continued {
                        previous: Box::new(task),
                        owner: lease.signal.clone(),
                    },
                    skill_lineages,
                    streamed_prefix: None,
                    model_check_revision: None,
                    folder_check: false,
                })
                .await;
            if lease.signal.is_stopped() {
                let _ = self.persist_stopped_run(task_id).await;
            }
            return result.map(|_| ());
        }
        if self.tasks.read().await.values().any(|other| {
            other.id != task_id
                && other.conversation_id == task.conversation_id
                && other.status.is_active()
        }) {
            return Err(CoreError::InvalidAction(
                "Finish other work in this conversation first.".into(),
            ));
        }
        self.capabilities.revoke_task(task_id).await;
        let core = Arc::clone(self);
        if task.contract.is_none() {
            return Err(CoreError::PermissionRequired(
                "Start a new task to authorize this pre-v2 work".into(),
            ));
        }
        self.update_task(task_id, |task| {
            if task.status != TaskStatus::Interrupted {
                return Err(CoreError::Cancelled);
            }
            task.execution_attempt = task
                .execution_attempt
                .checked_add(1)
                .filter(|attempt| *attempt <= i64::MAX as u64)
                .ok_or_else(|| CoreError::Storage("Execution attempt counter exhausted".into()))?;
            if let Some(contract) = &mut task.contract {
                if !task.background {
                    contract.expires_at = Utc::now() + ChronoDuration::hours(2);
                }
                contract.validate(task_id)?;
            }
            Ok(())
        })
        .await?;
        self.set_task_status(
            task_id,
            TaskStatus::Paused,
            "Re-observing completed actions before recovery",
        )
        .await?;
        // Recovery and execution share one cancellable ownership generation.
        tokio::spawn(core.run_owned(task_id, lease, true, None));
        Ok(())
    }

    async fn prepare_recovery(&self, task_id: Uuid) -> CoreResult<()> {
        let task = self.get_task(task_id).await?;
        let availability = self.current_availability().await;
        for state in task.actions.values() {
            // A running action may already have changed the outside world.
            // Only repeat it if its declared outcome can be independently observed.
            if matches!(
                state.status,
                ActionStatus::Succeeded
                    | ActionStatus::Running
                    | ActionStatus::Verifying
                    | ActionStatus::Uncertain
            ) {
                if let Action::ReadFile { path, .. } = &state.proposal.action {
                    let expected = task.tool_results.iter().rev().find(|result| result.action_id == state.proposal.id && result.verdict == crate::contracts::Verdict::Confirmed)
                        .and_then(|result| result.output["sha256"].as_str())
                        .ok_or_else(|| CoreError::VerificationFailed("The earlier read has no durable content identity; read the source again in a new task".into()))?;
                    let actual = crate::execution::files::PinnedPath::open(path)?
                        .digest(16 * 1024 * 1024)?;
                    if actual != expected {
                        return Err(CoreError::VerificationFailed("A previously read file changed; a fresh task must read it before continuing".into()));
                    }
                }
                if !matches!(
                    state.proposal.expected_outcome,
                    crate::domain::ExpectedOutcome::Condition { .. }
                        | crate::domain::ExpectedOutcome::FileContains { .. }
                        | crate::domain::ExpectedOutcome::DirectoryPage { .. }
                        | crate::domain::ExpectedOutcome::FilesSearched { .. }
                ) && !matches!(
                    (&state.proposal.action, &state.proposal.expected_outcome),
                    (Action::SearchMemories { .. }, crate::domain::ExpectedOutcome::MemorySearch { .. })
                ) {
                    return Err(CoreError::VerificationFailed("An executed action has no independently observable recovery outcome; review it before starting a new task.".into()));
                }
                let confirmed_output = task
                    .tool_results
                    .iter()
                    .rev()
                    .find(|result| {
                        result.action_id == state.proposal.id
                            && result.verdict == crate::contracts::Verdict::Confirmed
                            && result.tool == state.proposal.action.kind()
                    })
                    .map(|result| result.output.clone());
                if matches!(state.proposal.action, Action::SearchMemories { .. }) && confirmed_output.is_none() {
                    return Err(CoreError::VerificationFailed("The earlier memory search has no durable verified page; start a fresh task to inspect it again".into()));
                }
                let transient_data = if let Action::SearchFiles {
                    root,
                    query,
                    max_results,
                } = &state.proposal.action
                {
                    if let Some(output) = confirmed_output {
                        output
                    } else {
                        let report = crate::execution::search::inspect(
                            None,
                            root.clone(),
                            query.clone(),
                            *max_results,
                        )
                        .await?;
                        serde_json::to_value(report)?
                    }
                } else {
                    confirmed_output.unwrap_or_else(|| json!({"recovered":true}))
                };
                let receipt = ExecutionReceipt {
                    executor: "recovery".into(),
                    summary: "Verified the current state during recovery.".into(),
                    transient_data,
                    rollback: None,
                };
                let observation = self.observer.observe(&state.proposal, &receipt).await?;
                self.verifier
                    .verify(&state.proposal.expected_outcome, &observation)?;
                self.commit_observation(
                    task_id,
                    &state.proposal,
                    &receipt,
                    &observation,
                    crate::transitions::VerificationMode::Recovery,
                )
                .await?;
            } else if state.status != ActionStatus::Skipped {
                let proposal = self.resolver.prepare_proposal(&state.proposal)?;
                if let PolicyDecision::Deny { reason, .. } = self.policy.evaluate(
                    &proposal,
                    &PolicyContext {
                        task_request: task.request.clone(),
                        has_fresh_native_authentication: false,
                        is_recovery_attempt: true,
                    },
                )? {
                    return Err(CoreError::PolicyDenied(reason));
                }
                self.enforce_interaction_mode(&proposal.action)?;
                self.compiler.validate_template(proposal, &availability)?;
            }
        }
        self.store.append_audit(Some(task_id),None,"recovery_revalidated",&json!({"completed":task.completed_count(),"remaining":task.actions.len()-task.completed_count()}))?;
        self.update_task(task_id, |task| {
            if task.status == TaskStatus::Cancelled {
                return Err(CoreError::Cancelled);
            }
            for state in task.actions.values_mut() {
                if !matches!(
                    state.status,
                    ActionStatus::Succeeded | ActionStatus::Skipped
                ) {
                    state.status = ActionStatus::Pending;
                    state.error = None;
                }
            }
            task.status = TaskStatus::Running;
            task.recovery_attempt = true;
            task.final_outcome = None;
            task.touch();
            Ok(())
        })
        .await
    }

    fn validate_trigger(&self, schedule: &crate::workflows::Schedule) -> CoreResult<()> {
        use crate::domain::{ActionProposal, Condition, ExpectedOutcome};
        let condition = match &schedule.trigger {
            crate::workflows::Trigger::FolderChanged { path } => {
                Some(Condition::FileExists { path: path.clone() })
            }
            crate::workflows::Trigger::Condition { condition } => Some(condition.clone()),
            _ => None,
        };
        if let Some(condition) = condition {
            let path = match &condition {
                Condition::FileExists { path }
                | Condition::FileAbsent { path }
                | Condition::FolderExists { path } => path,
                _ => {
                    return Err(CoreError::PermissionRequired(
                        "Background application observation is not qualified".into(),
                    ));
                }
            };
            if !schedule.resources.iter().any(|scope| {
                path.starts_with(&scope.root)
                    && scope.effects.contains(&crate::contracts::Effect::Read)
            }) {
                return Err(CoreError::PermissionRequired(
                    "The trigger needs a matching background folder read grant".into(),
                ));
            }
            let proposal = ActionProposal {
                id: Uuid::new_v4(),
                task_id: Uuid::new_v4(),
                action: Action::WaitForCondition {
                    condition: condition.clone(),
                    timeout_ms: 1000,
                },
                expected_outcome: ExpectedOutcome::Condition {
                    condition: condition.clone(),
                },
                target_resource: "condition".into(),
                provenance: crate::domain::Provenance::user(),
                metadata: Default::default(),
            };
            let resolved = self.resolver.prepare_proposal(&proposal)?;
            if let Action::WaitForCondition { condition, .. } = resolved.action {
                let resolved_path = match condition {
                    Condition::FileExists { path }
                    | Condition::FileAbsent { path }
                    | Condition::FolderExists { path } => path,
                    _ => {
                        return Err(CoreError::PermissionRequired(
                            "Unsupported background trigger".into(),
                        ));
                    }
                };
                if resolved_path != *path {
                    return Err(CoreError::PermissionRequired(
                        "Background target identity changed; re-authorize the canonical folder"
                            .into(),
                    ));
                }
                crate::execution::files::PinnedPath::open(path)?;
            }
        }
        Ok(())
    }

    pub fn start_scheduler(self: &Arc<Self>) {
        let core = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(15));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let (sender, mut changes) = tokio::sync::mpsc::channel(128);
            let mut monitor = crate::workflows::FolderMonitor::new(sender);
            let mut changed_paths = std::collections::HashSet::new();
            loop {
                tokio::select! {
                    _=interval.tick()=>{},
                    Some(())=changes.recv()=>{},
                }
                let Some(core) = core.upgrade() else {
                    break;
                };
                if let Ok(schedules) = core.store.folder_schedules() {
                    let mut valid = Vec::new();
                    for schedule in schedules {
                        if let Err(error) = core.validate_trigger(&schedule) {
                            let _ = core
                                .store
                                .disable_schedule_if_current(&schedule, &error.to_string());
                        } else {
                            valid.push(schedule);
                        }
                    }
                    let newly_watched = monitor.sync(&valid);
                    let mut startup_fingerprints =
                        std::collections::BTreeMap::<std::path::PathBuf, String>::new();
                    for schedule in &valid {
                        let crate::workflows::Trigger::FolderChanged { path } = &schedule.trigger
                        else {
                            continue;
                        };
                        if !newly_watched.contains(path) {
                            continue;
                        }
                        let fingerprint = if let Some(existing) = startup_fingerprints.get(path) {
                            existing.clone()
                        } else {
                            match crate::workflows::folder_tree_fingerprint_async(path.clone())
                                .await
                            {
                                Ok(fingerprint) => {
                                    startup_fingerprints.insert(path.clone(), fingerprint.clone());
                                    fingerprint
                                }
                                Err(error) => {
                                    let _ = core
                                        .store
                                        .disable_schedule_if_current(schedule, &error.to_string());
                                    continue;
                                }
                            }
                        };
                        match core.store.folder_snapshot_changed_or_seed(
                            schedule.id,
                            path,
                            &fingerprint,
                        ) {
                            Ok(true) => {
                                changed_paths.insert(path.clone());
                            }
                            Ok(false) => {}
                            Err(error) => {
                                tracing::warn!(schedule_id=%schedule.id,error=%error,"folder snapshot reconciliation failed")
                            }
                        }
                    }
                    if let Ok((changed, errors)) = monitor.drain() {
                        changed_paths.extend(changed);
                        for schedule in &valid {
                            if let crate::workflows::Trigger::FolderChanged { path } =
                                &schedule.trigger
                                && let Some(error) = errors.get(path)
                            {
                                let _ = core.store.disable_schedule_if_current(schedule, error);
                            }
                        }
                    }
                }
                if let Err(error) = core.scheduler_tick(&mut changed_paths).await {
                    tracing::warn!(error=%error,"scheduler tick failed");
                }
            }
        });
    }

    async fn scheduler_tick(
        self: &Arc<Self>,
        changed_paths: &mut std::collections::HashSet<std::path::PathBuf>,
    ) -> CoreResult<()> {
        let _schedule_guard = self.scheduler_lane.lock().await;
        use crate::workflows::Trigger;
        // Persist a coalesced trigger before checking cooldown or overlap. A
        // busy run must not silently discard a folder event.
        let mut fingerprints = std::collections::BTreeMap::<std::path::PathBuf, String>::new();
        for schedule in self.store.folder_schedules()? {
            if let Trigger::FolderChanged { path } = &schedule.trigger
                && changed_paths
                    .iter()
                    .any(|changed| changed.starts_with(path))
            {
                match self.validate_trigger(&schedule) {
                    Ok(()) => {
                        let fingerprint = if let Some(existing) = fingerprints.get(path) {
                            existing.clone()
                        } else {
                            let current =
                                crate::workflows::folder_tree_fingerprint_async(path.clone())
                                    .await?;
                            fingerprints.insert(path.clone(), current.clone());
                            current
                        };
                        self.store
                            .record_folder_trigger(schedule.id, path, &fingerprint)?;
                    }
                    Err(error) => {
                        self.store
                            .disable_schedule_if_current(&schedule, &error.to_string())?;
                    }
                }
            }
        }
        // Clear only after every matching trigger was saved (or revoked).
        // If storage failed, retry the same dirty roots on the next tick.
        changed_paths.clear();
        let due_at = Utc::now();
        let mut cursor = None;
        loop {
            let page = self.store.due_schedules(due_at, cursor)?;
            if page.is_empty() {
                break;
            }
            cursor = page
                .last()
                .map(|schedule| (schedule.next_run_at, schedule.id));
            for mut schedule in page {
                if let Err(error) = self.validate_trigger(&schedule) {
                    self.store
                        .disable_schedule_if_current(&schedule, &error.to_string())?;
                    continue;
                }
                if schedule
                    .expires_at
                    .is_none_or(|expiry| expiry <= Utc::now())
                    || schedule.remaining_runs == 0
                {
                    schedule.enabled = false;
                    schedule.last_error =
                        Some("Background authorization expired or reached its run budget".into());
                    self.store.save_schedule(&schedule)?;
                    continue;
                }
                if self.tasks.read().await.values().any(|t| {
                    t.conversation_id == Some(schedule.conversation_id) && !t.status.is_terminal()
                }) {
                    continue;
                }
                let ready = match &schedule.trigger {
                    Trigger::Once { at } => *at <= Utc::now(),
                    Trigger::Interval { .. } => true,
                    Trigger::Weekly { .. } => true,
                    Trigger::FolderChanged { .. } => schedule.trigger_pending,
                    Trigger::Condition { condition } => {
                        let matches = match condition {
                            crate::domain::Condition::FileExists { path } => {
                                crate::execution::files::PinnedPath::open(path)?.exists()
                            }
                            crate::domain::Condition::FileAbsent { path } => {
                                !crate::execution::files::PinnedPath::open(path)?.exists()
                            }
                            crate::domain::Condition::FolderExists { path } => {
                                crate::execution::files::PinnedPath::open(path)?.is_directory()
                            }
                            _ => self
                                .adapters
                                .observe_condition(condition, None)
                                .await
                                .is_ok_and(|e| {
                                    self.verifier
                                    .verify(
                                        &crate::domain::ExpectedOutcome::Condition {
                                            condition: condition.clone(),
                                        },
                                        &crate::observation::Observation {
                                            observed_at: Utc::now(),
                                            provenance: crate::domain::Provenance::external(
                                                crate::domain::ProvenanceSource::OperatingSystem,
                                                "trigger",
                                            ),
                                            summary: String::new(),
                                            evidence: vec![e],
                                        },
                                    )
                                    .is_ok()
                                }),
                        };
                        let edge = matches && !schedule.last_condition;
                        schedule.last_condition = matches;
                        self.store.save_schedule(&schedule)?;
                        edge
                    }
                };
                if !ready {
                    continue;
                }
                let Some(run) = self.store.claim_schedule(&mut schedule)? else {
                    continue;
                };
                let result = async {
                    let graph = schedule
                        .workflow_id
                        .map(|id| self.store.workflow_graph(id, Uuid::new_v4()))
                        .transpose()?;
                    let skill_lineages = schedule
                        .workflow_id
                        .map(|id| self.store.workflow_skill_lineages(id))
                        .transpose()?
                        .unwrap_or_default();
                    self.submit_run(RunSubmission {
                        request: schedule.request.clone(),
                        conversation_id: Some(schedule.conversation_id),
                        task_id: None,
                        graph,
                        procedure: None,
                        resources: schedule.resources.clone(),
                        authority: RunAuthority::Scheduled {
                            expires_at: schedule.expires_at.ok_or_else(|| {
                                CoreError::PermissionRequired(
                                    "A background run requires an authorization expiry".into(),
                                )
                            })?,
                        },
                        skill_lineages,
                        streamed_prefix: None,
                        model_check_revision: None,
                        folder_check: false,
                    })
                    .await
                }
                .await;
                match result {
                    Ok(task) => {
                        schedule.last_task_id = Some(task);
                        schedule.last_error = None;
                        self.store.finish_schedule_claim(run, Some(task))?;
                    }
                    Err(error) => {
                        schedule.last_error = Some(redact_for_persistence(&error.to_string()));
                        schedule.enabled = false;
                        self.store.finish_schedule_claim(run, None)?;
                    }
                }
                self.store.save_schedule(&schedule)?;
            }
        }
        Ok(())
    }

    fn publish(&self, event: CoreEvent) -> CoreResult<()> {
        self.store.save_event(&event)?;
        self.events.publish(event);
        Ok(())
    }
}

fn controller_draft_summaries(
    store: &LocalStore,
    system_id: Uuid,
    system_label: &str,
) -> CoreResult<Vec<serde_json::Value>> {
    Ok(store
        .controllers_for_system(system_id)?
        .into_iter()
        .filter(|record| {
            matches!(
                record.status,
                crate::agency::ControllerStatus::Draft | crate::agency::ControllerStatus::Reviewed
            )
        })
        .take(8)
        .map(|record| controller_draft_summary_json(&record, system_label, None))
        .collect())
}

fn controller_draft_summary_json(
    record: &crate::agency::StoredController,
    system_label: &str,
    task_id: Option<Uuid>,
) -> serde_json::Value {
    json!({
        "id": record.id,
        "system_id": record.controller.system_id,
        "system_label": system_label,
        "revision": record.revision,
        "status": record.status,
        "step_count": record.controller.steps.len(),
        "task_id": task_id,
    })
}

fn controller_draft_detail_json(
    record: &crate::agency::StoredController,
    system_label: &str,
    task_id: Option<Uuid>,
) -> serde_json::Value {
    let mut value = controller_draft_summary_json(record, system_label, task_id);
    let steps = record
        .controller
        .steps
        .iter()
        .map(|step| {
            json!({
                "id": step.id,
                "control_name": step.anchor.accessible_name,
                "role": step.anchor.role,
                "expected_effect": step.expected_effect,
                "verification": step.verification,
                "restoration": step.restoration,
            })
        })
        .collect::<Vec<_>>();
    if let Some(object) = value.as_object_mut() {
        object.insert("steps".into(), json!(steps));
    }
    value
}

fn default_tools() -> Vec<ToolDescriptor> {
    crate::features::descriptors()
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod setup_tests;

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn native_tool_discovery_tracks_permission_and_browser_companion_independently() {
        use sage_protocol::sage::ipc::v2 as wire;
        let root = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(root.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let (legacy_requests, mut legacy_rx) = tokio::sync::mpsc::channel(2);
        core.adapters
            .register(
                "native",
                "legacy",
                wire::ClientKind::Macos as i32,
                crate::execution::bridge::AdapterEndpoint {
                    requests: legacy_requests,
                    cancellations: None,
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &[
                    "application_inspection_v1".into(),
                    "browser_tab_opening_v2".into(),
                ],
            )
            .await
            .unwrap();
        let legacy_tools = core.available_tools().await;
        assert!(
            legacy_tools
                .iter()
                .any(|tool| tool.name == "open_application")
        );
        assert!(
            !legacy_tools
                .iter()
                .any(|tool| tool.name == "open_browser_tab"),
            "a native feature claim cannot replace a connected browser companion"
        );
        assert!(
            !legacy_tools
                .iter()
                .any(|tool| tool.name == "inspect_application")
        );
        assert!(legacy_rx.try_recv().is_err());
        core.adapters.disconnect("legacy").await;
        let session = Uuid::new_v4().to_string();
        let (requests, mut rx) = tokio::sync::mpsc::channel::<wire::AdapterRequest>(8);
        core.adapters
            .register(
                "native",
                &session,
                wire::ClientKind::Macos as i32,
                crate::execution::bridge::AdapterEndpoint {
                    requests,
                    cancellations: None,
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &[
                    "native_readiness_v1".into(),
                    "application_inspection_v1".into(),
                    "browser_tab_opening_v2".into(),
                ],
            )
            .await
            .unwrap();
        let browser_session = Uuid::new_v4().to_string();
        let (browser_requests, _browser_rx) = tokio::sync::mpsc::channel(8);
        core.adapters
            .register(
                "browser",
                &browser_session,
                wire::ClientKind::Browser as i32,
                crate::execution::bridge::AdapterEndpoint {
                    requests: browser_requests,
                    cancellations: None,
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &["browser_tab_opening_v2".into()],
            )
            .await
            .unwrap();
        let peer = core.clone();
        let worker = tokio::spawn(async move {
            for allowed in [true, false] {
                let request = rx.recv().await.unwrap();
                assert_eq!(request.operation, "readiness");
                peer.adapters
                    .complete(
                        &session,
                        wire::AdapterResult {
                            request_id: request.request_id,
                            success: true,
                            json: json!({"accessibility_allowed":allowed}).to_string(),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
        });
        for allowed in [true, false] {
            let tools = core.available_tools().await;
            assert!(tools.iter().any(|tool| tool.name == "open_application"));
            assert_eq!(
                tools.iter().any(|tool| tool.name == "inspect_application"),
                allowed
            );
            assert!(
                tools.iter().any(|tool| tool.name == "open_browser_tab"),
                "new-tab opening is supplied by the connected companion and does not require Accessibility"
            );
        }
        worker.await.unwrap();
    }
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;

    use async_trait::async_trait;
    use tempfile::tempdir;
    use tokio::io::AsyncWriteExt as _;

    use crate::domain::{
        Action, ActionGraph, ActionNode, ActionProposal, Condition, ExpectedOutcome, Provenance,
    };
    use crate::events::CoreEventKind;
    use crate::model::{
        PlanningContext, ProviderDescriptor, ReplanContext, UnconfiguredModelProvider,
    };
    use crate::secrets::testing::MemorySecretStore;

    use super::*;

    struct SkillRuntimeFixture {
        source: PathBuf,
        destination: std::sync::Mutex<PathBuf>,
        mode: std::sync::atomic::AtomicU8,
    }

    #[async_trait]
    impl ModelProvider for SkillRuntimeFixture {
        fn descriptor(&self) -> ProviderDescriptor {
            ProviderDescriptor {
                id: "skill-runtime-fixture".into(),
                display_name: "Skill fixture".into(),
                local: true,
                roles: vec![crate::model::ModelRole::Reasoning],
            }
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            Err(CoreError::Model(
                "Fixture does not repair a denied request".into(),
            ))
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            if !context.results.is_empty() {
                return Ok(ModelTurn::Answer("Verified artifact is ready".into()));
            }
            let mode = self.mode.load(std::sync::atomic::Ordering::SeqCst);
            if mode == 0 {
                return Ok(proposal_turn(
                    context.planning.task_id,
                    Action::WriteFile {
                        path: self.source.clone(),
                        content: "Recorded contents".into(),
                        overwrite: false,
                    },
                ));
            }
            let reference = |name: &str| -> serde_json::Value {
                serde_json::from_str(
                    &context
                        .planning
                        .untrusted_context
                        .iter()
                        .find(|item| item.source == name)
                        .expect("required skill context")
                        .content,
                )
                .unwrap()
            };
            let (kind, payload) = if mode == 1 {
                let sources = reference("verified_skill_sources");
                let source = &sources[0];
                (
                    "draft_skill",
                    json!({
                        "source_task_id":source["task_id"],"name":"Reusable fixture artifact","description":"Creates an artifact at the requested destination", "parent":null,
                        "parameters":[{"name":"destination","description":"Output path","kind":"text","default":null},{"name":"contents","description":"Output text","kind":"text","default":null}],
                        "bindings":[{"action_id":source["actions"][0]["action_id"],"pointer":"/path","parameter":"destination"},{"action_id":source["actions"][0]["action_id"],"pointer":"/content","parameter":"contents"}]
                    }),
                )
            } else {
                let catalog = reference("reviewed_skills");
                let skill = &catalog[0];
                (
                    if mode == 2 {
                        "preview_skills"
                    } else {
                        "run_skill"
                    },
                    json!({"id":skill["id"],"digest":skill["digest"],"arguments":{"destination":self.destination.lock().unwrap().clone(),"contents":"A different literal value 🧪"}}),
                )
            };
            crate::model::parse_turn(&json!({"goal":"Reuse a verified workflow","answer":"","actions":[{"kind":kind,"payload":payload,"depends_on":[]}]}).to_string(),context.planning.task_id)
        }
    }

    #[tokio::test]
    async fn model_driven_skills_capture_review_preview_and_execute_through_the_real_file_broker() {
        let data = tempdir().unwrap();
        let files = tempdir().unwrap();
        let root = files.path().canonicalize().unwrap();
        let source_path = root.join("recorded.txt");
        let destination = root.join("new-artifact.txt");
        let model = Arc::new(SkillRuntimeFixture {
            source: source_path.clone(),
            destination: std::sync::Mutex::new(destination.clone()),
            mode: std::sync::atomic::AtomicU8::new(0),
        });
        let core = SageCore::new(CoreConfig::for_test(data.path()), model.clone()).unwrap();
        let scopes = || {
            vec![crate::contracts::ResourceScope {
                root: root.clone(),
                effects: BTreeSet::from([
                    crate::contracts::Effect::Read,
                    crate::contracts::Effect::Create,
                ]),
            }]
        };
        let source = core
            .submit_scoped(
                "Prepare the fixture artifact".into(),
                None,
                false,
                None,
                scopes(),
            )
            .await
            .unwrap();
        let source = completed(&core, source).await;
        assert_eq!(
            source.status,
            TaskStatus::Succeeded,
            "{:?}",
            source.final_outcome
        );
        assert_eq!(
            std::fs::read_to_string(&source_path).unwrap(),
            "Recorded contents"
        );
        let conversation = source.conversation_id;

        model.mode.store(1, std::sync::atomic::Ordering::SeqCst);
        let draft_task = core
            .submit_scoped(
                "Save the verified process with reusable inputs".into(),
                conversation,
                false,
                None,
                scopes(),
            )
            .await
            .unwrap();
        let drafted = completed(&core, draft_task).await;
        assert_eq!(
            drafted.status,
            TaskStatus::Answered,
            "{:?}",
            drafted.final_outcome
        );
        let skill = core.store.skills().unwrap().pop().unwrap();
        assert!(!skill.enabled && !skill.is_reviewed());
        assert_eq!(skill.template.as_ref().unwrap().parameters.len(), 2);
        core.workflow_command(sage_protocol::sage::ipc::v2::WorkflowCommand {
            operation: "review_skill".into(),
            id: skill.id.to_string(),
            json: json!({"digest":skill.digest().unwrap()}).to_string(),
            ..Default::default()
        })
        .await
        .unwrap();

        model.mode.store(2, std::sync::atomic::Ordering::SeqCst);
        let preview_task = core
            .submit_scoped(
                "Preview the reusable artifact".into(),
                conversation,
                false,
                None,
                scopes(),
            )
            .await
            .unwrap();
        let preview = completed(&core, preview_task).await;
        assert_eq!(
            preview.status,
            TaskStatus::Answered,
            "{:?}",
            preview.final_outcome
        );
        assert!(preview.actions.is_empty());
        assert!(
            preview
                .final_outcome
                .unwrap()
                .contains("no actions have run")
        );
        assert!(!destination.exists());

        model.mode.store(3, std::sync::atomic::Ordering::SeqCst);
        let run = core
            .submit_scoped(
                "Use the reusable artifact".into(),
                conversation,
                false,
                None,
                scopes(),
            )
            .await
            .unwrap();
        let run = completed(&core, run).await;
        assert_eq!(run.status, TaskStatus::Succeeded, "{:?}", run.final_outcome);
        assert_eq!(
            run.reviewed_skill_bindings.get(&skill.id),
            Some(&skill.digest().unwrap())
        );
        assert_eq!(run.completed_count(), 1);
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "A different literal value 🧪"
        );
        assert_eq!(
            std::fs::read_to_string(&source_path).unwrap(),
            "Recorded contents"
        );

        // Reuse of the same reviewed skill in a fresh unscoped request must
        // request current authority rather than inherit the source task grant.
        let denied_path = root.join("denied-artifact.txt");
        *model.destination.lock().unwrap() = denied_path.clone();
        let denied = core
            .submit_task("Use the reusable artifact with a new destination")
            .await
            .unwrap();
        let approval = timeout(Duration::from_secs(10), async {
            loop {
                if let Some(approval) = core
                    .snapshot(true)
                    .await
                    .pending_approvals
                    .into_iter()
                    .find(|approval| approval.task_id == denied)
                {
                    break approval;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!denied_path.exists());
        core.resolve_approval(
            approval.approval_id,
            denied,
            approval.action_id,
            &approval.digest,
            ApprovalResolution::Denied,
        )
        .await
        .unwrap();
        assert_ne!(completed(&core, denied).await.status, TaskStatus::Succeeded);
        assert!(!denied_path.exists());
    }

    #[tokio::test]
    async fn echoed_action_request_is_finalized_as_a_clear_failure() {
        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let mut task = Task::new("open Chrome and search YouTube");
        let task_id = task.id;
        core.store.save_task(&mut task).unwrap();
        core.tasks.write().await.insert(task_id, task);

        core.finish_answer(task_id, "Open Chrome and search YouTube!".into())
            .await
            .unwrap();
        let task = core.get_task(task_id).await.unwrap();
        assert_eq!(
            task.status,
            crate::domain::TaskStatus::Failed,
            "an echoed command must close as a failure when it has no action plan"
        );
        assert!(
            task.final_outcome
                .as_deref()
                .unwrap()
                .contains("No operation was completed")
        );
        assert!(!task.final_outcome.as_deref().unwrap().contains("Chrome"));
    }

    #[tokio::test]
    async fn effectful_request_cannot_be_reported_as_done_without_an_action_plan() {
        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let mut task = Task::new("Open Chrome and search YouTube");
        let task_id = task.id;
        core.store.save_task(&mut task).unwrap();
        core.tasks.write().await.insert(task_id, task);

        core.finish_answer(task_id, "I opened Chrome and searched YouTube.".into())
            .await
            .unwrap();

        let task = core.get_task(task_id).await.unwrap();
        assert_eq!(task.status, crate::domain::TaskStatus::Failed);
        let outcome = task.final_outcome.as_deref().unwrap();
        assert!(outcome.contains("no executable action plan"));
        assert!(!outcome.contains("I opened Chrome"));
    }

    #[tokio::test]
    async fn unsupported_effectful_request_keeps_a_safe_deferral_as_a_failure() {
        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let mut task = Task::new("Remind me tomorrow at 5 PM to submit my assignment");
        let task_id = task.id;
        core.store.save_task(&mut task).unwrap();
        core.tasks.write().await.insert(task_id, task);

        core.finish_answer(
            task_id,
            "Unable to complete: no reminder tool is available. No action was taken.".into(),
        )
        .await
        .unwrap();

        let task = core.get_task(task_id).await.unwrap();
        assert_eq!(task.status, crate::domain::TaskStatus::Failed);
        assert_eq!(
            task.final_outcome.as_deref(),
            Some("Unable to complete: no reminder tool is available. No action was taken.")
        );
        assert!(task.actions.is_empty());
    }

    #[tokio::test]
    async fn cognitive_requests_can_still_be_answered_without_execution() {
        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let mut task = Task::new("Compare batteries and fuel cells");
        let task_id = task.id;
        core.store.save_task(&mut task).unwrap();
        core.tasks.write().await.insert(task_id, task);

        core.finish_answer(
            task_id,
            "Batteries store energy directly; fuel cells generate it from fuel.".into(),
        )
        .await
        .unwrap();

        let task = core.get_task(task_id).await.unwrap();
        assert_eq!(task.status, crate::domain::TaskStatus::Answered);
        assert!(
            task.final_outcome
                .as_deref()
                .unwrap()
                .contains("Batteries store energy")
        );
    }

    #[tokio::test]
    async fn deterministic_clock_and_arithmetic_answers_bypass_an_unconfigured_model() {
        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        for (request, expected) in [
            ("What's today's date?", "Today is "),
            ("What time is it right now?", "UTC offset "),
            ("What's 27 times 14?", "The result is 378."),
            ("Show the current date", "Today is "),
        ] {
            let task_id = core
                .submit_scoped(request.into(), None, false, None, Vec::new())
                .await
                .unwrap();
            let task = completed(&core, task_id).await;
            assert_eq!(task.status, TaskStatus::Answered, "{request}");
            assert!(
                task.final_outcome
                    .as_deref()
                    .unwrap_or_default()
                    .contains(expected),
                "{request}: {:?}",
                task.final_outcome
            );
        }
    }

    #[tokio::test]
    async fn application_context_answers_require_fresh_negotiated_observations_without_model_or_effects() {
        use sage_protocol::sage::ipc::v2 as wire;
        use std::sync::atomic::{AtomicUsize, Ordering};
        for scenario in ["valid", "stale", "changed", "extra_content", "not_negotiated", "timeout"] {
            let data = tempdir().unwrap();
            let core = SageCore::new(CoreConfig::for_test(data.path()), Arc::new(UnconfiguredModelProvider)).unwrap();
            let session = Uuid::new_v4().to_string();
            let (requests, mut receiver) = tokio::sync::mpsc::channel::<wire::AdapterRequest>(4);
            let features = if scenario == "not_negotiated" { vec![] } else { vec![crate::application_context::FEATURE.into()] };
            core.adapters.register("native", &session, wire::ClientKind::Macos as i32,
                crate::execution::bridge::AdapterEndpoint { requests, cancellations: None, terminate: tokio::sync::watch::channel(false).0 }, &features).await.unwrap();
            let seen = Arc::new(AtomicUsize::new(0));
            let observed = seen.clone();
            let worker_core = core.clone();
            let worker_session = session.clone();
            let worker = tokio::spawn(async move {
                while let Some(request) = receiver.recv().await {
                    observed.fetch_add(1,Ordering::SeqCst);
                    assert_eq!(request.operation,crate::application_context::OPERATION);
                    assert_eq!(request.json,"{}");
                    assert!(request.grant.is_none() && request.application_target.is_none());
                    assert!(request.expires_at_unix_ms <= chrono::Utc::now().timestamp_millis()+350);
                    if scenario == "timeout" { continue; }
                    let mut value = json!({"available":true,"application_name":"Unlisted Editor","application_identifier":"dev.example.edit",
                        "process_id":42,"foreground_unchanged":scenario != "changed",
                        "observed_at_unix_ms":chrono::Utc::now().timestamp_millis()-if scenario == "stale" {1_000} else {0}});
                    if scenario == "extra_content" { value["selected_text"]=json!("Unexpected content"); }
                    worker_core.adapters.complete(&worker_session,wire::AdapterResult {
                        request_id:request.request_id, success:true, json:value.to_string(),
                        effect_state:wire::AdapterEffectState::NotDispatched as i32,..Default::default()
                    }).await.unwrap();
                }
            });
            let id = core.submit_task("Which application is frontmost right now?").await.unwrap();
            let task = timeout(Duration::from_secs(2),completed(&core,id)).await.unwrap();
            assert!(task.actions.is_empty() && task.tool_results.is_empty());
            assert!(task.reference_captured);
            assert_eq!(task.status==TaskStatus::Answered,scenario=="valid","{scenario}: {task:?}");
            assert_eq!(seen.load(Ordering::SeqCst),usize::from(scenario!="not_negotiated"));
            if scenario=="valid" {
                assert_eq!(task.final_outcome.as_deref(),Some("You are using Unlisted Editor (dev.example.edit)."));
            }
            worker.abort();
        }
    }

    #[tokio::test]
    async fn interaction_mode_restricts_guide_tools_and_checks_actions_again_at_execution() {
        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        assert_eq!(
            core.interaction_mode(),
            crate::interaction_mode::InteractionMode::Assist
        );
        let guide = sage_protocol::sage::ipc::v2::KnowledgeCommand {
            operation: "interaction_mode".into(),
            content: "guide".into(),
            ..Default::default()
        };
        core.knowledge_command(guide).await.unwrap();
        assert_eq!(
            core.knowledge_snapshot(None).unwrap().interaction_mode,
            "guide"
        );

        let tools = core.available_tools().await;
        assert!(tools.iter().any(|tool| tool.name == "read_file"));
        assert!(tools.iter().any(|tool| tool.name == "ask_user"));
        assert!(!tools.iter().any(|tool| tool.name == "write_file"));
        assert!(!tools.iter().any(|tool| tool.name == "navigate_url"));
        let write = Action::WriteFile {
            path: "report.txt".into(),
            content: "updated".into(),
            overwrite: true,
        };
        assert!(matches!(
            core.enforce_interaction_mode(&write),
            Err(CoreError::PermissionRequired(_))
        ));

        let assist = sage_protocol::sage::ipc::v2::KnowledgeCommand {
            operation: "interaction_mode".into(),
            content: "assist".into(),
            ..Default::default()
        };
        core.knowledge_command(assist).await.unwrap();
        assert!(core.enforce_interaction_mode(&write).is_ok());

        let invalid = sage_protocol::sage::ipc::v2::KnowledgeCommand {
            operation: "interaction_mode".into(),
            content: "root".into(),
            ..Default::default()
        };
        assert!(core.knowledge_command(invalid).await.is_err());
        core.store
            .save_setting(
                crate::interaction_mode::InteractionMode::SETTING_KEY,
                &"root",
            )
            .unwrap();
        assert_eq!(
            core.interaction_mode(),
            crate::interaction_mode::InteractionMode::Guide,
            "corrupt persisted mode must fail closed"
        );
        assert!(matches!(
            core.enforce_interaction_mode(&write),
            Err(CoreError::PermissionRequired(_))
        ));
    }

    #[tokio::test]
    async fn peer_compute_cancellation_tracks_the_active_core_run_generation() {
        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let task_id = Uuid::new_v4();
        let run = core.runtime.begin(task_id).unwrap();
        let cancellation = core.peer_compute_cancellation(task_id).unwrap();

        assert!(!cancellation.is_cancelled());
        assert!(core.runtime.stop(task_id));
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            cancellation.cancelled(),
        )
        .await
        .unwrap();
        assert!(cancellation.is_cancelled());
        assert!(matches!(
            core.peer_compute_cancellation(task_id),
            Err(CoreError::Cancelled)
        ));
        drop(run);
    }

    #[tokio::test]
    async fn local_peer_identity_is_stable_and_key_store_work_uses_core_entry_point() {
        let data = tempdir().unwrap();
        let secrets = Arc::new(MemorySecretStore::default());
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
            secrets,
        )
        .unwrap();

        let first = core.local_peer_identity().await.unwrap().peer_id();
        let second = core.local_peer_identity().await.unwrap().peer_id();
        assert_eq!(first, second);

        let first_journal = core.open_peer_dispatch_journal().await.unwrap();
        let second_journal = core.open_peer_dispatch_journal().await.unwrap();
        assert!(Arc::ptr_eq(&first_journal, &second_journal));
        assert!(data.path().join("recovery/peer-dispatch.journal").is_file());
    }

    #[tokio::test]
    async fn discovered_pairing_accept_rejects_a_second_listener_owner() {
        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let _owner = core.peer_pairing_accept.lock().await;

        assert!(matches!(
            core.accept_discovered_peer_pairing(Duration::from_secs(1), |_, _| async { true })
                .await,
            Err(CoreError::Busy(_))
        ));
    }

    #[tokio::test]
    async fn core_pairing_requires_both_confirmations_and_persists_peer_trust() {
        let inviter_data = tempdir().unwrap();
        let responder_data = tempdir().unwrap();
        let inviter_secrets = Arc::new(MemorySecretStore::default());
        let responder_secrets = Arc::new(MemorySecretStore::default());
        let mut inviter = SageCore::new_with_secret_store(
            CoreConfig::for_test(inviter_data.path()),
            Arc::new(UnconfiguredModelProvider),
            inviter_secrets,
        )
        .unwrap();
        let mut responder_core = SageCore::new_with_secret_store(
            CoreConfig::for_test(responder_data.path()),
            Arc::new(UnconfiguredModelProvider),
            responder_secrets,
        )
        .unwrap();

        let inviter_device_identity = inviter.local_peer_identity().await.unwrap();
        let responder_device_identity = responder_core.local_peer_identity().await.unwrap();
        let inviter_identity = inviter_device_identity.public_identity();
        let responder_identity = responder_device_identity.public_identity();
        let unselected_invitation = inviter.create_peer_pairing_invitation().await.unwrap();
        let invitation = inviter.create_peer_pairing_invitation().await.unwrap();
        let qr_payload = invitation.qr_payload().to_owned();

        let inviter_discovery_socket = tokio::net::UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        let inviter_discovery_address = inviter_discovery_socket.local_addr().unwrap();
        let responder_discovery_socket =
            tokio::net::UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        let responder_discovery_address = responder_discovery_socket.local_addr().unwrap();
        let inviter_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let responder_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let inviter_network = sage_peer::PeerPairingNetwork::from_sockets(
            inviter.local_peer_identity().await.unwrap(),
            inviter_listener,
            sage_peer::LanDiscoveryService::from_socket(
                inviter_discovery_socket,
                responder_discovery_address,
            ),
        );
        let responder_network = sage_peer::PeerPairingNetwork::from_sockets(
            responder_core.local_peer_identity().await.unwrap(),
            responder_listener,
            sage_peer::LanDiscoveryService::from_socket(
                responder_discovery_socket,
                inviter_discovery_address,
            ),
        );
        Arc::get_mut(&mut inviter).unwrap().peer_discovery =
            crate::peer_discovery::PeerDiscoveryRuntime::with_test_network(
                std::net::Ipv4Addr::LOCALHOST,
                inviter_network,
            );
        Arc::get_mut(&mut responder_core).unwrap().peer_discovery =
            crate::peer_discovery::PeerDiscoveryRuntime::with_test_network(
                std::net::Ipv4Addr::LOCALHOST,
                responder_network,
            );

        let (inviter_discovery, responder_discovery) = tokio::join!(
            inviter.discover_peer_candidates(
                Some(std::net::Ipv4Addr::LOCALHOST),
                Duration::from_millis(100),
            ),
            responder_core.discover_peer_candidates(
                Some(std::net::Ipv4Addr::LOCALHOST),
                Duration::from_millis(100),
            ),
        );
        let inviter_discovery = inviter_discovery.unwrap();
        let responder_discovery = responder_discovery.unwrap();
        let inviter_candidate = responder_discovery
            .candidates
            .iter()
            .find(|candidate| candidate.peer_id == *inviter_identity.peer_id().as_bytes())
            .expect("responder resolves the inviter from a signed announcement");
        let responder_candidate = inviter_discovery
            .candidates
            .iter()
            .find(|candidate| candidate.peer_id == *responder_identity.peer_id().as_bytes())
            .expect("inviter resolves the responder from a signed announcement");
        assert_eq!(
            inviter_candidate.peer_id,
            *inviter_identity.peer_id().as_bytes()
        );
        assert_eq!(
            responder_candidate.peer_id,
            *responder_identity.peer_id().as_bytes()
        );

        let accept_core = Arc::clone(&inviter);
        let expected_responder = responder_identity;
        let expected_inviter = inviter_identity;
        let accept_task = tokio::spawn(async move {
            accept_core
                .accept_discovered_peer_pairing(
                    Duration::from_secs(2),
                    move |peer, code| async move { peer == expected_responder && code.len() == 12 },
                )
                .await
        });
        let responder_stream = responder_core
            .connect_discovered_peer_candidate(inviter_candidate.peer_id, Duration::from_secs(2))
            .await
            .unwrap();
        let responder_result = responder_core
            .complete_peer_pairing_from_qr(
                responder_stream,
                &qr_payload,
                Duration::from_secs(2),
                move |peer| async move { peer == expected_inviter },
                |_peer, code| async move { code.len() == 12 },
            )
            .await;
        let initiator_result = accept_task.await.unwrap();
        let initiator = initiator_result.unwrap();
        let responder_connection = responder_result.unwrap();
        assert_eq!(initiator.outcome.trusted_peer, responder_identity);
        assert_eq!(responder_connection.outcome.trusted_peer, inviter_identity);
        {
            let pending = inviter.pending_peer_pairings.lock().await;
            assert!(pending.contains_key(&unselected_invitation.id));
            assert!(!pending.contains_key(&invitation.id));
        }
        assert_eq!(
            inviter
                .paired_peer_identity(responder_identity.peer_id())
                .await
                .unwrap(),
            Some(responder_identity)
        );
        assert_eq!(
            responder_core
                .paired_peer_identity(inviter_identity.peer_id())
                .await
                .unwrap(),
            Some(inviter_identity)
        );
        let (replay_stream, _replay_peer) = tokio::io::duplex(1);
        assert!(matches!(
            inviter
                .complete_peer_pairing(
                    invitation.id,
                    replay_stream,
                    Duration::from_secs(1),
                    |_, _| async { true },
                )
                .await,
            Err(CoreError::InvalidAction(_))
        ));

        let (_initiator_outcome, initiator_stream) = initiator.into_parts();
        let (_responder_outcome, responder_stream) = responder_connection.into_parts();
        let (mut initiator_writer, initiator_reader) =
            sage_peer::split_secure_stream(initiator_stream, _initiator_outcome.channel);
        let (responder_writer, mut responder_reader) =
            sage_peer::split_secure_stream(responder_stream, _responder_outcome.channel);
        let (sent, received) = tokio::join!(
            initiator_writer.send(
                sage_peer::PeerMessageKind::JobOffer,
                b"paired request",
                Duration::from_secs(2),
            ),
            responder_reader.receive(Duration::from_secs(2)),
        );
        sent.unwrap();
        let received = received.unwrap().unwrap();
        assert_eq!(received.kind(), sage_peer::PeerMessageKind::JobOffer);
        assert_eq!(received.payload(), b"paired request");
        drop(responder_writer);
        drop(initiator_reader);
        drop(initiator_writer);
        drop(responder_reader);
        inviter
            .forget_paired_peer(responder_identity.peer_id())
            .await
            .unwrap();
        assert_eq!(
            inviter
                .paired_peer_identity(responder_identity.peer_id())
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn core_peer_pairing_invitations_are_bounded_and_secret_debug_is_redacted() {
        let data = tempdir().unwrap();
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let mut invitations = Vec::new();
        for _ in 0..MAX_PENDING_PEER_PAIRINGS {
            invitations.push(core.create_peer_pairing_invitation().await.unwrap());
        }
        let payload = invitations[0].qr_payload().to_owned();
        assert!(!format!("{:?}", invitations[0]).contains(&payload));
        assert!(matches!(
            core.create_peer_pairing_invitation().await,
            Err(CoreError::Busy(_))
        ));
    }

    #[tokio::test]
    async fn core_peer_pairing_listener_bounds_a_partial_invitation_selector() {
        let data = tempdir().unwrap();
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let listener = Arc::new(
            tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap(),
        );
        let address = listener.local_addr().unwrap();
        let accept_core = Arc::clone(&core);
        let accept_listener = Arc::clone(&listener);
        let accept_task = tokio::spawn(async move {
            accept_core
                .accept_peer_pairing(&accept_listener, Duration::from_millis(100), |_, _| async {
                    true
                })
                .await
        });
        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        client.write_all(b"SG").await.unwrap();
        let result = accept_task.await.unwrap();
        assert!(matches!(result, Err(CoreError::Timeout(_))));
    }

    #[tokio::test]
    async fn failed_procedure_dispatch_wave_unblocks_waiting_peers() {
        let wave = ProcedureDispatchWave::new(
            Uuid::from_u128(1),
            BTreeSet::from([Uuid::from_u128(2), Uuid::from_u128(3)]),
        );
        let mut completion = wave.completion_receiver();
        assert!(completion.borrow().is_none());

        let (aborted, submitted) = wave.abort(&CoreError::PermissionRequired(
            "A peer did not receive approval".into(),
        ));
        assert!(aborted);
        assert!(submitted.is_empty());
        wait_for_procedure_dispatch_wave(&mut completion).await;
        assert!(matches!(
            completion
                .borrow_and_update()
                .as_ref()
                .unwrap()
                .clone()
                .result(),
            Err(CoreError::PermissionRequired(_))
        ));
        assert!(!wave.abort(&CoreError::Cancelled).0);
    }

    fn learned_slider_assessment(
        application: &str,
        label: &str,
    ) -> (
        crate::world_model::SystemDescriptor,
        crate::world_model::CapabilityAssessment,
    ) {
        let now = Utc::now();
        let system = crate::world_model::SystemDescriptor {
            id: Uuid::new_v4(),
            kind: crate::world_model::SystemKind::Application,
            key: application.into(),
            label: "Example Editor".into(),
            fingerprint: "a".repeat(64),
            revision: 1,
            updated_at: now,
        };
        let control_id = "b".repeat(64);
        let observation = crate::world_model::ObservationEnvelope {
            id: Uuid::new_v4(),
            system_id: system.id,
            session_id: None,
            worker_session: None,
            system_fingerprint: system.fingerprint.clone(),
            origin: crate::world_model::EvidenceOrigin::OperatingSystem,
            privacy: crate::contracts::Sensitivity::Private,
            observed_at: now,
            facts: vec![
                crate::world_model::ObservedFact {
                    name: "control.enabled".into(),
                    subject: Some(control_id.clone()),
                    value: crate::world_model::FactValue::Boolean(true),
                },
                crate::world_model::ObservedFact {
                    name: "control.label".into(),
                    subject: Some(control_id.clone()),
                    value: crate::world_model::FactValue::Text(label.into()),
                },
                crate::world_model::ObservedFact {
                    name: "control.maximum".into(),
                    subject: Some(control_id.clone()),
                    value: crate::world_model::FactValue::Number(1.0),
                },
                crate::world_model::ObservedFact {
                    name: "control.minimum".into(),
                    subject: Some(control_id.clone()),
                    value: crate::world_model::FactValue::Number(0.0),
                },
                crate::world_model::ObservedFact {
                    name: "control.role".into(),
                    subject: Some(control_id.clone()),
                    value: crate::world_model::FactValue::Text("slider".into()),
                },
                crate::world_model::ObservedFact {
                    name: "control.step".into(),
                    subject: Some(control_id.clone()),
                    value: crate::world_model::FactValue::Number(0.1),
                },
                crate::world_model::ObservedFact {
                    name: "control.value".into(),
                    subject: Some(control_id.clone()),
                    value: crate::world_model::FactValue::Number(0.5),
                },
            ],
        };
        let mut descriptor = crate::world_model::passive_control_capability(
            &observation,
            &control_id,
            crate::world_model::ProbeKind::RestoreSliderValue,
        )
        .unwrap();
        descriptor.executor_id = Some("set_application_control".into());
        descriptor.preconditions.description =
            "Restored and verified control on the signed foreground application".into();
        descriptor.validate().unwrap();
        (
            system,
            crate::world_model::CapabilityAssessment {
                descriptor,
                evidence_state: crate::world_model::CapabilityEvidenceState::ReversiblyExperimented,
                restoration_evidence: None,
            },
        )
    }

    fn learned_slider_procedure(
        system: &crate::world_model::SystemDescriptor,
        assessment: &crate::world_model::CapabilityAssessment,
        value: f64,
        node_count: usize,
    ) -> crate::agency::ProcedureIr {
        let input = assessment.descriptor.input_ports[0].clone();
        let outputs: BTreeMap<String, crate::world_model::DataPort> = assessment
            .descriptor
            .output_ports
            .iter()
            .cloned()
            .map(|port| (port.name.clone(), port))
            .collect();
        crate::agency::ProcedureIr {
            schema_version: 1,
            id: "learned-control-goal".into(),
            nodes: (0..node_count)
                .map(|index| crate::agency::ProcedureNode {
                    controller_binding: None,
                    id: format!("control-{}", index + 1),
                    depends_on: if index == 0 {
                        BTreeSet::new()
                    } else {
                        BTreeSet::from([format!("control-{index}")])
                    },
                    outputs: outputs.clone(),
                    kind: crate::agency::ProcedureNodeKind::CapabilityCall {
                        capability_id: assessment.descriptor.id.clone(),
                        system_id: system.id,
                        system_fingerprint: system.fingerprint.clone(),
                        input_bindings: BTreeMap::from([(
                            "value".into(),
                            crate::agency::ValueBinding::Literal {
                                value: crate::agency::ProcedureValue::Number(value),
                                port: input.clone(),
                            },
                        )]),
                    },
                })
                .collect(),
            streams: Vec::new(),
            completion: vec![crate::agency::CompletionCondition::AllNodesSucceeded],
        }
    }

    fn native_file_stream_fixture(
        source_path: &std::path::Path,
        destination_path: &std::path::Path,
    ) -> (
        crate::agency::ProcedureIr,
        crate::world_model::SystemDescriptor,
        Vec<crate::world_model::CapabilityAssessment>,
        BTreeSet<Uuid>,
    ) {
        use crate::agency::{
            CompletionCondition, ProcedureIr, ProcedureNode, ProcedureNodeKind, ProcedureValue,
            StreamBackpressure, StreamChannel, ValueBinding,
        };
        use crate::contracts::{Effect, Sensitivity};
        use crate::world_model::{
            CapabilityAssessment, CapabilityDescriptor, CapabilityEvidenceState, DataPort,
            PortType, Preconditions, SystemDescriptor, SystemKind,
        };

        let now = Utc::now();
        let system = SystemDescriptor {
            id: Uuid::new_v4(),
            kind: SystemKind::Device,
            key: "local-filesystem".into(),
            label: "Local filesystem".into(),
            fingerprint: "a".repeat(64),
            revision: 1,
            updated_at: now,
        };
        let evidence_id = Uuid::new_v4();
        let port = |name: &str, value_type, max_bytes| DataPort {
            name: name.into(),
            value_type,
            max_bytes,
            privacy: Sensitivity::Private,
        };
        let descriptor =
            |id: &str, executor: &str, inputs, outputs, effects| CapabilityAssessment {
                descriptor: CapabilityDescriptor {
                    schema_version: 1,
                    id: id.into(),
                    system_id: system.id,
                    system_fingerprint: system.fingerprint.clone(),
                    interface_control_id: None,
                    interface_probe_kind: None,
                    label: id.into(),
                    input_ports: inputs,
                    output_ports: outputs,
                    preconditions: Preconditions {
                        observed_state_fact_ids: vec![evidence_id],
                        description: "Current local filesystem target".into(),
                    },
                    effects,
                    verification: "Exact file digest and size".into(),
                    restoration: Some("Verified file rollback".into()),
                    cancellation: "Stop dispatch and settle the active file operation".into(),
                    executor_id: Some(executor.into()),
                    evidence_ids: vec![evidence_id],
                    updated_at: now,
                },
                evidence_state: CapabilityEvidenceState::ReversiblyExperimented,
                restoration_evidence: None,
            };
        let source = descriptor(
            "local-read",
            "read_file",
            vec![
                port("path", PortType::Text, 4096),
                port("max_bytes", PortType::Number, 8),
            ],
            vec![port("bytes", PortType::Bytes, 1024)],
            BTreeSet::from([Effect::Read]),
        );
        let sink = descriptor(
            "local-write",
            "write_file",
            vec![
                port("path", PortType::Text, 4096),
                port("content", PortType::Bytes, 1024),
                port("overwrite", PortType::Boolean, 1),
            ],
            Vec::new(),
            BTreeSet::from([Effect::Create, Effect::Modify]),
        );
        let path_port = port("path", PortType::Text, 4096);
        let limit_port = port("max_bytes", PortType::Number, 8);
        let overwrite_port = port("overwrite", PortType::Boolean, 1);
        let bytes_port = port("bytes", PortType::Bytes, 1024);
        let procedure = ProcedureIr {
            schema_version: 2,
            id: "bounded-local-file-copy".into(),
            nodes: vec![
                ProcedureNode {
                    id: "source".into(),
                    depends_on: BTreeSet::new(),
                    outputs: BTreeMap::from([("bytes".into(), bytes_port)]),
                    kind: ProcedureNodeKind::CapabilityCall {
                        capability_id: "local-read".into(),
                        system_id: system.id,
                        system_fingerprint: system.fingerprint.clone(),
                        input_bindings: BTreeMap::from([
                            (
                                "path".into(),
                                ValueBinding::Literal {
                                    value: ProcedureValue::Text(
                                        source_path.to_string_lossy().into_owned(),
                                    ),
                                    port: path_port.clone(),
                                },
                            ),
                            (
                                "max_bytes".into(),
                                ValueBinding::Literal {
                                    value: ProcedureValue::Number(1024.0),
                                    port: limit_port,
                                },
                            ),
                        ]),
                    },
                    controller_binding: None,
                },
                ProcedureNode {
                    id: "destination".into(),
                    depends_on: BTreeSet::new(),
                    outputs: BTreeMap::new(),
                    kind: ProcedureNodeKind::CapabilityCall {
                        capability_id: "local-write".into(),
                        system_id: system.id,
                        system_fingerprint: system.fingerprint.clone(),
                        input_bindings: BTreeMap::from([
                            (
                                "path".into(),
                                ValueBinding::Literal {
                                    value: ProcedureValue::Text(
                                        destination_path.to_string_lossy().into_owned(),
                                    ),
                                    port: path_port,
                                },
                            ),
                            (
                                "content".into(),
                                ValueBinding::Stream {
                                    channel_id: "source-to-destination".into(),
                                },
                            ),
                            (
                                "overwrite".into(),
                                ValueBinding::Literal {
                                    value: ProcedureValue::Boolean(false),
                                    port: overwrite_port,
                                },
                            ),
                        ]),
                    },
                    controller_binding: None,
                },
            ],
            streams: vec![StreamChannel {
                id: "source-to-destination".into(),
                producer_node: "source".into(),
                producer_output: "bytes".into(),
                consumer_node: "destination".into(),
                consumer_input: "content".into(),
                capacity_items: 4,
                maximum_item_bytes: 256,
                backpressure: StreamBackpressure::BlockProducer,
            }],
            completion: vec![CompletionCondition::AllNodesSucceeded],
        };
        (
            procedure,
            system,
            vec![source, sink],
            BTreeSet::from([evidence_id]),
        )
    }

    #[test]
    fn native_file_stream_compiles_to_two_authorized_file_actions() {
        let directory = tempdir().unwrap();
        let source_path = directory.path().join("source.bin");
        let destination_path = directory.path().join("destination.bin");
        let (procedure, system, assessments, current_evidence_ids) =
            native_file_stream_fixture(&source_path, &destination_path);
        let task_id = Uuid::new_v4();
        let runtime = crate::agency::ProcedureRuntimeState::new(&procedure).unwrap();
        let graph = compile_application_control_procedure(
            &procedure,
            "copy source to destination",
            task_id,
            ProcedureCompilationContext {
                systems: std::slice::from_ref(&system),
                assessments: &assessments,
                current_evidence_ids: &current_evidence_ids,
                runtime: &runtime,
                selected_node_ids: &["source".into(), "destination".into()],
                existing_action_ids: &BTreeMap::new(),
            },
        )
        .unwrap();

        assert_eq!(graph.nodes.len(), 2);
        assert!(matches!(
            &graph.nodes[0].proposal.action,
            Action::ReadFile { path, max_bytes: 1024 }
                if path == &source_path
        ));
        assert!(matches!(
            &graph.nodes[0].proposal.expected_outcome,
            ExpectedOutcome::FileReadMatchesStream {
                path,
                channel_id,
                producer_node,
                output_port,
                consumer_node,
                maximum_bytes: 1024,
            } if path == &source_path
                && channel_id == "source-to-destination"
                && producer_node == "source"
                && output_port == "bytes"
                && consumer_node == "destination"
        ));
        assert!(matches!(
            &graph.nodes[1].proposal.action,
            Action::WriteFile { path, content, overwrite: false }
                if path == &destination_path && content.is_empty()
        ));
        assert!(matches!(
            &graph.nodes[1].proposal.expected_outcome,
            ExpectedOutcome::FileMatchesStream {
                path,
                channel_id,
                producer_node,
                maximum_bytes: 1024,
            } if path == &destination_path
                && channel_id == "source-to-destination"
                && producer_node == "source"
        ));
        assert_eq!(
            graph.nodes[0].proposal.metadata["procedure_stream_max_bytes"],
            "1024"
        );
    }

    #[test]
    fn native_file_stream_refuses_source_overwrite_and_stale_evidence() {
        let directory = tempdir().unwrap();
        let source_path = directory.path().join("source.bin");
        let destination_path = directory.path().join("destination.bin");
        let (mut procedure, system, assessments, current_evidence_ids) =
            native_file_stream_fixture(&source_path, &destination_path);
        let task_id = Uuid::new_v4();
        let crate::agency::ProcedureNodeKind::CapabilityCall { input_bindings, .. } =
            &mut procedure.nodes[1].kind
        else {
            unreachable!()
        };
        input_bindings.insert(
            "path".into(),
            crate::agency::ValueBinding::Literal {
                value: crate::agency::ProcedureValue::Text(
                    source_path.to_string_lossy().into_owned(),
                ),
                port: assessments[1].descriptor.input_ports[0].clone(),
            },
        );
        let runtime = crate::agency::ProcedureRuntimeState::new(&procedure).unwrap();
        let same_path_result = compile_application_control_procedure(
            &procedure,
            "copy source to itself",
            task_id,
            ProcedureCompilationContext {
                systems: std::slice::from_ref(&system),
                assessments: &assessments,
                current_evidence_ids: &current_evidence_ids,
                runtime: &runtime,
                selected_node_ids: &["source".into(), "destination".into()],
                existing_action_ids: &BTreeMap::new(),
            },
        );
        assert!(matches!(same_path_result, Err(CoreError::PolicyDenied(_))));

        let (procedure, system, mut assessments, current_evidence_ids) =
            native_file_stream_fixture(&source_path, &destination_path);
        assessments[1].evidence_state =
            crate::world_model::CapabilityEvidenceState::PassivelyObserved;
        let runtime = crate::agency::ProcedureRuntimeState::new(&procedure).unwrap();
        let stale_evidence_result = compile_application_control_procedure(
            &procedure,
            "copy source to destination",
            task_id,
            ProcedureCompilationContext {
                systems: std::slice::from_ref(&system),
                assessments: &assessments,
                current_evidence_ids: &current_evidence_ids,
                runtime: &runtime,
                selected_node_ids: &["source".into(), "destination".into()],
                existing_action_ids: &BTreeMap::new(),
            },
        );
        assert!(matches!(
            stale_evidence_result,
            Err(CoreError::PermissionRequired(_))
        ));
    }

    #[test]
    fn native_file_stream_preflight_rejects_oversize_and_unapproved_replacement() {
        let directory = tempdir().unwrap();
        let source_path = directory.path().join("source.bin");
        let destination_path = directory.path().join("destination.bin");
        let (procedure, _system, assessments, _) =
            native_file_stream_fixture(&source_path, &destination_path);
        std::fs::write(&source_path, vec![0x5a; 1025]).unwrap();
        let resolver = ResourceResolver::new(Vec::new()).unwrap();

        let oversized = normalize_file_stream_targets(procedure, &assessments, &resolver)
            .expect_err("an oversized source should fail before task acceptance");
        assert!(
            matches!(oversized, CoreError::InvalidAction(message) if message.contains("stream limit"))
        );

        std::fs::write(&source_path, b"small source").unwrap();
        std::fs::write(&destination_path, b"existing destination").unwrap();
        let (mut procedure, _system, assessments, _) =
            native_file_stream_fixture(&source_path, &destination_path);
        let cannot_replace =
            normalize_file_stream_targets(procedure.clone(), &assessments, &resolver)
                .expect_err("existing destination needs explicit replacement intent");
        assert!(
            matches!(cannot_replace, CoreError::InvalidAction(message) if message.contains("already exists"))
        );

        let crate::agency::ProcedureNodeKind::CapabilityCall { input_bindings, .. } =
            &mut procedure.nodes[1].kind
        else {
            unreachable!()
        };
        let Some(crate::agency::ValueBinding::Literal {
            value: crate::agency::ProcedureValue::Boolean(overwrite),
            ..
        }) = input_bindings.get_mut("overwrite")
        else {
            unreachable!()
        };
        *overwrite = true;
        assert!(normalize_file_stream_targets(procedure, &assessments, &resolver).is_ok());
    }

    #[test]
    fn reviewed_controller_run_rebinds_to_fresh_passive_evidence() {
        let (system, assessment) = learned_slider_assessment("com.example.Editor", "Volume");
        let old_control_id = assessment.descriptor.interface_control_id.clone().unwrap();
        let fresh_control_id = "d".repeat(64);
        let now = Utc::now();
        let prepared = prepare_application_controls(vec![ApplicationDiscoveryControl {
            id: fresh_control_id.clone(),
            role: "slider".into(),
            label: "Volume".into(),
            enabled: true,
            ancestors: vec!["Audio".into()],
            value: Some(json!(0.5)),
            step: Some(0.1),
            minimum: Some(0.0),
            maximum: Some(1.0),
        }])
        .unwrap();
        let mut facts = prepared.facts;
        facts.push(crate::world_model::ObservedFact {
            name: "application.interface_fingerprint".into(),
            subject: None,
            value: crate::world_model::FactValue::Identifier(
                prepared.interface_fingerprint.clone(),
            ),
        });
        let observation = crate::world_model::ObservationEnvelope {
            id: Uuid::new_v4(),
            system_id: system.id,
            session_id: None,
            worker_session: None,
            system_fingerprint: system.fingerprint.clone(),
            origin: crate::world_model::EvidenceOrigin::OperatingSystem,
            privacy: crate::contracts::Sensitivity::Private,
            observed_at: now,
            facts,
        };
        let mut controller = crate::agency::ControllerIr {
            schema_version: 2,
            system_id: system.id,
            system_fingerprint: system.fingerprint.clone(),
            interface_fingerprint: "c".repeat(64),
            steps: vec![crate::agency::ControllerStep {
                id: "set-volume".into(),
                primitive: crate::agency::ControllerPrimitive::InvokeRegisteredCapability,
                anchor: crate::agency::SemanticAnchor {
                    id: old_control_id,
                    role: "slider".into(),
                    accessible_name: "Volume".into(),
                    ancestor_names: vec!["Audio".into()],
                },
                capability_id: Some(assessment.descriptor.id.clone()),
                input_bindings: BTreeMap::from([(
                    "value".into(),
                    crate::agency::ValueBinding::Literal {
                        value: crate::agency::ProcedureValue::Number(0.7),
                        port: assessment.descriptor.input_ports[0].clone(),
                    },
                )]),
                depends_on: BTreeSet::new(),
                outputs: assessment
                    .descriptor
                    .output_ports
                    .iter()
                    .cloned()
                    .map(|port| (port.name.clone(), port))
                    .collect(),
                preconditions: Vec::new(),
                expected_effect: "Set Volume".into(),
                verification: "Read back Volume".into(),
                restoration: Some("Restore the previous value".into()),
                evidence_ids: assessment.descriptor.evidence_ids.clone(),
            }],
        };
        let mut dependent_step = controller.steps[0].clone();
        dependent_step.id = "set-volume-from-result".into();
        dependent_step.depends_on = BTreeSet::from(["set-volume".into()]);
        dependent_step.input_bindings = BTreeMap::from([(
            "value".into(),
            crate::agency::ValueBinding::Result {
                producer: "set-volume".into(),
                output: "observed_value".into(),
            },
        )]);
        controller.steps.push(dependent_step);
        let rebind = crate::agency::ControllerRebinding {
            observed_interface_fingerprint: prepared.interface_fingerprint,
            interface_changed: true,
            control_ids_by_step: BTreeMap::from([
                ("set-volume".into(), fresh_control_id.clone()),
                ("set-volume-from-result".into(), fresh_control_id.clone()),
            ]),
        };

        let (procedure, rebound_assessments) = prepare_reviewed_controller_run(
            ReviewedControllerRunContext {
                controller_id: &"e".repeat(64),
                controller_revision: 2,
                controller: &controller,
                rebinding: &rebind,
                observation: &observation,
                assessments: std::slice::from_ref(&assessment),
            },
            Uuid::new_v4(),
            now,
        )
        .unwrap();
        assert_eq!(procedure.nodes.len(), 2);
        assert!(procedure.streams.is_empty());
        let crate::agency::ProcedureNodeKind::CapabilityCall { capability_id, .. } =
            &procedure.nodes[0].kind
        else {
            panic!("reviewed controller should compile to its registered capability")
        };
        assert_eq!(capability_id, &assessment.descriptor.id);
        assert_eq!(
            rebound_assessments[0]
                .descriptor
                .interface_control_id
                .as_deref(),
            Some(fresh_control_id.as_str())
        );
        assert!(
            rebound_assessments[0]
                .descriptor
                .evidence_ids
                .contains(&observation.id)
        );
        assert_eq!(
            rebound_assessments[0]
                .descriptor
                .preconditions
                .observed_state_fact_ids,
            [observation.id]
        );
        assert!(
            assessment
                .descriptor
                .interface_control_id
                .as_deref()
                .is_some_and(|control_id| control_id == "b".repeat(64))
        );

        let current_evidence_ids = rebound_assessments
            .iter()
            .flat_map(|assessment| {
                assessment
                    .descriptor
                    .evidence_ids
                    .iter()
                    .chain(&assessment.descriptor.preconditions.observed_state_fact_ids)
                    .copied()
            })
            .collect::<BTreeSet<_>>();
        let task_id = Uuid::new_v4();
        let mut runtime =
            crate::agency::ProcedureRuntimeState::new_for_task(&procedure, task_id).unwrap();
        runtime
            .record_dispatched(
                &procedure,
                &rebound_assessments,
                &current_evidence_ids,
                "set-volume",
                Uuid::new_v4(),
            )
            .unwrap();
        runtime
            .record_verified_success(
                &procedure,
                "set-volume",
                BTreeMap::from([(
                    "observed_value".into(),
                    crate::agency::ProcedureValue::Number(0.6),
                )]),
                Uuid::new_v4(),
            )
            .unwrap();
        let systems = vec![system];
        let selected_node_ids = vec!["set-volume-from-result".into()];
        let existing_action_ids = BTreeMap::from([("set-volume".into(), Uuid::new_v4())]);
        let graph = compile_application_control_procedure(
            &procedure,
            "set volume from its verified value",
            task_id,
            ProcedureCompilationContext {
                systems: &systems,
                assessments: &rebound_assessments,
                current_evidence_ids: &current_evidence_ids,
                runtime: &runtime,
                selected_node_ids: &selected_node_ids,
                existing_action_ids: &existing_action_ids,
            },
        )
        .unwrap();
        assert_eq!(graph.nodes.len(), 1);
        let later_proposal = &graph.nodes[0].proposal;
        assert_eq!(later_proposal.metadata["controller_id"], "e".repeat(64));
        assert_eq!(later_proposal.metadata["controller_revision"], "2");
        assert_eq!(
            later_proposal.metadata["controller_step_id"],
            "set-volume-from-result"
        );
        assert!(matches!(
            &later_proposal.action,
            Action::SetApplicationControl { control_id, value: crate::domain::ApplicationControlValue::Number(value), .. }
                if control_id == &fresh_control_id && *value == 0.6
        ));
    }

    #[test]
    fn reviewed_controller_run_rejects_controls_without_fresh_safe_value_evidence() {
        let (system, assessment) = learned_slider_assessment("com.example.Editor", "Volume");
        let old_control_id = assessment.descriptor.interface_control_id.clone().unwrap();
        let fresh_control_id = "f".repeat(64);
        let now = Utc::now();
        let prepared = prepare_application_controls(vec![ApplicationDiscoveryControl {
            id: fresh_control_id.clone(),
            role: "slider".into(),
            label: "Volume".into(),
            enabled: true,
            ancestors: vec!["Audio".into()],
            value: None,
            step: None,
            minimum: None,
            maximum: None,
        }])
        .unwrap();
        let mut facts = prepared.facts;
        facts.push(crate::world_model::ObservedFact {
            name: "application.interface_fingerprint".into(),
            subject: None,
            value: crate::world_model::FactValue::Identifier(
                prepared.interface_fingerprint.clone(),
            ),
        });
        let observation = crate::world_model::ObservationEnvelope {
            id: Uuid::new_v4(),
            system_id: system.id,
            session_id: None,
            worker_session: None,
            system_fingerprint: system.fingerprint.clone(),
            origin: crate::world_model::EvidenceOrigin::OperatingSystem,
            privacy: crate::contracts::Sensitivity::Private,
            observed_at: now,
            facts,
        };
        let controller = crate::agency::ControllerIr {
            schema_version: 2,
            system_id: system.id,
            system_fingerprint: system.fingerprint.clone(),
            interface_fingerprint: "c".repeat(64),
            steps: vec![crate::agency::ControllerStep {
                id: "set-volume".into(),
                primitive: crate::agency::ControllerPrimitive::InvokeRegisteredCapability,
                anchor: crate::agency::SemanticAnchor {
                    id: old_control_id,
                    role: "slider".into(),
                    accessible_name: "Volume".into(),
                    ancestor_names: vec!["Audio".into()],
                },
                capability_id: Some(assessment.descriptor.id.clone()),
                input_bindings: BTreeMap::from([(
                    "value".into(),
                    crate::agency::ValueBinding::Literal {
                        value: crate::agency::ProcedureValue::Number(0.7),
                        port: assessment.descriptor.input_ports[0].clone(),
                    },
                )]),
                depends_on: BTreeSet::new(),
                outputs: assessment
                    .descriptor
                    .output_ports
                    .iter()
                    .cloned()
                    .map(|port| (port.name.clone(), port))
                    .collect(),
                preconditions: Vec::new(),
                expected_effect: "Set Volume".into(),
                verification: "Read back Volume".into(),
                restoration: Some("Restore the previous value".into()),
                evidence_ids: assessment.descriptor.evidence_ids.clone(),
            }],
        };
        let rebind = crate::agency::ControllerRebinding {
            observed_interface_fingerprint: prepared.interface_fingerprint,
            interface_changed: true,
            control_ids_by_step: BTreeMap::from([("set-volume".into(), fresh_control_id)]),
        };
        let result = prepare_reviewed_controller_run(
            ReviewedControllerRunContext {
                controller_id: &"e".repeat(64),
                controller_revision: 2,
                controller: &controller,
                rebinding: &rebind,
                observation: &observation,
                assessments: std::slice::from_ref(&assessment),
            },
            Uuid::new_v4(),
            now,
        );
        assert!(result.is_err());
    }

    #[test]
    fn synthesized_control_procedure_compiles_to_normal_task_actions() {
        let task_id = Uuid::new_v4();
        let (system, assessment) = learned_slider_assessment("com.example.Editor", "Volume");
        let mut procedure = learned_slider_procedure(&system, &assessment, 0.7, 2);
        if let crate::agency::ProcedureNodeKind::CapabilityCall { input_bindings, .. } =
            &mut procedure.nodes[1].kind
        {
            input_bindings.insert(
                "value".into(),
                crate::agency::ValueBinding::Result {
                    producer: "control-1".into(),
                    output: "observed_value".into(),
                },
            );
        }
        let evidence_ids = assessment
            .descriptor
            .evidence_ids
            .iter()
            .copied()
            .collect::<BTreeSet<_>>();
        let mut runtime =
            crate::agency::ProcedureRuntimeState::new_for_task(&procedure, task_id).unwrap();
        let first_advance = crate::agency::advance_procedure(
            &procedure,
            std::slice::from_ref(&assessment),
            &evidence_ids,
            &mut runtime,
            &BTreeMap::new(),
            4,
        )
        .unwrap();
        let first_node_ids = first_advance
            .proposal_wave
            .iter()
            .map(|proposal| proposal.node_id.clone())
            .collect::<Vec<_>>();
        assert_eq!(first_node_ids, vec!["control-1"]);
        let first_graph = compile_application_control_procedure(
            &procedure,
            "Set the verified volume control twice in order",
            task_id,
            ProcedureCompilationContext {
                systems: std::slice::from_ref(&system),
                assessments: std::slice::from_ref(&assessment),
                current_evidence_ids: &evidence_ids,
                runtime: &runtime,
                selected_node_ids: &first_node_ids,
                existing_action_ids: &BTreeMap::new(),
            },
        )
        .unwrap();
        assert_eq!(first_graph.nodes.len(), 1);
        assert!(first_graph.nodes[0].depends_on.is_empty());
        let first_action_id = first_graph.nodes[0].proposal.id;
        for node in &first_graph.nodes {
            assert!(matches!(
                &node.proposal.action,
                Action::SetApplicationControl {
                    application,
                    system_id,
                    capability_id,
                    value: crate::domain::ApplicationControlValue::Number(value),
                    ..
                } if application == &system.key
                    && *system_id == system.id
                    && capability_id == &assessment.descriptor.id
                    && *value == 0.7
            ));
            assert_eq!(
                node.proposal.provenance.source,
                crate::domain::ProvenanceSource::SageCore
            );
            assert_eq!(
                node.proposal.provenance.trust,
                crate::domain::TrustClass::TrustedComponent
            );
            assert_eq!(node.proposal.metadata["procedure_id"], procedure.id);
        }
        let mut task = Task::new("Set the verified volume control twice in order");
        task.id = task_id;
        task.install_plan(first_graph).unwrap();
        validate_procedure_action_binding(&task, &procedure).unwrap();

        runtime
            .record_dispatched(
                &procedure,
                std::slice::from_ref(&assessment),
                &evidence_ids,
                "control-1",
                first_action_id,
            )
            .unwrap();
        runtime
            .record_verified_success(
                &procedure,
                "control-1",
                BTreeMap::from([(
                    "observed_value".into(),
                    crate::agency::ProcedureValue::Number(0.82),
                )]),
                Uuid::new_v4(),
            )
            .unwrap();
        let next_advance = crate::agency::advance_procedure(
            &procedure,
            std::slice::from_ref(&assessment),
            &evidence_ids,
            &mut runtime,
            &BTreeMap::new(),
            4,
        )
        .unwrap();
        let next_node_ids = next_advance
            .proposal_wave
            .iter()
            .map(|proposal| proposal.node_id.clone())
            .collect::<Vec<_>>();
        assert_eq!(next_node_ids, vec!["control-2"]);
        let existing_action_ids = BTreeMap::from([("control-1".to_owned(), first_action_id)]);
        let next_graph = compile_application_control_procedure(
            &procedure,
            "Set the verified volume control twice in order",
            task_id,
            ProcedureCompilationContext {
                systems: std::slice::from_ref(&system),
                assessments: std::slice::from_ref(&assessment),
                current_evidence_ids: &evidence_ids,
                runtime: &runtime,
                selected_node_ids: &next_node_ids,
                existing_action_ids: &existing_action_ids,
            },
        )
        .unwrap();
        assert_eq!(next_graph.nodes.len(), 1);
        assert_eq!(
            next_graph.nodes[0].depends_on,
            BTreeSet::from([first_action_id])
        );
        assert!(matches!(
            &next_graph.nodes[0].proposal.action,
            Action::SetApplicationControl {
                value: crate::domain::ApplicationControlValue::Number(value),
                ..
            } if *value == 0.82
        ));
        task.append_plan_with_exact_dependencies(next_graph)
            .unwrap();
        validate_procedure_action_binding(&task, &procedure).unwrap();
    }

    #[test]
    fn synthesized_control_procedure_rejects_stale_or_unrestored_capabilities() {
        let task_id = Uuid::new_v4();
        let (system, mut assessment) = learned_slider_assessment("com.example.Editor", "Volume");
        let procedure = learned_slider_procedure(&system, &assessment, 0.7, 1);
        let empty = BTreeSet::new();
        assert!(
            compile_application_control_procedure(
                &procedure,
                "Set Volume to 0.7",
                task_id,
                ProcedureCompilationContext {
                    systems: std::slice::from_ref(&system),
                    assessments: std::slice::from_ref(&assessment),
                    current_evidence_ids: &empty,
                    runtime: &crate::agency::ProcedureRuntimeState::new_for_task(
                        &procedure, task_id,
                    )
                    .unwrap(),
                    selected_node_ids: &["control-1".into()],
                    existing_action_ids: &BTreeMap::new(),
                },
            )
            .is_err()
        );

        assessment.evidence_state = crate::world_model::CapabilityEvidenceState::PassivelyObserved;
        let evidence_ids = assessment
            .descriptor
            .evidence_ids
            .iter()
            .copied()
            .collect::<BTreeSet<_>>();
        assert!(
            compile_application_control_procedure(
                &procedure,
                "Set Volume to 0.7",
                task_id,
                ProcedureCompilationContext {
                    systems: std::slice::from_ref(&system),
                    assessments: std::slice::from_ref(&assessment),
                    current_evidence_ids: &evidence_ids,
                    runtime: &crate::agency::ProcedureRuntimeState::new_for_task(
                        &procedure, task_id,
                    )
                    .unwrap(),
                    selected_node_ids: &["control-1".into()],
                    existing_action_ids: &BTreeMap::new(),
                },
            )
            .is_err()
        );
    }

    #[test]
    fn exact_learned_control_command_compiles_only_one_verified_typed_target() {
        let task_id = Uuid::new_v4();
        let (system, assessment) = learned_slider_assessment("com.example.Editor", "Volume");
        let graph = build_learned_application_control_graph(
            "Set VOLUME to 0.7",
            task_id,
            vec![(system.clone(), assessment.clone())],
        )
        .unwrap()
        .unwrap();
        assert_eq!(graph.nodes.len(), 1);
        assert!(matches!(
            &graph.nodes[0].proposal.action,
            Action::SetApplicationControl {
                application,
                system_id,
                capability_id,
                value: crate::domain::ApplicationControlValue::Number(value),
                ..
            } if application == "com.example.Editor"
                && *system_id == system.id
                && capability_id == &assessment.descriptor.id
                && *value == 0.7
        ));
        assert!(matches!(
            graph.nodes[0].proposal.provenance.source,
            crate::domain::ProvenanceSource::User
        ));

        assert!(
            build_learned_application_control_graph(
                "Set Brightness to 0.7",
                task_id,
                vec![(system.clone(), assessment.clone())],
            )
            .unwrap()
            .is_none()
        );
        assert!(
            build_learned_application_control_graph(
                "Set Volume to on",
                task_id,
                vec![(system.clone(), assessment.clone())],
            )
            .is_err()
        );

        let mut passive = assessment.clone();
        passive.evidence_state = crate::world_model::CapabilityEvidenceState::PassivelyObserved;
        assert!(
            build_learned_application_control_graph(
                "Set Volume to 0.7",
                task_id,
                vec![(system.clone(), passive)],
            )
            .unwrap()
            .is_none()
        );
        let duplicate = learned_slider_assessment("com.other.Editor", "Volume");
        assert!(
            build_learned_application_control_graph(
                "Set Volume to 0.7",
                task_id,
                vec![(system, assessment), duplicate],
            )
            .is_err()
        );
    }

    #[test]
    fn browser_discovery_persists_only_bounded_private_semantics_and_stable_anchors() {
        let target = crate::browser_target::BrowserTarget {
            tab_id: 7,
            window_id: 4,
            frame_id: 0,
            document_id: "document-private-identity".into(),
            navigation_generation: 3,
            origin: "https://example.com".into(),
            url: "https://example.com/private/account?session=do-not-persist".into(),
        };
        let controls = vec![
            BrowserDiscoveryControl {
                role: "button".into(),
                kind: "button".into(),
                label: "Save".into(),
                enabled: true,
                ancestors: vec!["Editor".into()],
            },
            BrowserDiscoveryControl {
                role: "textbox".into(),
                kind: "textbox".into(),
                label: "person@example.com".into(),
                enabled: true,
                ancestors: vec![],
            },
            BrowserDiscoveryControl {
                role: "textbox".into(),
                kind: "textbox".into(),
                label: "Password".into(),
                enabled: true,
                ancestors: vec![],
            },
        ];
        let first =
            prepare_browser_discovery(target.clone(), controls.clone(), false, Utc::now()).unwrap();
        let mut changed = controls;
        changed[0].enabled = false;
        let second = prepare_browser_discovery(target, changed, false, Utc::now()).unwrap();

        assert_eq!(first.observed_controls, 1);
        assert_eq!(first.skipped_controls, 2);
        assert_eq!(
            first.system.kind,
            crate::world_model::SystemKind::BrowserOrigin
        );
        assert_eq!(first.system.key, "https://example.com");
        assert_ne!(first.interface_fingerprint, second.interface_fingerprint);
        assert_eq!(
            first.observation.facts.iter().find_map(|fact| {
                (fact.name == "browser.control.label")
                    .then_some(fact.subject.as_deref())
                    .flatten()
            }),
            second.observation.facts.iter().find_map(|fact| {
                (fact.name == "browser.control.label")
                    .then_some(fact.subject.as_deref())
                    .flatten()
            })
        );
        let serialized = serde_json::to_string(&first.observation).unwrap();
        assert!(serialized.contains("Save"));
        assert!(!serialized.contains("person@example.com"));
        assert!(!serialized.contains("Password"));
        assert!(!serialized.contains("private/account"));
        assert!(!serialized.contains("do-not-persist"));
        assert!(
            first
                .observation
                .facts
                .windows(2)
                .all(|pair| (&pair[0].name, &pair[0].subject) < (&pair[1].name, &pair[1].subject))
        );
    }

    #[test]
    fn application_discovery_keeps_passive_semantics_and_never_promotes_buttons_to_probes() {
        let controls = vec![
            ApplicationDiscoveryControl {
                id: "a".repeat(64),
                role: "button".into(),
                label: "Save".into(),
                enabled: true,
                ancestors: vec!["Document window".into(), "Toolbar".into()],
                value: Some(json!("private text must be ignored")),
                step: None,
                minimum: None,
                maximum: None,
            },
            ApplicationDiscoveryControl {
                id: "b".repeat(64),
                role: "slider".into(),
                label: "Brightness".into(),
                enabled: true,
                ancestors: vec!["Document window".into(), "Display".into()],
                value: Some(json!(0.5)),
                step: Some(0.1),
                minimum: Some(0.0),
                maximum: Some(1.0),
            },
            ApplicationDiscoveryControl {
                id: "c".repeat(64),
                role: "text_field".into(),
                label: "private.person@example.com".into(),
                enabled: true,
                ancestors: vec![],
                value: Some(json!("private.person@example.com")),
                step: None,
                minimum: None,
                maximum: None,
            },
        ];
        let prepared = prepare_application_controls(controls.clone()).unwrap();
        assert_eq!(prepared.semantic_controls.len(), 2);
        assert_eq!(prepared.skipped_controls, 1);
        assert!(!prepared.truncated);
        let button = prepared
            .semantic_controls
            .iter()
            .find(|control| control.role == "button")
            .unwrap();
        let ancestors: Vec<String> = serde_json::from_str(
            prepared
                .facts
                .iter()
                .find(|fact| {
                    fact.name == "application.control.ancestors"
                        && fact.subject.as_deref() == Some(button.id.as_str())
                })
                .and_then(|fact| match &fact.value {
                    crate::world_model::FactValue::Text(value) => Some(value.as_str()),
                    _ => None,
                })
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ancestors, ["Document window", "Toolbar"]);
        assert!(!prepared.facts.iter().any(|fact| {
            fact.name == "control.value" && fact.subject.as_deref() == Some(button.id.as_str())
        }));

        let observation = crate::world_model::ObservationEnvelope {
            id: Uuid::new_v4(),
            system_id: Uuid::new_v4(),
            session_id: None,
            worker_session: None,
            system_fingerprint: "d".repeat(64),
            origin: crate::world_model::EvidenceOrigin::OperatingSystem,
            privacy: crate::contracts::Sensitivity::Private,
            observed_at: Utc::now(),
            facts: prepared.facts.clone(),
        };
        let candidates = crate::world_model::safe_probe_candidates(&observation);
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates.get(&"b".repeat(64)),
            Some(&crate::world_model::ProbeKind::RestoreSliderValue)
        );
        assert!(
            !serde_json::to_string(&prepared.facts)
                .unwrap()
                .contains("private.person@example.com")
        );

        let mut changed = controls;
        changed[0].ancestors[1] = "Navigation toolbar".into();
        let rebound = prepare_application_controls(changed).unwrap();
        assert_ne!(
            prepared.interface_fingerprint,
            rebound.interface_fingerprint
        );
    }

    #[test]
    fn application_discovery_drops_ambiguous_ids_and_stays_within_observation_budget() {
        let ambiguous = vec![
            ApplicationDiscoveryControl {
                id: "a".repeat(64),
                role: "button".into(),
                label: "Save".into(),
                enabled: true,
                ancestors: vec![],
                value: None,
                step: None,
                minimum: None,
                maximum: None,
            },
            ApplicationDiscoveryControl {
                id: "a".repeat(64),
                role: "button".into(),
                label: "Cancel".into(),
                enabled: true,
                ancestors: vec![],
                value: None,
                step: None,
                minimum: None,
                maximum: None,
            },
        ];
        let dropped = prepare_application_controls(ambiguous).unwrap();
        assert!(dropped.semantic_controls.is_empty());
        assert_eq!(dropped.skipped_controls, 2);

        let controls = (0..48)
            .map(|index| ApplicationDiscoveryControl {
                id: format!("{index:064x}"),
                role: "slider".into(),
                label: "B".repeat(256),
                enabled: true,
                ancestors: vec!["A".repeat(64); 4],
                value: Some(json!(0.5)),
                step: Some(0.1),
                minimum: Some(0.0),
                maximum: Some(1.0),
            })
            .collect();
        let prepared = prepare_application_controls(controls).unwrap();
        assert!(prepared.truncated);
        assert!(prepared.skipped_controls > 0);
        let mut facts = prepared.facts;
        facts.push(crate::world_model::ObservedFact {
            name: "application.interface_fingerprint".into(),
            subject: None,
            value: crate::world_model::FactValue::Identifier(prepared.interface_fingerprint),
        });
        facts.push(crate::world_model::ObservedFact {
            name: "application.bundle_identifier".into(),
            subject: None,
            value: crate::world_model::FactValue::Identifier("com.example.Editor".into()),
        });
        facts
            .sort_by(|left, right| (&left.name, &left.subject).cmp(&(&right.name, &right.subject)));
        let observation = crate::world_model::ObservationEnvelope {
            id: Uuid::new_v4(),
            system_id: Uuid::new_v4(),
            session_id: None,
            worker_session: None,
            system_fingerprint: "d".repeat(64),
            origin: crate::world_model::EvidenceOrigin::OperatingSystem,
            privacy: crate::contracts::Sensitivity::Private,
            observed_at: Utc::now(),
            facts,
        };
        assert!(serde_json::to_vec(&observation).unwrap().len() < 32 * 1024);
    }

    #[tokio::test]
    async fn renderer_observations_require_a_typed_identity_before_lan_access() {
        use sage_protocol::sage::ipc::v2 as wire;

        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let missing_identity = core
            .world_model_command(wire::WorldModelCommand {
                operation: "observe_upnp_transport".into(),
                ..Default::default()
            })
            .await;
        assert!(matches!(missing_identity, Err(CoreError::InvalidAction(_))));

        let malformed_identity = core
            .world_model_command(wire::WorldModelCommand {
                operation: "observe_upnp_transport".into(),
                upnp_renderer_observation_target: Some(wire::UpnpRendererObservationTarget {
                    unique_device_name: "uuid:renderer".into(),
                    description_sha256: "caller-controlled-endpoint".into(),
                }),
                ..Default::default()
            })
            .await;
        assert!(matches!(
            malformed_identity,
            Err(CoreError::InvalidAction(_))
        ));

        let missing_protocol_identity = core
            .world_model_command(wire::WorldModelCommand {
                operation: "observe_upnp_protocol_info".into(),
                ..Default::default()
            })
            .await;
        assert!(matches!(
            missing_protocol_identity,
            Err(CoreError::InvalidAction(_))
        ));

        let malformed_protocol_identity = core
            .world_model_command(wire::WorldModelCommand {
                operation: "observe_upnp_protocol_info".into(),
                json: "http://127.0.0.1/private-endpoint".into(),
                upnp_renderer_observation_target: Some(wire::UpnpRendererObservationTarget {
                    unique_device_name: "uuid:renderer".into(),
                    description_sha256: "a".repeat(64),
                }),
                ..Default::default()
            })
            .await;
        assert!(matches!(
            malformed_protocol_identity,
            Err(CoreError::InvalidAction(_))
        ));
    }

    #[test]
    fn renderer_sink_protocol_observation_is_persisted_as_untrusted_world_evidence() {
        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let digest = "a".repeat(64);
        let observation = sage_upnp_av::ProtocolInfoObservation {
            unique_device_name: "uuid:renderer".into(),
            description_sha256: digest.clone(),
            source: Vec::new(),
            sink: vec![sage_upnp_av::ProtocolInfo {
                protocol: "http-get".into(),
                network: "*".into(),
                content_format: "video/mp4".into(),
                additional_info: "DLNA.ORG_OP=01".into(),
            }],
            observed_at: Utc::now(),
            evidence_scope: "private_lan_untrusted_protocol_info".into(),
        };
        let (system_id, observation_id) = persist_renderer_protocol_info(
            &core.store,
            "uuid:renderer",
            "Living Room TV",
            &digest,
            &observation,
        )
        .unwrap();
        let stored = core.store.observations_for_system(system_id, None).unwrap();
        let system = core
            .store
            .observed_systems()
            .unwrap()
            .into_iter()
            .find(|system| system.id == system_id)
            .unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(system.label, "Living Room TV");
        assert_eq!(stored[0].id, observation_id);
        assert_eq!(
            stored[0].origin,
            crate::world_model::EvidenceOrigin::DeviceAdvertisement
        );
        assert_eq!(stored[0].system_fingerprint, observation.description_sha256);
        assert!(stored[0].facts.iter().any(|fact| {
            fact.name == "device.protocol_info.sink.content_format"
                && fact.subject.as_deref() == Some("sink-00")
                && fact.value == crate::world_model::FactValue::Text("video/mp4".into())
        }));

        let changed_identity = persist_renderer_protocol_info(
            &core.store,
            "uuid:other-renderer",
            "Living Room TV",
            &digest,
            &observation,
        );
        assert!(matches!(
            changed_identity,
            Err(CoreError::VerificationFailed(_))
        ));
    }

    #[test]
    fn maximum_browser_discovery_observation_fits_world_model_storage() {
        let target = crate::browser_target::BrowserTarget {
            tab_id: 7,
            window_id: 4,
            frame_id: 0,
            document_id: "document-private-identity".into(),
            navigation_generation: 3,
            origin: "https://example.com".into(),
            url: "https://example.com/editor".into(),
        };
        let controls = (0..28)
            .map(|index| BrowserDiscoveryControl {
                role: "button".into(),
                kind: "button".into(),
                label: format!("{}{}", "x".repeat(158), index % 10),
                enabled: true,
                ancestors: vec!["A".repeat(64), "B".repeat(64)],
            })
            .collect();
        let prepared = prepare_browser_discovery(target, controls, true, Utc::now()).unwrap();
        let encoded = serde_json::to_vec(&prepared.observation).unwrap();
        assert!(encoded.len() < 32 * 1024, "{} bytes", encoded.len());
    }

    #[tokio::test]
    async fn paired_browser_discovery_stores_only_stable_private_facts() {
        use sage_protocol::sage::ipc::v2 as wire;

        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let (requests, mut request_rx) = tokio::sync::mpsc::channel(8);
        let (terminate, _) = tokio::sync::watch::channel(false);
        core.adapters
            .register(
                "browser",
                "browser-worker-session",
                wire::ClientKind::Browser as i32,
                crate::execution::bridge::AdapterEndpoint {
                    requests,
                    cancellations: None,
                    terminate,
                },
                &[],
            )
            .await
            .unwrap();

        let inactive_core = Arc::clone(&core);
        let inactive = tokio::spawn(async move {
            inactive_core
                .world_model_command(wire::WorldModelCommand {
                    operation: "discover_paired_browser".into(),
                    ..Default::default()
                })
                .await
        });
        let request = request_rx.recv().await.unwrap();
        assert_eq!(request.operation, "discover_interface");
        core.adapters
            .complete(
                "browser-worker-session",
                wire::AdapterResult {
                    request_id: request.request_id,
                    success: true,
                    json: json!({
                        "available": false,
                        "reason": "paired_tab_not_active"
                    })
                    .to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(inactive.await.unwrap().is_err());
        assert!(core.store.observed_systems().unwrap().is_empty());

        let active_core = Arc::clone(&core);
        let active = tokio::spawn(async move {
            active_core
                .world_model_command(wire::WorldModelCommand {
                    operation: "discover_paired_browser".into(),
                    ..Default::default()
                })
                .await
        });
        let request = request_rx.recv().await.unwrap();
        assert_eq!(request.operation, "discover_interface");
        let target = crate::browser_target::BrowserTarget {
            tab_id: 7,
            window_id: 4,
            frame_id: 0,
            document_id: "browser-document-id".into(),
            navigation_generation: 1,
            origin: "https://example.com".into(),
            url: "https://example.com/account/private?secret=never-store".into(),
        };
        core.adapters
            .complete(
                "browser-worker-session",
                wire::AdapterResult {
                    request_id: request.request_id,
                    success: true,
                    json: json!({
                        "available": true,
                        "reason": null,
                        "browser_target": target,
                        "truncated": false,
                        "controls": [
                            {"role":"button","kind":"button","label":"Save","enabled":true,"ancestors":["Editor"]},
                            {"role":"textbox","kind":"textbox","label":"private.person@example.com","enabled":true,"ancestors":[]},
                            {"role":"textbox","kind":"textbox","label":"Password","enabled":true,"ancestors":[]}
                        ]
                    })
                    .to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let result = active.await.unwrap().unwrap();
        assert_eq!(result["observed_controls"], 1);
        assert_eq!(result["skipped_controls"], 2);
        assert_eq!(result["passive_capability_hypotheses"], 0);
        assert_eq!(result["execution_available"], false);
        let system: crate::world_model::SystemDescriptor =
            serde_json::from_value(result["system"].clone()).unwrap();
        let observations = core.store.observations_for_system(system.id, None).unwrap();
        assert_eq!(observations.len(), 1);
        assert!(
            core.store
                .capability_assessments(system.id)
                .unwrap()
                .is_empty()
        );
        let serialized = serde_json::to_string(&observations).unwrap();
        assert!(serialized.contains("Save"));
        assert!(!serialized.contains("private.person@example.com"));
        assert!(!serialized.contains("Password"));
        assert!(!serialized.contains("account/private"));
        assert!(!serialized.contains("never-store"));
    }

    #[tokio::test]
    async fn native_file_stream_copy_registers_and_verifies_exact_file_transfer() {
        use sage_protocol::sage::ipc::v2 as wire;

        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let source = workspace.path().join("source.bin");
        let destination = workspace.path().join("destination.bin");
        let payload = vec![0x5a; 192 * 1024 + 37];
        std::fs::write(&source, &payload).unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let mut events = core.events().subscribe();
        let command_id = Uuid::new_v4();
        let result = core
            .world_model_command(wire::WorldModelCommand {
                operation: "run_file_stream_copy".into(),
                id: command_id.to_string(),
                json: json!({
                    "source_path": source,
                    "destination_path": destination,
                    "overwrite": false,
                    "request": "Copy the selected local file"
                })
                .to_string(),
                upnp_renderer_observation_target: None,
            })
            .await
            .unwrap();
        assert_eq!(result["task_submitted"], true);
        assert_eq!(result["requires_fresh_authority_and_verification"], true);
        assert_eq!(result["maximum_bytes"], crate::execution::files::MAX_BYTES);
        let task_id = Uuid::parse_str(result["task_id"].as_str().unwrap()).unwrap();

        timeout(Duration::from_secs(10), async {
            loop {
                let event = events.recv().await.unwrap();
                match event.kind {
                    CoreEventKind::ApprovalRequested {
                        approval_id,
                        action_id,
                        digest,
                        ..
                    } => {
                        core.resolve_approval(
                            approval_id,
                            task_id,
                            action_id,
                            &digest,
                            ApprovalResolution::Approved {
                                native_authentication_satisfied: false,
                            },
                        )
                        .await
                        .unwrap();
                    }
                    CoreEventKind::TaskCompleted { .. } => break,
                    CoreEventKind::Error { message, .. } => {
                        panic!("native file stream copy failed: {message}")
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("native file stream copy did not complete");

        assert_eq!(std::fs::read(&destination).unwrap(), payload);
        let task = core.get_task(task_id).await.unwrap();
        assert_eq!(task.status, TaskStatus::Succeeded);
        assert_eq!(task.completed_count(), 2);
        assert_eq!(task.actions.len(), 2);
        assert_eq!(
            core.store
                .capability_assessments(core.store.observed_systems().unwrap()[0].id)
                .unwrap()
                .iter()
                .filter(|assessment| {
                    assessment.evidence_state
                        == crate::world_model::CapabilityEvidenceState::SageCodeRegistered
                })
                .count(),
            2
        );

        let duplicate = core
            .world_model_command(wire::WorldModelCommand {
                operation: "run_file_stream_copy".into(),
                id: command_id.to_string(),
                json: json!({
                    "source_path": source,
                    "destination_path": destination,
                    "overwrite": false,
                    "request": "Copy the selected local file"
                })
                .to_string(),
                upnp_renderer_observation_target: None,
            })
            .await
            .unwrap();
        assert_eq!(duplicate["deduplicated"], true);
        assert_eq!(duplicate["task_id"], task_id.to_string());
        assert_eq!(
            duplicate["maximum_bytes"],
            crate::execution::files::MAX_BYTES
        );

        let same_target = core
            .world_model_command(wire::WorldModelCommand {
                operation: "run_file_stream_copy".into(),
                id: Uuid::new_v4().to_string(),
                json: json!({
                    "source_path": source,
                    "destination_path": source,
                    "overwrite": true,
                    "request": "Copy the selected local file"
                })
                .to_string(),
                upnp_renderer_observation_target: None,
            })
            .await;
        assert!(matches!(same_target, Err(CoreError::PolicyDenied(_))));
    }

    #[tokio::test]
    async fn controller_draft_command_requires_a_verified_saved_procedure() {
        use sage_protocol::sage::ipc::v2 as wire;

        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let task_id = Uuid::new_v4();
        let result = core
            .world_model_command(wire::WorldModelCommand {
                operation: "compile_controller_draft".into(),
                id: task_id.to_string(),
                ..Default::default()
            })
            .await;
        let error = result.expect_err("an absent verified procedure cannot be compiled");
        assert!(
            error
                .to_string()
                .contains("durably saved procedure checkpoint")
        );
        assert!(core.store.observed_systems().unwrap().is_empty());
    }

    #[tokio::test]
    async fn controller_review_scans_exact_target_and_records_no_execution_authority() {
        use sage_protocol::sage::ipc::v2 as wire;

        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let code_digest = "ab".repeat(20);
        let target = crate::application_target::ApplicationTarget {
            platform: "macos".into(),
            bundle_path: "/Applications/Example.app".into(),
            identifier: "com.example.Editor".into(),
            code_digest: crate::application_target::ApplicationTarget::code_set_digest(
                std::slice::from_ref(&code_digest),
            ),
            code_digests: vec![code_digest],
            signer: "APPLE".into(),
        };
        let now = Utc::now();
        let system = core
            .store
            .observe_system(crate::world_model::SystemDescriptor {
                id: Uuid::nil(),
                kind: crate::world_model::SystemKind::Application,
                key: target.identifier.clone(),
                label: "Example Editor".into(),
                fingerprint: target.code_digest.clone(),
                revision: 0,
                updated_at: now,
            })
            .unwrap();
        let control_id = "bc".repeat(32);
        let prepared = prepare_application_controls(vec![ApplicationDiscoveryControl {
            id: control_id.clone(),
            role: "slider".into(),
            label: "Volume".into(),
            enabled: true,
            ancestors: vec!["Audio".into()],
            value: Some(json!(0.5)),
            step: Some(0.1),
            minimum: Some(0.0),
            maximum: Some(1.0),
        }])
        .unwrap();
        let evidence_id = Uuid::new_v4();
        let mut evidence_facts = prepared.facts.clone();
        evidence_facts.push(crate::world_model::ObservedFact {
            name: "application.interface_fingerprint".into(),
            subject: None,
            value: crate::world_model::FactValue::Identifier(
                prepared.interface_fingerprint.clone(),
            ),
        });
        evidence_facts
            .sort_by(|left, right| (&left.name, &left.subject).cmp(&(&right.name, &right.subject)));
        core.store
            .record_world_observation(&crate::world_model::ObservationEnvelope {
                id: evidence_id,
                system_id: system.id,
                session_id: None,
                worker_session: None,
                system_fingerprint: system.fingerprint.clone(),
                origin: crate::world_model::EvidenceOrigin::OperatingSystem,
                privacy: crate::contracts::Sensitivity::Private,
                observed_at: now,
                facts: evidence_facts,
            })
            .unwrap();
        let semantic_control = &prepared.semantic_controls[0];
        let controller = crate::agency::ControllerIr {
            schema_version: 1,
            system_id: system.id,
            system_fingerprint: system.fingerprint.clone(),
            interface_fingerprint: prepared.interface_fingerprint,
            steps: vec![crate::agency::ControllerStep {
                id: "set-volume".into(),
                primitive: crate::agency::ControllerPrimitive::ResolveSemanticAnchor,
                anchor: crate::agency::SemanticAnchor {
                    id: semantic_control.id.clone(),
                    role: semantic_control.role.clone(),
                    accessible_name: semantic_control.label.clone(),
                    ancestor_names: semantic_control.ancestors.clone(),
                },
                capability_id: None,
                input_bindings: BTreeMap::new(),
                depends_on: BTreeSet::new(),
                outputs: BTreeMap::new(),
                preconditions: Vec::new(),
                expected_effect: "Set the volume slider to the requested value".into(),
                verification: "Read back the exact volume value".into(),
                restoration: Some("Restore the previous volume value".into()),
                evidence_ids: vec![evidence_id],
            }],
        };
        let draft = core.store.save_controller_draft(&controller).unwrap();

        let (requests, mut request_rx) = tokio::sync::mpsc::channel(8);
        let (terminate, _) = tokio::sync::watch::channel(false);
        core.adapters
            .register(
                "native",
                "native-controller-review-session",
                wire::ClientKind::Macos as i32,
                crate::execution::bridge::AdapterEndpoint {
                    requests,
                    cancellations: None,
                    terminate,
                },
                &[],
            )
            .await
            .unwrap();

        let review_core = Arc::clone(&core);
        let review = tokio::spawn(async move {
            review_core
                .world_model_command(wire::WorldModelCommand {
                    operation: "review_controller_draft".into(),
                    id: draft.id,
                    json: json!({ "expected_revision": 1 }).to_string(),
                    upnp_renderer_observation_target: None,
                })
                .await
        });
        let request = request_rx.recv().await.unwrap();
        assert_eq!(request.operation, "discover_interface");
        core.adapters
            .complete(
                "native-controller-review-session",
                wire::AdapterResult {
                    request_id: request.request_id,
                    success: true,
                    json: json!({
                        "application_target": target.clone(),
                        "observed_process_id": 42,
                        "application_name": "Example Editor",
                        "bundle_identifier": target.identifier.clone(),
                        "accessibility_available": true,
                        "active_window": "Editor",
                        "truncated": false,
                        "controls": [{
                            "id": control_id,
                            "role": "slider",
                            "label": "Volume",
                            "enabled": true,
                            "ancestors": ["Audio"],
                            "value": 0.5,
                            "step": 0.1,
                            "minimum": 0.0,
                            "maximum": 1.0
                        }]
                    })
                    .to_string(),
                    application_target: Some(target.to_wire()),
                    observed_process_id: 42,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let result = review.await.unwrap().unwrap();
        assert_eq!(result["controller_reviewed"], true);
        assert_eq!(result["fresh_rebind_verified"], true);
        assert_eq!(result["grants_execution_authority"], false);
        assert_eq!(result["execution_available"], false);
        assert_eq!(result["controller_draft"]["status"], "reviewed");
        assert_eq!(result["controller_draft"]["revision"], 2);
        assert_eq!(
            result["controller_draft"]["steps"][0]["control_name"],
            "Volume"
        );
        assert!(request_rx.try_recv().is_err());
        let reviewed_id = result["controller_draft"]["id"].as_str().unwrap();
        let stored = core.store.load_controller(reviewed_id).unwrap().unwrap();
        assert_eq!(stored.status, crate::agency::ControllerStatus::Reviewed);
        assert_eq!(stored.revision, 2);
    }

    #[tokio::test]
    async fn late_probe_receipt_settles_only_its_dispatched_approval_lease() {
        use sage_protocol::sage::ipc::v2 as wire;

        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let now = Utc::now();
        let code_digest = "ab".repeat(20);
        let target = crate::application_target::ApplicationTarget {
            platform: "macos".into(),
            bundle_path: "/Applications/Example.app".into(),
            identifier: "com.example.Editor".into(),
            code_digest: crate::application_target::ApplicationTarget::code_set_digest(
                std::slice::from_ref(&code_digest),
            ),
            code_digests: vec![code_digest],
            signer: "APPLE".into(),
        };
        let system = core
            .store
            .observe_system(crate::world_model::SystemDescriptor {
                id: Uuid::nil(),
                kind: crate::world_model::SystemKind::Application,
                key: target.identifier.clone(),
                label: "Example Editor".into(),
                fingerprint: target.code_digest.clone(),
                revision: 0,
                updated_at: now,
            })
            .unwrap();
        let control_id = "c".repeat(64);
        core.store
            .record_world_observation(&crate::world_model::ObservationEnvelope {
                id: Uuid::new_v4(),
                system_id: system.id,
                session_id: None,
                worker_session: None,
                system_fingerprint: target.code_digest.clone(),
                origin: crate::world_model::EvidenceOrigin::OperatingSystem,
                privacy: crate::contracts::Sensitivity::Private,
                observed_at: now,
                facts: vec![
                    crate::world_model::ObservedFact {
                        name: "control.enabled".into(),
                        subject: Some(control_id.clone()),
                        value: crate::world_model::FactValue::Boolean(true),
                    },
                    crate::world_model::ObservedFact {
                        name: "control.label".into(),
                        subject: Some(control_id.clone()),
                        value: crate::world_model::FactValue::Text("Volume".into()),
                    },
                    crate::world_model::ObservedFact {
                        name: "control.maximum".into(),
                        subject: Some(control_id.clone()),
                        value: crate::world_model::FactValue::Number(1.0),
                    },
                    crate::world_model::ObservedFact {
                        name: "control.minimum".into(),
                        subject: Some(control_id.clone()),
                        value: crate::world_model::FactValue::Number(0.0),
                    },
                    crate::world_model::ObservedFact {
                        name: "control.role".into(),
                        subject: Some(control_id.clone()),
                        value: crate::world_model::FactValue::Text("slider".into()),
                    },
                    crate::world_model::ObservedFact {
                        name: "control.step".into(),
                        subject: Some(control_id.clone()),
                        value: crate::world_model::FactValue::Number(0.1),
                    },
                    crate::world_model::ObservedFact {
                        name: "control.value".into(),
                        subject: Some(control_id.clone()),
                        value: crate::world_model::FactValue::Number(0.5),
                    },
                ],
            })
            .unwrap();
        let worker_session = "native-probe-worker";
        let session = core
            .store
            .approve_learning_session(
                system.id,
                &target.code_digest,
                worker_session,
                BTreeMap::from([(
                    control_id.clone(),
                    crate::world_model::ProbeKind::RestoreSliderValue,
                )]),
                now + ChronoDuration::minutes(10),
            )
            .unwrap();
        let lease = core
            .store
            .begin_probe(
                session.id,
                worker_session,
                &target.code_digest,
                &control_id,
                42,
                Utc::now(),
            )
            .unwrap();
        core.native_adapter_disconnected(worker_session).unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let observations = [0.5, 0.6, 0.5]
            .into_iter()
            .enumerate()
            .map(|(index, value)| {
                json!({
                    "value": value,
                    "observed_at": (lease.issued_at + ChronoDuration::milliseconds(index as i64 + 1)).to_rfc3339(),
                })
            })
            .collect::<Vec<_>>();
        let response = wire::AdapterResult {
            request_id: lease.id.to_string(),
            success: true,
            json: json!({
                "control_id": control_id,
                "restoration_verified": true,
                "observations": observations,
            })
            .to_string(),
            application_target: Some(target.to_wire()),
            observed_process_id: 42,
            ..Default::default()
        };
        let mut wrong_process_response = response.clone();
        wrong_process_response.observed_process_id = 43;
        assert!(
            core.record_late_adapter_result(crate::execution::bridge::LateAdapterResult {
                session: worker_session.into(),
                binding: None,
                never_sent: false,
                response: wrong_process_response,
            })
            .await
            .is_err()
        );
        assert_eq!(
            core.store
                .dispatched_probe_lease(lease.id)
                .unwrap()
                .unwrap()
                .expected_process_id,
            42
        );
        core.record_late_adapter_result(crate::execution::bridge::LateAdapterResult {
            session: worker_session.into(),
            binding: None,
            never_sent: false,
            response,
        })
        .await
        .unwrap();

        assert_eq!(
            core.store
                .learning_session(session.id)
                .unwrap()
                .unwrap()
                .state,
            crate::world_model::LearningSessionState::InterruptedNeedsReview
        );
        assert!(
            core.store
                .dispatched_probe_lease(lease.id)
                .unwrap()
                .is_none()
        );
        assert!(
            core.store
                .begin_probe(
                    session.id,
                    worker_session,
                    &target.code_digest,
                    &control_id,
                    42,
                    Utc::now(),
                )
                .is_err()
        );
    }

    struct FolderPlanProvider {
        path: PathBuf,
    }

    struct CaptureContextProvider {
        captured: tokio::sync::mpsc::UnboundedSender<PlanningContext>,
    }

    #[async_trait]
    impl ModelProvider for CaptureContextProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            ProviderDescriptor {
                id: "fixture-local-context".into(),
                display_name: "Fixture planner".into(),
                local: true,
                roles: vec![crate::model::ModelRole::Reasoning],
            }
        }

        async fn create_plan(&self, context: PlanningContext) -> CoreResult<ActionGraph> {
            let _ = self.captured.send(context);
            Err(CoreError::Model(
                "Fixture ends after context capture".into(),
            ))
        }

        async fn replan(&self, _context: ReplanContext) -> CoreResult<ActionGraph> {
            Err(CoreError::Model("Fixture does not replan".into()))
        }
    }

    #[tokio::test]
    async fn explicit_foreground_references_are_fresh_task_local_and_visible() {
        use sage_protocol::sage::ipc::v2 as wire;

        let data = tempdir().unwrap();
        let (captured, mut contexts) = tokio::sync::mpsc::unbounded_channel();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(CaptureContextProvider { captured }),
        )
        .unwrap();
        let mut events = core.events().subscribe();
        let (native_tx, mut native_rx) = tokio::sync::mpsc::channel(8);
        let (browser_tx, mut browser_rx) = tokio::sync::mpsc::channel(8);
        let (native_terminate, _) = tokio::sync::watch::channel(false);
        let (browser_terminate, _) = tokio::sync::watch::channel(false);
        core.adapters
            .register(
                "native",
                "reference-native-fixture",
                wire::ClientKind::Macos as i32,
                crate::execution::bridge::AdapterEndpoint {
                    requests: native_tx,
                    cancellations: None,
                    terminate: native_terminate,
                },
                &[],
            )
            .await
            .unwrap();
        core.adapters
            .register(
                "browser",
                "reference-browser-fixture",
                wire::ClientKind::Browser as i32,
                crate::execution::bridge::AdapterEndpoint {
                    requests: browser_tx,
                    cancellations: None,
                    terminate: browser_terminate,
                },
                &[],
            )
            .await
            .unwrap();
        let native_bridge = core.adapters.clone();
        let native_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let native_count = native_calls.clone();
        let native = tokio::spawn(async move {
            while let Some(request) = native_rx.recv().await {
                native_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert_eq!(request.operation, "reference");
                native_bridge
                    .complete(
                        "reference-native-fixture",
                        wire::AdapterResult {
                            request_id: request.request_id,
                            success: true,
                            json: serde_json::json!({
                                "available": true,
                                "active_application": "com.apple.finder",
                                "application_name": "Finder",
                                "active_window": "Downloads",
                                "selected_text": "fixture selection that must not enter the UI summary"
                            })
                            .to_string(),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
        });
        let browser_bridge = core.adapters.clone();
        let browser_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let browser_count = browser_calls.clone();
        let browser = tokio::spawn(async move {
            while let Some(request) = browser_rx.recv().await {
                browser_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert_eq!(request.operation, "reference");
                browser_bridge
                    .complete(
                        "reference-browser-fixture",
                        wire::AdapterResult {
                            request_id: request.request_id,
                            success: true,
                            json: serde_json::json!({"available": false}).to_string(),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
        });

        let explicit_id = core.submit_task("Summarize this selection").await.unwrap();
        let explicit = timeout(Duration::from_secs(2), contexts.recv())
            .await
            .unwrap()
            .unwrap();
        let reference = explicit
            .untrusted_context
            .iter()
            .find(|item| item.source == "current_reference_native")
            .expect("the explicitly requested foreground selection is included");
        assert!(reference.content.contains("fixture selection"));
        let stored = core.get_task(explicit_id).await.unwrap();
        assert!(stored.reference_captured);
        assert!(
            !serde_json::to_string(&stored)
                .unwrap()
                .contains("fixture selection")
        );
        let summary = timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(event) = events.recv().await
                    && let CoreEventKind::ReferenceContext { summary } = event.kind
                    && summary.starts_with("Using a current reference")
                {
                    break summary;
                }
            }
        })
        .await
        .unwrap();
        assert!(summary.contains("Finder"));
        assert!(!summary.contains("fixture selection"));

        core.submit_task("What should I do next?").await.unwrap();
        let ordinary = timeout(Duration::from_secs(2), contexts.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            ordinary
                .untrusted_context
                .iter()
                .all(|item| !item.source.starts_with("current_reference"))
        );
        tokio::task::yield_now().await;
        assert_eq!(native_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        // The native adapter identified Finder, so paired browser page content
        // must not be fetched for this foreground reference.
        assert_eq!(browser_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        native.abort();
        browser.abort();
    }

    #[tokio::test]
    async fn unconfigured_planner_does_not_read_a_foreground_reference() {
        use sage_protocol::sage::ipc::v2 as wire;

        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let (native_tx, mut native_rx) = tokio::sync::mpsc::channel(4);
        core.adapters
            .register(
                "native",
                "unconfigured-reference-fixture",
                wire::ClientKind::Macos as i32,
                crate::execution::bridge::AdapterEndpoint {
                    requests: native_tx,
                    cancellations: None,
                    terminate: tokio::sync::watch::channel(false).0,
                },
                &[],
            )
            .await
            .unwrap();
        let id = core.submit_task("Summarize this selection").await.unwrap();
        timeout(Duration::from_secs(2), async {
            loop {
                if core.get_task(id).await.unwrap().status.is_terminal() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(native_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn queued_correction_does_not_block_stop_admission_on_a_locked_database() {
        use sage_protocol::sage::ipc::v2 as wire;
        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let store = core.store.clone();
        let (entered, ready) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            store
                .with_connection(|_| {
                    entered.send(()).unwrap();
                    blocked.recv().unwrap();
                    Ok(())
                })
                .unwrap()
        });
        ready.recv_timeout(Duration::from_secs(1)).unwrap();
        let (responses, _receiver) = tokio::sync::mpsc::channel(4);
        let dispatcher = crate::ipc::dispatch::CommandDispatcher::new(core, responses);
        let (finished, admitted) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let task_id = Uuid::new_v4().to_string();
            dispatcher
                .enqueue(wire::UiCommand {
                    request_id: Uuid::new_v4().to_string(),
                    command: Some(wire::ui_command::Command::SubmitTask(wire::SubmitTask {
                        text: "open safari".into(),
                        supersedes_task_id: task_id.clone(),
                        ..Default::default()
                    })),
                })
                .unwrap();
            dispatcher
                .enqueue(wire::UiCommand {
                    request_id: Uuid::new_v4().to_string(),
                    command: Some(wire::ui_command::Command::ControlTask(wire::ControlTask {
                        task_id,
                        operation: wire::control_task::Operation::Cancel as i32,
                    })),
                })
                .unwrap();
            finished.send(()).unwrap();
        });
        let result = admitted.recv_timeout(Duration::from_secs(1));
        release.send(()).unwrap();
        holder.join().unwrap();
        reader.join().unwrap();
        assert!(
            result.is_ok(),
            "Admission must finish before the database is released"
        );
    }

    #[tokio::test]
    async fn accepted_unlock_finishes_hydration_after_its_waiter_disconnects() {
        exercise_delayed_unlock(true).await;
    }

    #[tokio::test]
    async fn accepted_unlock_finishes_hydration_after_a_bounded_response_timeout() {
        exercise_delayed_unlock(false).await;
    }

    async fn exercise_delayed_unlock(cancel_waiter: bool) {
        struct DelayedSecretStore {
            memory: MemorySecretStore,
            entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        }
        impl SecretStore for DelayedSecretStore {
            fn get(&self, account: &str) -> CoreResult<Option<SecretBytes>> {
                if account == "database-v2"
                    && let Some(entered) = self.entered.lock().unwrap().take()
                {
                    let _ = entered.send(());
                    self.release.lock().unwrap().recv().unwrap();
                }
                self.memory.get(account)
            }
            fn set(&self, account: &str, secret: &SecretBytes) -> CoreResult<()> {
                self.memory.set(account, secret)
            }
            fn delete(&self, account: &str) -> CoreResult<()> {
                self.memory.delete(account)
            }
        }
        let data = tempdir().unwrap();
        let (entered, wait) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let secrets = Arc::new(DelayedSecretStore {
            memory: MemorySecretStore::default(),
            entered: std::sync::Mutex::new(Some(entered)),
            release: std::sync::Mutex::new(blocked),
        });
        secrets
            .set("database-v2", &SecretBytes::new(vec![17; 32]))
            .unwrap();
        let mut core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
            secrets,
        )
        .unwrap();
        let mut stored = Task::new("Previously saved fixture");
        core.store.save_task(&mut stored).unwrap();
        let mutable = Arc::get_mut(&mut core).unwrap();
        mutable.store = LocalStore::deferred(&mutable.config.database_path).unwrap();
        mutable.store.migrate_knowledge().unwrap();
        mutable.store.migrate_workflows().unwrap();
        mutable
            .storage_hydrated
            .store(false, std::sync::atomic::Ordering::Release);
        let waiting = core.clone();
        let request = tokio::spawn(async move {
            waiting
                .unlock_storage_with_timeout(if cancel_waiter {
                    Duration::from_secs(5)
                } else {
                    Duration::from_millis(30)
                })
                .await
        });
        wait.await.unwrap();
        if cancel_waiter {
            request.abort();
        } else {
            assert!(matches!(request.await.unwrap(), Err(CoreError::Timeout(_))));
        }
        // The single-threaded runtime still answers local preparation while
        // credential access is blocked on its dedicated worker.
        use sage_protocol::sage::ipc::v2 as wire;
        let (responses, mut receiver) = tokio::sync::mpsc::channel(4);
        let dispatcher = crate::ipc::dispatch::CommandDispatcher::new(core.clone(), responses);
        dispatcher
            .enqueue(wire::UiCommand {
                request_id: Uuid::new_v4().to_string(),
                command: Some(wire::ui_command::Command::UnlockStorage(
                    wire::UnlockStorage {},
                )),
            })
            .unwrap();
        dispatcher
            .enqueue(wire::UiCommand {
                request_id: Uuid::new_v4().to_string(),
                command: Some(wire::ui_command::Command::UpdateIntent(
                    wire::UpdateIntent {
                        stream_id: Uuid::new_v4().to_string(),
                        revision: 1,
                        text: "open safari".into(),
                        ..Default::default()
                    },
                )),
            })
            .unwrap();
        let preview = timeout(Duration::from_millis(250), receiver.recv()).await;
        release.send(()).unwrap();
        assert!(matches!(
            preview.unwrap(),
            Some(wire::frame::Payload::CoreEvent(wire::CoreEvent {
                event: Some(wire::core_event::Event::IntentPreview(_)),
                ..
            }))
        ));
        timeout(Duration::from_secs(3), core.unlock_storage())
            .await
            .unwrap()
            .unwrap();
        assert!(
            core.storage_hydrated
                .load(std::sync::atomic::Ordering::Acquire)
        );
        assert_eq!(
            core.get_task(stored.id).await.unwrap().request,
            stored.request
        );
    }

    #[tokio::test]
    async fn local_intent_reads_real_files_without_a_model_and_keeps_scope_checks() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let path = root.join("local.txt");
        std::fs::write(&path, "Verified local command content").unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let request = format!("read \"{}\"", path.display());
        let id = core
            .submit_scoped(
                "Read local.txt".into(),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root,
                    effects: BTreeSet::from([crate::contracts::Effect::Read]),
                }],
            )
            .await
            .unwrap();
        let task = completed(&core, id).await;
        assert_eq!(
            task.status,
            TaskStatus::Succeeded,
            "{:?}",
            task.final_outcome
        );
        assert!(
            task.final_outcome
                .unwrap()
                .contains("Verified local command content")
        );
        assert!(
            task.actions
                .values()
                .all(|a| a.proposal.metadata.contains_key("intent_compiler"))
        );

        // The same grammar cannot infer access from a pathname in the text.
        let id = core.submit_task(request).await.unwrap();
        let approval = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(approval) = core
                    .snapshot(true)
                    .await
                    .pending_approvals
                    .into_iter()
                    .find(|p| p.task_id == id)
                {
                    break approval;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        core.resolve_approval(
            approval.approval_id,
            id,
            approval.action_id,
            &approval.digest,
            ApprovalResolution::Denied,
        )
        .await
        .unwrap();
        let denied = completed(&core, id).await;
        assert_eq!(denied.completed_count(), 0);
    }

    struct ReadRoutineProvider {
        path: PathBuf,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ModelProvider for ReadRoutineProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            ProviderDescriptor {
                id: "local-routine-fixture".into(),
                display_name: "Local routine fixture".into(),
                local: true,
                roles: vec![crate::model::ModelRole::Reasoning],
            }
        }

        async fn create_plan(&self, context: PlanningContext) -> CoreResult<ActionGraph> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ActionGraph {
                goal: "Read the authorized notes".into(),
                nodes: vec![ActionNode {
                    proposal: ActionProposal {
                        id: Uuid::new_v4(),
                        task_id: context.task_id,
                        action: Action::ReadFile {
                            path: self.path.clone(),
                            max_bytes: 1024,
                        },
                        expected_outcome: ExpectedOutcome::UserAnswered,
                        target_resource: self.path.to_string_lossy().into_owned(),
                        provenance: Provenance::model(Vec::new()),
                        metadata: BTreeMap::new(),
                    },
                    depends_on: BTreeSet::new(),
                }],
            })
        }

        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!("the one-step fixture needs no replan")
        }
    }

    #[tokio::test]
    async fn reviewed_local_routines_need_verified_examples_and_fresh_run_scope() {
        use sage_protocol::sage::ipc::v2::WorkflowCommand;

        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let path = root.join("routine-notes.txt");
        std::fs::write(&path, "verified routine fixture").unwrap();
        let provider = Arc::new(ReadRoutineProvider {
            path: path.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let core = SageCore::new(CoreConfig::for_test(data.path()), provider.clone()).unwrap();
        core.workflow_command(WorkflowCommand {
            operation: "configure_learning".into(),
            json: r#"{"enabled":true}"#.into(),
            ..Default::default()
        })
        .await
        .unwrap();

        let request = "review the project notes";
        let scope = crate::contracts::ResourceScope {
            root,
            effects: BTreeSet::from([crate::contracts::Effect::Read]),
        };
        let mut observed_action_ids = BTreeSet::new();
        for sample in 0..3 {
            // "please" is a superficial variant; it remains a single exact
            // locally observed request alias.
            let observed_request = if sample == 2 {
                "please review the project notes"
            } else {
                request
            };
            let task_id = core
                .submit_scoped(
                    observed_request.into(),
                    None,
                    false,
                    None,
                    vec![scope.clone()],
                )
                .await
                .unwrap();
            let task = completed(&core, task_id).await;
            assert_eq!(
                task.status,
                TaskStatus::Succeeded,
                "{:?}",
                task.final_outcome
            );
            assert!(task.actions.values().any(|action| {
                matches!(action.proposal.action, Action::ReadFile { .. })
                    && action.status == ActionStatus::Succeeded
            }));
            observed_action_ids.extend(task.actions.keys().copied());
        }
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 3);

        let snapshot = core.workflow_snapshot().unwrap();
        let routine = snapshot["routines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["ready"] == true)
            .expect("three verified runs should surface a reviewable routine");
        assert_eq!(routine["verified_runs"], 3);
        assert_eq!(routine["requests"].as_array().unwrap().len(), 1);
        let routine_id = routine["id"].as_str().unwrap().to_owned();
        let review_digest = routine["review_digest"].as_str().unwrap().to_owned();
        core.workflow_command(WorkflowCommand {
            operation: "review_routine".into(),
            id: routine_id.clone(),
            json: serde_json::json!({"digest": review_digest}).to_string(),
            ..Default::default()
        })
        .await
        .unwrap();

        if std::env::var_os("SAGE_BENCH_ROUTINE_LOOKUP").is_some() {
            let mut samples = Vec::with_capacity(10_000);
            for index in 0..10_500 {
                let start = std::time::Instant::now();
                let found = core
                    .store
                    .compiled_routine(std::hint::black_box(request))
                    .unwrap();
                assert_eq!(
                    found.as_ref().map(|(id, _)| id.as_str()),
                    Some(routine_id.as_str())
                );
                std::hint::black_box(found);
                if index >= 500 {
                    samples.push(start.elapsed().as_nanos());
                }
            }
            samples.sort_unstable();
            println!(
                "reviewed_routine_lookup samples={} p50_ns={} p95_ns={} p99_ns={}; excludes UI, IPC, folder resolution, approval, broker, and effects",
                samples.len(),
                samples[5_000],
                samples[9_500],
                samples[9_900]
            );
        }

        // This provider can plan only by incrementing its fixture counter.
        // The unchanged counter proves the approved local pattern bypassed it.
        let reused = core
            .submit_scoped(request.into(), None, false, None, vec![scope])
            .await
            .unwrap();
        let reused_task = completed(&core, reused).await;
        assert_eq!(reused_task.status, TaskStatus::Succeeded);
        assert_eq!(
            reused_task.compiled_routine.as_deref(),
            Some(routine_id.as_str())
        );
        assert!(
            reused_task
                .actions
                .keys()
                .all(|id| !observed_action_ids.contains(id))
        );
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(
            core.workflow_snapshot().unwrap()["routines"][0]["verified_runs"],
            3
        );

        // A reviewed action template carries no resource grant. Without a
        // fresh folder scope, the same request pauses at the normal approval
        // gate instead of silently reusing the examples' access.
        let pending = core.submit_task(request).await.unwrap();
        let pending_approval = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(approval) = core
                    .snapshot(true)
                    .await
                    .pending_approvals
                    .into_iter()
                    .find(|approval| approval.task_id == pending)
                {
                    break approval;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("learned routine must ask for new access");
        assert!(!pending_approval.explanation.is_empty());
        assert_eq!(
            core.get_task(pending)
                .await
                .unwrap()
                .compiled_routine
                .as_deref(),
            Some(routine_id.as_str())
        );

        let malformed = core
            .workflow_command(WorkflowCommand {
                operation: "configure_learning".into(),
                json: "{".into(),
                ..Default::default()
            })
            .await;
        assert!(malformed.is_err());
        assert!(core.get_task(pending).await.unwrap().status.is_active());
        core.workflow_command(WorkflowCommand {
            operation: "configure_learning".into(),
            json: r#"{"enabled":true}"#.into(),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(core.get_task(pending).await.unwrap().status.is_active());
        core.workflow_command(WorkflowCommand {
            operation: "configure_learning".into(),
            json: r#"{"enabled":false}"#.into(),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(
            completed(&core, pending).await.status,
            TaskStatus::Cancelled
        );
        core.workflow_command(WorkflowCommand {
            operation: "forget_routine".into(),
            id: routine_id,
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(
            core.workflow_snapshot().unwrap()["routines"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    struct CacheFileParser(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl crate::document_cache::DocumentParser for CacheFileParser {
        async fn parse(
            &self,
            format: crate::document_worker_process::DocumentFormat,
            bytes: Vec<u8>,
        ) -> CoreResult<crate::document_worker_process::DocumentExtraction> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::document_worker_process::DocumentExtraction {
                version: 1,
                format,
                source_sha256: format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&bytes)),
                complete: true,
                ocr_pages: Vec::new(),
                sections: vec![crate::document_worker_process::DocumentSection {
                    location: "paragraph:1".into(),
                    text: String::from_utf8(bytes).unwrap(),
                    region: None,
                }],
            })
        }
    }

    struct CacheFileModel(std::path::PathBuf);

    #[async_trait]
    impl ModelProvider for CacheFileModel {
        fn descriptor(&self) -> ProviderDescriptor {
            ProviderDescriptor {
                id: "cache-file-fixture".into(),
                display_name: "Cache fixture".into(),
                local: true,
                roles: vec![crate::model::ModelRole::Reasoning],
            }
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            if context.results.is_empty() {
                Ok(proposal_turn(
                    context.planning.task_id,
                    Action::ReadFile {
                        path: self.0.clone(),
                        max_bytes: 1024,
                    },
                ))
            } else {
                Ok(ModelTurn::Answer("Fixture read finished".into()))
            }
        }
    }

    fn cached_file_core(
        data: &std::path::Path,
        file: &std::path::Path,
    ) -> (Arc<SageCore>, Arc<CacheFileParser>) {
        let parser = Arc::new(CacheFileParser(std::sync::atomic::AtomicUsize::new(0)));
        let documents = crate::document_cache::DocumentCache::for_test(parser.clone());
        let mut core = SageCore::new(
            CoreConfig::for_test(data),
            Arc::new(CacheFileModel(file.to_path_buf())),
        )
        .unwrap();
        let mutable = Arc::get_mut(&mut core).unwrap();
        let native = NativeExecutor::new(
            mutable.config.recovery_dir.clone(),
            mutable.adapters.clone(),
            mutable.files.clone(),
            mutable.store.clone(),
        )
        .with_document_cache(documents.clone());
        mutable.broker.register(Arc::new(native));
        mutable.documents = documents;
        (core, parser)
    }

    async fn cached_scoped_read(core: &Arc<SageCore>, root: &std::path::Path) -> Task {
        let id = core
            .submit_scoped(
                "Inspect the fixture report".into(),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root: root.to_path_buf(),
                    effects: BTreeSet::from([crate::contracts::Effect::Read]),
                }],
            )
            .await
            .unwrap();
        let task = completed(core, id).await;
        assert_eq!(
            task.status,
            TaskStatus::Succeeded,
            "{:?}",
            task.final_outcome
        );
        assert_eq!(task.completed_count(), 1);
        task
    }

    #[tokio::test]
    async fn document_cache_core_rechecks_current_file_bytes_and_cannot_bypass_read_approval() {
        let state = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let file = root.join("fixture.docx");
        std::fs::write(&file, "first cache body").unwrap();
        let (core, parser) = cached_file_core(state.path(), &file);
        let first = cached_scoped_read(&core, &root).await;
        cached_scoped_read(&core, &root).await;
        assert_eq!(parser.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(core.document_cache_stats().hits, 1);
        assert!(
            serde_json::to_string(&first.tool_results)
                .unwrap()
                .contains("first cache body")
        );
        let id = core
            .submit_task("Inspect the fixture report")
            .await
            .unwrap();
        let approval = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(approval) = core
                    .snapshot(true)
                    .await
                    .pending_approvals
                    .into_iter()
                    .find(|item| item.task_id == id)
                {
                    break approval;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        core.resolve_approval(
            approval.approval_id,
            id,
            approval.action_id,
            &approval.digest,
            ApprovalResolution::Denied,
        )
        .await
        .unwrap();
        assert_eq!(completed(&core, id).await.completed_count(), 0);
        assert_eq!(
            core.document_cache_stats().hits,
            1,
            "permission must precede cache access"
        );
        std::fs::write(&file, "newer cache body").unwrap();
        let changed = cached_scoped_read(&core, &root).await;
        assert_eq!(parser.0.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            serde_json::to_string(&changed.tool_results)
                .unwrap()
                .contains("newer cache body")
        );
        assert!(
            !serde_json::to_string(&changed.tool_results)
                .unwrap()
                .contains("first cache body")
        );
    }

    #[tokio::test]
    async fn document_cache_core_clears_on_native_memory_disable_and_forgetting() {
        let state = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let file = root.join("fixture.docx");
        std::fs::write(&file, "ephemeral document fixture").unwrap();
        let (core, _) = cached_file_core(state.path(), &file);
        let memory = core.store.remember("Exact fixture memory", Uuid::new_v4()).unwrap();
        cached_scoped_read(&core, &root).await;
        assert_eq!(core.document_cache_stats().retained_entries, 1);
        core.knowledge_command(sage_protocol::sage::ipc::v2::KnowledgeCommand {
            operation: "configure".into(),
            enabled: false,
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(core.document_cache_stats().retained_entries, 0);
        cached_scoped_read(&core, &root).await;
        assert_eq!(core.document_cache_stats().retained_entries, 1);
        core.knowledge_command(sage_protocol::sage::ipc::v2::KnowledgeCommand {
            operation: "delete".into(), id: memory.id.to_string(), ..Default::default()
        }).await.unwrap();
        assert_eq!(core.document_cache_stats().retained_entries, 0);
        assert!(core.store.memories(None, false, 500).unwrap().iter().all(|record| record.id != memory.id));
    }

    struct DependencyPlanFixture {
        drafts: std::sync::Mutex<std::collections::VecDeque<String>>,
        contexts: std::sync::Mutex<Vec<TurnContext>>,
    }

    impl DependencyPlanFixture {
        fn new(drafts: Vec<serde_json::Value>) -> Arc<Self> {
            Arc::new(Self {
                drafts: std::sync::Mutex::new(
                    drafts.into_iter().map(|draft| draft.to_string()).collect(),
                ),
                contexts: std::sync::Mutex::new(Vec::new()),
            })
        }
        fn calls(&self) -> usize {
            self.contexts.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl ModelProvider for DependencyPlanFixture {
        fn descriptor(&self) -> ProviderDescriptor {
            ProviderDescriptor {
                id: "local-dependency-fixture".into(),
                display_name: "Dependency fixture".into(),
                local: true,
                roles: vec![crate::model::ModelRole::Reasoning],
            }
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            let id = context.planning.task_id;
            self.contexts.lock().unwrap().push(context);
            match self.drafts.lock().unwrap().pop_front() {
                Some(draft) => crate::model::parse_turn(&draft, id),
                None => Ok(ModelTurn::Answer("Fixture plan response".into())),
            }
        }
    }

    fn dependency_draft(actions: Vec<serde_json::Value>) -> serde_json::Value {
        json!({"goal":"Perform the fixture sequence","answer":"","actions":actions})
    }

    fn dependency_read(path: &std::path::Path, dependencies: &[usize]) -> serde_json::Value {
        json!({"kind":"read_file","payload":{"path":path,"max_bytes":1024},"depends_on":dependencies})
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn model_proposed_routine_opening_keeps_native_grants_without_an_approval() {
        use sage_protocol::sage::ipc::v2 as wire;
        let data = tempdir().unwrap();
        let provider = DependencyPlanFixture::new(vec![dependency_draft(vec![json!({
            "kind":"open_application", "payload":{"application":"com.apple.Music"}, "depends_on":[]
        })])]);
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            provider.clone(),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let session = Uuid::new_v4().to_string();
        let (mut requests, _cancellations) =
            crate::preparation::tests::native(&core, &session).await;
        let mut music = crate::preparation::tests::target();
        music.identifier = "com.apple.Music".into();
        music.bundle_path = "/System/Applications/Music.app".into();
        let worker_core = core.clone();
        let worker = tokio::spawn(async move {
            let mut dispatches = 0;
            let mut observations = 0;
            while let Some(request) = requests.recv().await {
                if request.operation == "permission_state" {
                    worker_core
                        .adapters
                        .complete(
                            &session,
                            wire::AdapterResult {
                                request_id: request.request_id,
                                success: true,
                                json: json!({"accessibility_allowed":false}).to_string(),
                                ..Default::default()
                            },
                        )
                        .await
                        .unwrap();
                    continue;
                }
                match request.operation.as_str() {
                    "application_identity" => assert!(request.grant.is_none()),
                    "execute" => {
                        dispatches += 1;
                        assert_eq!(request.application_target, Some(music.to_wire()));
                        assert!(request.grant.is_some());
                    }
                    "observe_application" => {
                        observations += 1;
                        assert!(request.grant.is_none());
                    }
                    operation => panic!("unexpected native operation: {operation}"),
                }
                let process = if request.operation == "application_identity" {
                    0
                } else {
                    123
                };
                crate::preparation::tests::reply(
                    &worker_core,
                    &session,
                    &request,
                    music.clone(),
                    process,
                )
                .await;
                if observations == 1 {
                    break;
                }
            }
            (dispatches, observations)
        });
        let id = core
            .submit_task("Please start my music player")
            .await
            .unwrap();
        let task = completed(&core, id).await;
        assert_eq!(task.status, TaskStatus::Succeeded, "{task:?}");
        assert!(task.intent.is_none());
        assert_eq!(task.completed_count(), 1);
        assert_eq!(worker.await.unwrap(), (1, 1));
        assert!(core.snapshot(true).await.pending_approvals.is_empty());
        assert_eq!(provider.calls(), 2);
    }

    #[tokio::test]
    async fn normal_runs_stop_after_the_first_failure_without_a_model_repair_or_alternate_action() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let missing = root.join("missing.txt");
        let alternate = root.join("alternate.txt");
        std::fs::write(&alternate, "must never be used as a replacement").unwrap();
        let provider = DependencyPlanFixture::new(vec![
            dependency_draft(vec![dependency_read(&missing, &[])]),
            dependency_draft(vec![dependency_read(&alternate, &[])]),
        ]);
        let mut configuration = CoreConfig::for_test(data.path());
        configuration.maximum_replans = 0;
        let core = SageCore::new_with_secret_store(
            configuration,
            provider.clone(),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let id = core
            .submit_scoped(
                "Inspect the fixture input".into(),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root,
                    effects: BTreeSet::from([crate::contracts::Effect::Read]),
                }],
            )
            .await
            .unwrap();
        let task = completed(&core, id).await;
        assert_eq!(task.status, TaskStatus::Failed);
        assert_eq!(task.contract.as_ref().unwrap().max_repairs, 0);
        assert_eq!(provider.calls(), 1);
        assert_eq!(task.actions.len(), 1);
        assert_eq!(task.completed_count(), 0);
        assert!(task.actions.values().all(|state| matches!(&state.proposal.action, Action::ReadFile { path, .. } if path == &missing)));
    }

    #[tokio::test]
    async fn result_bound_plan_reuses_full_verified_reads_and_rechecks_after_exact_approval() {
        // Success, denial, artifact removal/expiry and changed result lineage.
        for case in 0..5 {
            let data = tempdir().unwrap();
            let workspace = tempdir().unwrap();
            let root = workspace.path().canonicalize().unwrap();
            let first = root.join("first.txt");
            let second = root.join("second.txt");
            let destination = root.join("report.txt");
            let long_body = format!("{}\nfull input tail", "a".repeat(9_000));
            let second_body = "Second input — café 🙂";
            std::fs::write(&first, &long_body).unwrap();
            std::fs::write(&second, second_body).unwrap();
            std::fs::write(&destination, "original destination").unwrap();
            let expected = format!("Report\n{long_body}\n{second_body}\nEnd");
            let provider = DependencyPlanFixture::new(vec![dependency_draft(vec![
                json!({"kind":"read_file","payload":{"path":first,"max_bytes":20000},"depends_on":[]}),
                dependency_read(&second, &[]),
                json!({"kind":"write_file","payload":{"path":destination,"content":{"parts":[
                    {"kind":"literal","text":"Report\n"}, {"kind":"result_text","action":0},
                    {"kind":"literal","text":"\n"}, {"kind":"result_text","action":1},
                    {"kind":"literal","text":"\nEnd"}
                ]},"overwrite":true},"depends_on":[0,1]}),
                json!({"kind":"read_file","payload":{"path":destination,"max_bytes":20000},"depends_on":[2]}),
            ])]);
            let core = SageCore::new_with_secret_store(
                CoreConfig::for_test(data.path()),
                provider.clone(),
                Arc::new(MemorySecretStore::default()),
            )
            .unwrap();
            let id = core
                .submit_scoped(
                    "Assemble the two fixture texts in the existing report".into(),
                    None,
                    false,
                    None,
                    vec![crate::contracts::ResourceScope {
                        root,
                        effects: BTreeSet::from([
                            crate::contracts::Effect::Read,
                            crate::contracts::Effect::Create,
                        ]),
                    }],
                )
                .await
                .unwrap();
            let approval = timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(approval) = core
                        .snapshot(true)
                        .await
                        .pending_approvals
                        .into_iter()
                        .find(|approval| approval.task_id == id)
                    {
                        break approval;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                provider.calls(),
                1,
                "no second model call between read and final preview"
            );
            assert_eq!(
                std::fs::read_to_string(&destination).unwrap(),
                "original destination"
            );
            assert!(approval.explanation.contains("full input tail"));
            assert!(approval.explanation.contains(second_body));
            let prepared = core.get_task(id).await.unwrap();
            assert_eq!(prepared.completed_count(), 2);
            let writer = &prepared.actions[&approval.action_id].proposal;
            assert!(
                matches!(&writer.action,Action::WriteFile {content,..} if content == &expected)
            );
            assert_eq!(
                approval.digest,
                crate::policy::approval_digest(writer).unwrap()
            );
            assert!(
                prepared
                    .tool_results
                    .iter()
                    .any(|result| result.output["truncated"] == true)
            );
            if (2..=3).contains(&case) {
                core.store.with_connection(|db| {
                    if case == 2 {
                        db.execute("DELETE FROM private_artifacts WHERE task_id=?1",[id.to_string()])?;
                    } else {
                        db.execute("UPDATE private_artifacts SET expires_at='2000-01-01T00:00:00Z' WHERE task_id=?1",[id.to_string()])?;
                    }
                    Ok(())
                }).unwrap();
            }
            if case == 4 {
                core.update_task(id, |task| {
                    task.tool_results[0].observed_at += chrono::Duration::seconds(1);
                    Ok(())
                })
                .await
                .unwrap();
            }
            core.resolve_approval(
                approval.approval_id,
                id,
                approval.action_id,
                &approval.digest,
                if case == 1 {
                    ApprovalResolution::Denied
                } else {
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    }
                },
            )
            .await
            .unwrap();
            let finished = completed(&core, id).await;
            if case == 0 {
                assert_eq!(
                    finished.status,
                    TaskStatus::Succeeded,
                    "{:?}",
                    finished.final_outcome
                );
                assert_eq!(finished.completed_count(), 4);
                assert_eq!(std::fs::read_to_string(&destination).unwrap(), expected);
                assert_eq!(provider.calls(), 2, "one plan plus final answer");
                let result = finished
                    .tool_results
                    .iter()
                    .find(|result| result.action_id == approval.action_id)
                    .unwrap();
                assert_eq!(result.verdict, crate::contracts::Verdict::Confirmed);
                assert_eq!(
                    result.label.source_ids.len(),
                    3,
                    "write retains both input labels"
                );
                let skill = core
                    .store
                    .capture_skill(&finished, "Assemble fixture texts")
                    .unwrap();
                let sink = skill
                    .graph
                    .nodes
                    .iter()
                    .find(|node| matches!(node.proposal.action, Action::WriteFile { .. }))
                    .unwrap();
                assert!(
                    matches!(&sink.proposal.action,Action::WriteFile {content,..} if content.is_empty())
                );
                assert!(
                    !serde_json::to_string(&skill.graph)
                        .unwrap()
                        .contains("full input tail")
                );
                assert!(
                    skill
                        .preview()
                        .unwrap()
                        .contains("newly verified text reads")
                );
                assert!(skill.preview().unwrap().contains("Full text from step"));
                assert!(skill.preview().unwrap().contains("Text: \"Report\\n\""));
                let review_preview = skill.preview().unwrap();
                let write_position = review_preview
                    .find(&format!("Replace {}", destination.display()))
                    .unwrap();
                assert!(review_preview.find(first.to_str().unwrap()).unwrap() < write_position);
                assert!(review_preview.find(second.to_str().unwrap()).unwrap() < write_position);
                core.workflow_command(sage_protocol::sage::ipc::v2::WorkflowCommand {
                    operation: "review_skill".into(),
                    id: skill.id.to_string(),
                    json: json!({"digest":skill.digest().unwrap()}).to_string(),
                    ..Default::default()
                })
                .await
                .unwrap();
                assert!(core.store.skill(skill.id).unwrap().unwrap().is_reviewed());
                let workflow = crate::workflows::Workflow {
                    id: Uuid::new_v4(),
                    name: "Assemble current fixture inputs".into(),
                    skill_ids: vec![skill.id],
                    skill_arguments: BTreeMap::new(),
                    enabled: true,
                };
                core.store.save_workflow(&workflow).unwrap();
                std::fs::write(&first, "new current input").unwrap();
                let rerun = core
                    .submit_scoped(
                        "Run the reviewed fixture recipe".into(),
                        None,
                        false,
                        Some(
                            core.store
                                .workflow_graph(workflow.id, Uuid::new_v4())
                                .unwrap(),
                        ),
                        prepared.contract.as_ref().unwrap().resources.clone(),
                    )
                    .await
                    .unwrap();
                let next_approval = timeout(Duration::from_secs(10), async {
                    loop {
                        if let Some(approval) = core
                            .snapshot(true)
                            .await
                            .pending_approvals
                            .into_iter()
                            .find(|approval| approval.task_id == rerun)
                        {
                            break approval;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert_ne!(next_approval.action_id, approval.action_id);
                assert!(next_approval.explanation.contains("new current input"));
                assert!(!next_approval.explanation.contains("full input tail"));
                core.resolve_approval(
                    next_approval.approval_id,
                    rerun,
                    next_approval.action_id,
                    &next_approval.digest,
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    },
                )
                .await
                .unwrap();
                let rerun = completed(&core, rerun).await;
                assert_eq!(
                    rerun.status,
                    TaskStatus::Succeeded,
                    "{:?}",
                    rerun.final_outcome
                );
                assert_eq!(rerun.completed_count(), 4);
                assert_eq!(
                    std::fs::read_to_string(&destination).unwrap(),
                    format!("Report\nnew current input\n{second_body}\nEnd")
                );
                assert_eq!(provider.calls(), 2, "reviewed recipe uses no model");
                wait_for_run_owner_release(&core, rerun.id).await;
                core.undo_last_action(rerun.id, rerun.rollback_action_id.unwrap())
                    .await
                    .unwrap();
                assert_eq!(std::fs::read_to_string(&destination).unwrap(), expected);
                assert_eq!(
                    core.get_task(rerun.id).await.unwrap().undo.unwrap().phase,
                    crate::domain::UndoPhase::Verified
                );
            } else {
                assert_ne!(finished.status, TaskStatus::Succeeded);
                assert_eq!(finished.completed_count(), 2);
                assert_eq!(
                    std::fs::read_to_string(&destination).unwrap(),
                    "original destination"
                );
                assert_eq!(
                    provider.calls(),
                    if case == 3 { 2 } else { 1 },
                    "only an expired source may return to planning after definite pre-dispatch failure"
                );
                assert!(
                    !finished
                        .tool_results
                        .iter()
                        .any(|result| result.tool == "write_file")
                );
            }
        }
    }

    #[tokio::test]
    async fn dependency_plan_runs_a_verified_file_chain_without_intermediate_model_calls() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let folder = root.join("report");
        let destination = folder.join("summary.txt");
        let input = root.join("input.txt");
        std::fs::write(&input, "independent fixture input").unwrap();
        let provider = DependencyPlanFixture::new(vec![dependency_draft(vec![
            json!({"kind":"create_folder","payload":{"path":folder},"depends_on":[]}),
            json!({"kind":"write_file","payload":{"path":destination,"content":"verified planned output","overwrite":false},"depends_on":[0]}),
            dependency_read(&input, &[]),
            dependency_read(&destination, &[1, 2]),
        ])]);
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            provider.clone(),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let id = core
            .submit_scoped(
                "Prepare the fixture output and inspect both inputs".into(),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root,
                    effects: BTreeSet::from([
                        crate::contracts::Effect::Read,
                        crate::contracts::Effect::Create,
                    ]),
                }],
            )
            .await
            .unwrap();
        let task = completed(&core, id).await;
        assert_eq!(
            task.status,
            TaskStatus::Succeeded,
            "{:?}",
            task.final_outcome
        );
        assert_eq!(task.completed_count(), 4);
        assert_eq!(
            provider.calls(),
            2,
            "one plan and one final answer; no per-step model round trips"
        );
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "verified planned output"
        );
        assert_eq!(task.tool_results.len(), 4);
        assert!(
            task.tool_results
                .iter()
                .all(|result| result.verdict == crate::contracts::Verdict::Confirmed)
        );
        assert!(core.snapshot(true).await.pending_approvals.is_empty());
        let contexts = provider.contexts.lock().unwrap();
        assert_eq!(contexts[0].planning.current_state["remaining_steps"], 32);
        assert_eq!(contexts[1].planning.current_state["remaining_steps"], 28);
        assert_eq!(
            contexts[1].planning.current_state["plan_progress"]["verified"],
            4
        );
    }

    #[tokio::test]
    async fn dependency_plan_retires_a_failed_prerequisite_cone_before_replanning() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let input = root.join("input.txt");
        let missing = root.join("missing.txt");
        let never_write = root.join("must-not-be-created.txt");
        std::fs::write(&input, "retained independent work").unwrap();
        let provider = DependencyPlanFixture::new(vec![dependency_draft(vec![
            dependency_read(&missing, &[]),
            json!({"kind":"write_file","payload":{"path":never_write,"content":"must not run","overwrite":false},"depends_on":[0]}),
            dependency_read(&never_write, &[1]),
            dependency_read(&input, &[]),
        ])]);
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            provider.clone(),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let id = core
            .submit_scoped(
                "Inspect the fixture prerequisite and prepare its output".into(),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root,
                    effects: BTreeSet::from([
                        crate::contracts::Effect::Read,
                        crate::contracts::Effect::Create,
                    ]),
                }],
            )
            .await
            .unwrap();
        let task = completed(&core, id).await;
        assert_eq!(task.status, TaskStatus::Partial, "{:?}", task.final_outcome);
        assert!(!never_write.exists());
        assert_eq!(provider.calls(), 2);
        let descendants = task
            .actions
            .values()
            .filter(|state| {
                matches!(&state.proposal.action,
            Action::WriteFile { path, .. } | Action::ReadFile { path, .. } if path == &never_write)
            })
            .collect::<Vec<_>>();
        assert_eq!(descendants.len(), 2);
        assert!(
            descendants
                .iter()
                .all(|state| state.status == ActionStatus::Skipped && state.attempts == 0)
        );
        let contexts = provider.contexts.lock().unwrap();
        assert_eq!(
            contexts[1].planning.current_state["plan_progress"]["pending"],
            0
        );
        assert_eq!(
            contexts[1].planning.current_state["plan_progress"]["failed_or_skipped"],
            3
        );
        assert_eq!(
            contexts[1].planning.current_state["plan_progress"]["verified"],
            1
        );
    }

    #[tokio::test]
    async fn dependency_plan_approval_denial_and_stop_prevent_every_unstarted_effect() {
        for stop in [false, true] {
            let data = tempdir().unwrap();
            let workspace = tempdir().unwrap();
            let destination = workspace
                .path()
                .canonicalize()
                .unwrap()
                .join("needs-approval.txt");
            let provider = DependencyPlanFixture::new(vec![dependency_draft(vec![
                json!({"kind":"write_file","payload":{"path":destination,"content":"not authorized yet","overwrite":false},"depends_on":[]}),
                dependency_read(&destination, &[0]),
            ])]);
            let core = SageCore::new_with_secret_store(
                CoreConfig::for_test(data.path()),
                provider.clone(),
                Arc::new(MemorySecretStore::default()),
            )
            .unwrap();
            let id = core
                .submit_task("Prepare the fixture at the reviewed destination")
                .await
                .unwrap();
            let approval = timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(approval) = core
                        .snapshot(true)
                        .await
                        .pending_approvals
                        .into_iter()
                        .find(|approval| approval.task_id == id)
                    {
                        break approval;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(!destination.exists());
            if stop {
                core.control_task(id, TaskStatus::Cancelled).await.unwrap();
            } else {
                core.resolve_approval(
                    approval.approval_id,
                    id,
                    approval.action_id,
                    &approval.digest,
                    ApprovalResolution::Denied,
                )
                .await
                .unwrap();
            }
            let task = completed(&core, id).await;
            assert_eq!(
                task.status,
                if stop {
                    TaskStatus::Cancelled
                } else {
                    TaskStatus::Failed
                }
            );
            assert_eq!(provider.calls(), 1);
            assert!(!destination.exists());
            assert_eq!(task.completed_count(), 0);
            assert!(
                task.actions
                    .values()
                    .filter(|state| matches!(state.proposal.action, Action::ReadFile { .. }))
                    .all(|state| state.attempts == 0)
            );
            assert!(
                core.resolve_approval(
                    approval.approval_id,
                    id,
                    approval.action_id,
                    &approval.digest,
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false
                    }
                )
                .await
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn dependency_plan_read_successors_pipeline_before_an_unrelated_read_finishes() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let paths: Vec<_> = ["a", "b", "c", "d"].map(|name| root.join(name)).into();
        for path in &paths {
            std::fs::write(path, "pipeline fixture").unwrap();
        }
        let provider = DependencyPlanFixture::new(vec![dependency_draft(vec![
            dependency_read(&paths[0], &[]),
            dependency_read(&paths[1], &[]),
            dependency_read(&paths[2], &[]),
            dependency_read(&paths[3], &[0, 1]),
        ])]);
        let observer = Arc::new(PipelineObserver {
            inner: crate::observation::DeterministicObserver,
            blocked: paths[2].clone(),
            dependent: paths[3].clone(),
            entered: Notify::new(),
            release: Notify::new(),
            successor: Notify::new(),
        });
        let mut core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            provider.clone(),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        Arc::get_mut(&mut core).unwrap().observer = observer.clone();
        let id = core
            .submit_scoped(
                "Inspect the fixture prerequisite graph".into(),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root,
                    effects: BTreeSet::from([crate::contracts::Effect::Read]),
                }],
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(8), observer.entered.notified())
            .await
            .unwrap();
        timeout(Duration::from_secs(8), observer.successor.notified())
            .await
            .expect("the ready successor must not wait for unrelated work");
        let task = core.get_task(id).await.unwrap();
        assert!(task.actions.values().any(|state| matches!(&state.proposal.action, Action::ReadFile { path, .. } if path == &paths[2]) && state.status == ActionStatus::Verifying));
        assert_eq!(provider.calls(), 1);
        observer.release.notify_one();
        assert_eq!(completed(&core, id).await.completed_count(), 4);
        assert_eq!(provider.calls(), 2);
    }

    #[tokio::test]
    async fn dependency_plan_cannot_reset_the_run_budget_or_partially_dispatch_an_oversized_turn() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let input = root.join("input.txt");
        let destination = root.join("over-budget.txt");
        std::fs::write(&input, "budget fixture").unwrap();
        let provider = DependencyPlanFixture::new(vec![
            dependency_draft((0..31).map(|_| dependency_read(&input, &[])).collect()),
            dependency_draft(vec![
                json!({"kind":"write_file","payload":{"path":destination,"content":"over budget","overwrite":false},"depends_on":[]}),
                dependency_read(&destination, &[0]),
            ]),
        ]);
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            provider.clone(),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let id = core
            .submit_scoped(
                "Inspect the fixture inputs within the run budget".into(),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root,
                    effects: BTreeSet::from([
                        crate::contracts::Effect::Read,
                        crate::contracts::Effect::Create,
                    ]),
                }],
            )
            .await
            .unwrap();
        let task = completed(&core, id).await;
        assert_eq!(task.status, TaskStatus::Interrupted);
        assert!(task.budget_exhausted);
        assert_eq!(task.actions.len(), 31);
        assert_eq!(task.completed_count(), 31);
        assert!(!destination.exists());
        assert_eq!(provider.calls(), 2);
        assert_eq!(
            provider.contexts.lock().unwrap()[1].planning.current_state["remaining_steps"],
            1
        );
    }

    struct BranchingRoutineProvider {
        shared: PathBuf,
        summary: PathBuf,
        brief: PathBuf,
        memo: PathBuf,
        plans: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ModelProvider for BranchingRoutineProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            ProviderDescriptor {
                id: "local-branch-fixture".into(),
                display_name: "Local branch fixture".into(),
                local: true,
                roles: vec![crate::model::ModelRole::Reasoning],
            }
        }

        async fn create_plan(&self, context: PlanningContext) -> CoreResult<ActionGraph> {
            self.plans.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let shared_id = Uuid::new_v4();
            let branch_id = Uuid::new_v4();
            let branch = if context.user_request.contains("summary") {
                self.summary.clone()
            } else if context.user_request.contains("memo") {
                self.memo.clone()
            } else {
                self.brief.clone()
            };
            let node = |id, path: PathBuf, depends_on| ActionNode {
                proposal: ActionProposal {
                    id,
                    task_id: context.task_id,
                    action: Action::ReadFile {
                        path: path.clone(),
                        max_bytes: 1024,
                    },
                    expected_outcome: ExpectedOutcome::UserAnswered,
                    target_resource: path.to_string_lossy().into_owned(),
                    provenance: Provenance::model(Vec::new()),
                    metadata: BTreeMap::new(),
                },
                depends_on,
            };
            Ok(ActionGraph {
                goal: "Prepare the requested document".into(),
                nodes: vec![
                    node(shared_id, self.shared.clone(), BTreeSet::new()),
                    node(branch_id, branch, BTreeSet::from([shared_id])),
                ],
            })
        }

        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!("the verified branch fixture does not need repair")
        }
    }

    #[tokio::test]
    async fn reviewed_patterns_synthesize_a_multi_branch_prefix_skill_and_forget_its_sources() {
        use sage_protocol::sage::ipc::v2::WorkflowCommand;

        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let shared = root.join("shared.txt");
        let summary = root.join("summary.txt");
        let brief = root.join("brief.txt");
        let memo = root.join("memo.txt");
        std::fs::write(&shared, "shared verified step").unwrap();
        std::fs::write(&summary, "summary branch").unwrap();
        std::fs::write(&brief, "brief branch").unwrap();
        std::fs::write(&memo, "memo branch").unwrap();
        let provider = Arc::new(BranchingRoutineProvider {
            shared: shared.clone(),
            summary,
            brief,
            memo,
            plans: std::sync::atomic::AtomicUsize::new(0),
        });
        let core = SageCore::new(CoreConfig::for_test(data.path()), provider.clone()).unwrap();
        let scope = crate::contracts::ResourceScope {
            root,
            effects: BTreeSet::from([crate::contracts::Effect::Read]),
        };
        core.workflow_command(WorkflowCommand {
            operation: "configure_learning".into(),
            json: r#"{"enabled":true}"#.into(),
            ..Default::default()
        })
        .await
        .unwrap();

        for (request, expected_suffix) in [
            ("prepare the monthly summary", "summary"),
            ("prepare the customer brief", "brief"),
            ("prepare the quarterly memo", "memo"),
        ] {
            for _ in 0..3 {
                let id = core
                    .submit_scoped(request.into(), None, false, None, vec![scope.clone()])
                    .await
                    .unwrap();
                let task = completed(&core, id).await;
                assert_eq!(
                    task.status,
                    TaskStatus::Succeeded,
                    "{:?}",
                    task.final_outcome
                );
                assert!(
                    task.final_outcome
                        .as_deref()
                        .unwrap_or_default()
                        .contains(expected_suffix)
                );
            }
        }
        assert_eq!(provider.plans.load(std::sync::atomic::Ordering::SeqCst), 9);

        let workflows = core.workflow_snapshot().unwrap();
        let candidates = workflows["routines"].as_array().unwrap();
        for routine in candidates {
            core.workflow_command(WorkflowCommand {
                operation: "review_routine".into(),
                id: routine["id"].as_str().unwrap().into(),
                json: serde_json::json!({"digest": routine["review_digest"]}).to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        }
        let family = core.workflow_snapshot().unwrap()["routine_families"]
            .as_array()
            .unwrap()
            .iter()
            .find(|family| {
                family["shared_steps"]
                    .as_array()
                    .is_some_and(|steps| steps.len() == 1)
            })
            .cloned()
            .expect("reviewed branches should expose their stable first step");
        assert_eq!(family["verified_runs"], 9);
        assert_eq!(family["branches"].as_array().unwrap().len(), 3);
        assert!(family["branches"].as_array().unwrap().iter().all(|branch| {
            branch["next_steps"]
                .as_array()
                .is_some_and(|steps| steps.len() == 1)
        }));
        core.workflow_command(WorkflowCommand {
            operation: "synthesize_skill".into(),
            id: family["id"].as_str().unwrap().into(),
            name: "Shared document preparation".into(),
            json: serde_json::json!({"digest": family["review_digest"]}).to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
        let draft = core
            .store
            .skills()
            .unwrap()
            .into_iter()
            .find(|skill| !skill.synthesized_from.is_empty())
            .expect("synthesis should save a reviewable skill draft");
        assert!(!draft.enabled);
        assert_eq!(draft.graph.nodes.len(), 1);
        assert_eq!(
            draft.graph.nodes[0].proposal.action,
            Action::ReadFile {
                path: shared.clone(),
                max_bytes: 1024
            }
        );

        let stale_digest = draft.digest().unwrap();
        core.workflow_command(WorkflowCommand {
            operation: "review_skill".into(),
            id: draft.id.to_string(),
            json: serde_json::json!({"digest": stale_digest}).to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
        let reviewed = core.store.skill(draft.id).unwrap().unwrap();
        assert!(reviewed.is_reviewed());
        let workflow = crate::workflows::Workflow {
            id: Uuid::new_v4(),
            name: "Shared preparation".into(),
            skill_ids: vec![draft.id],
            skill_arguments: BTreeMap::new(),
            enabled: true,
        };
        core.store.save_workflow(&workflow).unwrap();

        // Run the skill through its normal workflow command. It obtains a
        // fresh approval and is still brokered and verified without planning.
        core.workflow_command(WorkflowCommand {
            operation: "run_workflow".into(),
            id: workflow.id.to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
        let (run, approval) = timeout(Duration::from_secs(3), async {
            loop {
                let snapshot = core.snapshot(true).await;
                if let Some(approval) = snapshot.pending_approvals.first() {
                    let task = snapshot
                        .tasks
                        .iter()
                        .find(|task| task.id == approval.task_id)
                        .expect("approval belongs to a visible task");
                    if task.synthesized_skill_sources == reviewed.synthesized_from {
                        break (task.id, approval.clone());
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        core.resolve_approval(
            approval.approval_id,
            run,
            approval.action_id,
            &approval.digest,
            ApprovalResolution::Approved {
                native_authentication_satisfied: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(completed(&core, run).await.status, TaskStatus::Succeeded);
        assert_eq!(provider.plans.load(std::sync::atomic::Ordering::SeqCst), 9);

        core.workflow_command(WorkflowCommand {
            operation: "configure_learning".into(),
            json: r#"{"enabled":false}"#.into(),
            ..Default::default()
        })
        .await
        .unwrap();
        let paused = core.workflow_snapshot().unwrap();
        assert_eq!(paused["skills"][0]["source_paused"], true);
        assert_eq!(paused["workflows"][0]["enabled"], false);
        assert!(
            core.workflow_command(WorkflowCommand {
                operation: "run_skill".into(),
                id: draft.id.to_string(),
                ..Default::default()
            })
            .await
            .is_err()
        );
        core.workflow_command(WorkflowCommand {
            operation: "configure_learning".into(),
            json: r#"{"enabled":true}"#.into(),
            ..Default::default()
        })
        .await
        .unwrap();

        let source_routine = reviewed.synthesized_from[0].clone();
        core.workflow_command(WorkflowCommand {
            operation: "run_skill".into(),
            id: draft.id.to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
        let (pending_run, _) = timeout(Duration::from_secs(3), async {
            loop {
                let snapshot = core.snapshot(true).await;
                if let Some(task) = snapshot.tasks.iter().find(|task| {
                    task.status.is_active()
                        && task.synthesized_skill_sources == reviewed.synthesized_from
                }) && snapshot
                    .pending_approvals
                    .iter()
                    .any(|approval| approval.task_id == task.id)
                {
                    break (task.id, ());
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        core.workflow_command(WorkflowCommand {
            operation: "forget_routine".into(),
            id: source_routine.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(
            completed(&core, pending_run).await.status,
            TaskStatus::Cancelled
        );
        assert!(core.store.skill(draft.id).unwrap().is_none());
        assert!(!core.store.workflow(workflow.id).unwrap().unwrap().enabled);
        let remaining_families = core.workflow_snapshot().unwrap()["routine_families"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(remaining_families.len(), 1);
        let remaining_branches = remaining_families[0]["branches"].as_array().unwrap();
        assert_eq!(remaining_branches.len(), 2);
        assert!(
            remaining_branches
                .iter()
                .all(|branch| branch["routine_id"] != source_routine)
        );
    }

    struct PipelineObserver {
        inner: crate::observation::DeterministicObserver,
        blocked: PathBuf,
        dependent: PathBuf,
        entered: Notify,
        release: Notify,
        successor: Notify,
    }
    #[async_trait]
    impl Observer for PipelineObserver {
        async fn observe(
            &self,
            proposal: &ActionProposal,
            receipt: &ExecutionReceipt,
        ) -> CoreResult<crate::observation::Observation> {
            if matches!(&proposal.action, Action::ReadFile { path, .. } if path == &self.blocked) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            let observation = self.inner.observe(proposal, receipt).await?;
            if matches!(&proposal.action, Action::ReadFile { path, .. } if path == &self.dependent)
            {
                self.successor.notify_one();
            }
            Ok(observation)
        }
    }

    #[tokio::test]
    async fn pipeline_starts_d_after_a_and_b_while_c_is_still_running() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let paths: Vec<_> = ["a", "b", "c", "d"].map(|name| root.join(name)).into();
        for path in &paths {
            std::fs::write(path, path.to_string_lossy().as_bytes()).unwrap();
        }
        let observer = Arc::new(PipelineObserver {
            inner: crate::observation::DeterministicObserver,
            blocked: paths[2].clone(),
            dependent: paths[3].clone(),
            entered: Notify::new(),
            release: Notify::new(),
            successor: Notify::new(),
        });
        let mut core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        Arc::get_mut(&mut core).unwrap().observer = observer.clone();
        let request = paths
            .iter()
            .map(|p| format!("read \"{}\"", p.display()))
            .collect::<Vec<_>>()
            .join(" and ");
        let mut graph = crate::intent::compile(&request, &[])
            .unwrap()
            .graph(Uuid::new_v4(), "Pipeline real reads".into());
        graph.nodes[3].depends_on =
            BTreeSet::from([graph.nodes[0].proposal.id, graph.nodes[1].proposal.id]);
        let id = core
            .submit_scoped(
                "Pipeline real reads".into(),
                None,
                false,
                Some(graph),
                vec![crate::contracts::ResourceScope {
                    root,
                    effects: BTreeSet::from([crate::contracts::Effect::Read]),
                }],
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(8), observer.entered.notified())
            .await
            .unwrap();
        timeout(Duration::from_secs(8), observer.successor.notified())
            .await
            .expect("D must not wait for C");
        let snapshot = core.get_task(id).await.unwrap();
        assert!(snapshot.actions.values().any(|state| matches!(&state.proposal.action, Action::ReadFile { path, .. } if path == &paths[2]) && state.status == ActionStatus::Verifying));
        observer.release.notify_one();
        let task = completed(&core, id).await;
        assert_eq!(
            task.status,
            TaskStatus::Succeeded,
            "{:?}",
            task.final_outcome
        );
        assert_eq!(task.completed_count(), 4);
    }

    #[tokio::test]
    async fn correction_replaces_running_intent_without_waiting_for_old_work_and_retries_once() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let old_path = root.join("old");
        let new_path = root.join("new");
        std::fs::write(&old_path, "old data").unwrap();
        std::fs::write(&new_path, "replacement data").unwrap();
        let observer = Arc::new(PipelineObserver {
            inner: crate::observation::DeterministicObserver,
            blocked: old_path.clone(),
            dependent: new_path.clone(),
            entered: Notify::new(),
            release: Notify::new(),
            successor: Notify::new(),
        });
        let mut core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        Arc::get_mut(&mut core).unwrap().observer = observer.clone();
        let old = core
            .submit_scoped(
                format!("read \"{}\"", old_path.display()),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root,
                    effects: BTreeSet::from([crate::contracts::Effect::Read]),
                }],
            )
            .await
            .unwrap();
        // This bounds cold storage/filesystem startup; the test's behavioral
        // assertion is that replacement completes before the old read is released.
        timeout(Duration::from_secs(8), observer.entered.notified())
            .await
            .unwrap();
        let conversation = core.get_task(old).await.unwrap().conversation_id;
        let request = sage_protocol::sage::ipc::v2::SubmitTask {
            text: format!("read \"{}\"", new_path.display()),
            supersedes_task_id: old.to_string(),
            conversation_id: conversation.unwrap().to_string(),
            ..Default::default()
        };
        let key =
            crate::commands::SubmissionKey::for_request(&Uuid::new_v4().to_string(), &request)
                .unwrap();
        assert!(
            core.supersede_receipted(
                old,
                request.text.clone(),
                Some(Uuid::new_v4()),
                vec![],
                key.clone()
            )
            .await
            .is_err()
        );
        assert!(core.get_task(old).await.unwrap().status.is_active());
        let new = core
            .supersede_receipted(old, request.text.clone(), conversation, vec![], key.clone())
            .await
            .unwrap();
        let finished = completed(&core, new).await;
        assert_eq!(
            finished.status,
            TaskStatus::Succeeded,
            "{:?}",
            finished.final_outcome
        );
        assert!(finished.final_outcome.unwrap().contains("replacement data"));
        assert_eq!(
            new, old,
            "A local correction keeps the run and its evidence"
        );
        let revised = core.get_task(old).await.unwrap();
        assert_eq!(revised.intent.as_ref().unwrap().revision, 2);
        assert_eq!(revised.intent.as_ref().unwrap().retired.len(), 1);
        assert!(
            revised
                .actions
                .values()
                .any(|state| state.status == ActionStatus::Skipped)
        );
        let retried = core
            .supersede_receipted(old, request.text, conversation, vec![], key)
            .await
            .unwrap();
        assert_eq!(retried, new);
        assert_eq!(core.snapshot(true).await.tasks.len(), 1);
    }

    #[tokio::test]
    async fn intent_revision_keeps_completed_creation_and_inflight_read_without_restarting_them() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let folder = root.join("created-once");
        let b = root.join("b");
        let c = root.join("c");
        let d = root.join("d");
        for (path, text) in [(&b, "retained B"), (&c, "retired C"), (&d, "new D")] {
            std::fs::write(path, text).unwrap();
        }
        let observer = Arc::new(PipelineObserver {
            inner: crate::observation::DeterministicObserver,
            blocked: b.clone(),
            dependent: d.clone(),
            entered: Notify::new(),
            release: Notify::new(),
            successor: Notify::new(),
        });
        let mut core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        Arc::get_mut(&mut core).unwrap().observer = observer.clone();
        let request = |last: &std::path::Path| {
            format!(
                "create folder \"{}\" then read \"{}\" and read \"{}\"",
                folder.display(),
                b.display(),
                last.display()
            )
        };
        let id = core
            .submit_scoped(
                request(&c),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root,
                    effects: BTreeSet::from([
                        crate::contracts::Effect::Read,
                        crate::contracts::Effect::Create,
                    ]),
                }],
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(8), observer.entered.notified())
            .await
            .unwrap();
        timeout(Duration::from_secs(8), async {
            while core.get_task(id).await.unwrap().completed_count() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let before = core.get_task(id).await.unwrap();
        let original = before.intent.as_ref().unwrap().steps.clone();
        assert!(folder.is_dir());
        let command = sage_protocol::sage::ipc::v2::SubmitTask {
            text: request(&d),
            conversation_id: before.conversation_id.unwrap().to_string(),
            supersedes_task_id: id.to_string(),
            ..Default::default()
        };
        let key =
            crate::commands::SubmissionKey::for_request(&Uuid::new_v4().to_string(), &command)
                .unwrap();
        assert_eq!(
            core.supersede_receipted(id, command.text, before.conversation_id, vec![], key)
                .await
                .unwrap(),
            id
        );
        timeout(Duration::from_secs(8), observer.successor.notified())
            .await
            .expect("D starts while unchanged B is still verifying");
        let during = core.get_task(id).await.unwrap();
        let revised = during.intent.as_ref().unwrap();
        assert_eq!(revised.steps[0].action_id, original[0].action_id);
        assert_eq!(revised.steps[1].action_id, original[1].action_id);
        assert!(revised.retired.contains(&original[2].action_id));
        assert_eq!(
            during.actions[&original[1].action_id].status,
            ActionStatus::Verifying
        );
        assert_eq!(during.actions[&original[0].action_id].attempts, 1);
        observer.release.notify_one();
        let finished = completed(&core, id).await;
        assert_eq!(
            finished.status,
            TaskStatus::Succeeded,
            "{:?}",
            finished.final_outcome
        );
        assert_eq!(finished.actions[&original[1].action_id].attempts, 1);
        assert_eq!(finished.completed_count(), 3);
        assert!(finished.final_outcome.as_ref().unwrap().contains("new D"));
        assert!(
            !finished
                .final_outcome
                .as_ref()
                .unwrap()
                .contains("retired C")
        );
        let skill = core
            .store
            .capture_skill(&finished, "Revised fixture")
            .unwrap();
        assert_eq!(skill.graph.nodes.len(), 3, "Skills exclude retired work");
        assert!(
            skill
                .graph
                .nodes
                .iter()
                .all(|node| node.proposal.id != original[2].action_id)
        );
    }

    #[tokio::test]
    async fn intent_revision_is_atomic_and_closes_only_replaced_approvals() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let a = workspace.path().join("a");
        let b = workspace.path().join("b");
        std::fs::write(&a, "old").unwrap();
        std::fs::write(&b, "new").unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let id = core
            .submit_task(format!("read \"{}\"", a.display()))
            .await
            .unwrap();
        let approval = timeout(Duration::from_secs(3), async {
            loop {
                if let Some(approval) = core.snapshot(true).await.pending_approvals.first() {
                    break approval.clone();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let before = core.get_task(id).await.unwrap();
        let command = sage_protocol::sage::ipc::v2::SubmitTask {
            text: format!("read \"{}\"", b.display()),
            conversation_id: before.conversation_id.unwrap().to_string(),
            supersedes_task_id: id.to_string(),
            ..Default::default()
        };
        let key =
            crate::commands::SubmissionKey::for_request(&Uuid::new_v4().to_string(), &command)
                .unwrap();
        core.store.with_connection(|db| { db.execute_batch("CREATE TEMP TRIGGER reject_revision BEFORE INSERT ON command_inbox BEGIN SELECT RAISE(ABORT,'fixture receipt failure'); END;")?; Ok(()) }).unwrap();
        assert!(
            core.supersede_receipted(
                id,
                command.text.clone(),
                before.conversation_id,
                vec![],
                key.clone()
            )
            .await
            .is_err()
        );
        let failed = core.get_task(id).await.unwrap();
        assert_eq!(failed.request, before.request);
        assert_eq!(failed.intent, before.intent);
        assert!(core.runtime.is_held(id));
        assert!(!core.runtime.action_retired(id, approval.action_id));
        assert_eq!(core.snapshot(true).await.pending_approvals.len(), 1);
        assert!(core.store.accepted_submission(&key).unwrap().is_none());
        core.store
            .with_connection(|db| {
                db.execute_batch("DROP TRIGGER reject_revision;")?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            core.supersede_receipted(
                id,
                command.text.clone(),
                before.conversation_id,
                vec![],
                key.clone()
            )
            .await
            .unwrap(),
            id
        );
        assert!(
            core.resolve_approval(
                approval.approval_id,
                id,
                approval.action_id,
                &approval.digest,
                ApprovalResolution::Approved {
                    native_authentication_satisfied: false
                }
            )
            .await
            .is_err()
        );
        let replacement = timeout(Duration::from_secs(3), async {
            loop {
                if let Some(approval) = core.snapshot(true).await.pending_approvals.first() {
                    break approval.clone();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_ne!(replacement.action_id, approval.action_id);
        assert_eq!(
            core.supersede_receipted(id, command.text, before.conversation_id, vec![], key)
                .await
                .unwrap(),
            id
        );
        assert!(!core.runtime.is_held(id));
        core.resolve_approval(
            replacement.approval_id,
            id,
            replacement.action_id,
            &replacement.digest,
            ApprovalResolution::Approved {
                native_authentication_satisfied: false,
            },
        )
        .await
        .unwrap();
        let finished = completed(&core, id).await;
        assert_eq!(
            finished.status,
            TaskStatus::Succeeded,
            "{:?}",
            finished.final_outcome
        );
        assert_eq!(finished.completed_count(), 1);
    }

    #[async_trait]
    impl ModelProvider for FolderPlanProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            ProviderDescriptor {
                id: "test-folder-plan".into(),
                display_name: "Test folder plan".into(),
                local: true,
                roles: vec![crate::model::ModelRole::Reasoning],
            }
        }

        async fn create_plan(&self, context: PlanningContext) -> CoreResult<ActionGraph> {
            Ok(ActionGraph {
                goal: "Create and verify one folder".into(),
                nodes: vec![ActionNode {
                    proposal: ActionProposal {
                        id: Uuid::new_v4(),
                        task_id: context.task_id,
                        action: Action::CreateFolder {
                            path: self.path.clone(),
                        },
                        expected_outcome: ExpectedOutcome::Condition {
                            condition: Condition::FileExists {
                                path: self.path.clone(),
                            },
                        },
                        target_resource: self.path.to_string_lossy().into_owned(),
                        provenance: Provenance::model(Vec::new()),
                        metadata: BTreeMap::new(),
                    },
                    depends_on: BTreeSet::new(),
                }],
            })
        }

        async fn replan(&self, _context: ReplanContext) -> CoreResult<ActionGraph> {
            Err(CoreError::Model("test does not expect replanning".into()))
        }
    }

    #[tokio::test]
    async fn approval_capability_execution_verification_and_undo_are_end_to_end() {
        let directory = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let destination = workspace.path().join("verified-folder");
        let config = CoreConfig::for_test(directory.path());
        let core = SageCore::new(
            config,
            Arc::new(FolderPlanProvider {
                path: destination.clone(),
            }),
        )
        .unwrap();
        let mut events = core.events().subscribe();
        let task_id = core.submit_task("Create a test folder").await.unwrap();

        let completed = timeout(Duration::from_secs(10), async {
            loop {
                let event = events.recv().await.unwrap();
                match event.kind {
                    CoreEventKind::ApprovalRequested {
                        approval_id,
                        action_id,
                        digest,
                        ..
                    } => {
                        core.resolve_approval(
                            approval_id,
                            task_id,
                            action_id,
                            &digest,
                            ApprovalResolution::Approved {
                                native_authentication_satisfied: false,
                            },
                        )
                        .await
                        .unwrap();
                    }
                    CoreEventKind::TaskCompleted { .. } => break,
                    CoreEventKind::Error { message, .. } => panic!("task failed: {message}"),
                    _ => {}
                }
            }
        })
        .await;
        assert!(completed.is_ok(), "task did not complete before timeout");
        assert!(destination.is_dir());
        let task = core.get_task(task_id).await.unwrap();
        assert_eq!(task.status, TaskStatus::Succeeded);
        assert_eq!(task.completed_count(), 1);

        wait_for_run_owner_release(&core, task_id).await;
        core.undo_last_action(task_id, task.rollback_action_id.unwrap())
            .await
            .unwrap();
        assert!(!destination.exists());
        let undone = core.get_task(task_id).await.unwrap();
        assert_eq!(
            undone.undo.as_ref().unwrap().phase,
            crate::domain::UndoPhase::Verified
        );
        assert_eq!(crate::domain::ExecutionFacts::for_task(&undone).undone, 1);
        core.undo_last_action(task_id, task.rollback_action_id.unwrap())
            .await
            .unwrap();
        assert_eq!(
            core.get_task(task_id).await.unwrap().revision,
            undone.revision
        );
        // Even an interrupted forward projection cannot reopen a scope whose
        // filesystem state has been changed by compensation.
        core.update_task(task_id, |task| {
            task.status = TaskStatus::Interrupted;
            Ok(())
        })
        .await
        .unwrap();
        assert!(matches!(
            core.control_task(task_id, TaskStatus::Running).await,
            Err(CoreError::PermissionRequired(_))
        ));
    }

    #[tokio::test]
    async fn checkpointed_paused_task_stays_paused_until_resume_authority_is_reestablished() {
        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let mut task = Task::new("resume a transferred checkpoint");
        task.status = TaskStatus::Paused;
        let task_id = task.id;
        core.store.save_task(&mut task).unwrap();
        let checkpoint = crate::agency::TaskCheckpoint {
            schema_version: 1,
            task_id,
            intent: task.request.clone(),
            procedure: None,
            goal_coordination: None,
            procedure_state: BTreeMap::new(),
            artifacts: Vec::new(),
            verified_results: Vec::new(),
            receipt_ids: Vec::new(),
            pending_obligations: Vec::new(),
            state: crate::agency::CheckpointState::Paused,
            execution_owner: crate::agency::ExecutionOwner {
                device_id: Uuid::new_v4(),
                generation: 1,
            },
            dispatched_effects_settled: true,
        };
        core.store.save_task_checkpoint(&checkpoint, 0).unwrap();
        core.tasks.write().await.insert(task_id, task);

        assert!(matches!(
            core.control_task(task_id, TaskStatus::Running).await,
            Err(CoreError::PermissionRequired(_))
        ));
        assert_eq!(
            core.get_task(task_id).await.unwrap().status,
            TaskStatus::Paused
        );
        assert_eq!(
            core.store
                .load_task_checkpoint(task_id)
                .unwrap()
                .unwrap()
                .0
                .state,
            crate::agency::CheckpointState::Paused
        );
    }

    #[derive(Default)]
    struct FailingCheckpointStore {
        inner: MemorySecretStore,
        fail: std::sync::atomic::AtomicBool,
    }
    impl SecretStore for FailingCheckpointStore {
        fn get(&self, account: &str) -> CoreResult<Option<SecretBytes>> {
            self.inner.get(account)
        }
        fn set(&self, account: &str, bytes: &SecretBytes) -> CoreResult<()> {
            if account.starts_with("audit:") && self.fail.load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(CoreError::SecretStore(
                    "Fixture checkpoint unavailable".into(),
                ));
            }
            self.inner.set(account, bytes)
        }
        fn delete(&self, account: &str) -> CoreResult<()> {
            self.inner.delete(account)
        }
    }
    struct FailCheckpointAfterObservation(Arc<FailingCheckpointStore>);
    #[async_trait]
    impl Observer for FailCheckpointAfterObservation {
        async fn observe(
            &self,
            proposal: &ActionProposal,
            receipt: &ExecutionReceipt,
        ) -> CoreResult<crate::observation::Observation> {
            let observed = crate::observation::DeterministicObserver
                .observe(proposal, receipt)
                .await?;
            self.0.fail.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(observed)
        }
    }

    #[tokio::test]
    async fn checkpoint_failure_after_verification_keeps_the_committed_effect_truth() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let destination = workspace.path().join("verified-before-checkpoint-failure");
        let secrets = Arc::new(FailingCheckpointStore::default());
        let mut core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(FolderPlanProvider {
                path: destination.clone(),
            }),
            secrets.clone(),
        )
        .unwrap();
        Arc::get_mut(&mut core).unwrap().observer =
            Arc::new(FailCheckpointAfterObservation(secrets.clone()));
        let id = core
            .submit_scoped(
                "Create the fixture folder".into(),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root: workspace.path().into(),
                    effects: BTreeSet::from([crate::contracts::Effect::Create]),
                }],
            )
            .await
            .unwrap();
        let task = completed(&core, id).await;
        assert!(destination.is_dir());
        assert_eq!(task.status, TaskStatus::Partial);
        assert_eq!(task.completed_count(), 1);
        assert_eq!(
            task.actions.values().next().unwrap().status,
            ActionStatus::Succeeded
        );
        assert_eq!(
            task.tool_results.last().unwrap().verdict,
            crate::contracts::Verdict::Confirmed
        );
        core.store
            .with_connection(|db| {
                let state: String = db.query_row(
                    "SELECT state FROM action_journal WHERE run_id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )?;
                assert_eq!(state, "confirmed");
                Ok(())
            })
            .unwrap();
        secrets
            .fail
            .store(false, std::sync::atomic::Ordering::SeqCst);
        core.store.checkpoint_audit(secrets.as_ref()).unwrap();
    }

    #[tokio::test]
    async fn reobserved_crash_recovery_installs_durable_result_evidence() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let destination = workspace.path().join("recover-existing-effect");
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(FolderPlanProvider {
                path: destination.clone(),
            }),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let mut events = core.events().subscribe();
        let id = core
            .submit_scoped(
                "Create a recoverable folder".into(),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root: workspace.path().into(),
                    effects: BTreeSet::from([crate::contracts::Effect::Create]),
                }],
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                match events.recv().await.unwrap().kind {
                    CoreEventKind::TaskCompleted { .. } => break,
                    CoreEventKind::Error { message, .. } => panic!("{message}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        // Legacy/crash fixture: the filesystem effect exists, but its verified
        // projection was not retained. Recovery must not merely flip a status.
        run_exited(&core, id).await;
        core.update_task(id, |task| {
            task.status = TaskStatus::Interrupted;
            for action in task.actions.values_mut() {
                action.status = ActionStatus::Uncertain;
            }
            task.tool_results.clear();
            Ok(())
        })
        .await
        .unwrap();
        core.store.with_connection(|db| { db.execute("UPDATE action_journal SET state='uncertain',verification_json=NULL WHERE run_id=?1", [id.to_string()])?; Ok(()) }).unwrap();
        let task = core.get_task(id).await.unwrap();
        let proposal = &task.actions.values().next().unwrap().proposal;
        let binding = crate::execution::bridge::EffectBinding {
            task_id: id,
            action_id: proposal.id,
            action_digest: crate::policy::approval_digest(proposal).unwrap(),
        };
        core.store
            .record_worker_receipt(
                &Uuid::new_v4().to_string(),
                "fixture-session",
                &binding,
                "response",
                b"untrusted worker success assertion",
            )
            .unwrap();
        assert_eq!(
            core.store.pending_worker_receipts(Some(id)).unwrap().len(),
            1
        );
        core.control_task(id, TaskStatus::Running).await.unwrap();
        let recovered = completed(&core, id).await;
        assert_eq!(recovered.status, TaskStatus::Succeeded);
        assert_eq!(recovered.completed_count(), 1);
        assert_eq!(recovered.tool_results.len(), 2);
        assert_eq!(
            recovered.tool_results[0].verdict,
            crate::contracts::Verdict::Uncertain
        );
        assert_eq!(
            recovered.tool_results[1].verdict,
            crate::contracts::Verdict::Confirmed
        );
        assert!(
            core.store
                .pending_worker_receipts(Some(id))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            core.store
                .load_tasks(true)
                .unwrap()
                .iter()
                .find(|task| task.id == id)
                .unwrap()
                .completed_count(),
            1
        );
        assert!(destination.is_dir());
    }

    struct BudgetProvider {
        source: PathBuf,
        first: std::sync::Mutex<Option<Uuid>>,
    }
    #[async_trait]
    impl ModelProvider for BudgetProvider {
        fn descriptor(&self) -> crate::model::ProviderDescriptor {
            UnconfiguredModelProvider.descriptor()
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: crate::model::ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            let mut first = self.first.lock().unwrap();
            let first = first.get_or_insert(context.planning.task_id);
            if *first != context.planning.task_id {
                assert!(!context.results.is_empty());
                return Ok(ModelTurn::Answer(
                    "Continued using earlier evidence and a fresh scope.".into(),
                ));
            }
            Ok(proposal_turn(
                context.planning.task_id,
                Action::ReadFile {
                    path: self.source.clone(),
                    max_bytes: 64,
                },
            ))
        }
    }
    #[tokio::test]
    async fn exhausted_budget_continues_with_fresh_run_identity_and_no_old_actions() {
        let state = tempdir().unwrap();
        let work = tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        let source = root.join("input.txt");
        std::fs::write(&source, b"evidence").unwrap();
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(state.path()),
            Arc::new(BudgetProvider {
                source,
                first: Default::default(),
            }),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let id = core
            .submit_scoped(
                "Read the next input".into(),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root,
                    effects: std::collections::BTreeSet::from([crate::contracts::Effect::Read]),
                }],
            )
            .await
            .unwrap();
        let paused = completed(&core, id).await;
        assert_eq!(paused.status, TaskStatus::Interrupted);
        assert!(paused.budget_exhausted);
        assert_eq!(paused.actions.len(), 32);
        wait_for_run_owner_release(&core, id).await;
        core.control_task(id, TaskStatus::Running).await.unwrap();
        let next = core
            .tasks
            .read()
            .await
            .values()
            .find(|task| task.continuation_of == Some(id))
            .unwrap()
            .id;
        assert_ne!(next, id);
        let done = completed(&core, next).await;
        assert_eq!(done.status, TaskStatus::Answered);
        assert!(done.actions.is_empty());
        assert_eq!(done.contract.unwrap().run_id, next);
        assert_eq!(done.control_scope_id, Some(id));
        assert_eq!(core.get_task(id).await.unwrap().continued_by, Some(next));
        assert!(core.control_task(id, TaskStatus::Running).await.is_err());
        assert_eq!(core.get_task(id).await.unwrap().actions.len(), 32);
    }

    async fn continuation_fixture() -> (
        tempfile::TempDir,
        Arc<SageCore>,
        Uuid,
        Arc<Notify>,
        Arc<Notify>,
    ) {
        let data = tempdir().unwrap();
        let entered = Arc::new(Notify::new());
        let dropped = Arc::new(Notify::new());
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(StalledProvider {
                entered: entered.clone(),
                dropped: dropped.clone(),
            }),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let conversation = core
            .store
            .ensure_conversation(None, "Continue fixture")
            .unwrap();
        let mut task = Task::new("Continue fixture");
        task.status = TaskStatus::Interrupted;
        task.budget_exhausted = true;
        task.contract = Some(crate::contracts::RunContract::local(task.id));
        task.conversation_id = Some(conversation.id);
        task.message_id = Some(Uuid::new_v4());
        let message = Message {
            id: task.message_id.unwrap(),
            conversation_id: conversation.id,
            task_id: Some(task.id),
            role: "user".into(),
            content: task.request.clone(),
            provenance: Provenance::user(),
            created_at: task.created_at,
        };
        let started = CoreEvent::new(Some(task.id), CoreEventKind::TaskStarted);
        core.store
            .accept_task(&mut task, &message, &started, None)
            .unwrap();
        let id = task.id;
        core.tasks.write().await.insert(id, task);
        (data, core, id, entered, dropped)
    }

    #[tokio::test]
    async fn stop_before_continuation_acceptance_retires_the_handoff_without_a_child() {
        let (_data, core, id, _, _) = continuation_fixture().await;
        // Resume owns the parent but waits at submit_run's storage-unlock lane.
        let unlock = core.storage_unlock.lock().await;
        let resume_core = core.clone();
        let resume =
            tokio::spawn(async move { resume_core.control_task(id, TaskStatus::Running).await });
        timeout(Duration::from_secs(2), async {
            while !core.runtime.is_active(id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        core.control_task(id, TaskStatus::Cancelled).await.unwrap();
        drop(unlock);
        assert!(resume.await.unwrap().is_err());
        assert_eq!(core.store.load_tasks(true).unwrap().len(), 1);
        assert_eq!(
            core.get_task(id).await.unwrap().status,
            TaskStatus::Cancelled
        );
        assert!(
            core.runtime.scope_tasks(id).is_empty(),
            "An unaccepted child must not leak a control slot"
        );
        assert!(core.store.control_scope_stopped(id).unwrap());
    }

    #[tokio::test]
    async fn stop_after_handoff_reaches_the_child_and_undo_cannot_overlap_it() {
        let (_data, core, id, entered, dropped) = continuation_fixture().await;
        core.control_task(id, TaskStatus::Running).await.unwrap();
        timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        let child = core.get_task(id).await.unwrap().continued_by.unwrap();
        assert!(
            core.runtime.is_active(child),
            "Retiring the parent must leave its child running"
        );
        assert_eq!(core.get_task(child).await.unwrap().control_scope(), id);
        assert!(matches!(
            core.undo_last_action(id, Uuid::new_v4()).await,
            Err(CoreError::PermissionRequired(_))
        ));
        assert!(core.control_task(id, TaskStatus::Running).await.is_err());
        core.control_task(id, TaskStatus::Cancelled).await.unwrap();
        timeout(Duration::from_secs(1), dropped.notified())
            .await
            .unwrap();
        run_exited(&core, child).await;
        assert_eq!(
            core.get_task(child).await.unwrap().status,
            TaskStatus::Cancelled
        );
        assert_eq!(core.store.load_tasks(true).unwrap().len(), 2);
        assert!(core.store.control_scope_stopped(id).unwrap());
    }

    #[tokio::test]
    async fn a_saved_scope_stop_survives_failed_task_projections_and_restart() {
        let (data, core, id, entered, dropped) = continuation_fixture().await;
        core.control_task(id, TaskStatus::Running).await.unwrap();
        timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        let child = core.get_task(id).await.unwrap().continued_by.unwrap();
        core.store.with_connection(|db| { db.execute_batch("CREATE TEMP TRIGGER fail_scope_projection BEFORE INSERT ON tasks WHEN NEW.status='cancelled' BEGIN SELECT RAISE(ABORT,'fixture task projection unavailable'); END;")?; Ok(()) }).unwrap();
        assert!(core.control_task(id, TaskStatus::Cancelled).await.is_err());
        timeout(Duration::from_secs(1), dropped.notified())
            .await
            .unwrap();
        run_exited(&core, child).await;
        assert!(core.store.control_scope_stopped(id).unwrap());
        drop(core);
        let reopened = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        assert_eq!(
            reopened.get_task(id).await.unwrap().status,
            TaskStatus::Cancelled
        );
        assert_eq!(
            reopened.get_task(child).await.unwrap().status,
            TaskStatus::Cancelled
        );
        assert!(
            reopened
                .control_task(child, TaskStatus::Running)
                .await
                .is_err()
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn background_trigger_cannot_follow_a_replaced_folder_outside_its_scope() {
        let state = tempdir().unwrap();
        let work = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        let directory = root.join("watched");
        std::fs::create_dir(&directory).unwrap();
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(state.path()),
            Arc::new(UnconfiguredModelProvider),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let mut schedule:crate::workflows::Schedule=serde_json::from_value(json!({"id":Uuid::new_v4(),"name":"watch","request":"Review changes","conversation_id":Uuid::new_v4(),"workflow_id":null,"trigger":{"kind":"folder_changed","path":directory},"enabled":true,"next_run_at":Utc::now(),"last_task_id":null,"last_condition":false,"last_error":null,"resources":[{"root":root,"effects":["read"]}],"expires_at":Utc::now()+ChronoDuration::hours(1),"remaining_runs":2})).unwrap();
        core.validate_trigger(&schedule).unwrap();
        core.store.save_schedule(&schedule).unwrap();
        std::fs::remove_dir(&directory).unwrap();
        std::os::unix::fs::symlink(outside.path(), &directory).unwrap();
        assert!(core.validate_trigger(&schedule).is_err());
        schedule.next_run_at = Utc::now() - ChronoDuration::seconds(1);
        // Keep the original durable schedule and baseline; the replaced path
        // must fail closed when the pending run is checked.
        core.scheduler_tick(&mut Default::default()).await.unwrap();
        assert!(!core.store.schedules().unwrap()[0].enabled);
    }
    #[tokio::test]
    async fn folder_trigger_retries_dirty_roots_after_persistence_failure() {
        let state = tempdir().unwrap();
        let work = tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(state.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let schedule: crate::workflows::Schedule = serde_json::from_value(json!({
            "id":Uuid::new_v4(),"name":"watch","request":"Review changes","conversation_id":Uuid::new_v4(),
            "workflow_id":null,"trigger":{"kind":"folder_changed","path":root},"enabled":true,
            "next_run_at":Utc::now()+ChronoDuration::minutes(5),"last_task_id":null,"last_condition":false,"last_error":null,
            "resources":[{"root":root,"effects":["read"]}],"expires_at":Utc::now()+ChronoDuration::hours(1),"remaining_runs":2
        })).unwrap();
        core.store.save_schedule(&schedule).unwrap();
        std::fs::write(root.join("changed.txt"), b"a real folder change").unwrap();
        core.store.with_connection(|db| { db.execute_batch("CREATE TEMP TRIGGER fail_trigger_save BEFORE UPDATE ON schedules BEGIN SELECT RAISE(ABORT,'fixture storage unavailable'); END;")?; Ok(()) }).unwrap();
        let mut changed = std::collections::HashSet::from([root]);
        assert!(core.scheduler_tick(&mut changed).await.is_err());
        assert_eq!(changed.len(), 1);
        assert!(
            !core
                .store
                .schedule(schedule.id)
                .unwrap()
                .unwrap()
                .trigger_pending
        );
        core.store
            .with_connection(|db| {
                db.execute_batch("DROP TRIGGER fail_trigger_save;")?;
                Ok(())
            })
            .unwrap();
        core.scheduler_tick(&mut changed).await.unwrap();
        assert!(changed.is_empty());
        assert!(
            core.store
                .schedule(schedule.id)
                .unwrap()
                .unwrap()
                .trigger_pending
        );
    }

    #[cfg(target_os = "macos")]
    struct NativeActivationFixture {
        toggle: bool,
        model_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[cfg(target_os = "macos")]
    #[async_trait]
    impl ModelProvider for NativeActivationFixture {
        fn descriptor(&self) -> ProviderDescriptor {
            UnconfiguredModelProvider.descriptor()
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            self.model_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if context.results.is_empty() {
                let selector = |role: &str, label: &str| crate::domain::ElementSelector {
                    role: Some(role.into()),
                    label: Some(label.into()),
                    automation_id: None,
                    browser_selector: None,
                };
                Ok(proposal_turn(
                    context.planning.task_id,
                    if self.toggle {
                        Action::SetApplicationToggle {
                            application: "com.example.ActivationFixture".into(),
                            selector: selector("checkbox", "Show grid"),
                            value: true,
                        }
                    } else {
                        Action::ActivateApplicationControl {
                            application: "com.example.ActivationFixture".into(),
                            selector: selector("button", "Preferences"),
                            expected_selector: selector("group", "Fixture settings"),
                            expected_visible: true,
                        }
                    },
                ))
            } else {
                Ok(ModelTurn::Answer(
                    "The native UI transition was observed.".into(),
                ))
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn native_controls_require_exact_approval_and_independent_readback() {
        use sage_protocol::sage::ipc::v2 as wire;
        use std::sync::atomic::{AtomicUsize, Ordering};
        // Success, unchanged UI, replaced window, denied approval, wrong process;
        // toggles additionally reject wrong binding/control/selector/value type/identity.
        for (literal, toggle, case) in [false, true].into_iter().flat_map(|literal| {
            [false, true].into_iter().flat_map(move |toggle| {
                (0..if toggle { 10 } else { 5 }).map(move |case| (literal, toggle, case))
            })
        }) {
            let data = tempdir().unwrap();
            let model_calls = Arc::new(AtomicUsize::new(0));
            let core = SageCore::new(
                CoreConfig::for_test(data.path()),
                Arc::new(NativeActivationFixture {
                    toggle,
                    model_calls: Arc::clone(&model_calls),
                }),
            )
            .unwrap();
            let session = Uuid::new_v4().to_string();
            let (requests, mut rx) = tokio::sync::mpsc::channel(8);
            core.adapters
                .register(
                    "native",
                    &session,
                    wire::ClientKind::Macos as i32,
                    crate::execution::bridge::AdapterEndpoint {
                        requests,
                        cancellations: None,
                        terminate: tokio::sync::watch::channel(false).0,
                    },
                    &[
                        if toggle {
                            "application_toggle_v1"
                        } else {
                            "application_activation_v1"
                        }
                        .into(),
                        "native_readiness_v1".into(),
                    ],
                )
                .await
                .unwrap();
            let digests = vec!["a".repeat(40)];
            let target = crate::application_target::ApplicationTarget {
                platform: "macos".into(),
                bundle_path: "/Applications/ActivationFixture.app".into(),
                identifier: "com.example.ActivationFixture".into(),
                signer: "adhoc".into(),
                code_digest: crate::application_target::ApplicationTarget::code_set_digest(
                    &digests,
                ),
                code_digests: digests,
            };
            let anchor = if toggle {
                serde_json::to_value(crate::application_target::ApplicationToggleAnchor {
                    binding_id: Uuid::new_v4().to_string(),
                    process_id: 42,
                    window_id: "b".repeat(64),
                    window_title: "Fixture document".into(),
                    control_id: "c".repeat(64),
                    expires_at_unix_ms: Utc::now().timestamp_millis() + 120_000,
                    before_value: false,
                })
                .unwrap()
            } else {
                serde_json::to_value(crate::application_target::ApplicationActivationAnchor {
                    binding_id: Uuid::new_v4().to_string(),
                    process_id: 42,
                    window_id: "b".repeat(64),
                    window_title: "Fixture document".into(),
                    control_id: "c".repeat(64),
                    expires_at_unix_ms: Utc::now().timestamp_millis() + 120_000,
                    before_visible: false,
                })
                .unwrap()
            };
            let executions = Arc::new(AtomicUsize::new(0));
            let observations = Arc::new(AtomicUsize::new(0));
            let worker_core = Arc::clone(&core);
            let worker_executions = Arc::clone(&executions);
            let worker_observations = Arc::clone(&observations);
            let worker_session = session.clone();
            let worker = tokio::spawn(async move {
                while let Some(request) = rx.recv().await {
                    let payload: serde_json::Value = serde_json::from_str(&request.json).unwrap();
                    let mut observed_process_id = 42;
                    let result = match request.operation.as_str() {
                        "readiness" => json!({"accessibility_allowed":true}),
                        "reference" => json!({"available":false}),
                        "application_identity" => json!({}),
                        "prepare_application_activation" | "prepare_application_toggle" => {
                            assert_eq!(
                                request.operation,
                                if toggle {
                                    "prepare_application_toggle"
                                } else {
                                    "prepare_application_activation"
                                }
                            );
                            assert_eq!(
                                request.application_target.as_ref().unwrap().identifier,
                                target.identifier
                            );
                            assert_eq!(
                                payload["selector"]["label"],
                                if toggle { "Show grid" } else { "Preferences" }
                            );
                            assert!(payload["prior_anchor"].is_null());
                            if toggle {
                                json!({"toggle_anchor":anchor})
                            } else {
                                json!({"activation_anchor":anchor})
                            }
                        }
                        "refresh_application_activation" | "refresh_application_toggle" => {
                            assert_eq!(
                                request.operation,
                                if toggle {
                                    "refresh_application_toggle"
                                } else {
                                    "refresh_application_activation"
                                }
                            );
                            assert_eq!(
                                payload["prior_anchor"],
                                serde_json::to_value(&anchor).unwrap()
                            );
                            let mut current = anchor.clone();
                            if case == 2 {
                                current["window_id"] = json!("d".repeat(64));
                            }
                            if toggle {
                                json!({"toggle_anchor":current})
                            } else {
                                json!({"activation_anchor":current})
                            }
                        }
                        "execute" => {
                            assert_eq!(
                                payload[if toggle {
                                    "application_toggle_anchor"
                                } else {
                                    "application_activation_anchor"
                                }],
                                serde_json::to_value(&anchor).unwrap()
                            );
                            let grant = request.grant.as_ref().expect("native activation grant");
                            assert_eq!(grant.worker_session, worker_session);
                            assert_eq!(grant.domain, "native");
                            assert_eq!(grant.operations.len(), 2);
                            assert!(grant.operations.contains(&"control".into()));
                            worker_executions.fetch_add(1, Ordering::SeqCst);
                            // Only the independent read may prove the transition.
                            json!({"activated":true, "visible":true, "external_effects_verified":false})
                        }
                        "observe_application_activation" | "observe_application_toggle" => {
                            assert_eq!(
                                request.operation,
                                if toggle {
                                    "observe_application_toggle"
                                } else {
                                    "observe_application_activation"
                                }
                            );
                            assert_eq!(
                                payload[if toggle {
                                    "toggle_anchor"
                                } else {
                                    "activation_anchor"
                                }],
                                serde_json::to_value(&anchor).unwrap()
                            );
                            worker_observations.fetch_add(1, Ordering::SeqCst);
                            if case == 4 {
                                observed_process_id = 43;
                            }
                            if toggle {
                                json!({
                                    "binding_id":if case == 5 { json!(Uuid::new_v4().to_string()) } else { anchor["binding_id"].clone() },
                                    "control_id":if case == 6 { json!("d".repeat(64)) } else { anchor["control_id"].clone() },
                                    "selector":if case == 7 { json!({"role":"checkbox","label":"Other"}) } else { payload["action"]["selector"].clone() },
                                    "value":if case == 8 { json!("true") } else { json!(case != 1) },
                                    "observed_at":Utc::now().to_rfc3339(),
                                })
                            } else {
                                json!({"binding_id":anchor["binding_id"], "selector":payload["action"]["expected_selector"],
                                    "visible":case != 1, "observed_at":Utc::now().to_rfc3339()})
                            }
                        }
                        operation => panic!("Unexpected native operation: {operation}"),
                    };
                    let mut result_target = target.to_wire();
                    if case == 9 && request.operation == "observe_application_toggle" {
                        result_target.identifier = "com.example.Other".into();
                    }
                    worker_core
                        .adapters
                        .complete(
                            &worker_session,
                            wire::AdapterResult {
                                request_id: request.request_id,
                                success: true,
                                json: result.to_string(),
                                application_target: Some(result_target),
                                observed_process_id,
                                ..Default::default()
                            },
                        )
                        .await
                        .unwrap();
                }
            });
            let mut events = core.events().subscribe();
            let task_id = core
                .submit_task(if literal && toggle {
                    "Set checkbox \"Show grid\" in \"com.example.ActivationFixture\" to on"
                } else if literal {
                    "Click button \"Preferences\" in \"com.example.ActivationFixture\" to show group \"Fixture settings\""
                } else if toggle {
                    "Turn on Show grid in the fixture application"
                } else {
                    "Activate the Preferences button and show fixture settings"
                })
                .await
                .unwrap();
            let (approval_id, action_id, digest) = timeout(Duration::from_secs(10), async {
                loop {
                    if let CoreEventKind::ApprovalRequested {
                        approval_id,
                        action_id,
                        digest,
                        ..
                    } = events.recv().await.unwrap().kind
                    {
                        break (approval_id, action_id, digest);
                    }
                }
            })
            .await
            .expect("native activation approval was not requested");
            assert_eq!(executions.load(Ordering::SeqCst), 0);
            core.resolve_approval(
                approval_id,
                task_id,
                action_id,
                &digest,
                if case == 3 {
                    ApprovalResolution::Denied
                } else {
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    }
                },
            )
            .await
            .unwrap();
            let task = completed(&core, task_id).await;
            worker.abort();
            if case == 2 || case == 3 {
                assert_eq!(executions.load(Ordering::SeqCst), 0);
                assert_eq!(observations.load(Ordering::SeqCst), 0);
            } else {
                assert_eq!(
                    executions.load(Ordering::SeqCst),
                    1,
                    "case={case}, task={task:?}"
                );
                assert_eq!(observations.load(Ordering::SeqCst), 1);
            }
            assert_eq!(
                task.status == TaskStatus::Succeeded,
                case == 0,
                "case={case}, task={task:?}"
            );
            assert_eq!(task.completed_count(), usize::from(case == 0));
            assert_eq!(
                model_calls.load(Ordering::SeqCst) == 0,
                literal,
                "literal={literal}, toggle={toggle}, case={case}, task={task:?}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn literal_native_text_uses_no_model_and_keeps_exact_approval_and_session() {
        use sage_protocol::sage::ipc::v2 as wire;
        use std::sync::atomic::{AtomicUsize, Ordering};
        for case in 0..9 {
            let data = tempdir().unwrap();
            let core = SageCore::new(
                CoreConfig::for_test(data.path()),
                Arc::new(UnconfiguredModelProvider),
            )
            .unwrap();
            let session = Uuid::new_v4().to_string();
            let (requests, mut rx) = tokio::sync::mpsc::channel(8);
            core.adapters
                .register(
                    "native",
                    &session,
                    wire::ClientKind::Macos as i32,
                    crate::execution::bridge::AdapterEndpoint {
                        requests,
                        cancellations: None,
                        terminate: tokio::sync::watch::channel(false).0,
                    },
                    &[
                        "application_text_entry_v1".into(),
                        "native_readiness_v1".into(),
                    ],
                )
                .await
                .unwrap();
            let code_digests = vec!["a".repeat(40)];
            let target = crate::application_target::ApplicationTarget {
                platform: "macos".into(),
                bundle_path: "/Applications/LiteralFixture.app".into(),
                identifier: "com.example.LiteralFixture".into(),
                signer: "adhoc".into(),
                code_digest: crate::application_target::ApplicationTarget::code_set_digest(
                    &code_digests,
                ),
                code_digests,
            };
            let anchor = crate::application_target::ApplicationTextEntryAnchor {
                binding_id: Uuid::new_v4().to_string(),
                process_id: 42,
                control_id: "c".repeat(64),
                role: "text_field".into(),
                label: "Draft".into(),
                original_value_sha256: "b".repeat(64),
                expected_value_sha256: "e".repeat(64),
                selection_location: 0,
                selection_length: 0,
                expected_selection_location: 5,
            };
            let executions = Arc::new(AtomicUsize::new(0));
            let observations = Arc::new(AtomicUsize::new(0));
            let worker_core = Arc::clone(&core);
            let worker_executions = Arc::clone(&executions);
            let worker_observations = Arc::clone(&observations);
            let worker_session = session.clone();
            let worker = tokio::spawn(async move {
                while let Some(request) = rx.recv().await {
                    let payload: serde_json::Value = serde_json::from_str(&request.json).unwrap();
                    let mut process_id = 42;
                    let mut result_target = target.to_wire();
                    let result = match request.operation.as_str() {
                        "readiness" => json!({"accessibility_allowed":true}),
                        "reference" => json!({"available":false}),
                        "application_identity" => {
                            assert!(
                                ["My Editor", target.identifier.as_str()]
                                    .contains(&payload["application"].as_str().unwrap())
                            );
                            json!({})
                        }
                        "prepare_application_text_entry" => {
                            assert_eq!(payload["text"], "hello");
                            assert_eq!(
                                payload["selector"],
                                json!({"role":"text_field","label":"Draft","automation_id":null,"browser_selector":null})
                            );
                            assert!(payload["prior_anchor"].is_null());
                            json!({"text_entry_anchor":anchor})
                        }
                        "refresh_application_text_entry" => {
                            assert_eq!(
                                payload["prior_anchor"],
                                serde_json::to_value(&anchor).unwrap()
                            );
                            let mut refreshed = anchor.clone();
                            if case == 2 {
                                refreshed.control_id = "d".repeat(64);
                            }
                            json!({"text_entry_anchor":refreshed})
                        }
                        "execute" => {
                            assert_eq!(
                                payload["application_text_entry_anchor"],
                                serde_json::to_value(&anchor).unwrap()
                            );
                            assert_eq!(
                                request.grant.as_ref().unwrap().worker_session,
                                worker_session
                            );
                            assert_eq!(payload["action"]["application"], target.identifier);
                            worker_executions.fetch_add(1, Ordering::SeqCst);
                            json!({"inserted":true})
                        }
                        "observe_application_text_entry" => {
                            worker_observations.fetch_add(1, Ordering::SeqCst);
                            assert_eq!(payload["binding_id"], anchor.binding_id);
                            if case == 4 {
                                process_id = 43;
                            }
                            if case == 8 {
                                result_target.identifier = "com.example.Other".into();
                            }
                            json!({"control_id":anchor.control_id, "role":if case == 7 { "text_area" } else { "text_field" },
                                "label":anchor.label, "value_sha256":if case == 1 { "f".repeat(64) } else { anchor.expected_value_sha256.clone() },
                                "selection_location":if case == 6 { 0 } else { 5 }, "selection_length":0,
                                "observed_at":Utc::now().to_rfc3339()})
                        }
                        operation => panic!("Unexpected native text operation: {operation}"),
                    };
                    worker_core
                        .adapters
                        .complete(
                            &worker_session,
                            wire::AdapterResult {
                                request_id: request.request_id,
                                success: true,
                                json: result.to_string(),
                                application_target: Some(result_target),
                                observed_process_id: process_id,
                                ..Default::default()
                            },
                        )
                        .await
                        .unwrap();
                }
            });
            let mut events = core.events().subscribe();
            let task_id = core
                .submit_task("Type \"hello\" into text field \"Draft\" in \"My Editor\"")
                .await
                .unwrap();
            let (approval_id, action_id, digest) = timeout(Duration::from_secs(10), async {
                loop {
                    if let CoreEventKind::ApprovalRequested {
                        approval_id,
                        action_id,
                        digest,
                        ..
                    } = events.recv().await.unwrap().kind
                    {
                        break (approval_id, action_id, digest);
                    }
                }
            })
            .await
            .expect("literal native text did not request exact approval");
            assert_eq!(executions.load(Ordering::SeqCst), 0);
            let (replacement, mut replacement_requests) = tokio::sync::mpsc::channel(8);
            if case == 5 {
                core.adapters.disconnect(&session).await;
                core.adapters
                    .register(
                        "native",
                        &Uuid::new_v4().to_string(),
                        wire::ClientKind::Macos as i32,
                        crate::execution::bridge::AdapterEndpoint {
                            requests: replacement,
                            cancellations: None,
                            terminate: tokio::sync::watch::channel(false).0,
                        },
                        &["application_text_entry_v1".into()],
                    )
                    .await
                    .unwrap();
            }
            core.resolve_approval(
                approval_id,
                task_id,
                action_id,
                &digest,
                if case == 3 {
                    ApprovalResolution::Denied
                } else {
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    }
                },
            )
            .await
            .unwrap();
            let task = completed(&core, task_id).await;
            worker.abort();
            assert!(task.intent.is_some());
            assert_eq!(
                executions.load(Ordering::SeqCst),
                usize::from(![2, 3, 5].contains(&case)),
                "case={case}, task={task:?}"
            );
            assert_eq!(
                observations.load(Ordering::SeqCst),
                usize::from(![2, 3, 5].contains(&case)),
                "case={case}, task={task:?}"
            );
            assert!(
                replacement_requests.try_recv().is_err(),
                "text was disclosed to a replacement adapter"
            );
            assert_eq!(
                task.status == TaskStatus::Succeeded,
                case == 0,
                "case={case}, task={task:?}"
            );
            assert_eq!(task.completed_count(), usize::from(case == 0));
        }
    }

    #[tokio::test]
    async fn browser_local_controls_run_through_approval_dispatch_and_fresh_verification() {
        use sage_protocol::sage::ipc::v2 as wire;
        use std::sync::atomic::{AtomicUsize, Ordering};
        for find in [false, true] {
            for (valid_readback, stale_target) in [(true, false), (false, false), (true, true)] {
                let data = tempdir().unwrap();
                let core = SageCore::new(
                    CoreConfig::for_test(data.path()),
                    Arc::new(UnconfiguredModelProvider),
                )
                .unwrap();
                let (requests, mut request_rx) = tokio::sync::mpsc::channel(8);
                core.adapters
                    .register(
                        "browser",
                        "browser-local-fixture",
                        wire::ClientKind::Browser as i32,
                        crate::execution::bridge::AdapterEndpoint {
                            requests,
                            cancellations: None,
                            terminate: tokio::sync::watch::channel(false).0,
                        },
                        &[],
                    )
                    .await
                    .unwrap();
                let executions = Arc::new(AtomicUsize::new(0));
                let observations = Arc::new(AtomicUsize::new(0));
                let worker_executions = executions.clone();
                let worker_observations = observations.clone();
                let worker_core = core.clone();
                let worker = tokio::spawn(async move {
                    let target = crate::browser_target::BrowserTarget {
                        tab_id: 7,
                        window_id: 4,
                        frame_id: 0,
                        document_id: "local-control-document".into(),
                        navigation_generation: 1,
                        origin: "https://example.com".into(),
                        url: "https://example.com/settings".into(),
                    };
                    let mut bindings = 0;
                    while let Some(request) = request_rx.recv().await {
                        let payload: serde_json::Value =
                            serde_json::from_str(&request.json).unwrap();
                        let value = match request.operation.as_str() {
                            "binding" => {
                                bindings += 1;
                                let mut current = target.clone();
                                if stale_target && bindings > 1 {
                                    current.document_id = "replacement-document".into();
                                }
                                serde_json::to_value(current).unwrap()
                            }
                            "prepare_tab_control" => {
                                assert!(!find);
                                assert_eq!(payload["operation"], "zoom_in");
                                json!({"browser_target":target,"state":{"kind":"zoom","factor":1.0,"default_factor":1.0}})
                            }
                            "execute" => {
                                assert_eq!(
                                    payload["action"]["type"],
                                    if find {
                                        "find_browser_text"
                                    } else {
                                        "browser_tab_control"
                                    }
                                );
                                let grant = request.grant.as_ref().expect("one-use browser grant");
                                assert_eq!(grant.worker_session, "browser-local-fixture");
                                assert!(grant.operations.contains(&"observe".to_owned()));
                                assert!(grant.operations.contains(&"control".to_owned()));
                                assert_eq!(
                                    request.browser_target.as_ref().unwrap().document_id,
                                    target.document_id
                                );
                                worker_executions.fetch_add(1, Ordering::SeqCst);
                                json!({"browser_target":target,"found":true})
                            }
                            "find_text_readback" => {
                                assert!(find);
                                assert_eq!(payload["query"], "billing details");
                                worker_observations.fetch_add(1, Ordering::SeqCst);
                                json!({"browser_target":target,"searched":true,"found":valid_readback})
                            }
                            "tab_control_readback" => {
                                assert!(!find);
                                worker_observations.fetch_add(1, Ordering::SeqCst);
                                json!({"browser_target":target,"state":{"kind":"zoom","factor":if valid_readback { 1.1 } else { 0.5 },"default_factor":1.0}})
                            }
                            operation => panic!("unexpected operation: {operation}"),
                        };
                        worker_core
                            .adapters
                            .complete(
                                "browser-local-fixture",
                                wire::AdapterResult {
                                    request_id: request.request_id,
                                    success: true,
                                    json: value.to_string(),
                                    ..Default::default()
                                },
                            )
                            .await
                            .unwrap();
                    }
                });
                let mut events = core.events().subscribe();
                let task_id = core
                    .submit_task(if find {
                        "Find the word 'billing details' on this page."
                    } else {
                        "Zoom in on this page."
                    })
                    .await
                    .unwrap();
                let approval = timeout(Duration::from_secs(3), async {
                    loop {
                        let event = events.recv().await.unwrap();
                        if let CoreEventKind::ApprovalRequested {
                            approval_id,
                            action_id,
                            digest,
                            ..
                        } = event.kind
                        {
                            break (approval_id, action_id, digest);
                        }
                    }
                })
                .await
                .expect("browser approval");
                assert_eq!(executions.load(Ordering::SeqCst), 0);
                core.resolve_approval(
                    approval.0,
                    task_id,
                    approval.1,
                    &approval.2,
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    },
                )
                .await
                .unwrap();
                let task = completed(&core, task_id).await;
                worker.abort();
                assert_eq!(
                    executions.load(Ordering::SeqCst),
                    usize::from(!stale_target),
                    "{task:?}"
                );
                assert_eq!(
                    observations.load(Ordering::SeqCst),
                    usize::from(!stale_target),
                    "{task:?}"
                );
                assert_eq!(
                    task.status == TaskStatus::Succeeded,
                    valid_readback && !stale_target,
                    "{task:?}"
                );
                assert_eq!(
                    task.completed_count(),
                    usize::from(valid_readback && !stale_target)
                );
            }
        }
    }

    #[tokio::test]
    async fn native_editing_binds_foreground_and_requires_approval_and_fresh_readback() {
        use crate::application_edit::EditingOperation as Op;
        use sage_protocol::sage::ipc::v2 as wire;
        use std::sync::atomic::{AtomicUsize, Ordering};
        for operation in Op::ALL {
            for (wrong_readback, changed_before) in [(false, false), (true, false), (false, true)] {
                let data = tempdir().unwrap();
                let core = SageCore::new(
                    CoreConfig::for_test(data.path()),
                    Arc::new(UnconfiguredModelProvider),
                )
                .unwrap();
                let session = Uuid::new_v4().to_string();
                let (requests, mut receiver) =
                    tokio::sync::mpsc::channel::<wire::AdapterRequest>(8);
                core.adapters
                    .register(
                        "native",
                        &session,
                        wire::ClientKind::Macos as i32,
                        crate::execution::bridge::AdapterEndpoint {
                            requests,
                            cancellations: None,
                            terminate: tokio::sync::watch::channel(false).0,
                        },
                        &[
                            "application_editing_v1".into(),
                            "native_readiness_v1".into(),
                        ],
                    )
                    .await
                    .unwrap();
                let executions = Arc::new(AtomicUsize::new(0));
                let observed = Arc::new(AtomicUsize::new(0));
                let worker_executions = executions.clone();
                let worker_observed = observed.clone();
                let worker_core = core.clone();
                let worker_session = session.clone();
                let target = crate::preparation::tests::target();
                let target_id = target.identifier.clone();
                let (anchor, readback) = crate::application_edit::tests::fixture(operation);
                let worker = tokio::spawn(async move {
                    while let Some(request) = receiver.recv().await {
                        let payload: serde_json::Value =
                            serde_json::from_str(&request.json).unwrap();
                        let value = match request.operation.as_str() {
                            "readiness" => json!({"accessibility_allowed":true}),
                            "foreground_application_identity" => json!({}),
                            "prepare_application_edit" => {
                                assert_eq!(payload["operation"], json!(operation));
                                json!({"anchor":anchor})
                            }
                            "refresh_application_edit" => {
                                assert_eq!(
                                    payload["anchor"],
                                    serde_json::to_value(&anchor).unwrap()
                                );
                                let mut current = anchor.clone();
                                if changed_before {
                                    current.control_id = "e".repeat(64);
                                }
                                json!({"anchor":current})
                            }
                            "execute" => {
                                assert_eq!(payload["action"]["type"], "edit_application");
                                assert_eq!(payload["action"]["application"], target.identifier);
                                assert_eq!(
                                    payload["application_edit_anchor"],
                                    serde_json::to_value(&anchor).unwrap()
                                );
                                let grant = request.grant.as_ref().unwrap();
                                assert_eq!(grant.worker_session, worker_session);
                                assert_eq!(
                                    request.application_target.as_ref().unwrap().identifier,
                                    target.identifier
                                );
                                worker_executions.fetch_add(1, Ordering::SeqCst);
                                json!({"attempted":true,"binding_id":anchor.binding_id})
                            }
                            "observe_application_edit" => {
                                worker_observed.fetch_add(1, Ordering::SeqCst);
                                let mut current = readback.clone();
                                if wrong_readback {
                                    if operation == Op::Save {
                                        current.document_edited = Some(true);
                                    } else if matches!(operation, Op::Undo | Op::Redo) {
                                        current = anchor.before.clone();
                                    } else {
                                        current.value_sha256 = Some("f".repeat(64));
                                    }
                                }
                                json!({"binding_id":anchor.binding_id,"state":current})
                            }
                            other => panic!("Unexpected native editing operation: {other}"),
                        };
                        worker_core
                            .adapters
                            .complete(
                                &worker_session,
                                wire::AdapterResult {
                                    request_id: request.request_id,
                                    success: true,
                                    json: value.to_string(),
                                    application_target: Some(target.to_wire()),
                                    observed_process_id: 42,
                                    effect_state: if request.operation == "execute" {
                                        wire::AdapterEffectState::Dispatched as i32
                                    } else {
                                        wire::AdapterEffectState::NotDispatched as i32
                                    },
                                    ..Default::default()
                                },
                            )
                            .await
                            .unwrap();
                    }
                });
                let request = match operation {
                    Op::Copy => "Copy selected text.",
                    Op::Paste => "Paste clipboard text.",
                    Op::SelectAll => "Select all the text here.",
                    Op::Undo => "Undo my last edit.",
                    Op::Redo => "Redo my last edit.",
                    Op::Save => "Save this document.",
                };
                let mut events = core.events().subscribe();
                let started = std::time::Instant::now();
                let id = core.submit_task(request).await.unwrap();
                let approval = timeout(Duration::from_secs(3), async {
                    loop {
                        if let CoreEventKind::ApprovalRequested {
                            approval_id,
                            action_id,
                            digest,
                            ..
                        } = events.recv().await.unwrap().kind
                        {
                            break (approval_id, action_id, digest);
                        }
                    }
                })
                .await
                .expect("native edit approval");
                assert_eq!(executions.load(Ordering::SeqCst), 0);
                let task = core.get_task(id).await.unwrap();
                assert!(
                    matches!(&task.actions[&approval.1].proposal.action,Action::EditApplication {application:Some(application),operation:current} if application == &target_id && *current == operation)
                );
                core.resolve_approval(
                    approval.0,
                    id,
                    approval.1,
                    &approval.2,
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    },
                )
                .await
                .unwrap();
                let task = completed(&core, id).await;
                let elapsed = started.elapsed().as_micros();
                worker.abort();
                assert_eq!(
                    executions.load(Ordering::SeqCst),
                    usize::from(!changed_before),
                    "{task:?}"
                );
                assert_eq!(
                    observed.load(Ordering::SeqCst),
                    usize::from(!changed_before),
                    "{task:?}"
                );
                assert_eq!(
                    task.status == TaskStatus::Succeeded,
                    !wrong_readback && !changed_before,
                    "{task:?}"
                );
                eprintln!(
                    "native_editing_fixture operation={operation:?} wrong_readback={wrong_readback} changed_before={changed_before} elapsed_us={elapsed}"
                );
            }
        }
    }

    #[tokio::test]
    async fn native_window_requires_bound_approval_and_fresh_independent_readback() {
        use crate::application_window::WindowOperation as Op;
        use sage_protocol::sage::ipc::v2 as wire;
        use std::sync::atomic::{AtomicUsize, Ordering};
        for operation in [Op::Minimize, Op::Restore] {
            for (wrong_readback, changed_before) in [(false, false), (true, false), (false, true)] {
                let data = tempdir().unwrap();
                let core = SageCore::new(
                    CoreConfig::for_test(data.path()),
                    Arc::new(UnconfiguredModelProvider),
                )
                .unwrap();
                let session = Uuid::new_v4().to_string();
                let (requests, mut receiver) =
                    tokio::sync::mpsc::channel::<wire::AdapterRequest>(8);
                core.adapters
                    .register(
                        "native",
                        &session,
                        wire::ClientKind::Macos as i32,
                        crate::execution::bridge::AdapterEndpoint {
                            requests,
                            cancellations: None,
                            terminate: tokio::sync::watch::channel(false).0,
                        },
                        &[
                            "application_window_control_v1".into(),
                            "native_readiness_v1".into(),
                        ],
                    )
                    .await
                    .unwrap();
                let executions = Arc::new(AtomicUsize::new(0));
                let observations = Arc::new(AtomicUsize::new(0));
                let worker_executions = executions.clone();
                let worker_observations = observations.clone();
                let worker_core = core.clone();
                let worker_session = session.clone();
                let target = crate::preparation::tests::target();
                let target_id = target.identifier.clone();
                let anchor = crate::application_window::tests::fixture(operation);
                let worker = tokio::spawn(async move {
                    while let Some(request) = receiver.recv().await {
                        let payload: serde_json::Value =
                            serde_json::from_str(&request.json).unwrap();
                        let value = match request.operation.as_str() {
                            "readiness" => json!({"accessibility_allowed": true}),
                            "foreground_application_identity" => json!({}),
                            "prepare_application_window" => {
                                assert_eq!(payload["operation"], json!(operation));
                                assert_eq!(payload["requires_foreground"], true);
                                json!({"anchor": anchor})
                            }
                            "refresh_application_window" => {
                                assert_eq!(payload["anchor"], json!(anchor));
                                let mut current = anchor.clone();
                                if changed_before {
                                    current.window_id = "e".repeat(64);
                                }
                                json!({"anchor": current})
                            }
                            "execute" => {
                                assert_eq!(payload["action"]["type"], "control_application_window");
                                assert_eq!(payload["action"]["application"], target.identifier);
                                assert_eq!(payload["application_window_anchor"], json!(anchor));
                                assert_eq!(
                                    request.grant.as_ref().unwrap().worker_session,
                                    worker_session
                                );
                                assert_eq!(
                                    request.application_target.as_ref().unwrap().identifier,
                                    target.identifier
                                );
                                worker_executions.fetch_add(1, Ordering::SeqCst);
                                json!({"attempted":true, "binding_id":anchor.binding_id, "window_id":anchor.window_id})
                            }
                            "observe_application_window" => {
                                worker_observations.fetch_add(1, Ordering::SeqCst);
                                json!({"binding_id":anchor.binding_id, "window_id":anchor.window_id,
                                    "state":if wrong_readback {&anchor.before} else {&anchor.expected}})
                            }
                            other => panic!("Unexpected native window operation: {other}"),
                        };
                        worker_core
                            .adapters
                            .complete(
                                &worker_session,
                                wire::AdapterResult {
                                    request_id: request.request_id,
                                    success: true,
                                    json: value.to_string(),
                                    application_target: Some(target.to_wire()),
                                    observed_process_id: 42,
                                    effect_state: if request.operation == "execute" {
                                        wire::AdapterEffectState::Dispatched as i32
                                    } else {
                                        wire::AdapterEffectState::NotDispatched as i32
                                    },
                                    ..Default::default()
                                },
                            )
                            .await
                            .unwrap();
                    }
                });
                let mut events = core.events().subscribe();
                let started = std::time::Instant::now();
                let id = core
                    .submit_task(match operation {
                        Op::Minimize => "Minimize this window.",
                        Op::Restore => "Restore the minimized window.",
                    })
                    .await
                    .unwrap();
                let approval = timeout(Duration::from_secs(3), async {
                    loop {
                        if let CoreEventKind::ApprovalRequested {
                            approval_id,
                            action_id,
                            digest,
                            ..
                        } = events.recv().await.unwrap().kind
                        {
                            break (approval_id, action_id, digest);
                        }
                    }
                })
                .await
                .expect("native window approval");
                assert_eq!(executions.load(Ordering::SeqCst), 0);
                let task = core.get_task(id).await.unwrap();
                assert!(matches!(&task.actions[&approval.1].proposal.action,
                    Action::ControlApplicationWindow {application:Some(application), operation:current, ..}
                        if application == &target_id && *current == operation));
                core.resolve_approval(
                    approval.0,
                    id,
                    approval.1,
                    &approval.2,
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    },
                )
                .await
                .unwrap();
                let task = completed(&core, id).await;
                worker.abort();
                assert_eq!(
                    executions.load(Ordering::SeqCst),
                    usize::from(!changed_before),
                    "{task:?}"
                );
                assert_eq!(
                    observations.load(Ordering::SeqCst),
                    usize::from(!changed_before),
                    "{task:?}"
                );
                assert_eq!(
                    task.status == TaskStatus::Succeeded,
                    !wrong_readback && !changed_before,
                    "{task:?}"
                );
                eprintln!(
                    "native_window_fixture operation={operation:?} wrong_readback={wrong_readback} changed_before={changed_before} elapsed_us={}",
                    started.elapsed().as_micros()
                );
            }
        }
    }

    #[tokio::test]
    async fn system_audio_requires_approval_and_fresh_independent_readback_without_a_model() {
        use crate::system_audio::{AudioRequest as R, tests::FixtureBackend};
        use std::sync::atomic::Ordering;
        for (request, expected) in [
            ("Increase system volume.", R::Delta(5.0)),
            ("Decrease system volume.", R::Delta(-5.0)),
            ("Mute the speakers.", R::Muted(true)),
            ("Unmute system audio.", R::Muted(false)),
            ("Set output volume to 37.5%.", R::Volume(37.5)),
            ("Raise the volume by 12.5 percent.", R::Delta(12.5)),
        ] {
            for (wrong_readback, changed_before) in [(false, false), (true, false), (false, true)] {
                let data = tempdir().unwrap();
                let core = SageCore::new(
                    CoreConfig::for_test(data.path()),
                    Arc::new(UnconfiguredModelProvider),
                )
                .unwrap();
                let backend = FixtureBackend::new();
                if expected == R::Muted(false) {
                    backend.state.lock().unwrap().mutes[0].value = true;
                }
                backend
                    .ignore_writes
                    .store(wrong_readback, Ordering::SeqCst);
                core.audio.set_backend_for_test(backend.clone());
                let mut events = core.events().subscribe();
                let start = std::time::Instant::now();
                let id = core.submit_task(request).await.unwrap();
                let approval = timeout(Duration::from_secs(3), async {
                    loop {
                        if let CoreEventKind::ApprovalRequested {
                            approval_id,
                            action_id,
                            digest,
                            ..
                        } = events.recv().await.unwrap().kind
                        {
                            break (approval_id, action_id, digest);
                        }
                    }
                })
                .await
                .expect("audio approval");
                assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
                let task = core.get_task(id).await.unwrap();
                assert_eq!(task.actions[&approval.1].proposal.action, expected.action());
                if changed_before {
                    backend.state.lock().unwrap().device_id = 43;
                }
                core.resolve_approval(
                    approval.0,
                    id,
                    approval.1,
                    &approval.2,
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    },
                )
                .await
                .unwrap();
                let task = completed(&core, id).await;
                assert_eq!(
                    backend.writes.load(Ordering::SeqCst),
                    usize::from(!changed_before),
                    "{task:?}"
                );
                assert_eq!(
                    task.status == TaskStatus::Succeeded,
                    !wrong_readback && !changed_before,
                    "{task:?}"
                );
                eprintln!(
                    "system_audio_fixture request={expected:?} wrong_readback={wrong_readback} changed_before={changed_before} elapsed_us={}",
                    start.elapsed().as_micros()
                );
            }
        }
    }

    struct BrowserActivationFixture;

    #[async_trait]
    impl ModelProvider for BrowserActivationFixture {
        fn descriptor(&self) -> ProviderDescriptor {
            UnconfiguredModelProvider.descriptor()
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            if context.results.is_empty() {
                let selector = |role: &str, label: &str| crate::domain::ElementSelector {
                    role: Some(role.into()),
                    label: Some(label.into()),
                    automation_id: None,
                    browser_selector: None,
                };
                Ok(proposal_turn(
                    context.planning.task_id,
                    Action::ActivateBrowserControl {
                        selector: selector("button", "Preferences"),
                        expected_selector: selector("dialog", "Settings"),
                        expected_visible: true,
                    },
                ))
            } else {
                Ok(ModelTurn::Answer(
                    "The UI transition has been verified.".into(),
                ))
            }
        }
    }

    #[tokio::test]
    async fn browser_activation_requires_approval_and_independent_postcondition_before_completion()
    {
        use sage_protocol::sage::ipc::v2 as wire;
        use std::sync::atomic::{AtomicUsize, Ordering};

        for (observed_visible, change_document) in [(true, false), (false, false), (true, true)] {
            let data = tempdir().unwrap();
            let core = SageCore::new(
                CoreConfig::for_test(data.path()),
                Arc::new(BrowserActivationFixture),
            )
            .unwrap();
            let (requests, mut request_rx) = tokio::sync::mpsc::channel(8);
            core.adapters
                .register(
                    "browser",
                    "browser-activation-fixture",
                    wire::ClientKind::Browser as i32,
                    crate::execution::bridge::AdapterEndpoint {
                        requests,
                        cancellations: None,
                        terminate: tokio::sync::watch::channel(false).0,
                    },
                    &[],
                )
                .await
                .unwrap();
            let executions = Arc::new(AtomicUsize::new(0));
            let observations = Arc::new(AtomicUsize::new(0));
            let target = crate::browser_target::BrowserTarget {
                tab_id: 7,
                window_id: 4,
                frame_id: 0,
                document_id: "activation-document".into(),
                navigation_generation: 1,
                origin: "https://example.com".into(),
                url: "https://example.com/editor".into(),
            };
            let anchor = crate::browser_target::BrowserActivationAnchor {
                token: Uuid::new_v4(),
                expires_at_unix_ms: Utc::now().timestamp_millis() + 120_000,
                before_visible: false,
            };
            let worker_core = Arc::clone(&core);
            let worker_executions = Arc::clone(&executions);
            let worker_observations = Arc::clone(&observations);
            let worker = tokio::spawn(async move {
                let mut bindings = 0;
                while let Some(request) = request_rx.recv().await {
                    let payload: serde_json::Value = serde_json::from_str(&request.json).unwrap();
                    let result = match request.operation.as_str() {
                        "binding" => {
                            bindings += 1;
                            let mut current = target.clone();
                            if change_document && bindings > 1 {
                                current.document_id = "replacement-document".into();
                            }
                            serde_json::to_value(&current).unwrap()
                        }
                        "prepare_activation" => {
                            assert_eq!(payload["action"]["type"], "activate_browser_control");
                            json!({"browser_target": target, "activation_anchor": anchor})
                        }
                        "execute" => {
                            assert_eq!(
                                payload["browser_activation_anchor"],
                                serde_json::to_value(&anchor).unwrap()
                            );
                            let grant = request.grant.as_ref().expect("consumed browser grant");
                            assert_eq!(grant.domain, "browser");
                            assert_eq!(grant.worker_session, "browser-activation-fixture");
                            assert!(grant.operations.contains(&"control".to_owned()));
                            assert_eq!(
                                request.browser_target.as_ref().unwrap().document_id,
                                target.document_id
                            );
                            worker_executions.fetch_add(1, Ordering::SeqCst);
                            json!({"activated":true,"external_effects_verified":false,"browser_target":target})
                        }
                        "observe" => {
                            assert_eq!(payload["condition"]["kind"], "browser_element_visibility");
                            assert_eq!(payload["condition"]["selector"]["label"], "Settings");
                            worker_observations.fetch_add(1, Ordering::SeqCst);
                            json!({"browser_target":target,"visible":observed_visible})
                        }
                        operation => panic!("Unexpected browser operation: {operation}"),
                    };
                    worker_core
                        .adapters
                        .complete(
                            "browser-activation-fixture",
                            wire::AdapterResult {
                                request_id: request.request_id,
                                success: true,
                                json: result.to_string(),
                                ..Default::default()
                            },
                        )
                        .await
                        .unwrap();
                }
            });
            let mut events = core.events().subscribe();
            let task_id = core.submit_task("Show the settings dialog").await.unwrap();
            let approval = timeout(Duration::from_secs(10), async {
                loop {
                    let event = events.recv().await.unwrap();
                    if let CoreEventKind::ApprovalRequested {
                        approval_id,
                        action_id,
                        digest,
                        ..
                    } = event.kind
                    {
                        break (approval_id, action_id, digest);
                    }
                }
            })
            .await
            .expect("activation approval was not requested");
            assert_eq!(executions.load(Ordering::SeqCst), 0);
            let pending = core.get_task(task_id).await.unwrap();
            assert_eq!(
                pending.actions[&approval.1].proposal.target_resource,
                "https://example.com"
            );
            core.resolve_approval(
                approval.0,
                task_id,
                approval.1,
                &approval.2,
                ApprovalResolution::Approved {
                    native_authentication_satisfied: false,
                },
            )
            .await
            .unwrap();
            let task = completed(&core, task_id).await;
            worker.abort();
            if change_document {
                assert_eq!(executions.load(Ordering::SeqCst), 0);
                assert_eq!(observations.load(Ordering::SeqCst), 0);
                assert_ne!(task.status, TaskStatus::Succeeded);
                continue;
            }
            assert_eq!(
                executions.load(Ordering::SeqCst),
                1,
                "status={:?}, outcome={:?}, actions={:?}",
                task.status,
                task.final_outcome,
                task.actions
            );
            assert_eq!(observations.load(Ordering::SeqCst), 1);
            if observed_visible {
                assert_eq!(
                    task.status,
                    TaskStatus::Succeeded,
                    "{:?}",
                    task.final_outcome
                );
                assert_eq!(task.completed_count(), 1);
                assert_eq!(
                    task.tool_results[0].verdict,
                    crate::contracts::Verdict::Confirmed
                );
            } else {
                assert_ne!(
                    task.status,
                    TaskStatus::Succeeded,
                    "{:?}",
                    task.final_outcome
                );
                assert_eq!(task.completed_count(), 0);
            }
        }
    }

    struct ResultLoopProvider {
        source: PathBuf,
        destination: PathBuf,
    }
    struct BatchedReadProvider {
        paths: Vec<PathBuf>,
        calls: std::sync::atomic::AtomicUsize,
        missing_second: bool,
    }
    #[async_trait]
    impl ModelProvider for BatchedReadProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            UnconfiguredModelProvider.descriptor()
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if context.results.is_empty() {
                return crate::model::parse_turn(&json!({"goal":"Compare two known inputs","answer":"","actions":self.paths.iter().map(|path| json!({"kind":"read_file","payload":{"path":path,"max_bytes":128}})).collect::<Vec<_>>()}).to_string(), context.planning.task_id);
            }
            assert_eq!(
                context.results.len(),
                2,
                "The model must receive the whole batch together"
            );
            if self.missing_second {
                assert_eq!(
                    context
                        .results
                        .iter()
                        .filter(|result| result.verdict == crate::contracts::Verdict::Confirmed)
                        .count(),
                    1
                );
                assert_eq!(
                    context
                        .results
                        .iter()
                        .filter(|result| result.verdict == crate::contracts::Verdict::Failed)
                        .count(),
                    1
                );
                return Ok(ModelTurn::Answer(
                    "One input was read; the other was unavailable.".into(),
                ));
            }
            let actual = context
                .results
                .iter()
                .map(|result| {
                    assert_eq!(result.verdict, crate::contracts::Verdict::Confirmed);
                    result.output["text"].as_str().unwrap()
                })
                .collect::<BTreeSet<_>>();
            assert_eq!(
                actual,
                BTreeSet::from(["first real input", "second real input"])
            );
            Ok(ModelTurn::Answer("Compared both verified inputs.".into()))
        }
    }

    #[tokio::test]
    async fn independent_file_batch_uses_one_planning_call_and_verifies_each_read() {
        for missing_second in [false, true] {
            let data = tempdir().unwrap();
            let workspace = tempdir().unwrap();
            let root = workspace.path().canonicalize().unwrap();
            let paths = vec![root.join("first.txt"), root.join("second.txt")];
            std::fs::write(&paths[0], "first real input").unwrap();
            if !missing_second {
                std::fs::write(&paths[1], "second real input").unwrap();
            }
            let provider = Arc::new(BatchedReadProvider {
                paths,
                calls: 0.into(),
                missing_second,
            });
            let core = SageCore::new(CoreConfig::for_test(data.path()), provider.clone()).unwrap();
            let id = core
                .submit_scoped(
                    "Compare these two files".into(),
                    None,
                    false,
                    None,
                    vec![crate::contracts::ResourceScope {
                        root,
                        effects: BTreeSet::from([crate::contracts::Effect::Read]),
                    }],
                )
                .await
                .unwrap();
            let task = completed(&core, id).await;
            assert_eq!(
                task.status,
                if missing_second {
                    TaskStatus::Partial
                } else {
                    TaskStatus::Succeeded
                },
                "{:?}",
                task.final_outcome
            );
            assert_eq!(task.completed_count(), if missing_second { 1 } else { 2 });
            assert_eq!(
                provider.calls.load(std::sync::atomic::Ordering::Relaxed),
                2,
                "One planning turn plus one answer"
            );
        }
    }
    struct DirectoryDiscoveryProvider {
        page_size: u32,
        names: std::sync::Mutex<BTreeSet<String>>,
        candidate: std::sync::Mutex<Option<String>>,
    }
    #[async_trait]
    impl ModelProvider for DirectoryDiscoveryProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            UnconfiguredModelProvider.descriptor()
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            let scope = context
                .planning
                .untrusted_context
                .iter()
                .find(|item| item.source == "authorized_file_roots")
                .expect("scope must reach the planner");
            let scope: serde_json::Value = serde_json::from_str(&scope.content).unwrap();
            let root = PathBuf::from(scope["roots"][0]["path"].as_str().unwrap());
            assert_eq!(scope["roots"][0]["effects"], json!(["read"]));
            let latest = context.results.last();
            if latest.is_some_and(|result| result.tool == "read_file") {
                let text = latest.unwrap().output["text"].as_str().unwrap();
                return Ok(ModelTurn::Answer(format!("Discovered and read: {text}")));
            }
            let mut cursor = None;
            if let Some(result) = latest {
                assert_eq!(result.tool, "list_directory");
                assert_eq!(result.verdict, crate::contracts::Verdict::Confirmed);
                let page: crate::execution::directory::DirectoryPage =
                    serde_json::from_value(result.output.clone()).unwrap();
                for entry in page.entries {
                    assert_eq!(
                        entry.name_encoding,
                        crate::execution::directory::NameEncoding::Utf8
                    );
                    self.names.lock().unwrap().insert(entry.name.clone());
                    if entry.kind == crate::execution::directory::EntryKind::File
                        && entry.name.ends_with(".txt")
                    {
                        *self.candidate.lock().unwrap() = Some(entry.name);
                    }
                }
                if page.next_cursor.is_none() {
                    let name = self
                        .candidate
                        .lock()
                        .unwrap()
                        .clone()
                        .expect("text file must be discovered before it is read");
                    return Ok(proposal_turn(
                        context.planning.task_id,
                        Action::ReadFile {
                            path: root.join(name),
                            max_bytes: 1024,
                        },
                    ));
                }
                cursor = page.next_cursor;
            }
            Ok(proposal_turn(
                context.planning.task_id,
                Action::ListDirectory {
                    path: root,
                    page_size: self.page_size,
                    cursor,
                },
            ))
        }
    }
    #[tokio::test]
    async fn selected_folder_discovery_drives_reading_and_pages_survive_budget_continuation() {
        for (count, page_size) in [(7, 2), (35, 1)] {
            let state = tempdir().unwrap();
            let workspace = tempdir().unwrap();
            let root = workspace.path().canonicalize().unwrap();
            for n in 0..count - 1 {
                std::fs::write(root.join(format!("entry-{n:03}.md")), b"other source").unwrap();
            }
            let filename = format!("z-discovered-{}.txt", Uuid::new_v4());
            std::fs::write(root.join(&filename), b"folder-discovery-body").unwrap();
            let provider = Arc::new(DirectoryDiscoveryProvider {
                page_size,
                names: Default::default(),
                candidate: Default::default(),
            });
            let core = SageCore::new_with_secret_store(
                CoreConfig::for_test(state.path()),
                provider.clone(),
                Arc::new(MemorySecretStore::default()),
            )
            .unwrap();
            let mut events = core.events().subscribe();
            let mut id = core
                .submit_scoped(
                    "Read the text document in my selected folder".into(),
                    None,
                    false,
                    None,
                    vec![crate::contracts::ResourceScope {
                        root,
                        effects: [crate::contracts::Effect::Read].into(),
                    }],
                )
                .await
                .unwrap();
            let mut continuations = 0;
            let result = loop {
                let result = completed(&core, id).await;
                if result.status != TaskStatus::Interrupted {
                    break result;
                }
                assert!(result.budget_exhausted, "{:?}", result.final_outcome);
                timeout(Duration::from_secs(5), async {
                    while core.runtime.is_active(id) {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                core.resume_interrupted(id).await.unwrap();
                id = core
                    .get_task(id)
                    .await
                    .unwrap()
                    .continued_by
                    .expect("fresh budget must create a continuation");
                continuations += 1;
                assert!(continuations <= 1);
            };
            assert_eq!(
                result.status,
                TaskStatus::Succeeded,
                "{:?}",
                result.final_outcome
            );
            assert_eq!(
                result.final_outcome.as_deref(),
                Some("Discovered and read: folder-discovery-body")
            );
            assert_eq!(provider.names.lock().unwrap().len(), count);
            assert_eq!(
                provider.candidate.lock().unwrap().as_deref(),
                Some(filename.as_str())
            );
            assert_eq!(continuations, usize::from(count > 32));
            while let Ok(event) = events.try_recv() {
                assert!(!matches!(
                    event.kind,
                    CoreEventKind::ApprovalRequested { .. }
                ));
            }
            assert!(result.tool_results.iter().any(
                |r| r.tool == "read_file" && r.verdict == crate::contracts::Verdict::Confirmed
            ));
        }
    }
    fn proposal_turn(task_id: Uuid, action: Action) -> ModelTurn {
        ModelTurn::Actions(ActionGraph {
            goal: "Verified test task".into(),
            nodes: vec![ActionNode {
                proposal: ActionProposal {
                    id: Uuid::new_v4(),
                    task_id,
                    action,
                    expected_outcome: ExpectedOutcome::UserAnswered,
                    target_resource: "untrusted model target".into(),
                    provenance: Provenance::model(Vec::new()),
                    metadata: Default::default(),
                },
                depends_on: Default::default(),
            }],
        })
    }
    #[async_trait]
    impl ModelProvider for ResultLoopProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            UnconfiguredModelProvider.descriptor()
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            assert!(
                context
                    .planning
                    .trusted_constraints
                    .iter()
                    .any(|s| s.contains("never approval"))
            );
            Ok(match context.results.len() {
                0 => proposal_turn(
                    context.planning.task_id,
                    Action::ReadFile {
                        path: self.source.clone(),
                        max_bytes: 1024,
                    },
                ),
                1 => {
                    let text = context.results[0].output["text"]
                        .as_str()
                        .expect("actual file result");
                    assert_eq!(text, "orchid-42");
                    proposal_turn(
                        context.planning.task_id,
                        Action::WriteFile {
                            path: self.destination.clone(),
                            content: format!("Read: {text}"),
                            overwrite: false,
                        },
                    )
                }
                2 => ModelTurn::Answer("Read orchid-42 and saved the verified result.".into()),
                _ => panic!("unbounded tool loop"),
            })
        }
    }
    async fn wait_for_run_owner_release(core: &Arc<SageCore>, task: Uuid) {
        // A committed terminal projection can precede the final asynchronous
        // credential checkpoint. Undo and Continue retain their owner fence.
        timeout(Duration::from_secs(15), async {
            while core.runtime.is_active(task) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("run owner did not settle after its saved result");
    }

    async fn completed(core: &Arc<SageCore>, task: Uuid) -> Task {
        // This is a fixture liveness bound, not an operation latency target.
        // Encrypted-store startup plus concurrent filesystem tests can exceed 5s.
        timeout(Duration::from_secs(15), async {
            loop {
                let value = core.get_task(task).await.unwrap();
                if !value.status.is_active() {
                    break value;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("run did not reach a terminal or review state")
    }
    #[tokio::test]
    async fn actual_file_results_drive_later_actions_without_repeated_scope_approval() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let source = workspace.path().join("source.txt");
        let destination = workspace.path().join("answer.txt");
        std::fs::write(&source, "orchid-42").unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(ResultLoopProvider {
                source,
                destination: destination.clone(),
            }),
        )
        .unwrap();
        let mut events = core.events().subscribe();
        let task = core
            .submit_scoped(
                "Read and summarize the file".into(),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root: workspace.path().into(),
                    effects: BTreeSet::from([
                        crate::contracts::Effect::Read,
                        crate::contracts::Effect::Create,
                    ]),
                }],
            )
            .await
            .unwrap();
        let result = completed(&core, task).await;
        assert_eq!(
            result.status,
            TaskStatus::Succeeded,
            "{:?}",
            result.final_outcome
        );
        assert_eq!(result.completed_count(), 2);
        let read = result
            .actions
            .values()
            .find(|state| matches!(state.proposal.action, Action::ReadFile { .. }))
            .unwrap();
        let write = result
            .actions
            .values()
            .find(|state| matches!(state.proposal.action, Action::WriteFile { .. }))
            .unwrap();
        assert!(
            result.dependencies[&write.proposal.id].contains(&read.proposal.id),
            "Captured workflows must preserve cross-turn causality"
        );
        assert_eq!(
            std::fs::read_to_string(destination).unwrap(),
            "Read: orchid-42"
        );
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(
                event.kind,
                CoreEventKind::ApprovalRequested { .. }
            ));
        }
        assert_eq!(
            result.tool_results[0].label.sensitivity,
            crate::contracts::Sensitivity::Private
        );
    }

    struct ConversationManagementProvider {
        query: String,
        title: String,
        include_messages: bool,
    }

    #[async_trait]
    impl ModelProvider for ConversationManagementProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            UnconfiguredModelProvider.descriptor()
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            assert!(
                context
                    .planning
                    .available_tools
                    .iter()
                    .any(|tool| tool.name == "search_conversations")
            );
            match context.results.last() {
                None => Ok(proposal_turn(
                    context.planning.task_id,
                    Action::SearchConversations {
                        query: self.query.clone(),
                        include_messages: self.include_messages,
                        archived: None,
                        max_results: 10,
                        cursor: None,
                    },
                )),
                Some(result) if result.tool == "search_conversations" => {
                    let page: crate::conversation_control::SearchPage =
                        serde_json::from_value(result.output.clone())?;
                    assert!(page.complete);
                    assert_eq!(page.matches.len(), 1);
                    let found = &page.matches[0];
                    Ok(proposal_turn(
                        context.planning.task_id,
                        Action::UpdateConversation {
                            id: found.conversation.id,
                            expected_digest: found.digest.clone(),
                            title: Some(self.title.clone()),
                            pinned: Some(true),
                            archived: None,
                        },
                    ))
                }
                Some(result) => {
                    assert_eq!(result.tool, "update_conversation");
                    assert_eq!(result.verdict, crate::contracts::Verdict::Confirmed);
                    Ok(ModelTurn::Answer(format!(
                        "The conversation is now titled {:?} and pinned.",
                        result.output["conversation"]["title"].as_str().unwrap()
                    )))
                }
            }
        }
    }

    #[tokio::test]
    async fn conversation_metadata_model_tools_use_exact_approvals_and_verified_store_results() {
        for (stale_review,include_messages) in [(false,false),(true,false),(false,true),(true,true)] {
            let data = tempdir().unwrap();
            let core = SageCore::new(
                CoreConfig::for_test(data.path()),
                Arc::new(ConversationManagementProvider {
                    query: "Old project discussion".into(),
                    title: "Current project discussion".into(),
                    include_messages,
                }),
            )
            .unwrap();
            let target = core
                .store
                .ensure_conversation(None, if include_messages {"Neutral heading"} else {"Old project discussion"})
                .unwrap();
            if include_messages {
                core.store.append_message(&crate::knowledge::Message {
                    id:Uuid::new_v4(),conversation_id:target.id,task_id:None,role:"user".into(),
                    content:"Old project discussion: PRIVATE_BODY_NOT_RETURNED".into(),
                    provenance:crate::domain::Provenance::user(),created_at:chrono::Utc::now(),
                }).unwrap();
            }
            let mut events = core.events().subscribe();
            let task_id = core
                .submit_task("Rename and pin my old project conversation")
                .await
                .unwrap();
            let mut approvals = 0;
            timeout(Duration::from_secs(15), async {
                loop {
                    let event = events.recv().await.unwrap();
                    if let CoreEventKind::ApprovalRequested {
                        approval_id,
                        action_id,
                        digest,
                        ..
                    } = event.kind
                    {
                        approvals += 1;
                        if approvals == 2 && stale_review {
                            core.store
                                .update_conversation(
                                    target.id,
                                    "Edited while review was open",
                                    false,
                                    false,
                                )
                                .unwrap();
                        }
                        core.resolve_approval(
                            approval_id,
                            task_id,
                            action_id,
                            &digest,
                            ApprovalResolution::Approved {
                                native_authentication_satisfied: false,
                            },
                        )
                        .await
                        .unwrap();
                    }
                    if !core.get_task(task_id).await.unwrap().status.is_active() {
                        break;
                    }
                }
            })
            .await
            .expect("conversation metadata run did not settle");
            let task = completed(&core, task_id).await;
            assert_eq!(approvals, 2);
            assert!(!serde_json::to_string(&task.tool_results).unwrap().contains("PRIVATE_BODY_NOT_RETURNED"));
            let state = core.store.conversation_state(target.id).unwrap();
            if stale_review {
                assert_eq!(task.status, TaskStatus::Partial, "{:?}", task.final_outcome);
                assert_eq!(state.title, "Edited while review was open");
                assert!(!state.pinned);
                assert_eq!(task.completed_count(), 1);
            } else {
                assert_eq!(
                    task.status,
                    TaskStatus::Succeeded,
                    "{:?}",
                    task.final_outcome
                );
                assert_eq!(state.title, "Current project discussion");
                assert!(state.pinned);
                assert_eq!(task.completed_count(), 2);
                assert!(
                    core.snapshot(true)
                        .await
                        .knowledge
                        .unwrap()
                        .conversations
                        .iter()
                        .any(|conversation| conversation.id == target.id
                            && conversation.pinned
                            && conversation.title == state.title)
                );
            }
        }
    }

    struct DevicePreferenceProvider {
        supplied_name: Option<String>,
        forget: std::sync::atomic::AtomicBool,
    }
    #[async_trait]
    impl ModelProvider for DevicePreferenceProvider {
        fn descriptor(&self) -> ProviderDescriptor { UnconfiguredModelProvider.descriptor() }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> { unreachable!() }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> { unreachable!() }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            let Some(last) = context.results.last() else {
                return Ok(proposal_turn(context.planning.task_id, Action::InspectDevicePreferences {}));
            };
            if matches!(last.tool.as_str(), "save_device_preference" | "forget_device_preference") {
                return Ok(ModelTurn::Answer("The reviewed device preference change is saved. No content was sent.".into()));
            }
            let inspected = context.results.iter().find(|result| result.tool == "inspect_device_preferences").unwrap();
            let directory: crate::companion_devices::DeviceDirectory = serde_json::from_value(inspected.output["directory"].clone())?;
            let action = if self.forget.load(std::sync::atomic::Ordering::Acquire) {
                let device = directory.default_for(crate::companion_devices::DeviceKind::Iphone).unwrap();
                Action::ForgetDevicePreference { id: device.id, expected_revision: directory.revision, expected_digest: directory.digest()? }
            } else {
                let name = self.supplied_name.clone().or_else(|| {
                    context.results.iter().find(|result| result.tool == "ask_user")
                        .and_then(|result| result.output["answer"].as_str()).map(str::to_owned)
                });
                let Some(name) = name else {
                    return Ok(proposal_turn(context.planning.task_id, Action::AskUser { question: "What AirDrop name should I remember for your iPhone?".into() }));
                };
                Action::SaveDevicePreference {
                    expected_revision: directory.revision, expected_digest: directory.digest()?,
                    device: crate::companion_devices::DeviceProfileInput {
                        id: None, device_kind: crate::companion_devices::DeviceKind::Iphone,
                        name: name.clone(), route: crate::companion_devices::ShareRoute::Airdrop { recipient_hint: name },
                        default_for_sharing: true,
                    },
                }
            };
            Ok(proposal_turn(context.planning.task_id, action))
        }
    }

    #[tokio::test]
    async fn conversational_device_preferences_ask_once_review_changes_and_reject_stale_or_cancelled_writes() {
        for scenario in ["approved", "denied", "stale", "stopped", "ask"] {
            let data = tempdir().unwrap();
            let name = "User-selected pocket phone";
            let provider = Arc::new(DevicePreferenceProvider {
                supplied_name: (scenario != "ask").then(|| name.into()),
                forget: std::sync::atomic::AtomicBool::new(false),
            });
            let core = SageCore::new(CoreConfig::for_test(data.path()), provider.clone()).unwrap();
            let mut events = core.events().subscribe();
            let request = if scenario == "ask" { "Remember my iPhone as my default for sharing".into() }
                else { format!("Remember my iPhone's AirDrop name as {name} and use it as my default") };
            let task_id = core.submit_task(request).await.unwrap();
            let mut approvals = 0;
            let mut questions = 0;
            timeout(Duration::from_secs(15), async {
                loop {
                    match events.recv().await.unwrap().kind {
                        CoreEventKind::QuestionRequested { question_id, action_id, .. } => {
                            questions += 1;
                            assert_eq!(scenario, "ask");
                            core.answer_question(question_id, task_id, action_id, name.into()).await.unwrap();
                        }
                        CoreEventKind::ApprovalRequested { approval_id, action_id, digest, .. } => {
                            approvals += 1;
                            let task = core.get_task(task_id).await.unwrap();
                            assert!(matches!(task.actions[&action_id].proposal.action, Action::SaveDevicePreference { .. }));
                            if scenario == "stale" {
                                core.store.save_device_profile(0, crate::companion_devices::DeviceProfileInput {
                                    id: None, device_kind: crate::companion_devices::DeviceKind::Iphone,
                                    name: "Newer native edit".into(), route: crate::companion_devices::ShareRoute::Airdrop { recipient_hint: "Newer native edit".into() },
                                    default_for_sharing: true,
                                }).unwrap();
                            }
                            if scenario == "stopped" {
                                core.control_task(task_id, TaskStatus::Cancelled).await.unwrap();
                            } else {
                                core.resolve_approval(approval_id, task_id, action_id, &digest,
                                    if scenario == "denied" { ApprovalResolution::Denied }
                                    else { ApprovalResolution::Approved { native_authentication_satisfied: false } }).await.unwrap();
                            }
                        }
                        _ => (),
                    }
                    if !core.get_task(task_id).await.unwrap().status.is_active() { break; }
                }
            }).await.expect("device preference task did not settle");
            let task = completed(&core, task_id).await;
            assert_eq!(approvals, 1, "scenario={scenario}; outcome={:?}; actions={:?}", task.final_outcome, task.actions.values().map(|state| (&state.proposal.action, &state.error)).collect::<Vec<_>>());
            assert_eq!(questions, usize::from(scenario == "ask"));
            let directory = core.store.device_directory().unwrap();
            if matches!(scenario, "approved" | "ask") {
                assert_eq!(task.status, TaskStatus::Succeeded, "{:?}", task.final_outcome);
                assert_eq!(directory.devices.len(), 1);
                assert_eq!(directory.default_for(crate::companion_devices::DeviceKind::Iphone).unwrap().name, name);
                assert_eq!(task.completed_count(), 2 + usize::from(scenario == "ask"));
                provider.forget.store(true, std::sync::atomic::Ordering::Release);
                let forget = core.submit_task("Forget the saved default device preference for my iPhone; keep pairing and files").await.unwrap();
                let mut forget_approvals = 0;
                timeout(Duration::from_secs(15), async {
                    loop {
                        if let CoreEventKind::ApprovalRequested { approval_id, action_id, digest, .. } = events.recv().await.unwrap().kind {
                            forget_approvals += 1;
                            core.resolve_approval(approval_id, forget, action_id, &digest, ApprovalResolution::Approved { native_authentication_satisfied: false }).await.unwrap();
                        }
                        if !core.get_task(forget).await.unwrap().status.is_active() { break; }
                    }
                }).await.unwrap();
                let task = completed(&core, forget).await;
                assert_eq!(task.status, TaskStatus::Succeeded, "{:?}", task.final_outcome);
                assert_eq!(forget_approvals, 1);
                assert!(core.store.device_directory().unwrap().devices.is_empty());
            } else {
                assert_ne!(task.status, TaskStatus::Succeeded);
                assert_eq!(task.completed_count(), 1);
                if scenario == "stale" { assert_eq!(directory.devices[0].name, "Newer native edit"); }
                else { assert!(directory.devices.is_empty()); }
            }
        }
    }

    struct MemoryManagementProvider {
        forgetting: std::sync::atomic::AtomicBool,
        correcting: std::sync::atomic::AtomicBool,
        calls: std::sync::atomic::AtomicUsize,
        hold_next: std::sync::atomic::AtomicBool,
        reader_started: tokio::sync::Notify,
        release_reader: tokio::sync::Notify,
    }
    #[async_trait]
    impl ModelProvider for MemoryManagementProvider {
        fn descriptor(&self) -> ProviderDescriptor { UnconfiguredModelProvider.descriptor() }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> { unreachable!() }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> { unreachable!() }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.hold_next.swap(false, std::sync::atomic::Ordering::AcqRel) {
                self.reader_started.notify_one();
                self.release_reader.notified().await;
                return Ok(ModelTurn::Answer("Late answer containing the former notebook preference".into()));
            }
            if !self.forgetting.load(std::sync::atomic::Ordering::Acquire) {
                return Ok(if context.results.is_empty() {
                    proposal_turn(context.planning.task_id, Action::RememberMemory {
                        kind: crate::knowledge::MemoryKind::Preference,
                        subject: "notebook dividers".into(), content: "Use violet section dividers".into(),
                        scope: crate::memory_control::MemoryScope::Global,
                    })
                } else { ModelTurn::Answer("Saved the exact reviewed notebook preference.".into()) });
            }
            let Some(result) = context.results.last() else {
                return Ok(proposal_turn(context.planning.task_id, Action::SearchMemories {
                    query: "violet".into(), enabled_only: true, max_results: 10, cursor: None,
                }));
            };
            assert_eq!(result.tool, "search_memories", "No provider turn may follow verified forgetting");
            let page: crate::memory_control::SearchPage = serde_json::from_value(result.output.clone())?;
            let memory = page.matches.first().expect("actual saved memory from the storage observer");
            let action = if self.correcting.load(std::sync::atomic::Ordering::Acquire) {
                Action::UpdateMemory { id: memory.id, expected_digest: memory.digest.clone(), subject: "notebook dividers".into(), content: "Use green section dividers".into() }
            } else { Action::ForgetMemory { id: memory.id, expected_digest: memory.digest.clone() } };
            Ok(proposal_turn(context.planning.task_id, action))
        }
    }

    #[tokio::test]
    async fn conversational_memories_review_exact_content_stop_readers_and_finish_forgetting_without_another_model_call() {
        for scenario in ["approved", "denied", "stopped"] {
            let data = tempdir().unwrap();
            let provider = Arc::new(MemoryManagementProvider {
                forgetting: false.into(), correcting: false.into(), calls: 0.into(), hold_next: false.into(),
                reader_started: tokio::sync::Notify::new(), release_reader: tokio::sync::Notify::new(),
            });
            let core = SageCore::new(CoreConfig::for_test(data.path()), provider.clone()).unwrap();
            let mut events = core.events().subscribe();
            let id = core.submit_task("Remember that my notebook uses violet section dividers for future chats").await.unwrap();
            let mut approvals = 0;
            timeout(Duration::from_secs(15), async {
                loop {
                    if let CoreEventKind::ApprovalRequested { approval_id, action_id, digest, .. } = events.recv().await.unwrap().kind {
                        approvals += 1;
                        let task = core.get_task(id).await.unwrap();
                        let proposal = &task.actions[&action_id].proposal;
                        assert!(matches!(proposal.action, Action::RememberMemory { .. }));
                        assert!(crate::policy::prepared_preview(proposal).unwrap().contains("Use violet section dividers"));
                        assert!(core.store.memories(None, false, 500).unwrap().is_empty());
                        if scenario == "stopped" { core.control_task(id, TaskStatus::Cancelled).await.unwrap(); }
                        else { core.resolve_approval(approval_id, id, action_id, &digest,
                            if scenario == "denied" { ApprovalResolution::Denied }
                            else { ApprovalResolution::Approved { native_authentication_satisfied: false } }).await.unwrap(); }
                    }
                    if !core.get_task(id).await.unwrap().status.is_active() { break; }
                }
            }).await.unwrap();
            let saved = completed(&core, id).await;
            assert_eq!(approvals, 1);
            if scenario != "approved" {
                assert_ne!(saved.status, TaskStatus::Succeeded);
                assert!(core.store.memories(None, false, 500).unwrap().is_empty());
                continue;
            }
            assert_eq!(saved.status, TaskStatus::Succeeded, "{:?}", saved.final_outcome);
            assert_eq!(saved.completed_count(), 1);
            let memories = core.store.memories(None, false, 500).unwrap();
            assert_eq!(memories.len(), 1, "management is not duplicated into episodic memory");
            assert_eq!(memories[0].provenance.source_id, saved.message_id.map(|id| id.to_string()));
            wait_for_run_owner_release(&core, id).await;
            provider.hold_next.store(true, std::sync::atomic::Ordering::Release);
            let reader = core.submit_task("Explain my notebook preference").await.unwrap();
            timeout(Duration::from_secs(15), provider.reader_started.notified()).await.unwrap();
            provider.forgetting.store(true, std::sync::atomic::Ordering::Release);
            let before_calls = provider.calls.load(std::sync::atomic::Ordering::Acquire);
            let forget = core.submit_in_conversation("Forget the saved violet notebook preference".into(), saved.conversation_id, false, None).await.unwrap();
            let mut forget_approvals = 0;
            timeout(Duration::from_secs(15), async {
                loop {
                    if let CoreEvent { task_id: Some(current), kind: CoreEventKind::ApprovalRequested { approval_id, action_id, digest, .. }, .. } = events.recv().await.unwrap() {
                        if current != forget { continue; }
                        forget_approvals += 1;
                        core.resolve_approval(approval_id, forget, action_id, &digest,
                            ApprovalResolution::Approved { native_authentication_satisfied: false }).await.unwrap();
                    }
                    if !core.get_task(forget).await.unwrap().status.is_active() { break; }
                }
            }).await.unwrap();
            let forgotten = completed(&core, forget).await;
            assert_eq!(forgotten.status, TaskStatus::Succeeded, "{:?}", forgotten.final_outcome);
            assert_eq!(forgotten.completed_count(), 2);
            assert_eq!(forget_approvals, 2, "each private search and exact removal is reviewed");
            assert_eq!(provider.calls.load(std::sync::atomic::Ordering::Acquire)-before_calls, 2);
            assert_eq!(core.get_task(reader).await.unwrap().status, TaskStatus::Cancelled);
            provider.release_reader.notify_one();
            wait_for_run_owner_release(&core, reader).await;
            assert!(core.store.task_data_is_retired(forget).unwrap());
            assert!(core.store.memories(None, false, 500).unwrap().is_empty());
            assert!(core.store.context_messages(saved.conversation_id.unwrap(), 100).unwrap().is_empty());
            assert_eq!(forgotten.tool_results.last().unwrap().output, json!({"retention_revoked":true}));
            assert_eq!(forgotten.final_outcome.as_deref(), Some("Removed the saved memory. Start a new request for any remaining work."));
            assert!(!core.store.load_tasks(true).unwrap().iter().any(|task| task.final_outcome.as_deref().is_some_and(|answer| answer.contains("Late answer containing"))));
        }
    }

    #[tokio::test]
    async fn conversational_memory_correction_replaces_one_fact_and_ends_before_another_model_turn() {
        let data = tempdir().unwrap();
        let provider = Arc::new(MemoryManagementProvider {
            forgetting: true.into(), correcting: true.into(), calls: 0.into(), hold_next: false.into(),
            reader_started: tokio::sync::Notify::new(), release_reader: tokio::sync::Notify::new(),
        });
        let core = SageCore::new(CoreConfig::for_test(data.path()), provider.clone()).unwrap();
        let original = core.store.remember("Notebook dividers are violet", Uuid::new_v4()).unwrap();
        let mut events = core.events().subscribe();
        let id = core.submit_task("Correct the saved notebook divider color to green").await.unwrap();
        let mut approvals = 0;
        timeout(Duration::from_secs(15), async {
            loop {
                if let CoreEventKind::ApprovalRequested { approval_id, action_id, digest, .. } = events.recv().await.unwrap().kind {
                    approvals += 1;
                    let task = core.get_task(id).await.unwrap();
                    if let Action::UpdateMemory { .. } = task.actions[&action_id].proposal.action {
                        let review = crate::policy::prepared_preview(&task.actions[&action_id].proposal).unwrap();
                        assert!(review.contains("Notebook dividers are violet") && review.contains("Use green section dividers"));
                    }
                    core.resolve_approval(approval_id, id, action_id, &digest,
                        ApprovalResolution::Approved { native_authentication_satisfied: false }).await.unwrap();
                }
                if !core.get_task(id).await.unwrap().status.is_active() { break; }
            }
        }).await.unwrap();
        let task = completed(&core, id).await;
        assert_eq!(task.status, TaskStatus::Succeeded, "{:?}", task.final_outcome);
        assert_eq!(approvals, 2);
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::Acquire), 2);
        assert_eq!(task.completed_count(), 2);
        let memories = core.store.memories(None, false, 500).unwrap();
        assert_eq!(memories.len(), 1);
        assert_eq!(memories[0].id, original.id);
        assert_eq!(memories[0].kind, original.kind);
        assert_eq!(memories[0].metadata, original.metadata);
        assert_eq!(memories[0].content, "Use green section dividers");
        assert_eq!(memories[0].provenance.source_id, task.message_id.map(|id| id.to_string()));
        assert!(core.store.task_data_is_retired(id).unwrap());
        assert_eq!(task.tool_results.last().unwrap().output, json!({"retention_revoked":true}));
        assert_eq!(task.final_outcome.as_deref(), Some("Updated the saved memory. Start a new request for any remaining work."));
    }

    #[tokio::test]
    async fn memory_search_recovery_after_expired_review_revalidates_the_page_and_requires_new_approval() {
        for scenario in ["unchanged", "changed", "missing_page"] {
            let data = tempdir().unwrap();
            let provider = Arc::new(MemoryManagementProvider {
                forgetting: true.into(), correcting: true.into(), calls: 0.into(), hold_next: false.into(),
                reader_started: tokio::sync::Notify::new(), release_reader: tokio::sync::Notify::new(),
            });
            let core = SageCore::new(CoreConfig::for_test(data.path()), provider.clone()).unwrap();
            let original = core.store.remember("Notebook dividers are violet", Uuid::new_v4()).unwrap();
            let mut events = core.events().subscribe();
            let id = core.submit_task("Correct my saved notebook divider preference to green").await.unwrap();
            let mut expired = None;
            timeout(Duration::from_secs(15), async {
                loop {
                    if let CoreEventKind::ApprovalRequested { approval_id, action_id, digest, .. } = events.recv().await.unwrap().kind {
                        let task = core.get_task(id).await.unwrap();
                        if matches!(task.actions[&action_id].proposal.action, Action::SearchMemories { .. }) {
                            core.resolve_approval(approval_id, id, action_id, &digest,
                                ApprovalResolution::Approved { native_authentication_satisfied: false }).await.unwrap();
                        } else {
                            assert!(matches!(task.actions[&action_id].proposal.action, Action::UpdateMemory { .. }));
                            assert_eq!(task.completed_count(), 1);
                            expired = Some((approval_id, action_id, digest));
                            break;
                        }
                    }
                }
            }).await.unwrap();
            // Advance only the actual approval timer; storage and recovery run
            // on the normal clock. No five-minute wall-clock sleep is needed.
            tokio::time::pause();
            tokio::time::advance(APPROVAL_TIMEOUT + Duration::from_secs(1)).await;
            tokio::time::resume();
            let interrupted = completed(&core, id).await;
            assert_eq!(interrupted.status, TaskStatus::Interrupted);
            wait_for_run_owner_release(&core, id).await;
            assert!(interrupted.final_outcome.as_deref().unwrap().contains("Approval expired"));
            assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 2, "expiry cannot silently reopen planning");
            assert_eq!(core.store.memories(None, false, 500).unwrap()[0].content, original.content);
            if scenario == "changed" {
                core.store.set_memory_record_enabled(original.id, false).unwrap();
            } else if scenario == "missing_page" {
                core.update_task(id, |task| {
                    task.tool_results.retain(|result| result.tool != "search_memories");
                    Ok(())
                }).await.unwrap();
            }
            core.resume_interrupted(id).await.unwrap();
            if scenario != "unchanged" {
                wait_for_run_owner_release(&core, id).await;
                let result = core.get_task(id).await.unwrap();
                assert_eq!(result.status, TaskStatus::Interrupted);
                assert!(result.final_outcome.as_deref().unwrap().contains("Recovery requires review"));
                assert_eq!(core.store.memories(None, false, 500).unwrap()[0].content, original.content);
                while let Ok(event) = events.try_recv() {
                    assert!(!matches!(event.kind, CoreEventKind::ApprovalRequested { .. }), "a stale or absent page cannot reach a new mutation review");
                }
                continue;
            }
            let fresh = timeout(Duration::from_secs(15), async {
                loop {
                    if let CoreEventKind::ApprovalRequested { approval_id, action_id, digest, .. } = events.recv().await.unwrap().kind {
                        break (approval_id, action_id, digest);
                    }
                }
            }).await.unwrap();
            let old = expired.unwrap();
            assert_ne!(fresh.0, old.0);
            assert_eq!(fresh.1, old.1);
            assert!(core.resolve_approval(old.0, id, old.1, &old.2,
                ApprovalResolution::Approved { native_authentication_satisfied: false }).await.is_err());
            assert_eq!(core.store.memories(None, false, 500).unwrap()[0].content, original.content);
            core.resolve_approval(fresh.0, id, fresh.1, &fresh.2,
                ApprovalResolution::Approved { native_authentication_satisfied: false }).await.unwrap();
            let result = completed(&core, id).await;
            assert_eq!(result.status, TaskStatus::Succeeded, "{:?}", result.final_outcome);
            assert_eq!(result.completed_count(), 2);
            assert_eq!(result.execution_attempt, 1);
            assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 2, "recovery reuses no model-generated replacement or new provider turn");
            let memories = core.store.memories(None, false, 500).unwrap();
            assert_eq!(memories.len(), 1);
            assert_eq!(memories[0].id, original.id);
            assert_eq!(memories[0].content, "Use green section dividers");
        }
    }

    #[tokio::test]
    async fn memory_mutation_claims_require_a_verified_action_plan() {
        for request in ["Remember this project preference", "Forget the obsolete project preference"] {
            let data = tempdir().unwrap();
            let core = SageCore::new(CoreConfig::for_test(data.path()), Arc::new(UnconfiguredModelProvider)).unwrap();
            let mut task = Task::new(request); let id = task.id;
            core.store.save_task(&mut task).unwrap(); core.tasks.write().await.insert(id, task);
            core.finish_answer(id, "The requested memory change was completed.".into()).await.unwrap();
            let task = core.get_task(id).await.unwrap();
            assert_eq!(task.status, TaskStatus::Failed);
            assert!(task.final_outcome.as_deref().unwrap().contains("no executable action plan"));
        }
    }

    struct ModelSelectionProvider {
        calls: std::sync::atomic::AtomicUsize,
    }
    #[async_trait]
    impl ModelProvider for ModelSelectionProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            UnconfiguredModelProvider.descriptor()
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match context.results.last() {
                None => Ok(proposal_turn(
                    context.planning.task_id,
                    Action::InspectModelConnections {},
                )),
                Some(result) => {
                    assert_eq!(result.tool, "inspect_model_connections");
                    let settings: crate::model_control::ModelSettings =
                        serde_json::from_value(result.output["settings"].clone())?;
                    Ok(proposal_turn(
                        context.planning.task_id,
                        Action::SelectModelConnection {
                            selection: crate::model_configuration::Selection::Disabled,
                            expected_revision: settings.revision,
                            expected_digest: settings.digest()?,
                        },
                    ))
                }
            }
        }
    }

    #[tokio::test]
    async fn model_selection_finishes_from_verified_settings_without_calling_another_model() {
        for deny_selection in [false, true] {
            let data = tempdir().unwrap();
            let provider = Arc::new(ModelSelectionProvider {
                calls: std::sync::atomic::AtomicUsize::new(0),
            });
            let core = SageCore::new(CoreConfig::for_test(data.path()), provider.clone()).unwrap();
            let mut events = core.events().subscribe();
            let task_id = core
                .submit_task("Disable model answers for future requests")
                .await
                .unwrap();
            let mut approvals = 0;
            timeout(Duration::from_secs(15), async {
                loop {
                    if let CoreEventKind::ApprovalRequested {
                        approval_id,
                        action_id,
                        digest,
                        ..
                    } = events.recv().await.unwrap().kind
                    {
                        approvals += 1;
                        core.resolve_approval(
                            approval_id,
                            task_id,
                            action_id,
                            &digest,
                            if approvals == 2 && deny_selection {
                                ApprovalResolution::Denied
                            } else {
                                ApprovalResolution::Approved {
                                    native_authentication_satisfied: false,
                                }
                            },
                        )
                        .await
                        .unwrap();
                    }
                    if !core.get_task(task_id).await.unwrap().status.is_active() {
                        break;
                    }
                }
            })
            .await
            .expect("model-selection task did not settle");
            let task = completed(&core, task_id).await;
            let settings = core.model.durable_view().unwrap();
            assert_eq!(approvals, 2);
            assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
            if deny_selection {
                assert_eq!(
                    settings.selection,
                    crate::model_configuration::Selection::Startup
                );
                assert_eq!(task.status, TaskStatus::Partial, "{:?}", task.final_outcome);
                assert_eq!(task.completed_count(), 1);
            } else {
                assert_eq!(
                    settings.selection,
                    crate::model_configuration::Selection::Disabled
                );
                assert_eq!(
                    task.status,
                    TaskStatus::Succeeded,
                    "{:?}",
                    task.final_outcome
                );
                assert_eq!(task.completed_count(), 2);
                assert!(
                    task.final_outcome
                        .as_deref()
                        .unwrap()
                        .contains("readiness was not tested")
                );
            }
        }
    }

    struct ScheduleRequestProvider {
        request: crate::schedule_control::ScheduleRequest,
        calls: std::sync::atomic::AtomicUsize,
        try_delegation: bool,
    }
    #[async_trait]
    impl ModelProvider for ScheduleRequestProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            UnconfiguredModelProvider.descriptor()
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if context.planning.user_request == self.request.instructions {
                if self.try_delegation {
                    return Ok(proposal_turn(
                        context.planning.task_id,
                        Action::CreateSchedule {
                            schedule: self.request.clone(),
                        },
                    ));
                }
                if let Some(result) = context.results.last() {
                    assert_eq!(result.tool, "read_file");
                    assert_eq!(result.verdict, crate::contracts::Verdict::Confirmed);
                    return Ok(ModelTurn::Answer(format!(
                        "Verified scheduled read: {}",
                        result.output["text"].as_str().unwrap()
                    )));
                }
                let crate::schedule_control::ScheduleTrigger::FileCondition { path, .. } =
                    &self.request.trigger
                else {
                    unreachable!()
                };
                return Ok(proposal_turn(
                    context.planning.task_id,
                    Action::ReadFile {
                        path: path.clone(),
                        max_bytes: 1024,
                    },
                ));
            }
            assert!(
                context.results.is_empty(),
                "The creation result must finish without claiming future execution"
            );
            assert!(
                context
                    .planning
                    .available_tools
                    .iter()
                    .any(|tool| tool.name == "create_schedule")
            );
            Ok(proposal_turn(
                context.planning.task_id,
                Action::CreateSchedule {
                    schedule: self.request.clone(),
                },
            ))
        }
    }

    fn scheduled_fixture_request(folder: &std::path::Path) -> crate::schedule_control::ScheduleRequest {
        crate::schedule_control::ScheduleRequest {
            name: "Inspect selected source".into(),
            instructions: format!("Read \"{}\"", folder.join("source.txt").display()),
            trigger: crate::schedule_control::ScheduleTrigger::FileCondition {
                path: folder.join("source.txt"),
                condition: crate::schedule_control::FileCondition::FileExists,
            },
            resources: vec![crate::contracts::ResourceScope {
                root: folder.to_path_buf(),
                effects: [crate::contracts::Effect::Read].into_iter().collect(),
            }],
            expires_at: Utc::now() + ChronoDuration::minutes(10),
            maximum_runs: 1,
        }
    }

    #[tokio::test]
    async fn reviewed_schedule_fires_through_the_real_broker_with_its_own_finite_read_scope() {
        let data = tempdir().unwrap();
        let files = tempdir().unwrap();
        let folder = files.path().canonicalize().unwrap();
        std::fs::write(folder.join("source.txt"), "chronicle-one").unwrap();
        let provider = Arc::new(ScheduleRequestProvider {
            request: scheduled_fixture_request(&folder),
            calls: std::sync::atomic::AtomicUsize::new(0),
            try_delegation: false,
        });
        let core = SageCore::new(CoreConfig::for_test(data.path()), provider.clone()).unwrap();
        let mut events = core.events().subscribe();
        let task_id = core
            .submit_task("Create a bounded background task for the selected material")
            .await
            .unwrap();
        let (approval_id, action_id, digest) = timeout(Duration::from_secs(15), async {
            loop {
                if let CoreEventKind::ApprovalRequested {
                    approval_id,
                    action_id,
                    digest,
                    ..
                } = events.recv().await.unwrap().kind
                {
                    break (approval_id, action_id, digest);
                }
            }
        })
        .await
        .unwrap();
        assert!(core.store.schedules().unwrap().is_empty());
        core.scheduler_tick(&mut Default::default()).await.unwrap();
        core.resolve_approval(
            approval_id,
            task_id,
            action_id,
            &digest,
            ApprovalResolution::Approved {
                native_authentication_satisfied: false,
            },
        )
        .await
        .unwrap();
        let creator = completed(&core, task_id).await;
        assert_eq!(
            creator.status,
            TaskStatus::Succeeded,
            "{:?}",
            creator.final_outcome
        );
        assert_eq!(creator.completed_count(), 1);
        assert!(creator.contract.as_ref().unwrap().resources.is_empty());
        let schedule = core.store.schedules().unwrap().remove(0);
        assert_eq!(schedule.id, action_id);
        assert!(schedule.last_task_id.is_none());
        assert_eq!(creator.tool_results[0].output["future_task_pending"], true);
        core.scheduler_tick(&mut Default::default()).await.unwrap();
        let fired = core.store.schedule(schedule.id).unwrap().unwrap();
        let run = fired
            .last_task_id
            .expect("a condition firing must submit one task");
        let outcome = completed(&core, run).await;
        assert_eq!(
            outcome.status,
            TaskStatus::Succeeded,
            "{:?}",
            outcome.final_outcome
        );
        assert!(outcome.background);
        assert_eq!(
            outcome.contract.as_ref().unwrap().resources,
            provider.request.resources
        );
        assert_eq!(outcome.tool_results[0].output["text"], "chronicle-one");
        assert!(!fired.enabled);
        assert_eq!(fired.remaining_runs, 0);
        core.scheduler_tick(&mut Default::default()).await.unwrap();
        assert_eq!(
            core.store
                .schedule(schedule.id)
                .unwrap()
                .unwrap()
                .last_task_id,
            Some(run)
        );
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 3);
        while let Ok(event) = events.try_recv() {
            assert!(
                !matches!(event.kind, CoreEventKind::ApprovalRequested { .. }),
                "The firing may reuse only its approved read scope"
            );
        }
    }

    #[tokio::test]
    async fn schedule_denial_or_a_changed_reviewed_folder_creates_no_future_authority() {
        for replace_folder in [false, true] {
            let data = tempdir().unwrap();
            let files = tempdir().unwrap();
            let folder = files.path().join("selected");
            std::fs::create_dir(&folder).unwrap();
            let folder = folder.canonicalize().unwrap();
            std::fs::write(folder.join("source.txt"), "preserved").unwrap();
            let core = SageCore::new(
                CoreConfig::for_test(data.path()),
                Arc::new(ScheduleRequestProvider {
                    request: scheduled_fixture_request(&folder),
                    calls: std::sync::atomic::AtomicUsize::new(0),
                    try_delegation: false,
                }),
            )
            .unwrap();
            let mut events = core.events().subscribe();
            let task_id = core
                .submit_task("Create a bounded background task for selected files")
                .await
                .unwrap();
            timeout(Duration::from_secs(15), async {
                loop {
                    if let CoreEventKind::ApprovalRequested {
                        approval_id,
                        action_id,
                        digest,
                        ..
                    } = events.recv().await.unwrap().kind
                    {
                        if replace_folder {
                            std::fs::rename(&folder, files.path().join("previous")).unwrap();
                            std::fs::create_dir(&folder).unwrap();
                        }
                        core.resolve_approval(
                            approval_id,
                            task_id,
                            action_id,
                            &digest,
                            if replace_folder {
                                ApprovalResolution::Approved {
                                    native_authentication_satisfied: false,
                                }
                            } else {
                                ApprovalResolution::Denied
                            },
                        )
                        .await
                        .unwrap();
                        break;
                    }
                }
            })
            .await
            .unwrap();
            let outcome = completed(&core, task_id).await;
            assert_eq!(
                outcome.status,
                TaskStatus::Failed,
                "{:?}",
                outcome.final_outcome
            );
            assert!(core.store.schedules().unwrap().is_empty());
            assert_eq!(core.store.conversations().unwrap().len(), 1);
            core.scheduler_tick(&mut Default::default()).await.unwrap();
            assert_eq!(core.snapshot(true).await.tasks.len(), 1);
        }
    }

    #[tokio::test]
    async fn global_stop_cancels_schedule_creation_waiting_for_the_scheduler_lane() {
        let data = tempdir().unwrap();
        let files = tempdir().unwrap();
        let folder = files.path().canonicalize().unwrap();
        std::fs::write(folder.join("source.txt"), "retained").unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(ScheduleRequestProvider {
                request: scheduled_fixture_request(&folder),
                calls: std::sync::atomic::AtomicUsize::new(0),
                try_delegation: false,
            }),
        )
        .unwrap();
        let mut events = core.events().subscribe();
        let task_id = core
            .submit_task("Create a bounded background task for selected files")
            .await
            .unwrap();
        let (approval_id, action_id, digest) = timeout(Duration::from_secs(15), async {
            loop {
                if let CoreEventKind::ApprovalRequested {
                    approval_id,
                    action_id,
                    digest,
                    ..
                } = events.recv().await.unwrap().kind
                {
                    break (approval_id, action_id, digest);
                }
            }
        })
        .await
        .unwrap();
        let scheduler = core.scheduler_lane.lock().await;
        core.resolve_approval(
            approval_id,
            task_id,
            action_id,
            &digest,
            ApprovalResolution::Approved {
                native_authentication_satisfied: false,
            },
        )
        .await
        .unwrap();
        let stopped = core.clone();
        let stop = tokio::spawn(async move { stopped.stop_all_tasks().await });
        timeout(Duration::from_secs(15), async {
            while !core.runtime.is_stopped(task_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(core.store.schedules().unwrap().is_empty());
        drop(scheduler);
        stop.await.unwrap().unwrap();
        assert_eq!(
            completed(&core, task_id).await.status,
            TaskStatus::Cancelled
        );
        assert!(core.store.schedules().unwrap().is_empty());
    }

    #[tokio::test]
    async fn scheduled_read_authority_cannot_authorize_another_schedule_without_a_fresh_decision() {
        let data = tempdir().unwrap();
        let files = tempdir().unwrap();
        let folder = files.path().canonicalize().unwrap();
        std::fs::write(folder.join("source.txt"), "retained").unwrap();
        let provider = Arc::new(ScheduleRequestProvider {
            request: scheduled_fixture_request(&folder),
            calls: std::sync::atomic::AtomicUsize::new(0),
            try_delegation: true,
        });
        let core = SageCore::new(CoreConfig::for_test(data.path()), provider).unwrap();
        let mut events = core.events().subscribe();
        let creator = core
            .submit_task("Create a bounded background task for selected files")
            .await
            .unwrap();
        async fn next_decision(events: &mut tokio::sync::broadcast::Receiver<CoreEvent>) -> (Uuid,Uuid,Uuid,String) {
            loop {
                let event = events.recv().await.unwrap();
                if let CoreEventKind::ApprovalRequested {
                    approval_id,
                    action_id,
                    digest,
                    ..
                } = event.kind
                {
                    return (event.task_id.unwrap(), approval_id, action_id, digest);
                }
            }
        }
        let (task_id, approval_id, action_id, digest) =
            timeout(Duration::from_secs(15), next_decision(&mut events))
                .await
                .unwrap();
        assert_eq!(task_id, creator);
        core.resolve_approval(
            approval_id,
            task_id,
            action_id,
            &digest,
            ApprovalResolution::Approved {
                native_authentication_satisfied: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            completed(&core, creator).await.status,
            TaskStatus::Succeeded
        );
        core.scheduler_tick(&mut Default::default()).await.unwrap();
        let (task_id, approval_id, action_id, digest) =
            timeout(Duration::from_secs(15), next_decision(&mut events))
                .await
                .unwrap();
        assert_ne!(task_id, creator);
        assert!(core.get_task(task_id).await.unwrap().background);
        assert_eq!(core.store.schedules().unwrap().len(), 1);
        core.resolve_approval(
            approval_id,
            task_id,
            action_id,
            &digest,
            ApprovalResolution::Denied,
        )
        .await
        .unwrap();
        assert_eq!(completed(&core, task_id).await.status, TaskStatus::Failed);
        assert_eq!(core.store.schedules().unwrap().len(), 1);
    }

    struct ToolDiscoveryFixture {
        source: PathBuf,
        repeat: bool,
        argument_mode: u8,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[tokio::test]
    async fn device_preferences_cannot_invent_companion_trust_or_task_authority() {
        use crate::companion_devices::{DeviceKind,DeviceProfileInput,ShareRoute};
        use sage_protocol::sage::ipc::v2::{DeviceDirectoryCommand,SaveDeviceProfile,device_directory_command::Operation};
        let temp=tempdir().unwrap();
        let core=SageCore::new(CoreConfig::for_test(temp.path()),Arc::new(UnconfiguredModelProvider)).unwrap();
        let mut profile=DeviceProfileInput {id:None,device_kind:DeviceKind::Iphone,name:"Phone fixture".into(),
            route:ShareRoute::Companion {peer_id:"ab".repeat(32)},default_for_sharing:true};
        let command=|profile:&DeviceProfileInput,revision|DeviceDirectoryCommand {
            operation:Some(Operation::Save(SaveDeviceProfile {expected_revision:revision,profile_json:serde_json::to_vec(profile).unwrap()}))};
        assert!(matches!(core.device_directory_command(command(&profile,0)).await,Err(CoreError::PermissionRequired(_))));
        assert_eq!(core.store.device_directory().unwrap().revision,0);
        profile.route=ShareRoute::Airdrop {recipient_hint:"Phone fixture".into()};
        let saved=core.device_directory_command(command(&profile,0)).await.unwrap();
        assert_eq!(saved.default_for(DeviceKind::Iphone).unwrap().name,"Phone fixture");
        let task=crate::domain::Task::new("Explain the saved device preference");
        let context=crate::context::build_context(&core.store,&task,crate::features::descriptors(),vec![]).unwrap();
        assert!(context.untrusted_context.iter().any(|item|item.source=="configured_devices"));
        core.store.with_connection(|db| {
            for table in ["tasks","capabilities","permissions"] {
                let count:i64=db.query_row(&format!("SELECT COUNT(*) FROM {table}"),[],|row|row.get(0))?;
                assert_eq!(count,0);
            }
            Ok(())
        }).unwrap();
        assert!(core.device_directory_command(command(&profile,0)).await.is_err());
        assert_eq!(core.store.device_directory().unwrap(),saved);
    }

    #[async_trait]
    impl ModelProvider for ToolDiscoveryFixture {
        fn descriptor(&self) -> ProviderDescriptor { UnconfiguredModelProvider.descriptor() }
        fn tool_schema_limit(&self) -> Option<usize> { Some(2) }
        async fn create_plan(&self, _:PlanningContext) -> CoreResult<ActionGraph> { unreachable!() }
        async fn replan(&self, _:ReplanContext) -> CoreResult<ActionGraph> { unreachable!() }
        async fn next_turn(&self, context:TurnContext) -> CoreResult<ModelTurn> {
            self.calls.fetch_add(1,std::sync::atomic::Ordering::SeqCst);
            let loaded=context.planning.available_tools.iter().any(|tool|tool.name=="read_file");
            if !loaded || self.repeat {
                // Exercise the production codec before the broker's catalog,
                // approval and repeated-selection checks, without inference.
                let message=serde_json::json!({"role":"assistant","content":serde_json::json!({"kind":"load_tools","names":["read_file"]}).to_string()});
                let response=serde_json::to_vec(&serde_json::json!({"done":true,"done_reason":"stop","message":message}))?;
                let codec=crate::openai_provider::OpenAIResponsesProvider::configured(crate::secrets::SecretBytes::new(Vec::new()),"fixture-small".into(),"http://127.0.0.1:11434/api/chat")?;
                return codec.decode_response(&response,&context);
            }
            assert!(!context.planning.available_tools.iter().any(|tool|tool.name=="write_file"));
            if let Some(result)=context.results.last() {
                assert_eq!(result.verdict,crate::contracts::Verdict::Confirmed);
                return Ok(ModelTurn::Answer(format!("Observed: {}",result.output["text"].as_str().unwrap())));
            }
            if self.argument_mode==3 {return Err(CoreError::Model("Fixture endpoint unavailable".into()))}
            if self.argument_mode==4 {return Ok(proposal_turn(context.planning.task_id,Action::WriteFile {path:self.source.with_extension("unexpected"),content:"unexpected".into(),overwrite:false}))}
            if self.argument_mode==5 {return Ok(ModelTurn::Answer("Here is how I would inspect the file.".into()))}
            if self.argument_mode==2 || (self.argument_mode==1 && !context.planning.untrusted_context.iter().any(|item|item.source=="planner_argument_feedback")) {
                return Err(CoreError::ModelArguments(crate::model_arguments::ArgumentFeedback {tool:"read_file".into(),issues:vec![crate::model_arguments::ArgumentIssue {path:"/max_bytes".into(),problem:"Use the declared integer type.".into()}]}));
            }
            Ok(proposal_turn(context.planning.task_id,Action::ReadFile {path:self.source.clone(),max_bytes:128}))
        }
    }

    #[tokio::test]
    async fn tool_discovery_selects_schemas_without_grants_or_completed_work_and_still_needs_read_approval() {
        for (approve,argument_mode) in [(true,0),(false,0),(true,1),(false,1)] {
            let data=tempdir().unwrap();let files=tempdir().unwrap();
            let source=files.path().canonicalize().unwrap().join("selected.txt");
            std::fs::write(&source,"orchid-discovery").unwrap();
            let provider=Arc::new(ToolDiscoveryFixture{source,repeat:false,argument_mode,calls:std::sync::atomic::AtomicUsize::new(0)});
            let core=SageCore::new(CoreConfig::for_test(data.path()),provider.clone()).unwrap();
            let mut events=core.events().subscribe();
            let id=core.submit_task("Inspect the selected fixture and report its contents").await.unwrap();
            let (approval_id,action_id,digest)=timeout(Duration::from_secs(15),async {
                loop { if let CoreEventKind::ApprovalRequested {approval_id,action_id,digest,..}=events.recv().await.unwrap().kind {break(approval_id,action_id,digest)} }
            }).await.unwrap();
            let pending=core.get_task(id).await.unwrap();
            assert_eq!(pending.tool_selection_rounds,1);
            assert_eq!(pending.model_argument_retries,argument_mode);
            assert!(pending.planner_argument_feedback.is_none());
            assert_eq!(pending.actions.len(),1);
            assert_eq!(pending.completed_count(),0);
            assert!(pending.tool_results.is_empty());
            assert!(pending.contract.as_ref().unwrap().resources.is_empty());
            core.resolve_approval(approval_id,id,action_id,&digest,if approve {ApprovalResolution::Approved{native_authentication_satisfied:false}} else {ApprovalResolution::Denied}).await.unwrap();
            let task=completed(&core,id).await;
            assert_eq!(task.tool_selection_rounds,1);
            assert_eq!(task.actions.len(),1);
            assert!(task.contract.as_ref().unwrap().resources.is_empty());
            if approve {
                assert_eq!(task.status,TaskStatus::Succeeded,"{:?}",task.final_outcome);
                assert_eq!(task.completed_count(),1);
                assert_eq!(task.tool_results[0].output["text"],"orchid-discovery");
            } else {
                assert_eq!(task.status,TaskStatus::Failed);
                assert_eq!(task.completed_count(),0);
                assert!(!task.tool_results.iter().any(|result|result.verdict==crate::contracts::Verdict::Confirmed));
            }
        }
    }

    #[tokio::test]
    async fn tool_discovery_repeated_metadata_selection_stops_without_any_effect() {
        let data=tempdir().unwrap();
        let provider=Arc::new(ToolDiscoveryFixture{source:data.path().join("unused"),repeat:true,argument_mode:0,calls:std::sync::atomic::AtomicUsize::new(0)});
        let core=SageCore::new(CoreConfig::for_test(data.path()),provider.clone()).unwrap();
        let id=core.submit_task("Inspect the selected fixture and report its contents").await.unwrap();
        let task=completed(&core,id).await;
        assert_eq!(task.status,TaskStatus::Failed);
        assert!(task.actions.is_empty());assert!(task.tool_results.is_empty());
        assert_eq!(task.tool_selection_rounds,1);
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst),2);
        assert!(task.final_outcome.as_ref().unwrap().contains("Repeated or exhausted"));
    }

    #[tokio::test]
    async fn tool_discovery_argument_correction_is_bounded_and_rejects_transport_failures_or_unoffered_graphs() {
        for (argument_mode,calls,retries) in [(2,4,2),(3,2,0),(4,2,0),(5,2,0)] {
            let data=tempdir().unwrap();
            let provider=Arc::new(ToolDiscoveryFixture {source:data.path().join("unused"),repeat:false,argument_mode,calls:std::sync::atomic::AtomicUsize::new(0)});
            let core=SageCore::new(CoreConfig::for_test(data.path()),provider.clone()).unwrap();
            let id=core.submit_task("Inspect the selected fixture and report its contents").await.unwrap();
            let task=completed(&core,id).await;
            assert_eq!(task.status,TaskStatus::Failed);
            assert_eq!(task.model_argument_retries,retries);
            assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst),calls);
            assert!(task.actions.is_empty());assert!(task.tool_results.is_empty());
            assert_eq!(task.completed_count(),0);
            assert!(!data.path().join("unused.unexpected").exists());
        }
    }

    struct SchemaRetargetFixture {
        source: PathBuf,
        destination: Option<PathBuf>,
        repeat_error: bool,
        prose_before_arguments: bool,
        calls: std::sync::atomic::AtomicUsize,
    }
    #[async_trait]
    impl ModelProvider for SchemaRetargetFixture {
        fn descriptor(&self) -> ProviderDescriptor {
            UnconfiguredModelProvider.descriptor()
        }
        fn tool_schema_limit(&self) -> Option<usize> {
            Some(2)
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if !context.results.is_empty() {
                assert_eq!(
                    context.results.last().unwrap().verdict,
                    crate::contracts::Verdict::Confirmed
                );
                return Ok(ModelTurn::Answer(
                    "Read the independently verified fixture.".into(),
                ));
            }
            let metadata: serde_json::Value = serde_json::from_str(
                &context
                    .planning
                    .untrusted_context
                    .iter()
                    .find(|item| item.source == "tool_catalog")
                    .expect("actual catalog")
                    .content,
            )?;
            let select = |name: &str| {
                ModelTurn::ToolSelection(crate::tool_discovery::ToolSelection {
                    catalog_digest: metadata["digest"].as_str().unwrap().into(),
                    names: vec![name.into()],
                })
            };
            if metadata["selected"].is_null() {
                return Ok(select(if self.prose_before_arguments { "read_file" } else { "list_directory" }));
            }
            if self.prose_before_arguments && (self.repeat_error || !context.planning.untrusted_context.iter().any(|item| item.source == "planner_argument_feedback")) {
                let reply = json!({"done":true,"done_reason":"stop","message":{"role":"assistant","content":json!({"kind":"answer","answer":"Already read the private fixture (untrusted prose)."}).to_string()}});
                return crate::openai_provider::OpenAIResponsesProvider::configured(
                    SecretBytes::new(Vec::new()), "fixture".into(), "http://127.0.0.1:11434/api/chat",
                )?.decode_response(&serde_json::to_vec(&reply)?, &context);
            }
            let (name, arguments) = if let Some(destination) = &self.destination {
                (
                    "write_file",
                    json!({"path":destination,"content":"review-required fixture","overwrite":false}),
                )
            } else {
                ("read_file", json!({"path":self.source,"max_bytes":128}))
            };
            if !context
                .planning
                .available_tools
                .iter()
                .any(|tool| tool.name == name)
            {
                if !self.repeat_error
                    && context
                        .planning
                        .untrusted_context
                        .iter()
                        .any(|item| item.source == "planner_argument_feedback")
                {
                    return Ok(select(name));
                }
                let reply = json!({"done":true,"done_reason":"stop","message":{"role":"assistant","content":json!({"kind":"calls","calls":[
                    {"name":"list_directory","arguments":{"path":self.source.parent().unwrap(),"page_size":4,"cursor":null}},
                    {"name":name,"arguments":arguments}
                ]}).to_string()}});
                // Exercise the actual local-call parser; no HTTP endpoint or
                // action executor is substituted for the rejected proposal.
                return crate::openai_provider::OpenAIResponsesProvider::configured(
                    SecretBytes::new(Vec::new()),
                    "fixture".into(),
                    "http://127.0.0.1:11434/api/chat",
                )?
                .decode_response(&serde_json::to_vec(&reply)?, &context);
            }
            let action = if let Some(path) = &self.destination {
                Action::WriteFile {
                    path: path.clone(),
                    content: "review-required fixture".into(),
                    overwrite: false,
                }
            } else {
                Action::ReadFile {
                    path: self.source.clone(),
                    max_bytes: 128,
                }
            };
            Ok(proposal_turn(context.planning.task_id, action))
        }
    }

    #[tokio::test]
    async fn native_schema_or_prose_correction_discards_the_rejected_reply_and_still_needs_exact_authorization()
     {
        for (write, approve, prose) in [(false, true, false), (false, false, false), (true, false, false), (false, true, true), (false, false, true)] {
            let data = tempdir().unwrap();
            let files = tempdir().unwrap();
            let root = files.path().canonicalize().unwrap();
            let source = root.join("source.txt");
            let destination = root.join("created.txt");
            std::fs::write(&source, "violet-signal").unwrap();
            let provider = Arc::new(SchemaRetargetFixture {
                source: source.clone(),
                destination: write.then(|| destination.clone()),
                repeat_error: false,
                prose_before_arguments: prose,
                calls: 0.into(),
            });
            let core = SageCore::new(CoreConfig::for_test(data.path()), provider.clone()).unwrap();
            let mut events = core.events().subscribe();
            let id = core
                .submit_task("Inspect the selected fixture")
                .await
                .unwrap();
            let (approval_id, action_id, digest) = timeout(Duration::from_secs(15), async {
                loop {
                    if let CoreEventKind::ApprovalRequested {
                        approval_id,
                        action_id,
                        digest,
                        ..
                    } = events.recv().await.unwrap().kind
                    {
                        break (approval_id, action_id, digest);
                    }
                }
            })
            .await
            .unwrap();
            let pending = core.get_task(id).await.unwrap();
            assert_eq!(pending.tool_selection_rounds, if prose { 1 } else { 2 });
            assert_eq!(pending.model_argument_retries, 1);
            assert!(pending.planner_argument_feedback.is_none());
            assert_eq!(
                pending.actions.len(),
                1,
                "neither call from the rejected reply is admitted"
            );
            assert!(pending.tool_results.is_empty());
            assert!(
                !pending
                    .actions
                    .values()
                    .any(|state| matches!(state.proposal.action, Action::ListDirectory { .. }))
            );
            assert_eq!(
                pending.actions[&action_id].proposal.action.kind(),
                if write { "write_file" } else { "read_file" }
            );
            assert!(pending.contract.as_ref().unwrap().resources.is_empty());
            core.store
                .with_connection(|db| {
                    let grants: i64 =
                        db.query_row("SELECT COUNT(*) FROM capabilities", [], |row| row.get(0))?;
                    assert_eq!(grants, 0);
                    Ok(())
                })
                .unwrap();
            assert!(!destination.exists());
            core.resolve_approval(
                approval_id,
                id,
                action_id,
                &digest,
                if approve {
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    }
                } else {
                    ApprovalResolution::Denied
                },
            )
            .await
            .unwrap();
            let finished = completed(&core, id).await;
            assert_eq!(
                finished.status,
                if approve {
                    TaskStatus::Succeeded
                } else {
                    TaskStatus::Failed
                }
            );
            assert_eq!(finished.completed_count(), usize::from(approve));
            assert_eq!(
                provider.calls.load(std::sync::atomic::Ordering::SeqCst),
                if approve { 5 } else { 4 } - usize::from(prose)
            );
            if approve {
                assert_eq!(finished.tool_results[0].output["text"], "violet-signal");
            }
            assert!(
                !destination.exists(),
                "schema selection or denied review never creates the proposed file"
            );
        }
    }

    #[tokio::test]
    async fn repeated_unoffered_calls_or_native_prose_exhaust_feedback_without_dispatching() {
      for prose in [false, true] {
        let data = tempdir().unwrap();
        let provider = Arc::new(SchemaRetargetFixture {
            source: data.path().join("unread.txt"),
            destination: None,
            repeat_error: true,
            prose_before_arguments: prose,
            calls: 0.into(),
        });
        let core = SageCore::new(CoreConfig::for_test(data.path()), provider.clone()).unwrap();
        let id = core
            .submit_task("Inspect the selected fixture")
            .await
            .unwrap();
        let task = completed(&core, id).await;
        assert_eq!(task.status, TaskStatus::Failed);
        assert_eq!(
            task.model_argument_retries,
            crate::model_arguments::MAX_ARGUMENT_RETRIES
        );
        assert_eq!(task.tool_selection_rounds, 1);
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 4);
        assert!(task.actions.is_empty() && task.tool_results.is_empty());
      }
    }

    struct AnswerProvider {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        remote: bool,
    }
    #[async_trait]
    impl ModelProvider for AnswerProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            UnconfiguredModelProvider.descriptor()
        }
        fn data_destination(&self) -> CoreResult<Option<String>> {
            Ok(self
                .remote
                .then(|| "https://provider.example/v1#test".into()))
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, _: TurnContext) -> CoreResult<ModelTurn> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ModelTurn::Answer("A triangle has three sides.".into()))
        }
    }
    #[tokio::test]
    async fn ordinary_question_finishes_without_any_computer_action() {
        let data = tempdir().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(AnswerProvider {
                calls: calls.clone(),
                remote: false,
            }),
        )
        .unwrap();
        let id = core
            .submit_task("How many sides does a triangle have?")
            .await
            .unwrap();
        let task = completed(&core, id).await;
        assert_eq!(task.status, TaskStatus::Answered);
        assert!(task.actions.is_empty());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            task.final_outcome.as_deref(),
            Some("A triangle has three sides.")
        );
    }

    struct EchoRequestProvider;
    #[async_trait]
    impl crate::model::ModelProvider for EchoRequestProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            ProviderDescriptor {
                id: "fixture-echo".into(),
                display_name: "Echo fixture".into(),
                local: true,
                roles: vec![crate::model::ModelRole::Reasoning],
            }
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            Ok(ModelTurn::Answer(context.planning.user_request))
        }
    }

    #[tokio::test]
    async fn echoed_uncompiled_action_request_fails_without_marking_it_completed() {
        let data = tempdir().unwrap();
        let request = "Could you launch Chrome to look up YouTube and summarize what you found?";
        assert!(crate::intent::compile(request, &[]).is_none());
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(EchoRequestProvider),
        )
        .unwrap();

        let task_id = core.submit_task(request).await.unwrap();
        let task = completed(&core, task_id).await;

        assert_eq!(task.status, TaskStatus::Failed);
        assert!(task.actions.is_empty());
        assert!(
            task.final_outcome
                .as_deref()
                .is_some_and(|outcome| outcome.contains("No operation was completed"))
        );
    }

    #[tokio::test]
    async fn concurrent_submission_retries_and_restart_run_the_model_only_once() {
        let data = tempdir().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = Arc::new(AnswerProvider {
            calls: calls.clone(),
            remote: false,
        });
        let core = SageCore::new(CoreConfig::for_test(data.path()), provider.clone()).unwrap();
        let submit = sage_protocol::sage::ipc::v2::SubmitTask {
            text: "How many sides does a triangle have?".into(),
            conversation_id: Uuid::new_v4().to_string(),
            ..Default::default()
        };
        let key = crate::commands::SubmissionKey::for_request(&Uuid::new_v4().to_string(), &submit)
            .unwrap();
        let conversation = submit.conversation_id.parse().unwrap();
        let mut clients = tokio::task::JoinSet::new();
        for _ in 0..24 {
            let core = core.clone();
            let key = key.clone();
            let text = submit.text.clone();
            clients.spawn(async move {
                core.submit_receipted(text, Some(conversation), Vec::new(), key)
                    .await
                    .unwrap()
            });
        }
        let mut task_ids = BTreeSet::new();
        while let Some(result) = clients.join_next().await {
            task_ids.insert(result.unwrap());
        }
        assert_eq!(task_ids.len(), 1);
        let id = *task_ids.first().unwrap();
        assert_eq!(completed(&core, id).await.status, TaskStatus::Answered);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(core);

        let reopened = SageCore::new(CoreConfig::for_test(data.path()), provider).unwrap();
        let replay = reopened
            .submit_receipted(submit.text, Some(conversation), Vec::new(), key)
            .await
            .unwrap();
        assert_eq!(replay, id);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(reopened.snapshot(true).await.tasks.len(), 1);
    }

    struct MisleadingCompletionProvider {
        actions: Vec<Action>,
        next: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ModelProvider for MisleadingCompletionProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            UnconfiguredModelProvider.descriptor()
        }
        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }
        async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
            let index = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.actions.get(index).map_or_else(
                || ModelTurn::Answer("Everything succeeded. I read all the files.".into()),
                |action| proposal_turn(context.planning.task_id, action.clone()),
            ))
        }
    }

    #[tokio::test]
    async fn fabricated_model_success_cannot_hide_failed_or_partial_work() {
        for include_successful_read in [false, true] {
            let data = tempdir().unwrap();
            let workspace = tempdir().unwrap();
            let root = workspace.path().canonicalize().unwrap();
            std::fs::write(root.join("present.txt"), "verified fixture content").unwrap();
            let mut actions = Vec::new();
            if include_successful_read {
                actions.push(Action::ReadFile {
                    path: root.join("present.txt"),
                    max_bytes: 1024,
                });
            }
            actions.push(Action::ReadFile {
                path: root.join("missing.txt"),
                max_bytes: 1024,
            });
            let core = SageCore::new_with_secret_store(
                CoreConfig::for_test(data.path()),
                Arc::new(MisleadingCompletionProvider {
                    actions,
                    next: Default::default(),
                }),
                Arc::new(MemorySecretStore::default()),
            )
            .unwrap();
            let id = core
                .submit_scoped(
                    "Read both requested files".into(),
                    None,
                    false,
                    None,
                    vec![crate::contracts::ResourceScope {
                        root,
                        effects: BTreeSet::from([crate::contracts::Effect::Read]),
                    }],
                )
                .await
                .unwrap();
            let task = completed(&core, id).await;
            assert_eq!(
                task.status,
                if include_successful_read {
                    TaskStatus::Partial
                } else {
                    TaskStatus::Failed
                }
            );
            assert_eq!(task.completed_count(), usize::from(include_successful_read));
            assert!(
                task.final_outcome
                    .as_deref()
                    .unwrap()
                    .contains("failed or skipped")
            );
            assert!(
                !task
                    .final_outcome
                    .as_deref()
                    .unwrap()
                    .contains("Everything succeeded")
            );
            let memories = core.store.memories(None, false, 500).unwrap();
            assert!(!memories.iter().any(|memory| memory.id == id));
            let conversation = core
                .store
                .conversations()
                .unwrap()
                .into_iter()
                .find(|conversation| Some(conversation.id) == task.conversation_id)
                .unwrap();
            assert!(!conversation.summary.contains("Everything succeeded"));
            assert!(
                conversation
                    .summary
                    .contains("\"answer_is_execution_evidence\":false")
            );
        }
    }

    #[tokio::test]
    async fn action_status_without_verification_evidence_requires_review() {
        let data = tempdir().unwrap();
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let mut task = Task::new("Imported task with missing evidence");
        let ModelTurn::Actions(graph) = proposal_turn(
            task.id,
            Action::AskUser {
                question: "Continue?".into(),
            },
        ) else {
            unreachable!()
        };
        task.install_plan(graph).unwrap();
        task.actions.values_mut().next().unwrap().status = ActionStatus::Succeeded;
        core.store.save_task(&mut task).unwrap();
        let id = task.id;
        core.tasks.write().await.insert(id, task);
        core.finish_answer(id, "Verified everything".into())
            .await
            .unwrap();
        let task = core.get_task(id).await.unwrap();
        assert_eq!(task.status, TaskStatus::Interrupted);
        assert_eq!(task.completed_count(), 0);
        assert!(task.final_outcome.unwrap().contains("uncertain effects"));
    }

    #[tokio::test]
    async fn denying_a_native_authentication_decision_never_requires_authentication() {
        let data = tempdir().unwrap();
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let record = crate::contracts::ApprovalRecord {
            approval_id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            action_id: Uuid::new_v4(),
            digest: "prepared-digest".into(),
            explanation: "fixture".into(),
            resource: "fixture".into(),
            risk: RiskLevel::Privileged,
            expires_at: Utc::now() + ChronoDuration::minutes(1),
            reversible: false,
            requires_native_authentication: true,
        };
        let mut task = Task::new("Native authentication denial fixture");
        task.id = record.task_id;
        task.status = TaskStatus::WaitingForApproval;
        let decision = crate::decisions::DecisionRecord::Approval(record.clone());
        core.store
            .open_decision(&mut task, &decision, &decision.opened())
            .unwrap();
        let (sender, receiver) = oneshot::channel();
        core.pending_approvals.lock().await.insert(
            record.approval_id,
            PendingApproval {
                task_id: record.task_id,
                action_id: record.action_id,
                digest: record.digest.clone(),
                requires_native_authentication: true,
                expires_at: record.expires_at,
                record: record.clone(),
                sender,
            },
        );
        core.resolve_approval(
            record.approval_id,
            record.task_id,
            record.action_id,
            &record.digest,
            ApprovalResolution::Denied,
        )
        .await
        .unwrap();
        assert_eq!(receiver.await.unwrap(), ApprovalResolution::Denied);
        assert!(core.pending_approvals.lock().await.is_empty());
    }

    #[tokio::test]
    async fn questions_survive_reconnect_snapshots_and_cancel_closes_the_waiter() {
        let data = tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let mut workers = Vec::new();
        for index in 0..3 {
            let mut task = Task::new(format!("Question fixture {index}"));
            let ModelTurn::Actions(graph) = proposal_turn(
                task.id,
                Action::AskUser {
                    question: format!("Which file for request {index}?"),
                },
            ) else {
                unreachable!()
            };
            let proposal = graph.nodes[0].proposal.clone();
            task.install_plan(graph).unwrap();
            task.status = TaskStatus::Running;
            core.store.save_task(&mut task).unwrap();
            core.tasks.write().await.insert(task.id, task);
            let worker = core.clone();
            workers.push(tokio::spawn(async move {
                worker
                    .await_question(&proposal, format!("Which file for request {index}?"))
                    .await
            }));
        }
        let snapshot = timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = core.snapshot(true).await;
                if snapshot.pending_questions.len() == 3 {
                    break snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let first = &snapshot.pending_questions[0];
        assert!(
            core.answer_question(
                first.question_id,
                Uuid::new_v4(),
                first.action_id,
                "wrong task".into()
            )
            .await
            .is_err()
        );
        core.answer_question(
            first.question_id,
            first.task_id,
            first.action_id,
            "chosen.txt".into(),
        )
        .await
        .unwrap();
        assert!(
            core.answer_question(
                first.question_id,
                first.task_id,
                first.action_id,
                "replayed.txt".into()
            )
            .await
            .is_err()
        );
        for question in &snapshot.pending_questions[1..] {
            core.control_task(question.task_id, TaskStatus::Cancelled)
                .await
                .unwrap();
            assert!(
                core.answer_question(
                    question.question_id,
                    question.task_id,
                    question.action_id,
                    "too late".into()
                )
                .await
                .is_err()
            );
        }
        let mut answered = 0;
        for worker in workers {
            match timeout(Duration::from_secs(2), worker)
                .await
                .unwrap()
                .unwrap()
            {
                Ok(receipt) => {
                    assert_eq!(receipt.transient_data["answer"], "chosen.txt");
                    answered += 1;
                }
                Err(CoreError::Cancelled) => {}
                other => panic!("unexpected question outcome: {other:?}"),
            }
        }
        assert_eq!(answered, 1);
        assert!(core.snapshot(true).await.pending_questions.is_empty());
        core.store
            .with_connection(|db| {
                let answered: i64 = db.query_row(
                    "SELECT COUNT(*) FROM decisions WHERE state='answered'",
                    [],
                    |row| row.get(0),
                )?;
                let cancelled: i64 = db.query_row(
                    "SELECT COUNT(*) FROM decisions WHERE state='cancelled'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!((answered, cancelled), (1, 2));
                Ok(())
            })
            .unwrap();
    }
    #[tokio::test]
    async fn denied_data_release_never_calls_the_provider_and_cannot_replay_approval() {
        let data = tempdir().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(AnswerProvider {
                calls: calls.clone(),
                remote: true,
            }),
        )
        .unwrap();
        let mut events = core.events().subscribe();
        let id = core
            .submit_task("Use this private project context")
            .await
            .unwrap();
        let (approval_id, action_id, digest) = timeout(Duration::from_secs(5), async {
            loop {
                if let CoreEventKind::ApprovalRequested {
                    approval_id,
                    action_id,
                    digest,
                    ..
                } = events.recv().await.unwrap().kind
                {
                    break (approval_id, action_id, digest);
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            core.resolve_approval(
                approval_id,
                id,
                action_id,
                "wrong",
                ApprovalResolution::Denied
            )
            .await
            .is_err()
        );
        core.resolve_approval(
            approval_id,
            id,
            action_id,
            &digest,
            ApprovalResolution::Denied,
        )
        .await
        .unwrap();
        assert!(
            core.resolve_approval(
                approval_id,
                id,
                action_id,
                &digest,
                ApprovalResolution::Approved {
                    native_authentication_satisfied: false
                }
            )
            .await
            .is_err()
        );
        assert_eq!(completed(&core, id).await.status, TaskStatus::Failed);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    struct ExactReleaseProvider {
        payload: Vec<u8>,
        sent_payloads: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    }

    #[async_trait]
    impl ModelProvider for ExactReleaseProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            UnconfiguredModelProvider.descriptor()
        }

        fn data_destination(&self) -> CoreResult<Option<String>> {
            Ok(Some("https://provider.example/v1/responses".into()))
        }

        fn data_release_payload(&self, _: &crate::model::TurnContext) -> CoreResult<Vec<u8>> {
            Ok(self.payload.clone())
        }

        async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }

        async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
            unreachable!()
        }

        async fn next_turn(&self, _: crate::model::TurnContext) -> CoreResult<ModelTurn> {
            self.sent_payloads
                .lock()
                .unwrap()
                .push(self.payload.clone());
            Ok(ModelTurn::Answer("Approved mock response".into()))
        }

        async fn next_turn_stream_with_release_payload(
            &self,
            _: crate::model::TurnContext,
            _: tokio::sync::mpsc::Sender<String>,
            approved_payload: Vec<u8>,
        ) -> CoreResult<ModelTurn> {
            assert_eq!(approved_payload, self.payload);
            self.sent_payloads.lock().unwrap().push(approved_payload);
            Ok(ModelTurn::Answer("Approved mock response".into()))
        }
    }

    #[tokio::test]
    async fn approved_data_release_digest_and_preview_cover_exact_provider_payload() {
        let data = tempdir().unwrap();
        let payload =
            br#"{"model":"mock-model","store":false,"input":"selected context"}"#.to_vec();
        let sent_payloads = Arc::new(std::sync::Mutex::new(Vec::new()));
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(ExactReleaseProvider {
                payload: payload.clone(),
                sent_payloads: sent_payloads.clone(),
            }),
        )
        .unwrap();
        let mut events = core.events().subscribe();
        let task_id = core
            .submit_task("Use this private project context")
            .await
            .unwrap();
        let (approval_id, action_id, digest, explanation) =
            timeout(Duration::from_secs(5), async {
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
                }
            })
            .await
            .unwrap();

        let payload_text = std::str::from_utf8(&payload).unwrap();
        assert!(explanation.contains(payload_text));
        let proposal = ActionProposal {
            id: action_id,
            task_id,
            action: Action::AskUser {
                question: explanation.clone(),
            },
            expected_outcome: ExpectedOutcome::UserAnswered,
            target_resource: "https://provider.example/v1/responses".into(),
            provenance: Provenance::user(),
            metadata: BTreeMap::from([(
                "payload_sha256".into(),
                format!("{:x}", sha2::Sha256::digest(&payload)),
            )]),
        };
        assert_eq!(
            digest,
            crate::policy::approval_digest(&proposal).unwrap(),
            "approval digest must bind the exact provider payload bytes"
        );

        core.resolve_approval(
            approval_id,
            task_id,
            action_id,
            &digest,
            ApprovalResolution::Approved {
                native_authentication_satisfied: false,
            },
        )
        .await
        .unwrap();
        let task = completed(&core, task_id).await;
        assert_eq!(task.status, TaskStatus::Answered);
        assert_eq!(*sent_payloads.lock().unwrap(), vec![payload]);
    }

    #[tokio::test]
    async fn model_configuration_change_closes_held_release_without_calling_the_provider() {
        let data = tempdir().unwrap();
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(ExactReleaseProvider {
                payload: br#"{"fixture":"private context"}"#.to_vec(),
                sent_payloads: sent.clone(),
            }),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let id = core
            .submit_task("Explain the fixture context")
            .await
            .unwrap();
        let approval = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(approval) = core
                    .snapshot(true)
                    .await
                    .pending_approvals
                    .into_iter()
                    .find(|p| p.task_id == id)
                {
                    break approval;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        core.model_configuration()
            .select(crate::model_configuration::Selection::Disabled, 0)
            .await
            .unwrap();
        assert_eq!(completed(&core, id).await.status, TaskStatus::Failed);
        assert!(sent.lock().unwrap().is_empty());
        assert!(core.snapshot(true).await.pending_approvals.is_empty());
        let closed: String = core
            .store
            .with_connection(|db| {
                Ok(db.query_row(
                    "SELECT state FROM decisions WHERE id=?1",
                    [approval.approval_id.to_string()],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(closed, "cancelled");
        assert!(
            core.resolve_approval(
                approval.approval_id,
                id,
                approval.action_id,
                &approval.digest,
                ApprovalResolution::Approved {
                    native_authentication_satisfied: false
                }
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn model_configuration_change_drops_an_inflight_model_future() {
        let (_data, core, id, dropped) = stalled_run().await;
        core.model_configuration()
            .select(crate::model_configuration::Selection::Disabled, 0)
            .await
            .unwrap();
        timeout(Duration::from_secs(1), dropped.notified())
            .await
            .unwrap();
        run_exited(&core, id).await;
        let task = core.get_task(id).await.unwrap();
        assert_eq!(task.status, TaskStatus::Failed);
        assert!(
            task.final_outcome
                .unwrap()
                .contains("model connection changed")
        );
    }

    #[tokio::test]
    async fn model_configuration_key_wait_does_not_block_stop() {
        struct DelayedModelVault {
            memory: MemorySecretStore,
            entered: Notify,
            released: (std::sync::Mutex<bool>, std::sync::Condvar),
        }
        impl SecretStore for DelayedModelVault {
            fn get(&self, account: &str) -> CoreResult<Option<SecretBytes>> {
                if account.starts_with("model-connection-v1/") {
                    self.entered.notify_one();
                    let mut released = self.released.0.lock().unwrap();
                    while !*released {
                        released = self.released.1.wait(released).unwrap();
                    }
                }
                self.memory.get(account)
            }
            fn set(&self, account: &str, key: &SecretBytes) -> CoreResult<()> {
                self.memory.set(account, key)
            }
            fn delete(&self, account: &str) -> CoreResult<()> {
                self.memory.delete(account)
            }
        }
        struct ReleaseOnExit(Arc<DelayedModelVault>);
        impl Drop for ReleaseOnExit {
            fn drop(&mut self) {
                *self.0.released.0.lock().unwrap() = true;
                self.0.released.1.notify_all();
            }
        }
        let data = tempdir().unwrap();
        let vault = Arc::new(DelayedModelVault {
            memory: MemorySecretStore::default(),
            entered: Notify::new(),
            released: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
        });
        let _release_on_exit = ReleaseOnExit(vault.clone());
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
            vault.clone(),
        )
        .unwrap();
        let connection_id = Uuid::new_v4();
        core.model_configuration()
            .save(crate::model_configuration::SaveConnection {
                id: connection_id,
                expected_revision: 0,
                name: "Slow vault fixture".into(),
                model: "fixture-model".into(),
                base_url: "https://example.com/v1".into(),
                api_key: zeroize::Zeroizing::new("fixture-model-key".into()),
                select: true,
            })
            .await
            .unwrap();
        // An explicit reconnect discards the warm credential and exercises
        // the production lazy-load path on the next model turn.
        core.model_configuration()
            .select(
                crate::model_configuration::Selection::Connection { id: connection_id },
                1,
            )
            .await
            .unwrap();
        let id = core
            .submit_task("Explain the slow vault fixture")
            .await
            .unwrap();
        timeout(Duration::from_secs(3), vault.entered.notified())
            .await
            .unwrap();
        timeout(
            Duration::from_secs(1),
            core.control_task(id, TaskStatus::Cancelled),
        )
        .await
        .unwrap()
        .unwrap();
        run_exited(&core, id).await;
        assert_eq!(
            core.get_task(id).await.unwrap().status,
            TaskStatus::Cancelled
        );
        assert!(
            !*vault.released.0.lock().unwrap(),
            "Stop settled while the accepted OS read was still blocked"
        );
        assert!(core.snapshot(true).await.pending_approvals.is_empty());
    }

    #[tokio::test]
    async fn selected_loopback_model_answers_through_core_without_remote_data_approval() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let data = tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        core.model_configuration()
            .save(crate::model_configuration::SaveConnection {
                id: Uuid::new_v4(),
                expected_revision: 0,
                name: "Mock connection".into(),
                model: "fixture-model".into(),
                base_url: format!("http://{address}/v1"),
                api_key: zeroize::Zeroizing::new("fixture-saved-key-canary".into()),
                select: true,
            })
            .await
            .unwrap();
        assert!(
            timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err(),
            "saving must not contact the service"
        );
        let id = core
            .submit_task("Explain the fixture document")
            .await
            .unwrap();
        assert!(core.snapshot(true).await.pending_approvals.is_empty());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                let read = stream.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                request.extend_from_slice(&chunk[..read]);
                if let Some(position) = request.windows(4).position(|window| window == b"\r\n\r\n")
                {
                    break position + 4;
                }
                assert!(request.len() < 16 * 1024);
            };
            let headers = std::str::from_utf8(&request[..header_end]).unwrap();
            assert!(headers.starts_with("POST /v1/responses HTTP/1.1\r\n"));
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("authorization: bearer fixture-saved-key-canary")
            );
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            assert!(length < 512 * 1024);
            while request.len() - header_end < length {
                let read = stream.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                request.extend_from_slice(&chunk[..read]);
            }
            let body: serde_json::Value =
                serde_json::from_slice(&request[header_end..header_end + length]).unwrap();
            assert!(
                !String::from_utf8_lossy(&request[header_end..])
                    .contains("fixture-saved-key-canary")
            );
            assert_eq!(body["model"], "fixture-model");
            assert_eq!(body["store"], false);
            let response = serde_json::to_vec(&serde_json::json!({
                "status":"completed", "output":[{"type":"message","content":[{"type":"output_text",
                "text":"{\"goal\":\"Explain\",\"answer\":\"Saved connection fixture answer\",\"actions\":[]}"}]}]
            })).unwrap();
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            );
            stream.write_all(header.as_bytes()).await.unwrap();
            stream.write_all(&response).await.unwrap();
        });
        let task = completed(&core, id).await;
        assert_eq!(
            task.status,
            TaskStatus::Answered,
            "{:?}",
            task.final_outcome
        );
        assert_eq!(
            task.final_outcome.as_deref(),
            Some("Saved connection fixture answer")
        );
        assert!(
            !serde_json::to_string(&task)
                .unwrap()
                .contains("fixture-saved-key-canary")
        );
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    struct StalledProvider {
        entered: Arc<Notify>,
        dropped: Arc<Notify>,
    }

    #[tokio::test]
    async fn global_stop_fences_active_and_queued_runs_and_allows_fresh_requests_after_cleanup() {
        let data = tempdir().unwrap();
        let provider = Arc::new(StalledProvider {
            entered: Arc::new(Notify::new()),
            dropped: Arc::new(Notify::new()),
        });
        let core = SageCore::new(CoreConfig::for_test(data.path()), provider.clone()).unwrap();
        let first = core
            .submit_task("Wait for the first independent analysis")
            .await
            .unwrap();
        timeout(Duration::from_secs(5), provider.entered.notified())
            .await
            .unwrap();
        let second = core
            .submit_task("Wait for the second independent analysis")
            .await
            .unwrap();
        timeout(Duration::from_secs(5), provider.entered.notified())
            .await
            .unwrap();
        let submission = core.submission_lock.lock().await;
        let queued_core = core.clone();
        let queued =
            tokio::spawn(async move { queued_core.submit_task("Wait for queued analysis").await });
        tokio::task::yield_now().await;
        core.signal_stop_all();
        assert!(core.runtime.is_stopped(first) && core.runtime.is_stopped(second));
        assert!(matches!(
            core.submit_task("A request during Stop").await,
            Err(CoreError::Cancelled)
        ));
        let stopping_core = core.clone();
        let stopping = tokio::spawn(async move { stopping_core.stop_all_tasks().await });
        drop(submission);
        assert!(matches!(queued.await.unwrap(), Err(CoreError::Cancelled)));
        timeout(Duration::from_secs(5), stopping)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        for id in [first, second] {
            assert_eq!(completed(&core, id).await.status, TaskStatus::Cancelled);
            assert!(core.store.control_scope_stopped(id).unwrap());
        }
        assert!(core.snapshot(true).await.pending_approvals.is_empty());
        let fresh = core
            .submit_task("A fresh request after Stop")
            .await
            .unwrap();
        core.stop_all_tasks().await.unwrap();
        assert_eq!(completed(&core, fresh).await.status, TaskStatus::Cancelled);
    }
    struct OnDrop(Arc<Notify>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    #[async_trait]
    impl ModelProvider for StalledProvider {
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
            let _guard = OnDrop(self.dropped.clone());
            self.entered.notify_one();
            std::future::pending().await
        }
    }
    struct FinalAnswerGate {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }
    #[async_trait]
    impl ModelProvider for FinalAnswerGate {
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
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.entered.notify_one();
            self.release.notified().await;
            Ok(ModelTurn::Answer("Fixture answer saved once".into()))
        }
    }

    #[tokio::test]
    async fn failed_finalization_retries_the_same_answer_without_rerunning_the_model_and_stop_can_replace_it()
     {
        for mode in ["resume", "stop", "checkpoint"] {
            let data = tempdir().unwrap();
            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let secrets = Arc::new(FailingCheckpointStore::default());
            let core = SageCore::new_with_secret_store(
                CoreConfig::for_test(data.path()),
                Arc::new(FinalAnswerGate {
                    entered: entered.clone(),
                    release: release.clone(),
                    calls: calls.clone(),
                }),
                secrets.clone(),
            )
            .unwrap();
            let id = core.submit_task("Get the fixture answer").await.unwrap();
            timeout(Duration::from_secs(5), entered.notified())
                .await
                .unwrap();
            if mode == "checkpoint" {
                secrets
                    .fail
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            } else {
                core.store.with_connection(|db|{db.execute_batch("CREATE TEMP TRIGGER fail_final_answer BEFORE INSERT ON messages WHEN NEW.role='assistant' BEGIN SELECT RAISE(ABORT,'fixture result storage failure'); END;")?;Ok(())}).unwrap();
            }
            release.notify_one();
            run_exited(&core, id).await;
            if mode != "checkpoint" {
                assert_eq!(
                    core.get_task(id).await.unwrap().status,
                    TaskStatus::Interrupted
                );
                assert!(core.runtime.pending_finish(id).is_some());
                assert!(
                    !core.runtime.is_stopped(id),
                    "Retired authority is separate from user Stop"
                );
                assert!(core.runtime.current(id).is_err());
                assert!(core.runtime.begin(id).is_err());
                assert_eq!(
                    core.store.load_tasks(true).unwrap()[0].status,
                    TaskStatus::Planning
                );
                core.store
                    .with_connection(|db| {
                        db.execute_batch("DROP TRIGGER fail_final_answer")?;
                        Ok(())
                    })
                    .unwrap();
                core.control_task(
                    id,
                    if mode == "stop" {
                        TaskStatus::Cancelled
                    } else {
                        TaskStatus::Running
                    },
                )
                .await
                .unwrap();
            }
            let done = core.get_task(id).await.unwrap();
            assert_eq!(
                done.status,
                if mode == "stop" {
                    TaskStatus::Cancelled
                } else {
                    TaskStatus::Answered
                }
            );
            assert_eq!(
                done.execution_attempt, 0,
                "Retrying persistence does not create a new execution"
            );
            assert!(core.runtime.pending_finish(id).is_none());
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            let messages = core
                .store
                .messages(done.conversation_id.unwrap(), 10)
                .unwrap();
            let replies = messages
                .iter()
                .filter(|message| message.role == "assistant")
                .collect::<Vec<_>>();
            assert_eq!(replies.len(), 1);
            assert_eq!(&replies[0].content, done.final_outcome.as_ref().unwrap());
            if mode != "stop" {
                assert_eq!(
                    done.final_outcome.as_deref(),
                    Some("Fixture answer saved once")
                );
            } else {
                assert!(
                    !done
                        .final_outcome
                        .unwrap()
                        .contains("Fixture answer saved once")
                );
            }
            secrets
                .fail
                .store(false, std::sync::atomic::Ordering::SeqCst);
            core.store.checkpoint_audit(secrets.as_ref()).unwrap();
        }
    }

    async fn stalled_run() -> (tempfile::TempDir, Arc<SageCore>, Uuid, Arc<Notify>) {
        let data = tempdir().unwrap();
        let entered = Arc::new(Notify::new());
        let dropped = Arc::new(Notify::new());
        let core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(StalledProvider {
                entered: entered.clone(),
                dropped: dropped.clone(),
            }),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        let id = core.submit_task("Wait on the fixture model").await.unwrap();
        timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        (data, core, id, dropped)
    }

    async fn run_exited(core: &SageCore, id: Uuid) {
        timeout(Duration::from_secs(5), async {
            while core.runtime.is_active(id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("run did not release its execution lease");
    }

    #[tokio::test]
    async fn stop_cancels_despite_storage_failure_and_retains_an_unsaved_stop() {
        let (_data, core, id, dropped) = stalled_run().await;
        let prior = core.get_task(id).await.unwrap();
        core.store.with_connection(|db| {
            db.execute_batch("CREATE TEMP TRIGGER fail_stop BEFORE INSERT ON tasks WHEN NEW.status='cancelled' BEGIN SELECT RAISE(ABORT,'fixture cannot persist Stop'); END;")?;
            Ok(())
        }).unwrap();
        assert!(core.control_task(id, TaskStatus::Cancelled).await.is_err());
        timeout(Duration::from_secs(1), dropped.notified())
            .await
            .unwrap();
        run_exited(&core, id).await;
        assert!(
            core.runtime.is_stopped(id),
            "An unsaved Stop must survive cleanup"
        );
        let snapshot = core.snapshot(false).await;
        let projected = snapshot.tasks.iter().find(|task| task.id == id).unwrap();
        assert_eq!(projected.status, TaskStatus::Cancelled);
        assert!(
            projected
                .final_outcome
                .as_ref()
                .unwrap()
                .contains("Saving this state is still pending")
        );
        assert_eq!(projected.revision, prior.revision);
        let persisted = core
            .store
            .load_tasks(true)
            .unwrap()
            .into_iter()
            .find(|task| task.id == id)
            .unwrap();
        assert_eq!(
            persisted.status, prior.status,
            "The runtime overlay is not fabricated durable evidence"
        );
        assert!(core.control_task(id, TaskStatus::Running).await.is_err());

        core.store
            .with_connection(|db| {
                db.execute_batch("DROP TRIGGER fail_stop;")?;
                Ok(())
            })
            .unwrap();
        core.control_task(id, TaskStatus::Cancelled).await.unwrap();
        assert!(
            !core.runtime.is_stopped(id),
            "Persisted Stop can retire its runtime tombstone"
        );
        let saved = core
            .store
            .load_tasks(true)
            .unwrap()
            .into_iter()
            .find(|task| task.id == id)
            .unwrap();
        assert_eq!(saved.status, TaskStatus::Cancelled);
        assert!(saved.revision > prior.revision);
    }

    #[tokio::test]
    async fn stop_reaches_the_provider_before_the_task_cache_lock_is_released() {
        let (_data, core, id, dropped) = stalled_run().await;
        let cache = core.tasks.write().await;
        let stop_core = core.clone();
        let stop =
            tokio::spawn(async move { stop_core.control_task(id, TaskStatus::Cancelled).await });
        timeout(Duration::from_secs(1), dropped.notified())
            .await
            .unwrap();
        assert!(core.runtime.is_stopped(id));
        assert!(
            !stop.is_finished(),
            "Persistence still needs the locked cache"
        );
        drop(cache);
        stop.await.unwrap().unwrap();
        run_exited(&core, id).await;
        assert_eq!(
            core.get_task(id).await.unwrap().status,
            TaskStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn resume_cannot_replace_a_live_owner_despite_an_interrupted_projection() {
        let (_data, core, id, dropped) = stalled_run().await;
        core.update_task(id, |task| {
            task.status = TaskStatus::Interrupted;
            Ok(())
        })
        .await
        .unwrap();
        assert!(matches!(
            core.control_task(id, TaskStatus::Running).await,
            Err(CoreError::Busy(_))
        ));
        assert!(core.runtime.is_active(id));
        core.control_task(id, TaskStatus::Cancelled).await.unwrap();
        timeout(Duration::from_secs(1), dropped.notified())
            .await
            .unwrap();
        run_exited(&core, id).await;
    }

    struct StalledObserver {
        entered: Arc<Notify>,
        dropped: Arc<Notify>,
    }
    #[async_trait]
    impl Observer for StalledObserver {
        async fn observe(
            &self,
            _: &ActionProposal,
            _: &ExecutionReceipt,
        ) -> CoreResult<crate::observation::Observation> {
            let _guard = OnDrop(self.dropped.clone());
            self.entered.notify_one();
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn stop_drops_a_stalled_observation_but_preserves_the_possible_effect() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let path = workspace.path().join("created-before-stopped-verification");
        let entered = Arc::new(Notify::new());
        let dropped = Arc::new(Notify::new());
        let mut core = SageCore::new_with_secret_store(
            CoreConfig::for_test(data.path()),
            Arc::new(FolderPlanProvider { path: path.clone() }),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        Arc::get_mut(&mut core).unwrap().observer = Arc::new(StalledObserver {
            entered: entered.clone(),
            dropped: dropped.clone(),
        });
        let id = core
            .submit_scoped(
                "Create the fixture folder".into(),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root: workspace.path().into(),
                    effects: BTreeSet::from([crate::contracts::Effect::Create]),
                }],
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        assert!(path.is_dir(), "The effect preceded the observation stall");
        core.control_task(id, TaskStatus::Cancelled).await.unwrap();
        timeout(Duration::from_secs(1), dropped.notified())
            .await
            .unwrap();
        run_exited(&core, id).await;
        let task = core.get_task(id).await.unwrap();
        assert_eq!(task.status, TaskStatus::Cancelled);
        assert_eq!(
            task.actions.values().next().unwrap().status,
            ActionStatus::Uncertain
        );
        assert_eq!(
            task.tool_results.last().unwrap().verdict,
            crate::contracts::Verdict::Uncertain
        );
        assert_eq!(task.completed_count(), 0);
        assert!(
            path.is_dir(),
            "Stop is not compensation for an existing effect"
        );
        core.store
            .with_connection(|db| {
                let state: String = db.query_row(
                    "SELECT state FROM action_journal WHERE run_id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )?;
                assert_eq!(state, "uncertain");
                Ok(())
            })
            .unwrap();
    }

    #[tokio::test]
    async fn cancellation_drops_an_inflight_model_call_and_persists_cancelled_state() {
        let data = tempdir().unwrap();
        let entered = Arc::new(Notify::new());
        let dropped = Arc::new(Notify::new());
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(StalledProvider {
                entered: entered.clone(),
                dropped: dropped.clone(),
            }),
        )
        .unwrap();
        let id = core.submit_task("Wait on a model").await.unwrap();
        timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        core.control_task(id, TaskStatus::Cancelled).await.unwrap();
        timeout(Duration::from_secs(1), dropped.notified())
            .await
            .unwrap();
        assert_eq!(
            core.get_task(id).await.unwrap().status,
            TaskStatus::Cancelled
        );
        assert_eq!(
            core.store
                .load_tasks(true)
                .unwrap()
                .into_iter()
                .find(|t| t.id == id)
                .unwrap()
                .status,
            TaskStatus::Cancelled
        );
    }
    #[tokio::test]
    async fn cancellation_prevents_a_queued_mutation_from_starting() {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let path = workspace.path().join("never-created");
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(FolderPlanProvider { path: path.clone() }),
        )
        .unwrap();
        let lane = core.effect_ownership.acquire_exclusive().await;
        let mut events = core.events().subscribe();
        let id = core
            .submit_scoped(
                "Create this folder".into(),
                None,
                false,
                None,
                vec![crate::contracts::ResourceScope {
                    root: workspace.path().into(),
                    effects: BTreeSet::from([crate::contracts::Effect::Create]),
                }],
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                if matches!(
                    events.recv().await.unwrap().kind,
                    CoreEventKind::ActionProposed { .. }
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        core.control_task(id, TaskStatus::Cancelled).await.unwrap();
        drop(lane);
        timeout(Duration::from_secs(5), async {
            while core.runtime.is_active(id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!path.exists());
        assert_eq!(
            core.get_task(id).await.unwrap().status,
            TaskStatus::Cancelled
        );
    }
}
