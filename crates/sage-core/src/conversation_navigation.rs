//! Open an exact retained conversation in the authenticated native UI. History
//! travels only to that UI, never through a model result or proposal metadata.
use std::collections::BTreeSet;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::capability::{CapabilityGrant, CapabilityOperation, CapabilityResource};
use crate::conversation_control::ConversationState;
use crate::domain::{Action, ActionProposal, ExecutionDomain, Provenance, ProvenanceSource};
use crate::execution::ExecutionReceipt;
use crate::execution::bridge::AdapterBridge;
use crate::observation::{Evidence, Observation};
use crate::storage::LocalStore;
use crate::{CoreError, CoreResult};

pub const FEATURE: &str = "conversation_navigation_v1";
const ANCHOR: &str = "conversation_view_anchor";
const SESSION: &str = "conversation_view_session";
const STATE: &str = "conversation_view_metadata";
const EXECUTOR: &str = "sage-conversation-navigation";
const MAX_VIEW_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewAnchor {
    pub binding_id: Uuid,
    pub conversation_id: Uuid,
    pub metadata_digest: String,
    pub view_revision: Uuid,
    pub expires_at_unix_ms: i64,
}

impl ViewAnchor {
    pub fn validate(&self) -> CoreResult<()> {
        let now = Utc::now().timestamp_millis();
        if self.binding_id.is_nil()
            || self.conversation_id.is_nil()
            || self.view_revision.is_nil()
            || !crate::features::valid_lower_hex_digest(&self.metadata_digest)
            || self.expires_at_unix_ms <= now
            || self.expires_at_unix_ms > now + 60_000
        {
            return Err(changed());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewReadback {
    pub binding_id: Uuid,
    pub conversation_id: Uuid,
    pub metadata_digest: String,
    pub content_digest: String,
    pub view_revision: Uuid,
    pub rendered: bool,
    pub visible: bool,
}

impl ViewReadback {
    pub fn confirms(&self, anchor: &ViewAnchor) -> bool {
        self.binding_id == anchor.binding_id
            && self.conversation_id == anchor.conversation_id
            && self.metadata_digest == anchor.metadata_digest
            && !self.view_revision.is_nil()
            && self.view_revision != anchor.view_revision
            && crate::features::valid_lower_hex_digest(&self.content_digest)
            && self.rendered
            && self.visible
    }
}

#[derive(Debug, Serialize)]
struct ViewMessage {
    id: Uuid,
    conversation_id: Uuid,
    task_id: Option<Uuid>,
    role: String,
    content: String,
}

#[derive(Debug, Serialize)]
struct ViewData {
    conversation: ConversationState,
    messages: Vec<ViewMessage>,
}

fn changed() -> CoreError {
    CoreError::VerificationFailed(
        "Conversation, native view, or navigation binding changed; request a fresh opening".into(),
    )
}

pub(crate) fn validate(action: &Action) -> CoreResult<()> {
    match action {
        Action::OpenConversation {
            id,
            expected_digest,
        } if !id.is_nil() && crate::features::valid_lower_hex_digest(expected_digest) => Ok(()),
        _ => Err(CoreError::InvalidAction(
            "Conversation opening requires an exact ID and current metadata digest".into(),
        )),
    }
}

fn state(store: &LocalStore, action: &Action) -> CoreResult<ConversationState> {
    validate(action)?;
    let Action::OpenConversation {
        id,
        expected_digest,
    } = action
    else {
        unreachable!()
    };
    let state = store.conversation_state(*id)?;
    if state.digest()? != *expected_digest {
        return Err(changed());
    }
    Ok(state)
}

pub(crate) fn anchor(proposal: &ActionProposal) -> CoreResult<ViewAnchor> {
    validate(&proposal.action)?;
    let anchor: ViewAnchor =
        serde_json::from_str(proposal.metadata.get(ANCHOR).ok_or_else(changed)?)?;
    anchor.validate()?;
    let Action::OpenConversation {
        id,
        expected_digest,
    } = &proposal.action
    else {
        unreachable!()
    };
    if anchor.conversation_id != *id || anchor.metadata_digest != *expected_digest {
        return Err(changed());
    }
    Ok(anchor)
}

fn session(proposal: &ActionProposal) -> CoreResult<&str> {
    proposal
        .metadata
        .get(SESSION)
        .map(String::as_str)
        .filter(|id| Uuid::parse_str(id).is_ok_and(|id| !id.is_nil()))
        .ok_or_else(changed)
}

pub(crate) async fn prepare(
    store: &LocalStore,
    bridge: &AdapterBridge,
    proposal: &mut ActionProposal,
) -> CoreResult<()> {
    let state = state(store, &proposal.action)?;
    if !bridge.supports_feature("native", FEATURE).await {
        return Err(CoreError::ExecutorUnavailable(
            "The native Sage client has not negotiated conversation navigation".into(),
        ));
    }
    let session = bridge.session_id("native").await.ok_or_else(changed)?;
    let response = bridge
        .request_in_session(
            "native",
            &session,
            "prepare_conversation_view",
            json!({"conversation_id":state.id,"metadata_digest":state.digest()?}),
        )
        .await?;
    let anchor: ViewAnchor = serde_json::from_value(response)?;
    anchor.validate()?;
    if anchor.conversation_id != state.id || anchor.metadata_digest != state.digest()? {
        return Err(changed());
    }
    proposal
        .metadata
        .insert(ANCHOR.into(), serde_json::to_string(&anchor)?);
    proposal.metadata.insert(SESSION.into(), session);
    proposal
        .metadata
        .insert(STATE.into(), serde_json::to_string(&state)?);
    Ok(())
}

pub(crate) async fn refresh(
    store: &LocalStore,
    bridge: &AdapterBridge,
    proposal: &ActionProposal,
) -> CoreResult<()> {
    state(store, &proposal.action)?;
    let anchor = anchor(proposal)?;
    let response = bridge
        .request_in_session(
            "native",
            session(proposal)?,
            "check_conversation_view",
            json!({"anchor":anchor}),
        )
        .await?;
    if serde_json::from_value::<ViewAnchor>(response)? != anchor {
        return Err(changed());
    }
    Ok(())
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    let anchor = anchor(proposal)?;
    let state: ConversationState =
        serde_json::from_str(proposal.metadata.get(STATE).ok_or_else(changed)?)?;
    if state.id != anchor.conversation_id || state.digest()? != anchor.metadata_digest {
        return Err(changed());
    }
    Ok(format!(
        "Open conversation {:?}\n{}\nDisplays retained history in Sage without adding it to this task's model context.",
        state.title, state.id
    ))
}

// One storage snapshot, including archived/taskless chats outside the sidebar.
// The whole native view is bounded; no message is silently truncated.
fn view_json(store: &LocalStore, anchor: &ViewAnchor) -> CoreResult<String> {
    store.with_connection(|db| Ok((|| -> CoreResult<String> {
        let tx = db.transaction()?;
        let conversation = crate::conversation_control::read_state(&tx, anchor.conversation_id)?;
        if conversation.digest()? != anchor.metadata_digest { return Err(changed()); }
        let mut statement = tx.prepare("SELECT id,conversation_id,task_id,role,content FROM messages WHERE conversation_id=?1 ORDER BY created_at DESC,rowid DESC LIMIT 100")?;
        let rows = statement.query_map([anchor.conversation_id.to_string()], |row| Ok((
            row.get::<_,String>(0)?, row.get::<_,String>(1)?, row.get::<_,Option<String>>(2)?,
            row.get::<_,String>(3)?, row.get::<_,String>(4)?)))?;
        let mut messages = Vec::new();
        for row in rows {
            let (id,conversation_id,task_id,role,content) = row?;
            messages.push(ViewMessage {id:id.parse().map_err(|_| changed())?,conversation_id:conversation_id.parse().map_err(|_| changed())?,
                task_id:task_id.map(|id| id.parse().map_err(|_| changed())).transpose()?,role,content});
        }
        messages.reverse();
        let json = serde_json::to_string(&ViewData {conversation,messages})?;
        if json.len() > MAX_VIEW_BYTES { return Err(CoreError::InvalidAction("Conversation view exceeds its bounded native transfer size".into())); }
        Ok(json)
    })()))?
}

fn content_digest(json: &str) -> String {
    format!("{:x}", Sha256::digest(json.as_bytes()))
}

pub(crate) async fn execute(
    store: &LocalStore,
    bridge: &AdapterBridge,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    let anchor = anchor(proposal)?;
    let session = session(proposal)?;
    if grant.resource
        != (CapabilityResource::ConversationView {
            id: anchor.conversation_id,
        })
        || grant.operations
            != BTreeSet::from([CapabilityOperation::Observe, CapabilityOperation::Control])
        || grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.domain != ExecutionDomain::Native
        || grant.worker_session.as_deref() != Some(session)
        || grant.remaining_uses != 0
        || grant.revoked
        || grant.expires_at <= Utc::now()
    {
        return Err(CoreError::CapabilityRejected(
            "Navigation grant does not match the exact conversation and native session".into(),
        ));
    }
    let view = view_json(store, &anchor)?;
    let expected_content = content_digest(&view);
    let data = bridge
        .request_in_session(
            "native",
            session,
            "execute",
            json!({
                "action":proposal.action,"capability":grant,"anchor":anchor,"view_json":view,
            }),
        )
        .await?;
    let readback: ViewReadback = serde_json::from_value(data.clone())?;
    if !readback.confirms(&anchor) || readback.content_digest != expected_content {
        return Err(changed());
    }
    Ok(ExecutionReceipt {
        executor: EXECUTOR.into(),
        summary: "Opened the requested conversation view".into(),
        rollback: None,
        transient_data: data,
    })
}

pub(crate) async fn observe(
    store: &LocalStore,
    bridge: &AdapterBridge,
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let anchor = anchor(proposal)?;
    let sent: ViewReadback = serde_json::from_value(receipt.transient_data.clone())?;
    let observed: ViewReadback = serde_json::from_value(
        bridge
            .request_in_session(
                "native",
                session(proposal)?,
                "observe_conversation_view",
                json!({"anchor":anchor}),
            )
            .await?,
    )?;
    if receipt.executor != EXECUTOR
        || observed != sent
        || !observed.confirms(&anchor)
        || observed.content_digest != content_digest(&view_json(store, &anchor)?)
    {
        return Err(changed());
    }
    Ok(Observation {
        observed_at: Utc::now(),
        provenance: Provenance::external(
            ProvenanceSource::OperatingSystem,
            proposal.id.to_string(),
        ),
        summary: "Verified the requested conversation is loaded and visible in Sage".into(),
        evidence: vec![Evidence::ConversationView { readback: observed }],
    })
}

pub(crate) fn verify_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
) -> CoreResult<()> {
    if !matches!(proposal.action, Action::OpenConversation { .. }) {
        return Ok(());
    }
    let anchor = anchor(proposal)?;
    let readback: ViewReadback = serde_json::from_value(receipt.transient_data.clone())?;
    if receipt.executor != EXECUTOR
        || !readback.confirms(&anchor)
        || !observation.evidence.iter().any(
            |e| matches!(e,Evidence::ConversationView {readback:observed} if observed==&readback),
        )
    {
        return Err(changed());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ExpectedOutcome;
    use crate::execution::bridge::AdapterEndpoint;
    use sage_protocol::sage::ipc::v2 as wire;
    use std::sync::Arc;

    struct Fixture {
        _directory: tempfile::TempDir,
        store: LocalStore,
        bridge: Arc<AdapterBridge>,
        proposal: ActionProposal,
        anchor: ViewAnchor,
        session: String,
        grant: CapabilityGrant,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let store = LocalStore::open_encrypted(
                &directory.path().join("state.db"),
                &crate::secrets::SecretBytes::new(vec![37; 32]),
            )
            .unwrap();
            store.migrate_knowledge().unwrap();
            let conversation = store
                .ensure_conversation(None, "Retained discussion")
                .unwrap();
            store
                .update_conversation(conversation.id, &conversation.title, false, true)
                .unwrap();
            let metadata = store.conversation_state(conversation.id).unwrap();
            let anchor = ViewAnchor {
                binding_id: Uuid::new_v4(),
                conversation_id: conversation.id,
                metadata_digest: metadata.digest().unwrap(),
                view_revision: Uuid::new_v4(),
                expires_at_unix_ms: Utc::now().timestamp_millis() + 30_000,
            };
            let session = Uuid::new_v4().to_string();
            let action = Action::OpenConversation {
                id: conversation.id,
                expected_digest: anchor.metadata_digest.clone(),
            };
            let proposal = ActionProposal {
                id: Uuid::new_v4(),
                task_id: Uuid::new_v4(),
                target_resource: crate::resources::target_resource(&action),
                action,
                expected_outcome: ExpectedOutcome::ConversationOpened {
                    anchor: anchor.clone(),
                },
                provenance: Provenance::model(vec![]),
                metadata: [
                    (ANCHOR.into(), serde_json::to_string(&anchor).unwrap()),
                    (SESSION.into(), session.clone()),
                    (STATE.into(), serde_json::to_string(&metadata).unwrap()),
                ]
                .into(),
            };
            let grant = CapabilityGrant {
                id: Uuid::new_v4(),
                task_id: proposal.task_id,
                action_id: proposal.id,
                action_digest: crate::policy::approval_digest(&proposal).unwrap(),
                policy_version: crate::contracts::POLICY_VERSION,
                worker_session: Some(session.clone()),
                domain: ExecutionDomain::Native,
                resource: CapabilityResource::ConversationView {
                    id: conversation.id,
                },
                operations: BTreeSet::from([
                    CapabilityOperation::Observe,
                    CapabilityOperation::Control,
                ]),
                issued_at: Utc::now(),
                expires_at: Utc::now() + chrono::Duration::minutes(1),
                remaining_uses: 0,
                revoked: false,
            };
            let prepared =
                crate::contracts::PreparedAction::new(&proposal, Default::default()).unwrap();
            store.journal_prepared(&prepared).unwrap();
            store.journal_dispatch(&prepared, Some(&grant)).unwrap();
            Self {
                _directory: directory,
                bridge: Arc::new(AdapterBridge::new(store.clone())),
                store,
                proposal,
                anchor,
                session,
                grant,
            }
        }

        fn append(&self, content: &str) {
            self.store
                .append_message(&crate::knowledge::Message {
                    id: Uuid::new_v4(),
                    conversation_id: self.anchor.conversation_id,
                    task_id: None,
                    role: "user".into(),
                    content: content.into(),
                    provenance: Provenance::user(),
                    created_at: Utc::now(),
                })
                .unwrap();
        }

        async fn register(
            &self,
            feature: bool,
            session: &str,
        ) -> tokio::sync::mpsc::Receiver<wire::AdapterRequest> {
            let (requests, rx) = tokio::sync::mpsc::channel(8);
            self.bridge
                .register(
                    "native",
                    session,
                    wire::ClientKind::Macos as i32,
                    AdapterEndpoint {
                        requests,
                        cancellations: None,
                        terminate: tokio::sync::watch::channel(false).0,
                    },
                    &if feature {
                        vec![FEATURE.into()]
                    } else {
                        vec![]
                    },
                )
                .await
                .unwrap();
            rx
        }

        fn readback(&self) -> ViewReadback {
            ViewReadback {
                binding_id: self.anchor.binding_id,
                conversation_id: self.anchor.conversation_id,
                metadata_digest: self.anchor.metadata_digest.clone(),
                content_digest: content_digest(&view_json(&self.store, &self.anchor).unwrap()),
                view_revision: Uuid::new_v4(),
                rendered: true,
                visible: true,
            }
        }
    }

    #[test]
    fn view_snapshot_opens_archived_taskless_history_outside_sidebar_without_truncating_messages() {
        let f = Fixture::new();
        for index in 0..205 {
            f.store
                .ensure_conversation(None, &format!("Newer {index}"))
                .unwrap();
        }
        let empty: serde_json::Value =
            serde_json::from_str(&view_json(&f.store, &f.anchor).unwrap()).unwrap();
        assert_eq!(empty["conversation"]["archived"], true);
        assert_eq!(empty["messages"], json!([]));
        for index in 0..103 {
            f.append(&format!("Message {index}: complete α/🧪"));
        }
        let view: serde_json::Value =
            serde_json::from_str(&view_json(&f.store, &f.anchor).unwrap()).unwrap();
        assert_eq!(view["messages"].as_array().unwrap().len(), 100);
        assert_eq!(view["messages"][0]["content"], "Message 3: complete α/🧪");
        assert_eq!(
            view["messages"][99]["content"],
            "Message 102: complete α/🧪"
        );
        assert!(
            view["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["task_id"].is_null())
        );
        assert!(
            !serde_json::to_string(&f.proposal)
                .unwrap()
                .contains("Message 102")
        );
        f.append(&"x".repeat(MAX_VIEW_BYTES));
        assert!(matches!(
            view_json(&f.store, &f.anchor),
            Err(CoreError::InvalidAction(_))
        ));
    }

    #[test]
    fn metadata_changes_and_invalid_receipts_cannot_confirm_a_view() {
        let f = Fixture::new();
        let good = f.readback();
        assert!(good.confirms(&f.anchor));
        for case in 0..7 {
            let mut bad = good.clone();
            match case {
                0 => bad.binding_id = Uuid::new_v4(),
                1 => bad.conversation_id = Uuid::new_v4(),
                2 => bad.metadata_digest = "b".repeat(64),
                3 => bad.content_digest = "untrusted".into(),
                4 => bad.view_revision = f.anchor.view_revision,
                5 => bad.rendered = false,
                _ => bad.visible = false,
            }
            assert!(!bad.confirms(&f.anchor));
        }
        let mut extra = serde_json::to_value(&good).unwrap();
        extra["messages"] = json!(["hidden body"]);
        assert!(serde_json::from_value::<ViewReadback>(extra).is_err());
        f.store
            .update_conversation(f.anchor.conversation_id, "Changed title", false, true)
            .unwrap();
        assert!(state(&f.store, &f.proposal.action).is_err());
        assert!(view_json(&f.store, &f.anchor).is_err());
    }

    #[tokio::test]
    async fn navigation_requires_negotiation_current_session_and_exact_consumed_grant() {
        let mut f = Fixture::new();
        let mut rx = f.register(false, &f.session).await;
        assert!(prepare(&f.store, &f.bridge, &mut f.proposal).await.is_err());
        assert!(
            execute(&f.store, &f.bridge, &f.proposal, &f.grant)
                .await
                .is_err()
        );
        assert!(rx.try_recv().is_err());
        f.bridge.disconnect(&f.session).await;
        let mut rx = f.register(true, &f.session).await;
        for case in 0..10 {
            let mut bad = f.grant.clone();
            match case {
                0 => bad.resource = CapabilityResource::ConversationView { id: Uuid::new_v4() },
                1 => bad.worker_session = Some(Uuid::new_v4().to_string()),
                2 => bad.action_digest = "b".repeat(64),
                3 => bad.remaining_uses = 1,
                4 => bad.revoked = true,
                5 => bad.expires_at = Utc::now(),
                6 => {
                    bad.operations.remove(&CapabilityOperation::Control);
                }
                7 => bad.task_id = Uuid::new_v4(),
                8 => bad.domain = ExecutionDomain::Browser,
                _ => bad.policy_version += 1,
            }
            assert!(
                execute(&f.store, &f.bridge, &f.proposal, &bad)
                    .await
                    .is_err()
            );
            assert!(rx.try_recv().is_err());
        }
        f.bridge.disconnect(&f.session).await;
        let mut other = f.register(true, &Uuid::new_v4().to_string()).await;
        assert!(refresh(&f.store, &f.bridge, &f.proposal).await.is_err());
        assert!(
            execute(&f.store, &f.bridge, &f.proposal, &f.grant)
                .await
                .is_err()
        );
        assert!(other.try_recv().is_err());
    }

    #[tokio::test]
    async fn execution_and_independent_observation_require_exact_rendered_content() {
        // Valid readback, false rendering, wrong content hash, changed view on
        // observation, and storage changes after dispatch are distinct cases.
        for case in 0..5 {
            let f = Fixture::new();
            f.append("PRIVATE_BODY_NATIVE_ONLY");
            let mut rx = f.register(true, &f.session).await;
            let bridge = Arc::clone(&f.bridge);
            let session = f.session.clone();
            let mut reply = f.readback();
            if case == 1 {
                reply.rendered = false;
            }
            if case == 2 {
                reply.content_digest = "b".repeat(64);
            }
            let worker = tokio::spawn(async move {
                while let Some(request) = rx.recv().await {
                    let payload: serde_json::Value = serde_json::from_str(&request.json).unwrap();
                    match request.operation.as_str() {
                        "execute" => {
                            assert!(
                                payload["view_json"]
                                    .as_str()
                                    .unwrap()
                                    .contains("PRIVATE_BODY_NATIVE_ONLY")
                            );
                            assert!(request.grant.is_some());
                            assert!(request.application_target.is_none());
                        }
                        "observe_conversation_view" => {
                            assert!(payload.get("view_json").is_none());
                            if case == 3 {
                                reply.view_revision = Uuid::new_v4();
                            }
                        }
                        unexpected => panic!("unexpected operation: {unexpected}"),
                    }
                    bridge
                        .complete(
                            &session,
                            wire::AdapterResult {
                                request_id: request.request_id,
                                success: true,
                                json: serde_json::to_string(&reply).unwrap(),
                                ..Default::default()
                            },
                        )
                        .await
                        .unwrap();
                }
            });
            let receipt = execute(&f.store, &f.bridge, &f.proposal, &f.grant).await;
            if case == 1 || case == 2 {
                assert!(receipt.is_err());
            } else {
                let receipt = receipt.unwrap();
                assert!(
                    !receipt
                        .transient_data
                        .to_string()
                        .contains("PRIVATE_BODY_NATIVE_ONLY")
                );
                if case == 4 {
                    f.append("Later content changed the native view");
                }
                let observed = observe(&f.store, &f.bridge, &f.proposal, &receipt).await;
                if case == 0 {
                    let observed = observed.unwrap();
                    verify_output(&f.proposal, &receipt, &observed).unwrap();
                    let mut missing = observed.clone();
                    missing.evidence.clear();
                    assert!(verify_output(&f.proposal, &receipt, &missing).is_err());
                } else {
                    assert!(observed.is_err());
                }
            }
            worker.abort();
        }
    }
}
