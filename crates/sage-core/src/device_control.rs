//! Reviewed device preferences. A name, default or route remains reference data;
//! none of these operations pairs, connects, sends content or grants control.
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Value, json};

use crate::capability::{CapabilityGrant, CapabilityOperation, CapabilityResource};
use crate::companion_devices::{DeviceChange, DeviceDirectory, ShareRoute};
use crate::domain::{
    Action, ActionProposal, ExecutionDomain, Provenance, ProvenanceSource, TrustClass,
};
use crate::execution::ExecutionReceipt;
use crate::observation::{Evidence, Observation, Observer};
use crate::peer_identity::PeerIdentityVault;
use crate::storage::LocalStore;
use crate::{CoreError, CoreResult};

const ANCHOR: &str = "device_preferences_before";
pub(crate) const RESOURCE_KEY: &str = "devices";

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}

pub(crate) fn is_control(action: &Action) -> bool {
    matches!(
        action,
        Action::InspectDevicePreferences {}
            | Action::SaveDevicePreference { .. }
            | Action::ForgetDevicePreference { .. }
    )
}

pub(crate) fn is_read(action: &Action) -> bool {
    matches!(action, Action::InspectDevicePreferences {})
}

pub(crate) fn validate(action: &Action) -> CoreResult<()> {
    let (revision, digest) = match action {
        Action::InspectDevicePreferences {} => return Ok(()),
        Action::SaveDevicePreference {
            expected_revision,
            expected_digest,
            device,
        } => {
            device.validate()?;
            (*expected_revision, expected_digest)
        }
        Action::ForgetDevicePreference {
            id,
            expected_revision,
            expected_digest,
        } if !id.is_nil() => (*expected_revision, expected_digest),
        _ => return Err(invalid("Expected a device preference operation")),
    };
    if revision >= i64::MAX as u64 || !crate::features::valid_lower_hex_digest(digest) {
        return Err(invalid(
            "Inspect current device preferences before changing them",
        ));
    }
    Ok(())
}

fn change(proposal: &ActionProposal) -> CoreResult<DeviceChange> {
    if proposal.id.is_nil() {
        return Err(invalid("Device preference action identity is missing"));
    }
    match &proposal.action {
        Action::SaveDevicePreference { device, .. } => Ok(DeviceChange::Save {
            input: device.clone(),
            new_id: proposal.id,
        }),
        Action::ForgetDevicePreference { id, .. } => Ok(DeviceChange::Forget { id: *id }),
        _ => Err(invalid("Expected a device preference change")),
    }
}

fn check_review(before: &DeviceDirectory, action: &Action) -> CoreResult<()> {
    validate(action)?;
    let (revision, digest) = match action {
        Action::SaveDevicePreference {
            expected_revision,
            expected_digest,
            ..
        }
        | Action::ForgetDevicePreference {
            expected_revision,
            expected_digest,
            ..
        } => (*expected_revision, expected_digest),
        _ => return Err(invalid("Expected a device preference change")),
    };
    if before.revision != revision || before.digest()? != *digest {
        return Err(CoreError::ApprovalRejected(
            "Device preferences changed. Inspect them again before applying this change.".into(),
        ));
    }
    Ok(())
}

fn require_paired_route(peers: Option<&PeerIdentityVault>, action: &Action) -> CoreResult<()> {
    if let Action::SaveDevicePreference { device, .. } = action
        && let ShareRoute::Companion { peer_id } = &device.route
    {
        let peer = crate::companion_devices::parse_peer_id(peer_id)?;
        let peers = peers.ok_or_else(|| {
            CoreError::ExecutorUnavailable("Paired device identities are unavailable".into())
        })?;
        if peers.load_peer_identity(peer)?.is_none() {
            return Err(CoreError::PermissionRequired("Pair and confirm this device before saving a companion route. A name or fingerprint does not establish trust.".into()));
        }
    }
    Ok(())
}

pub(crate) async fn prepare(
    store: LocalStore,
    peers: PeerIdentityVault,
    mut proposal: ActionProposal,
) -> CoreResult<ActionProposal> {
    validate(&proposal.action)?;
    if is_read(&proposal.action) {
        return Ok(proposal);
    }
    crate::execution::io::bounded_read(move |_| {
        let before = store.device_directory()?;
        check_review(&before, &proposal.action)?;
        change(&proposal)?.apply(&before)?;
        require_paired_route(Some(&peers), &proposal.action)?;
        proposal
            .metadata
            .insert(ANCHOR.into(), serde_json::to_string(&before)?);
        Ok(proposal)
    })
    .await
}

fn before(proposal: &ActionProposal) -> CoreResult<DeviceDirectory> {
    let text = proposal
        .metadata
        .get(ANCHOR)
        .filter(|value| value.len() <= 64 * 1024)
        .ok_or_else(|| invalid("Device preference review is missing"))?;
    let before: DeviceDirectory = serde_json::from_str(text)?;
    check_review(&before, &proposal.action)?;
    Ok(before)
}

pub(crate) fn expected(proposal: &ActionProposal) -> CoreResult<DeviceDirectory> {
    change(proposal)?.apply(&before(proposal)?)
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    match &proposal.action {
        Action::InspectDevicePreferences {} => Ok("Read your saved device names, types, sharing routes and defaults. This does not connect to a device or share anything.".into()),
        Action::SaveDevicePreference { device, .. } => {
            let before = before(proposal)?;
            expected(proposal)?;
            let route = match &device.route {
                ShareRoute::Airdrop { recipient_hint } => format!("AirDrop chooser name: {recipient_hint}"),
                ShareRoute::Companion { peer_id } => format!("Paired device fingerprint: {peer_id}"),
            };
            let replaced = if device.default_for_sharing {
                before.default_for(device.device_kind).filter(|previous| Some(previous.id) != device.id)
                    .map(|previous| format!("\nReplaces default: {}", previous.name)).unwrap_or_default()
            } else { String::new() };
            Ok(format!("Save device: {}\nType: {:?}\n{}\nDefault for sharing: {}{}\nThis saves a preference. It does not send content or grant device control.",
                device.name, device.device_kind, route, if device.default_for_sharing { "Yes" } else { "No" }, replaced))
        }
        Action::ForgetDevicePreference { id, .. } => {
            let before = before(proposal)?;
            expected(proposal)?;
            let device = before.devices.iter().find(|device| device.id == *id)
                .ok_or_else(|| invalid("The selected device no longer exists"))?;
            Ok(format!("Forget saved device preference: {}\nRemoves its saved name, route and default. Pairing and received files are kept.", device.name))
        }
        _ => Err(invalid("Expected a device preference operation")),
    }
}

fn require_grant(proposal: &ActionProposal, grant: &CapabilityGrant) -> CoreResult<()> {
    let operations = if is_read(&proposal.action) {
        [CapabilityOperation::Read, CapabilityOperation::Observe]
            .into_iter()
            .collect()
    } else {
        [CapabilityOperation::Observe, CapabilityOperation::Write]
            .into_iter()
            .collect()
    };
    if grant.resource
        != (CapabilityResource::Setting {
            namespace: "sage".into(),
            key: RESOURCE_KEY.into(),
        })
        || grant.operations != operations
        || grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.domain != ExecutionDomain::Native
        || grant.expires_at <= Utc::now()
        || grant.revoked
    {
        return Err(CoreError::CapabilityRejected(
            "Device-preference grant does not match this exact operation".into(),
        ));
    }
    Ok(())
}

fn payload(directory: &DeviceDirectory) -> CoreResult<Value> {
    Ok(json!({"directory":directory,"digest":directory.digest()?}))
}

pub(crate) async fn execute(
    store: LocalStore,
    peers: Option<PeerIdentityVault>,
    proposal: ActionProposal,
    grant: CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    let read = is_read(&proposal.action);
    let operation = move |cancelled: &AtomicBool| {
        validate(&proposal.action)?;
        require_grant(&proposal, &grant)?;
        let directory = if read {
            store.device_directory()?
        } else {
            let before = before(&proposal)?;
            let after = expected(&proposal)?;
            require_paired_route(peers.as_ref(), &proposal.action)?;
            let directory = store.change_device_directory(
                before.revision,
                Some(&before.digest()?),
                change(&proposal)?,
                || {
                    if cancelled.load(Ordering::Acquire) {
                        return Err(CoreError::Cancelled);
                    }
                    require_grant(&proposal, &grant)
                },
            )?;
            if directory != after {
                return Err(CoreError::VerificationFailed(
                    "Saved device preferences differ from the approved change".into(),
                ));
            }
            directory
        };
        require_grant(&proposal, &grant)?;
        Ok(ExecutionReceipt {
            executor: "sage-device-preferences".into(),
            summary: if read {
                format!("Read {} saved device preferences", directory.devices.len())
            } else {
                "Saved the reviewed device preference change. No content was sent.".into()
            },
            transient_data: payload(&directory)?,
            rollback: None,
        })
    };
    if read {
        crate::execution::io::bounded_read(operation).await
    } else {
        crate::execution::io::bounded_write(operation).await
    }
}

pub(crate) struct DevicePreferencesObserver {
    pub store: LocalStore,
    pub inner: Arc<dyn Observer>,
}

#[async_trait]
impl Observer for DevicePreferencesObserver {
    async fn observe(
        &self,
        proposal: &ActionProposal,
        receipt: &ExecutionReceipt,
    ) -> CoreResult<Observation> {
        if !is_control(&proposal.action) {
            return self.inner.observe(proposal, receipt).await;
        }
        let store = self.store.clone();
        let directory =
            crate::execution::io::bounded_read(move |_| store.device_directory()).await?;
        if receipt.executor != "sage-device-preferences"
            || receipt.transient_data != payload(&directory)?
            || (!is_read(&proposal.action) && directory != expected(proposal)?)
        {
            return Err(CoreError::VerificationFailed(
                "Device-preference result differs from independent storage readback".into(),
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
                "Verified {} saved device preferences at revision {}",
                directory.devices.len(),
                directory.revision
            ),
            evidence: vec![Evidence::DevicePreferences { state: directory }],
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
    let directory: DeviceDirectory =
        serde_json::from_value(receipt.transient_data["directory"].clone())?;
    if receipt.executor != "sage-device-preferences" || receipt.transient_data != payload(&directory)?
        || (!is_read(&proposal.action) && directory != expected(proposal)?)
        || !observation.evidence.iter().any(|evidence| matches!(evidence, Evidence::DevicePreferences { state } if state == &directory))
    { return Err(CoreError::VerificationFailed("Device-preference output does not match its verified state".into())); }
    Ok(())
}

pub(crate) fn save_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{
        "expected_revision":{"type":"integer","minimum":0,"maximum":i64::MAX-1},
        "expected_digest":{"type":"string","pattern":"^[0-9a-f]{64}$"},
        "device":{"type":"object","additionalProperties":false,"properties":{
            "id":{"type":["string","null"],"format":"uuid"},
            "device_kind":{"type":"string","enum":["iphone","ipad","mac"]},
            "name":{"type":"string","minLength":1,"maxLength":128},
            "default_for_sharing":{"type":"boolean"},
            "route":{"anyOf":[
                {"type":"object","additionalProperties":false,"properties":{"kind":{"type":"string","const":"airdrop"},"recipient_hint":{"type":"string","minLength":1,"maxLength":128}},"required":["kind","recipient_hint"]},
                {"type":"object","additionalProperties":false,"properties":{"kind":{"type":"string","const":"companion"},"peer_id":{"type":"string","pattern":"^[0-9a-f]{64}$"}},"required":["kind","peer_id"]}
            ]}
        },"required":["id","device_kind","name","default_for_sharing","route"]}
    },"required":["expected_revision","expected_digest","device"]})
}

pub(crate) fn forget_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{
        "id":{"type":"string","format":"uuid"},
        "expected_revision":{"type":"integer","minimum":0,"maximum":i64::MAX-1},
        "expected_digest":{"type":"string","pattern":"^[0-9a-f]{64}$"}
    },"required":["id","expected_revision","expected_digest"]})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::CapabilityBroker;
    use crate::companion_devices::{DeviceKind, DeviceProfileInput};
    use crate::domain::ExpectedOutcome;
    use crate::observation::DeterministicObserver;
    use crate::secrets::{SecretBytes, SecretStore, testing::MemorySecretStore};
    use std::sync::atomic::AtomicUsize;
    use uuid::Uuid;

    #[derive(Default)]
    struct CountingSecrets {
        inner: MemorySecretStore,
        gets: AtomicUsize,
    }
    impl SecretStore for CountingSecrets {
        fn get(&self, account: &str) -> CoreResult<Option<SecretBytes>> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            self.inner.get(account)
        }
        fn set(&self, account: &str, value: &SecretBytes) -> CoreResult<()> {
            self.inner.set(account, value)
        }
        fn delete(&self, account: &str) -> CoreResult<()> {
            self.inner.delete(account)
        }
    }

    fn fixture(path: &std::path::Path) -> (LocalStore, PeerIdentityVault, Arc<CountingSecrets>) {
        let store =
            LocalStore::open_encrypted(&path.join("devices.db"), &SecretBytes::new(vec![31; 32]))
                .unwrap();
        let secrets = Arc::new(CountingSecrets::default());
        (store, PeerIdentityVault::new(secrets.clone()), secrets)
    }
    fn input(name: &str) -> DeviceProfileInput {
        DeviceProfileInput {
            id: None,
            device_kind: DeviceKind::Iphone,
            name: name.into(),
            route: ShareRoute::Airdrop {
                recipient_hint: name.into(),
            },
            default_for_sharing: true,
        }
    }
    fn save(directory: &DeviceDirectory, device: DeviceProfileInput) -> Action {
        Action::SaveDevicePreference {
            expected_revision: directory.revision,
            expected_digest: directory.digest().unwrap(),
            device,
        }
    }
    fn forget(directory: &DeviceDirectory, id: Uuid) -> Action {
        Action::ForgetDevicePreference {
            id,
            expected_revision: directory.revision,
            expected_digest: directory.digest().unwrap(),
        }
    }
    async fn prepared(
        store: &LocalStore,
        peers: &PeerIdentityVault,
        action: Action,
    ) -> ActionProposal {
        let proposal = ActionProposal {
            id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            action,
            target_resource: "sage:devices".into(),
            expected_outcome: ExpectedOutcome::UserAnswered,
            provenance: Provenance::model(vec![]),
            metadata: Default::default(),
        };
        let mut proposal = prepare(store.clone(), peers.clone(), proposal)
            .await
            .unwrap();
        crate::verification::bind_required_outcome(&mut proposal).unwrap();
        proposal
    }
    async fn grant(proposal: &ActionProposal) -> CapabilityGrant {
        CapabilityBroker::default()
            .issue_unprepared_for_test(proposal, ExecutionDomain::Native)
            .await
            .unwrap()
    }
    async fn run(
        store: &LocalStore,
        peers: &PeerIdentityVault,
        proposal: &ActionProposal,
    ) -> (ExecutionReceipt, Observation) {
        let receipt = execute(
            store.clone(),
            Some(peers.clone()),
            proposal.clone(),
            grant(proposal).await,
        )
        .await
        .unwrap();
        let observer = DevicePreferencesObserver {
            store: store.clone(),
            inner: Arc::new(DeterministicObserver),
        };
        let observation = observer.observe(proposal, &receipt).await.unwrap();
        crate::verification::Verifier
            .verify(&proposal.expected_outcome, &observation)
            .unwrap();
        verify_output(proposal, &receipt, &observation).unwrap();
        (receipt, observation)
    }

    #[tokio::test]
    async fn reviewed_device_preferences_persist_without_contacts_keys_or_implicit_default_fallback()
     {
        let temp = tempfile::tempdir().unwrap();
        let (store, peers, secrets) = fixture(temp.path());
        let inspection = prepared(&store, &peers, Action::InspectDevicePreferences {}).await;
        let (receipt, _) = run(&store, &peers, &inspection).await;
        let empty: DeviceDirectory =
            serde_json::from_value(receipt.transient_data["directory"].clone()).unwrap();
        assert!(empty.devices.is_empty());
        let first = prepared(&store, &peers, save(&empty, input("Ana’s pocket phone"))).await;
        let expected_first = expected(&first).unwrap();
        assert_eq!(expected_first.devices[0].id, first.id);
        assert!(preview(&first).unwrap().contains("Ana’s pocket phone"));
        run(&store, &peers, &first).await;
        assert_eq!(store.device_directory().unwrap(), expected_first);
        let second = prepared(&store, &peers, save(&expected_first, input("Other phone"))).await;
        run(&store, &peers, &second).await;
        let directory = store.device_directory().unwrap();
        assert_eq!(directory.devices.len(), 2);
        assert_eq!(
            directory.default_for(DeviceKind::Iphone).unwrap().id,
            second.id
        );
        let mut edit = input("Renamed phone");
        edit.id = Some(second.id);
        let edited = prepared(&store, &peers, save(&directory, edit)).await;
        run(&store, &peers, &edited).await;
        let directory = store.device_directory().unwrap();
        assert_eq!(directory.devices.len(), 2);
        let removed = prepared(&store, &peers, forget(&directory, second.id)).await;
        run(&store, &peers, &removed).await;
        let directory = store.device_directory().unwrap();
        assert_eq!(directory.devices.len(), 1);
        assert!(
            directory.default_for(DeviceKind::Iphone).is_none(),
            "Forgetting a default must not silently select another recipient"
        );
        assert_eq!(
            secrets.gets.load(Ordering::SeqCst),
            0,
            "AirDrop preferences must not read pairing keys"
        );
        drop(store);
        let reopened = LocalStore::open_encrypted(
            &temp.path().join("devices.db"),
            &SecretBytes::new(vec![31; 32]),
        )
        .unwrap();
        assert_eq!(reopened.device_directory().unwrap(), directory);
        assert!(
            !std::fs::read(temp.path().join("devices.db"))
                .unwrap()
                .windows("Ana’s pocket phone".len())
                .any(|bytes| bytes == "Ana’s pocket phone".as_bytes())
        );
    }

    #[tokio::test]
    async fn fabricated_and_revoked_companion_routes_are_rejected_and_forgetting_keeps_pairing() {
        let temp = tempfile::tempdir().unwrap();
        let (store, peers, _) = fixture(temp.path());
        let identity = sage_peer::DeviceIdentity::from_seed([53; 32]).public_identity();
        let mut device = input("Paired phone");
        device.route = ShareRoute::Companion {
            peer_id: identity
                .peer_id()
                .as_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        };
        let action = save(&store.device_directory().unwrap(), device.clone());
        let raw = ActionProposal {
            id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            action,
            target_resource: "sage:devices".into(),
            expected_outcome: ExpectedOutcome::UserAnswered,
            provenance: Provenance::model(vec![]),
            metadata: Default::default(),
        };
        assert!(matches!(
            prepare(store.clone(), peers.clone(), raw).await,
            Err(CoreError::PermissionRequired(_))
        ));
        peers
            .store_peer_trust(identity, zeroize::Zeroizing::new([67; 32]))
            .unwrap();
        let proposal = prepared(
            &store,
            &peers,
            save(&store.device_directory().unwrap(), device.clone()),
        )
        .await;
        let approved = grant(&proposal).await;
        peers.delete_peer_trust(identity.peer_id()).unwrap();
        assert!(matches!(
            execute(store.clone(), Some(peers.clone()), proposal, approved).await,
            Err(CoreError::PermissionRequired(_))
        ));
        assert!(store.device_directory().unwrap().devices.is_empty());
        peers
            .store_peer_trust(identity, zeroize::Zeroizing::new([71; 32]))
            .unwrap();
        let saved = prepared(
            &store,
            &peers,
            save(&store.device_directory().unwrap(), device),
        )
        .await;
        run(&store, &peers, &saved).await;
        let remove = prepared(
            &store,
            &peers,
            forget(&store.device_directory().unwrap(), saved.id),
        )
        .await;
        run(&store, &peers, &remove).await;
        assert_eq!(
            peers.load_peer_identity(identity.peer_id()).unwrap(),
            Some(identity)
        );
    }

    #[tokio::test]
    async fn stale_reviews_substituted_grants_and_forged_results_cannot_update_preferences() {
        let temp = tempfile::tempdir().unwrap();
        let (store, peers, _) = fixture(temp.path());
        let before = store.device_directory().unwrap();
        let stale = prepared(&store, &peers, save(&before, input("Reviewed phone"))).await;
        let approved = grant(&stale).await;
        let newer = store.save_device_profile(0, input("Native edit")).unwrap();
        assert!(
            execute(store.clone(), Some(peers.clone()), stale, approved)
                .await
                .is_err()
        );
        assert_eq!(store.device_directory().unwrap(), newer);
        let fresh = prepared(&store, &peers, save(&newer, input("Reviewed phone"))).await;
        let approved = grant(&fresh).await;
        let mut wrong = approved.clone();
        wrong.resource = CapabilityResource::Setting {
            namespace: "sage".into(),
            key: "models".into(),
        };
        assert!(
            execute(store.clone(), Some(peers.clone()), fresh.clone(), wrong)
                .await
                .is_err()
        );
        let mut wrong = approved.clone();
        wrong.action_id = Uuid::new_v4();
        assert!(
            execute(store.clone(), Some(peers.clone()), fresh.clone(), wrong)
                .await
                .is_err()
        );
        let mut expired = approved.clone();
        expired.expires_at = Utc::now() - chrono::Duration::seconds(1);
        assert!(
            execute(store.clone(), Some(peers.clone()), fresh.clone(), expired)
                .await
                .is_err()
        );
        assert_eq!(store.device_directory().unwrap(), newer);
        // A same-revision data change must also reject the old review.
        let mut inconsistent = newer.clone();
        inconsistent.devices[0].name = "Changed without revision".into();
        store
            .with_connection(|db| {
                db.execute(
                    "UPDATE settings SET value_json=?1 WHERE key='companion_device_directory_v1'",
                    [serde_json::to_string(&inconsistent)?],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            execute(
                store.clone(),
                Some(peers.clone()),
                fresh.clone(),
                approved.clone()
            )
            .await
            .is_err()
        );
        assert_eq!(store.device_directory().unwrap(), inconsistent);
        store
            .with_connection(|db| {
                db.execute(
                    "UPDATE settings SET value_json=?1 WHERE key='companion_device_directory_v1'",
                    [serde_json::to_string(&newer)?],
                )?;
                Ok(())
            })
            .unwrap();
        let receipt = execute(store.clone(), Some(peers.clone()), fresh.clone(), approved)
            .await
            .unwrap();
        let observer = DevicePreferencesObserver {
            store: store.clone(),
            inner: Arc::new(DeterministicObserver),
        };
        let observation = observer.observe(&fresh, &receipt).await.unwrap();
        assert!(
            DeterministicObserver
                .observe(&fresh, &receipt)
                .await
                .is_err()
        );
        let mut forged = receipt.clone();
        forged.transient_data["directory"]["devices"][0]["name"] = json!("Substituted name");
        assert!(observer.observe(&fresh, &forged).await.is_err());
        assert!(verify_output(&fresh, &forged, &observation).is_err());
        let directory = store.device_directory().unwrap();
        assert!(
            store
                .change_device_directory(
                    directory.revision,
                    Some(&directory.digest().unwrap()),
                    DeviceChange::Forget { id: fresh.id },
                    || Err(CoreError::Cancelled)
                )
                .is_err()
        );
        assert_eq!(
            store.device_directory().unwrap(),
            directory,
            "Cancellation after acquiring storage must prevent the write"
        );
    }

    #[test]
    fn device_preference_tools_have_closed_planner_schemas_and_enforce_guide_mode() {
        let state = DeviceDirectory::default();
        for action in [
            Action::InspectDevicePreferences {},
            save(&state, input("User supplied phone")),
            forget(&state, Uuid::new_v4()),
        ] {
            crate::features::validate_enabled(&action).unwrap();
            assert_eq!(
                crate::interaction_mode::InteractionMode::Guide.permits_action(&action),
                is_read(&action)
            );
            assert_eq!(
                crate::interaction_mode::InteractionMode::Guide.permits_tool(action.kind()),
                is_read(&action)
            );
            let mut value = serde_json::to_value(&action).unwrap();
            value.as_object_mut().unwrap().remove("type");
            let turn = json!({"goal":"Manage the requested saved device preference","answer":"","actions":[{"kind":action.kind(),"payload":value,"depends_on":[]}]}).to_string();
            crate::model::validate_turn_json(&turn).unwrap();
            crate::model::parse_turn(&turn, Uuid::new_v4()).unwrap();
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
        }
    }
}
