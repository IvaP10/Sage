//! Exact, user-directed reductions of Sage's listening and model authority.

use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{
    CoreError, CoreResult,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    domain::{Action, ActionProposal, ExecutionDomain, Provenance, ProvenanceSource, Task},
    execution::{ExecutionReceipt, bridge::AdapterBridge},
    model_configuration::ModelConfiguration,
    observation::{Evidence, Observation, Observer},
};

pub(crate) const TOOL: &str = "disable_sage_feature";
pub(crate) const NATIVE_FEATURE: &str = "sage_wake_word_v1";
pub(crate) const READ_WAKE_WORD: &str = "observe_sage_wake_word";
const BINDING: &str = "sage_feature_before";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Feature {
    CloudModels,
    WakeWordListening,
}

impl Feature {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::CloudModels => "cloud inference",
            Self::WakeWordListening => "wake-word listening",
        }
    }
}

pub(crate) fn disabled_in_clause(clause: &str) -> Option<Feature> {
    let normalized = crate::intent::strip_request_preamble(clause)
        .to_ascii_lowercase()
        .replace('-', " ");
    let normalized = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
    let target = ["disable ", "turn off ", "switch off ", "stop "]
        .into_iter()
        .find_map(|prefix| normalized.strip_prefix(prefix))
        .or_else(|| {
            normalized
                .strip_prefix("turn ")
                .and_then(|rest| rest.strip_suffix(" off"))
        })
        .or_else(|| {
            normalized
                .strip_prefix("switch ")
                .and_then(|rest| rest.strip_suffix(" off"))
        })?;
    let target = target.strip_prefix("the ").unwrap_or(target);
    let target = target.strip_prefix("sage's ").unwrap_or(target);
    match target {
        "cloud inference" | "cloud models" | "cloud model access" | "hosted inference"
        | "hosted models" => Some(Feature::CloudModels),
        "wake word"
        | "wake word listening"
        | "listening for the wake word"
        | "wake phrase detection" => Some(Feature::WakeWordListening),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Binding {
    Cloud { revision: u64, disabled: bool },
    Wake { session: String, revision: Uuid },
}

impl Binding {
    fn read(proposal: &ActionProposal) -> CoreResult<Self> {
        Self::from_action(&proposal.action, &proposal.metadata)
    }

    fn from_action(action: &Action, metadata: &BTreeMap<String, String>) -> CoreResult<Self> {
        let encoded = metadata
            .get(BINDING)
            .ok_or_else(|| stale("Prepare the exact Sage setting again."))?;
        let binding: Self = serde_json::from_str(encoded)?;
        match (&binding, action) {
            (
                Self::Cloud { .. },
                Action::DisableSageFeature {
                    feature: Feature::CloudModels,
                },
            ) => Ok(binding),
            (
                Self::Wake { session, revision },
                Action::DisableSageFeature {
                    feature: Feature::WakeWordListening,
                },
            ) if Uuid::parse_str(session).is_ok_and(|id| !id.is_nil()) && !revision.is_nil() => {
                Ok(binding)
            }
            _ => Err(stale(
                "The prepared Sage setting no longer matches the request.",
            )),
        }
    }

    fn resource(&self) -> CapabilityResource {
        match self {
            Self::Cloud { .. } => CapabilityResource::Setting {
                namespace: "sage".into(),
                key: "cloud_models".into(),
            },
            Self::Wake { revision, .. } => CapabilityResource::SageWakeWord {
                revision: *revision,
            },
        }
    }

    fn session(&self) -> Option<&str> {
        match self {
            Self::Cloud { .. } => None,
            Self::Wake { session, .. } => Some(session),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WakeState {
    revision: Uuid,
    configured: bool,
    listening_enabled: bool,
    wake_capture_active: bool,
}

impl WakeState {
    fn disabled(&self) -> bool {
        !self.revision.is_nil()
            && !self.configured
            && !self.listening_enabled
            && !self.wake_capture_active
    }
}

fn feature(proposal: &ActionProposal) -> CoreResult<Feature> {
    match proposal.action {
        Action::DisableSageFeature { feature } => Ok(feature),
        _ => Err(CoreError::InvalidAction("Expected a Sage setting.".into())),
    }
}

fn stale(message: &str) -> CoreError {
    CoreError::ApprovalRejected(message.into())
}

async fn wake_state(bridge: &AdapterBridge, session: &str) -> CoreResult<WakeState> {
    Ok(serde_json::from_value(
        bridge
            .request_in_session("native", session, READ_WAKE_WORD, json!({}))
            .await?,
    )?)
}

pub(crate) async fn prepare(
    task: &Task,
    proposal: &mut ActionProposal,
    models: &ModelConfiguration,
    bridge: &AdapterBridge,
) -> CoreResult<()> {
    let resources = task
        .contract
        .as_ref()
        .map_or(&[][..], |contract| contract.resources.as_slice());
    let exact = crate::intent::compile(&task.request, resources).is_some_and(|intent| {
        intent
            .steps
            .iter()
            .any(|step| step.action == proposal.action)
    });
    if !exact
        || task.background
        || task.is_setup_check()
        || task.compiled_routine.is_some()
        || !task.reviewed_skill_bindings.is_empty()
        || proposal.metadata.contains_key("streamed_prefix")
    {
        return Err(CoreError::PermissionRequired(
            "Explicitly name the Sage setting to turn off in a foreground request.".into(),
        ));
    }
    let binding = match feature(proposal)? {
        Feature::CloudModels => {
            let observed = models.durable_view()?;
            Binding::Cloud {
                revision: observed.revision,
                disabled: observed.cloud_models_disabled,
            }
        }
        Feature::WakeWordListening => {
            let session = bridge.session_id("native").await.ok_or_else(|| {
                CoreError::ExecutorUnavailable(
                    "Connect the native Sage app to turn off wake-word listening.".into(),
                )
            })?;
            let observed = wake_state(bridge, &session).await?;
            if observed.revision.is_nil() {
                return Err(stale(
                    "The wake-word preference did not return a valid revision.",
                ));
            }
            Binding::Wake {
                session,
                revision: observed.revision,
            }
        }
    };
    proposal
        .metadata
        .insert(BINDING.into(), serde_json::to_string(&binding)?);
    Ok(())
}

pub(crate) fn resource(
    action: &Action,
    metadata: &BTreeMap<String, String>,
) -> CoreResult<CapabilityResource> {
    Ok(Binding::from_action(action, metadata)?.resource())
}

pub(crate) fn verified_summary(task: &Task) -> Option<String> {
    if !crate::domain::ExecutionFacts::for_task(task).all_verified() {
        return None;
    }
    let mut features = Vec::new();
    for (_, state) in task.current_actions() {
        let Action::DisableSageFeature { feature } = state.proposal.action else {
            return None;
        };
        if !features.contains(&feature) {
            features.push(feature);
        }
    }
    let labels = features.into_iter().map(Feature::label).collect::<Vec<_>>();
    (!labels.is_empty()).then(|| format!("Turned off {}.", labels.join(" and ")))
}

pub(crate) fn target_binding(proposal: &ActionProposal) -> CoreResult<Option<String>> {
    Ok(Binding::read(proposal)?.session().map(str::to_owned))
}

pub(crate) async fn recheck(
    proposal: &ActionProposal,
    models: &ModelConfiguration,
    bridge: &AdapterBridge,
) -> CoreResult<()> {
    let unchanged = match Binding::read(proposal)? {
        Binding::Cloud { revision, disabled } => {
            let state = models.durable_view()?;
            state.revision == revision && state.cloud_models_disabled == disabled
        }
        Binding::Wake { session, revision } => {
            wake_state(bridge, &session).await?.revision == revision
        }
    };
    if !unchanged {
        return Err(stale(
            "Sage's setting changed before execution. Ask again to use the current setting.",
        ));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Readback {
    Cloud { revision: u64 },
    Wake { revision: Uuid },
}

pub(crate) async fn execute(
    models: Option<&ModelConfiguration>,
    bridge: Option<&AdapterBridge>,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    let binding = Binding::read(proposal)?;
    if grant.domain != ExecutionDomain::Native
        || grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.revoked
        || grant.remaining_uses != 0
        || grant.expires_at <= Utc::now()
        || grant.resource != binding.resource()
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.operations != [CapabilityOperation::Write, CapabilityOperation::Observe].into()
        || (binding.session().is_some() && grant.worker_session.as_deref() != binding.session())
    {
        return Err(CoreError::CapabilityRejected(
            "The setting grant changed or expired.".into(),
        ));
    }
    let result = match binding {
        Binding::Cloud { revision, .. } => {
            let models = models.ok_or_else(|| {
                CoreError::ExecutorUnavailable("Model settings are unavailable.".into())
            })?;
            let state = models.set_cloud_models_disabled(true, revision)?;
            Readback::Cloud {
                revision: state.revision,
            }
        }
        Binding::Wake { session, revision } => {
            let bridge = bridge.ok_or_else(|| {
                CoreError::ExecutorUnavailable("The native Sage app is unavailable.".into())
            })?;
            let reported: WakeState = serde_json::from_value(bridge.request_in_session("native", &session, "execute", json!({
                "action": proposal.action, "capability": grant, "before_revision": revision,
            })).await?)?;
            if !reported.disabled() || reported.revision == revision {
                return Err(CoreError::VerificationFailed(
                    "The wake-word change has no valid execution receipt.".into(),
                ));
            }
            Readback::Wake {
                revision: reported.revision,
            }
        }
    };
    Ok(ExecutionReceipt {
        executor: TOOL.into(),
        summary: format!("Disabled {}", feature(proposal)?.label()),
        transient_data: serde_json::to_value(result)?,
        rollback: None,
    })
}

pub(crate) struct PreferencesObserver {
    pub models: Arc<ModelConfiguration>,
    pub bridge: Arc<AdapterBridge>,
    pub inner: Arc<dyn Observer>,
}

#[async_trait]
impl Observer for PreferencesObserver {
    async fn observe(
        &self,
        proposal: &ActionProposal,
        receipt: &ExecutionReceipt,
    ) -> CoreResult<Observation> {
        if !matches!(proposal.action, Action::DisableSageFeature { .. }) {
            return self.inner.observe(proposal, receipt).await;
        }
        let claim: Readback = serde_json::from_value(receipt.transient_data.clone())?;
        let verified = match (Binding::read(proposal)?, claim) {
            (
                Binding::Cloud {
                    revision: before,
                    disabled,
                },
                Readback::Cloud { revision },
            ) => {
                let state = self.models.durable_view()?;
                let expected = before.checked_add(u64::from(!disabled));
                expected == Some(revision)
                    && state.revision == revision
                    && state.cloud_models_disabled
            }
            (
                Binding::Wake {
                    session,
                    revision: before,
                },
                Readback::Wake { revision },
            ) => {
                let read = wake_state(&self.bridge, &session).await?;
                before != revision && read.revision == revision && read.disabled()
            }
            _ => false,
        };
        if receipt.executor != TOOL || !verified {
            return Err(CoreError::VerificationFailed(
                "Sage could not independently confirm the requested setting is off.".into(),
            ));
        }
        let feature = feature(proposal)?;
        Ok(Observation {
            observed_at: Utc::now(),
            provenance: Provenance::external(ProvenanceSource::SageCore, TOOL),
            summary: format!("Verified that {} is off", feature.label()),
            evidence: vec![Evidence::SageFeatureDisabled { feature }],
        })
    }
}

#[cfg(all(test, target_os = "macos"))]
#[path = "sage_preferences_tests.rs"]
mod tests;
