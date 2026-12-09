//! Model-facing metadata and explicit selection of existing connections.
//! Credentials and endpoint calls stay outside this control surface.
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::capability::{CapabilityGrant, CapabilityOperation, CapabilityResource};
use crate::domain::{Action, ActionProposal, Provenance, ProvenanceSource, TrustClass};
use crate::execution::ExecutionReceipt;
use crate::model_configuration::{ModelConfiguration, Selection};
use crate::observation::{Evidence, Observation, Observer};
use crate::{CoreError, CoreResult};

const ANCHOR: &str = "model_settings_before";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionMetadata {
    pub id: Uuid,
    pub name: String,
    pub model: String,
    pub endpoint: String,
    pub removing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSettings {
    pub revision: u64,
    pub selection: Selection,
    pub startup_id: String,
    pub startup_name: String,
    pub connections: Vec<ConnectionMetadata>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub native_package_saved: bool,
}

impl ModelSettings {
    pub(crate) fn read(models: &ModelConfiguration) -> CoreResult<Self> {
        let view = models.durable_view()?;
        Ok(Self {
            revision: view.revision,
            selection: view.selection,
            startup_id: view.startup.id,
            startup_name: view.startup.display_name,
            native_package_saved: view.native_package_saved,
            connections: view
                .connections
                .into_iter()
                .map(|connection| ConnectionMetadata {
                    id: connection.id,
                    name: connection.name,
                    model: connection.model,
                    endpoint: connection.endpoint,
                    removing: connection.removing,
                })
                .collect(),
        })
    }

    pub fn digest(&self) -> CoreResult<String> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(self)?)))
    }

    fn selected(&self, action: &Action) -> CoreResult<Self> {
        let Action::SelectModelConnection {
            selection,
            expected_revision,
            expected_digest,
        } = action
        else {
            return Err(invalid("Expected an explicit model selection"));
        };
        validate(action)?;
        if self.revision != *expected_revision || self.digest()? != *expected_digest {
            return Err(CoreError::ApprovalRejected(
                "Saved model connections changed. Inspect them again before selecting one.".into(),
            ));
        }
        if let Selection::Connection { id } = selection
            && !self
                .connections
                .iter()
                .any(|connection| connection.id == *id && !connection.removing)
        {
            return Err(invalid("The selected saved connection is unavailable"));
        }
        if *selection == Selection::NativePackage && !self.native_package_saved {
            return Err(invalid("Load a signed local model package first"));
        }
        let mut after = self.clone();
        after.revision = self
            .revision
            .checked_add(1)
            .filter(|revision| *revision <= i64::MAX as u64)
            .ok_or_else(|| invalid("Model settings revision is exhausted"))?;
        after.selection = selection.clone();
        Ok(after)
    }

    fn selection_label(&self) -> CoreResult<String> {
        Ok(match &self.selection {
            Selection::Disabled => "Model answers disabled".into(),
            Selection::NativePackage if self.native_package_saved => "Sage Local (Qwen3.5)".into(),
            Selection::NativePackage => {
                return Err(invalid("The saved local model is unavailable"));
            }
            Selection::Startup => format!(
                "Startup provider: {} ({})",
                self.startup_name, self.startup_id
            ),
            Selection::Connection { id } => {
                let connection = self
                    .connections
                    .iter()
                    .find(|connection| connection.id == *id && !connection.removing)
                    .ok_or_else(|| invalid("The selected saved connection is unavailable"))?;
                format!(
                    "{} — {} at {}",
                    connection.name, connection.model, connection.endpoint
                )
            }
        })
    }
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}

pub(crate) fn is_control(action: &Action) -> bool {
    matches!(
        action,
        Action::InspectModelConnections {} | Action::SelectModelConnection { .. }
    )
}

pub(crate) fn validate(action: &Action) -> CoreResult<()> {
    let valid = match action {
        Action::InspectModelConnections {} => true,
        Action::SelectModelConnection {
            selection,
            expected_revision,
            expected_digest,
        } => {
            *expected_revision < i64::MAX as u64
                && crate::features::valid_lower_hex_digest(expected_digest)
                && !matches!(selection, Selection::Connection { id } if id.is_nil())
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(invalid("Invalid model selection arguments"))
    }
}

pub(crate) fn prepare(
    models: &ModelConfiguration,
    proposal: &mut ActionProposal,
) -> CoreResult<()> {
    validate(&proposal.action)?;
    if matches!(proposal.action, Action::SelectModelConnection { .. }) {
        let current = ModelSettings::read(models)?;
        current.selected(&proposal.action)?;
        proposal
            .metadata
            .insert(ANCHOR.into(), serde_json::to_string(&current)?);
    }
    Ok(())
}

pub(crate) fn expected(proposal: &ActionProposal) -> CoreResult<ModelSettings> {
    let before: ModelSettings = serde_json::from_str(
        proposal
            .metadata
            .get(ANCHOR)
            .ok_or_else(|| invalid("Model selection preparation is missing"))?,
    )?;
    before.selected(&proposal.action)
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    match &proposal.action {
        Action::InspectModelConnections {} => Ok("Read saved model connection names, model IDs, endpoints and current selection. Credentials and connection tests are excluded.".into()),
        Action::SelectModelConnection { .. } => {
            let after = expected(proposal)?;
            Ok(format!("Select model setting\n{}\nSelection is saved for future requests. Readiness and offline behavior require separate verification.", after.selection_label()?))
        }
        _ => Err(invalid("Expected a model settings operation")),
    }
}

pub(crate) fn execute(
    models: &ModelConfiguration,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    validate(&proposal.action)?;
    let selection = matches!(proposal.action, Action::SelectModelConnection { .. });
    let operations = if selection {
        [CapabilityOperation::Observe, CapabilityOperation::Write]
            .into_iter()
            .collect()
    } else {
        [CapabilityOperation::Read, CapabilityOperation::Observe]
            .into_iter()
            .collect()
    };
    if grant.resource
        != (CapabilityResource::Setting {
            namespace: "sage".into(),
            key: "models".into(),
        })
        || grant.operations != operations
        || grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.expires_at <= Utc::now()
        || grant.revoked
        || grant.domain != crate::domain::ExecutionDomain::Native
    {
        return Err(CoreError::CapabilityRejected(
            "Model-settings grant does not match this exact operation".into(),
        ));
    }
    if let Action::SelectModelConnection {
        selection,
        expected_revision,
        ..
    } = &proposal.action
    {
        let after = expected(proposal)?;
        let current = ModelSettings::read(models)?;
        if current.selected(&proposal.action)? != after {
            return Err(CoreError::ApprovalRejected(
                "Model selection changed while awaiting approval".into(),
            ));
        }
        models.select_for_action(selection.clone(), *expected_revision)?;
    }
    let state = ModelSettings::read(models)?;
    if selection && state != expected(proposal)? {
        return Err(CoreError::VerificationFailed(
            "Model selection did not match the approved setting".into(),
        ));
    }
    Ok(ExecutionReceipt {
        executor: "sage-model-settings".into(),
        summary: if selection {
            format!(
                "Saved selection: {}. Model readiness was not tested.",
                state.selection_label()?
            )
        } else {
            format!(
                "Read {} saved model connections and the current selection",
                state.connections.len()
            )
        },
        transient_data: serde_json::json!({"digest":state.digest()?,"settings":state}),
        rollback: None,
    })
}

pub(crate) struct ModelSettingsObserver {
    pub models: Arc<ModelConfiguration>,
    pub inner: Arc<dyn Observer>,
}

#[async_trait]
impl Observer for ModelSettingsObserver {
    async fn observe(
        &self,
        proposal: &ActionProposal,
        receipt: &ExecutionReceipt,
    ) -> CoreResult<Observation> {
        if !is_control(&proposal.action) {
            return self.inner.observe(proposal, receipt).await;
        }
        let state = ModelSettings::read(&self.models)?;
        if receipt.executor != "sage-model-settings"
            || receipt.transient_data
                != serde_json::json!({"digest":state.digest()?,"settings":state})
        {
            return Err(CoreError::VerificationFailed(
                "Model-settings result differs from independent storage readback".into(),
            ));
        }
        Ok(Observation {
            observed_at: Utc::now(),
            provenance: Provenance {
                source: ProvenanceSource::SageCore,
                trust: TrustClass::Observation,
                source_id: Some(proposal.id.to_string()),
                parent_ids: vec![],
            },
            summary: format!(
                "Verified model settings revision {}: {}",
                state.revision,
                state.selection_label()?
            ),
            evidence: vec![Evidence::ModelSettings { state }],
        })
    }
}

pub(crate) fn verify_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
) -> CoreResult<()> {
    if !is_control(&proposal.action) {
        return Ok(());
    }
    let state: ModelSettings = serde_json::from_value(receipt.transient_data["settings"].clone())?;
    if receipt.transient_data["digest"] != state.digest()?
        || !observation.evidence.iter().any(|evidence| matches!(evidence, Evidence::ModelSettings { state:observed } if observed == &state))
    {
        return Err(CoreError::VerificationFailed("Model-settings output does not match its verified state".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::CapabilityBroker;
    use crate::domain::ExpectedOutcome;
    use crate::model::UnconfiguredModelProvider;
    use crate::model_configuration::SaveConnection;
    use crate::observation::DeterministicObserver;
    use crate::secrets::{SecretBytes, SecretStore};
    use crate::storage::LocalStore;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zeroize::Zeroizing;

    #[derive(Default)]
    struct CountingVault {
        memory: crate::secrets::testing::MemorySecretStore,
        gets: AtomicUsize,
    }
    impl SecretStore for CountingVault {
        fn get(&self, account: &str) -> CoreResult<Option<SecretBytes>> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            self.memory.get(account)
        }
        fn set(&self, account: &str, secret: &SecretBytes) -> CoreResult<()> {
            self.memory.set(account, secret)
        }
        fn delete(&self, account: &str) -> CoreResult<()> {
            self.memory.delete(account)
        }
    }

    fn fixture(
        directory: &std::path::Path,
    ) -> (LocalStore, Arc<ModelConfiguration>, Arc<CountingVault>) {
        let store = LocalStore::open_encrypted(
            &directory.join("settings.db"),
            &SecretBytes::new(vec![39; 32]),
        )
        .unwrap();
        let vault = Arc::new(CountingVault::default());
        let models = ModelConfiguration::new(
            store.clone(),
            vault.clone(),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        (store, models, vault)
    }

    fn proposal(models: &ModelConfiguration, action: Action) -> ActionProposal {
        let mut proposal = ActionProposal {
            id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            action,
            target_resource: "sage:models".into(),
            expected_outcome: ExpectedOutcome::UserAnswered,
            provenance: Provenance::model(vec![]),
            metadata: Default::default(),
        };
        prepare(models, &mut proposal).unwrap();
        crate::verification::bind_required_outcome(&mut proposal).unwrap();
        proposal
    }

    fn select(state: &ModelSettings, selection: Selection) -> Action {
        Action::SelectModelConnection {
            selection,
            expected_revision: state.revision,
            expected_digest: state.digest().unwrap(),
        }
    }

    async fn grant(proposal: &ActionProposal) -> CapabilityGrant {
        CapabilityBroker::default()
            .issue_unprepared_for_test(proposal, crate::domain::ExecutionDomain::Native)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn model_metadata_and_explicit_selection_never_load_credentials_or_test_endpoints() {
        let directory = tempfile::tempdir().unwrap();
        let (_store, models, vault) = fixture(directory.path());
        let id = Uuid::new_v4();
        models
            .save(SaveConnection {
                id,
                expected_revision: 0,
                name: "Saved provider".into(),
                model: "fixture-model".into(),
                base_url: "https://provider.example/v1/responses".into(),
                api_key: Zeroizing::new("fixture-private-credential".into()),
                select: false,
            })
            .await
            .unwrap();
        vault.gets.store(0, Ordering::SeqCst);
        let inspection = proposal(&models, Action::InspectModelConnections {});
        let receipt = execute(&models, &inspection, &grant(&inspection).await).unwrap();
        let json = serde_json::to_string(&receipt.transient_data).unwrap();
        for forbidden in ["fixture-private-credential", "api_key", "account"] {
            assert!(!json.contains(forbidden));
        }
        let observed: ModelSettings =
            serde_json::from_value(receipt.transient_data["settings"].clone()).unwrap();
        let selected = proposal(&models, select(&observed, Selection::Connection { id }));
        assert!(
            preview(&selected)
                .unwrap()
                .contains("https://provider.example/v1/responses")
        );
        let old_lease = models.pin().await.unwrap();
        let receipt = execute(&models, &selected, &grant(&selected).await).unwrap();
        let observer = ModelSettingsObserver {
            models: models.clone(),
            inner: Arc::new(DeterministicObserver),
        };
        let observation = observer.observe(&selected, &receipt).await.unwrap();
        crate::verification::Verifier
            .verify(&selected.expected_outcome, &observation)
            .unwrap();
        verify_output(&selected, &receipt, &observation).unwrap();
        assert_eq!(
            ModelSettings::read(&models).unwrap().selection,
            Selection::Connection { id }
        );
        assert!(old_lease.ensure_current().is_err());
        assert_eq!(vault.gets.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn stale_model_selection_and_substituted_grants_or_results_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let (_store, models, _) = fixture(directory.path());
        let before = ModelSettings::read(&models).unwrap();
        let selected = proposal(&models, select(&before, Selection::Disabled));
        let approved = grant(&selected).await;
        let mut wrong = approved.clone();
        wrong.resource = CapabilityResource::Setting {
            namespace: "sage".into(),
            key: "conversations".into(),
        };
        assert!(execute(&models, &selected, &wrong).is_err());
        assert_eq!(ModelSettings::read(&models).unwrap(), before);
        models
            .select(Selection::Startup, before.revision)
            .await
            .unwrap();
        assert!(execute(&models, &selected, &approved).is_err());
        let fresh = proposal(
            &models,
            select(&ModelSettings::read(&models).unwrap(), Selection::Disabled),
        );
        let receipt = execute(&models, &fresh, &grant(&fresh).await).unwrap();
        let observer = ModelSettingsObserver {
            models: models.clone(),
            inner: Arc::new(DeterministicObserver),
        };
        let observation = observer.observe(&fresh, &receipt).await.unwrap();
        let mut forged = receipt.clone();
        forged.transient_data["settings"]["selection"] = serde_json::json!({"kind":"startup"});
        assert!(observer.observe(&fresh, &forged).await.is_err());
        assert!(verify_output(&fresh, &forged, &observation).is_err());
    }

    #[test]
    fn model_metadata_requires_consistent_durable_state() {
        let directory = tempfile::tempdir().unwrap();
        let (store, models, _) = fixture(directory.path());
        models.select_for_action(Selection::Startup, 0).unwrap();
        store.with_connection(|db| {
            db.execute("UPDATE model_configuration SET configuration=json_set(configuration,'$.selection.kind','disabled')",[])?;
            Ok(())
        }).unwrap();
        assert!(ModelSettings::read(&models).is_err());
    }

    #[test]
    fn saved_state_tools_use_the_closed_planner_schema() {
        for action in [
            Action::InspectModelConnections {},
            Action::SearchConversations {
                query: "Project".into(),
                include_messages: false,
                archived: None,
                max_results: 10,
                cursor: None,
            },
            Action::UpdateConversation {
                id: Uuid::new_v4(),
                expected_digest: "a".repeat(64),
                title: None,
                pinned: Some(true),
                archived: None,
            },
            select(
                &ModelSettings {
                    revision: 0,
                    selection: Selection::Startup,
                    startup_id: "fixture".into(),
                    startup_name: "fixture".into(),
                    connections: vec![],
                    native_package_saved: false,
                },
                Selection::Disabled,
            ),
        ] {
            let mut payload = serde_json::to_value(&action).unwrap();
            payload.as_object_mut().unwrap().remove("type");
            let turn = serde_json::json!({"goal":"Apply the requested saved setting","answer":"","actions":[{"kind":action.kind(),"payload":payload,"depends_on":[]}]}).to_string();
            crate::model::validate_turn_json(&turn).unwrap();
            #[cfg(any(feature = "qwen35-evaluation", feature = "qwen35-worker-generate"))]
            {
                let mut prefix = sage_constrained_generation::schema::PlannerSchemaPrefix::new(
                    &crate::model::draft_schema(),
                    crate::model::INDEPENDENT_READ_TOOLS,
                )
                .unwrap();
                for byte in turn.as_bytes() {
                    prefix.push(&[*byte]).unwrap();
                }
                assert!(prefix.is_complete());
            }
            assert!(matches!(
                crate::model::parse_turn(&turn, Uuid::new_v4()).unwrap(),
                crate::model::ModelTurn::Actions(_)
            ));
        }
    }
}
