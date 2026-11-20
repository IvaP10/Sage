use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use sage_protocol::sage::ipc::v2 as wire;
use tokio::sync::mpsc;

use crate::{
    SageCore,
    companion_devices::{
        CompanionContent, CompanionRecipient, DeviceDirectory, DeviceKind, DeviceProfile,
        DeviceProfileInput, ShareReferenceKind,
    },
    companion_share::RequestedRecipient,
    config::CoreConfig,
    contracts::{Effect, ResourceScope, Verdict},
    domain::{ActionGraph, ActionNode, ExpectedOutcome, Task, TaskStatus},
    engine::ApprovalResolution,
    events::CoreEventKind,
    execution::bridge::AdapterEndpoint,
    model::{
        ModelProvider, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext,
        UnconfiguredModelProvider,
    },
};

use super::*;

const LINK: &str = "https://example.com/sage-reviewed-airdrop";
const FILE: &[u8] = b"Harmless AirDrop staging and approval fixture.\n";
const DISPLAY: &str = "Pocket device fixture";
const PICKER_HINT: &str = "Pocket fixture in AirDrop";

struct SharePlan {
    action: Action,
    case: Case,
}

#[async_trait]
impl ModelProvider for SharePlan {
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
        let correction = context
            .planning
            .untrusted_context
            .iter()
            .any(|item| item.source == "planner_argument_feedback");
        if !context.results.is_empty() && (self.case != Case::RepeatedShare || correction) {
            // The broker cannot turn an unchecked model delivery claim into a
            // verified receipt from a named device.
            return Ok(ModelTurn::Answer(
                "The named phone received the item.".into(),
            ));
        }
        let mut action = self.action.clone();
        if !correction {
            match self.case {
                Case::SubstitutedCurrentLink => {
                    *action.sharing_content_mut().unwrap() = CompanionContent::HttpsLink {
                        url: "https://example.com/guessed".into(),
                    };
                }
                Case::SubstitutedPicker => {
                    let Action::ShareWithDevice {
                        method, recipient, ..
                    } = &mut action
                    else {
                        unreachable!()
                    };
                    *method = ShareMethod::Airdrop;
                    *recipient = None;
                }
                _ => {}
            }
        }
        let mut graph = ActionGraph {
            goal: "Share one item using the system picker".into(),
            nodes: vec![ActionNode {
                proposal: ActionProposal {
                    id: Uuid::new_v4(),
                    task_id: context.planning.task_id,
                    action,
                    expected_outcome: ExpectedOutcome::UserAnswered,
                    target_resource: "model hint".into(),
                    provenance: Provenance::model(vec![]),
                    metadata: Default::default(),
                },
                depends_on: Default::default(),
            }],
        };
        if self.case == Case::DuplicateShare && !correction {
            let mut duplicate = graph.nodes[0].clone();
            duplicate.depends_on.insert(duplicate.proposal.id);
            duplicate.proposal.id = Uuid::new_v4();
            graph.nodes.push(duplicate);
        }
        Ok(ModelTurn::Actions(graph))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    SavedLink,
    ExplicitPicker,
    CurrentLink,
    SubstitutedCurrentLink,
    SubstitutedPicker,
    DuplicateShare,
    RepeatedShare,
    File,
    ChangedFile,
    ChangedDefault,
    Denied,
    MismatchedReport,
    Stopped,
}

#[tokio::test]
async fn airdrop_saved_route_completes_a_reviewed_system_handoff() {
    for case in [
        Case::SavedLink,
        Case::ExplicitPicker,
        Case::CurrentLink,
        Case::SubstitutedCurrentLink,
        Case::SubstitutedPicker,
        Case::DuplicateShare,
        Case::RepeatedShare,
        Case::File,
    ] {
        exercise(case, None).await;
    }
}

#[tokio::test]
async fn airdrop_rejects_stale_reviews_and_requires_exact_report_readback() {
    for case in [
        Case::ChangedFile,
        Case::ChangedDefault,
        Case::Denied,
        Case::MismatchedReport,
        Case::Stopped,
    ] {
        exercise(case, None).await;
    }
}

#[test]
fn an_explicit_transport_is_not_substituted() {
    assert!(
        check_requested_method("AirDrop this file to my iPhone", ShareMethod::Companion).is_err()
    );
    assert!(
        check_requested_method("Send this file via Sage Companion", ShareMethod::Airdrop).is_err()
    );
    assert!(check_requested_method("Send this file to my iPhone", ShareMethod::Airdrop).is_ok());
    assert!(
        check_requested_method(
            "Send the file named \"AirDrop\" via Sage Companion",
            ShareMethod::Companion
        )
        .is_ok()
    );
    assert!(
        check_requested_method("Share https://example.com/airdrop", ShareMethod::Companion).is_ok()
    );
    assert!(
        check_requested_method(
            "Share /Users/Shared/airdrop/file.txt",
            ShareMethod::Companion
        )
        .is_ok()
    );
}

#[test]
fn the_picker_recipient_is_only_valid_in_the_airdrop_schema_branch() {
    for current_item_first in [false, true] {
        let schema = crate::companion_share::device_input_schema(current_item_first, None);
        let mut args = json!({"method":"airdrop","recipient":null,
            "content":{"kind":"https_link","url":LINK}});
        let check =
            |args: &Value| crate::model_arguments::check("share_with_device", args, &schema);
        check(&args).unwrap();
        for method in ["saved_route", "companion"] {
            args["method"] = json!(method);
            let Err(CoreError::ModelArguments(feedback)) = check(&args) else {
                panic!("{method} accepted a null recipient")
            };
            assert_eq!(feedback.issues[0].path, "/recipient");
        }
        args["recipient"] = json!({"kind":"default","device_kind":"iphone"});
        for method in ["saved_route", "companion", "airdrop"] {
            args["method"] = json!(method);
            check(&args).unwrap();
        }
    }
}

#[test]
fn the_explicit_device_alias_binds_only_to_an_opted_in_matching_route() {
    let mut directory = DeviceDirectory {
        revision: 1,
        devices: vec![DeviceProfile {
            id: Uuid::new_v4(),
            device_kind: DeviceKind::Ipad,
            name: "Test tablet".into(),
            route: ShareRoute::Airdrop {
                recipient_hint: "Tablet fixture".into(),
            },
            default_for_sharing: true,
        }],
    };
    let request = "AirDrop the selected file to my iPad.";
    let requested = RequestedRecipient::from_request(request, &directory).unwrap();
    assert_eq!(
        requested.selector(),
        CompanionRecipient::Default {
            device_kind: DeviceKind::Ipad
        }
    );
    let schema = crate::companion_share::device_input_schema(true, Some(&requested));
    assert_eq!(schema["properties"]["method"]["const"], "airdrop");
    assert_eq!(
        schema["properties"]["recipient"]["const"],
        json!({"kind":"default","device_kind":"ipad"})
    );
    for request in [
        "Share the report to my iPhone.",
        "Share the report to my iPhone and the guide to my iPad.",
        "Share the report to my iPad called Example.",
        "Send the report via Sage Companion to my iPad.",
        "Explain \"share the report to my iPad.\"",
    ] {
        assert!(
            RequestedRecipient::from_request(request, &directory).is_none(),
            "{request}"
        );
    }
    directory.devices[0].default_for_sharing = false;
    assert!(RequestedRecipient::from_request(request, &directory).is_none());
}

#[tokio::test]
#[ignore = "requires the selected local 2B model running on Ollama"]
async fn local_2b_can_request_the_native_airdrop_picker() {
    exercise(Case::SavedLink, Some(local_provider())).await;
}

#[tokio::test]
#[ignore = "requires the selected local 2B model running on Ollama"]
async fn local_2b_can_request_airdrop_for_a_saved_current_item() {
    exercise(Case::CurrentLink, Some(local_provider())).await;
}

fn local_provider() -> Arc<dyn ModelProvider> {
    let model = std::env::var("SAGE_COMPANION_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    Arc::new(
        crate::openai_provider::OpenAIResponsesProvider::configured(
            crate::secrets::SecretBytes::new(Vec::new()),
            model,
            "http://127.0.0.1:11434/api/chat",
        )
        .unwrap(),
    )
}

fn save(revision: u64, profile: DeviceProfileInput) -> wire::DeviceDirectoryCommand {
    wire::DeviceDirectoryCommand {
        operation: Some(wire::device_directory_command::Operation::Save(
            wire::SaveDeviceProfile {
                expected_revision: revision,
                profile_json: serde_json::to_vec(&profile).unwrap(),
            },
        )),
    }
}

async fn settle(core: &Arc<SageCore>, id: Uuid) -> Task {
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let task = core.get_task(id).await.unwrap();
            if !task.status.is_active() {
                return task;
            }
            assert!(
                task.completed_count() == 0
                    || !matches!(
                        task.status,
                        TaskStatus::WaitingForApproval | TaskStatus::WaitingForUser
                    ),
                "Additional review after the system report: {:?}",
                task.actions
                    .values()
                    .map(|action| &action.proposal.action)
                    .collect::<Vec<_>>()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

async fn exercise(case: Case, provider: Option<Arc<dyn ModelProvider>>) {
    let data = tempfile::tempdir().unwrap();
    let selected = tempfile::tempdir().unwrap();
    let fixture = selected.path().join("AirDrop check.txt");
    std::fs::write(&fixture, FILE).unwrap();
    let file = matches!(case, Case::File | Case::ChangedFile);
    let current = matches!(
        case,
        Case::CurrentLink
            | Case::SubstitutedCurrentLink
            | Case::SubstitutedPicker
            | Case::DuplicateShare
            | Case::RepeatedShare
    );
    let scope = ResourceScope {
        root: selected.path().canonicalize().unwrap(),
        effects: [Effect::Read].into(),
    };
    let requested_content = if file {
        CompanionContent::File {
            path: fixture.clone(),
        }
    } else if current {
        CompanionContent::CurrentItem {
            source: ShareReferenceKind::Foreground,
        }
    } else {
        CompanionContent::HttpsLink { url: LINK.into() }
    };
    let picker = case == Case::ExplicitPicker;
    let action = Action::ShareWithDevice {
        method: if picker {
            ShareMethod::Airdrop
        } else {
            ShareMethod::SavedRoute
        },
        recipient: (!picker).then_some(CompanionRecipient::Default {
            device_kind: DeviceKind::Iphone,
        }),
        content: requested_content,
    };
    let real = provider.is_some();
    let core = SageCore::new(
        CoreConfig::for_test(data.path()),
        provider.unwrap_or_else(|| Arc::new(SharePlan { action, case })),
    )
    .unwrap();
    let mut profile = DeviceProfileInput {
        id: None,
        device_kind: DeviceKind::Iphone,
        name: DISPLAY.into(),
        route: ShareRoute::Airdrop {
            recipient_hint: PICKER_HINT.into(),
        },
        default_for_sharing: true,
    };
    let directory = core
        .device_directory_command(save(0, profile.clone()))
        .await
        .unwrap();
    profile.id = Some(directory.devices[0].id);

    let session = Uuid::new_v4().to_string();
    let expected_session = session.clone();
    let (requests, mut reqs) = mpsc::channel(8);
    let (cancellations, mut cancels) = mpsc::channel(4);
    core.adapters
        .register(
            "native",
            &session,
            wire::ClientKind::Macos as i32,
            AdapterEndpoint {
                requests,
                cancellations: Some(cancellations),
                terminate: tokio::sync::watch::channel(false).0,
            },
            &[FEATURE.into(), crate::share_reference::FEATURE.into()],
        )
        .await
        .unwrap();
    let effects = Arc::new(AtomicUsize::new(0));
    let observations = Arc::new(AtomicUsize::new(0));
    let captured_stage = Arc::new(Mutex::new(None));
    let (started, mut start) = mpsc::channel(1);
    let stage_root = data.path().canonicalize().unwrap();
    let task_bytes = if file { FILE } else { LINK.as_bytes() };
    let worker = {
        let (adapter, effects, observations, captured_stage) = (
            core.adapters.clone(),
            effects.clone(),
            observations.clone(),
            captured_stage.clone(),
        );
        tokio::spawn(async move {
            let mut report = None;
            while let Some(request) = reqs.recv().await {
                let id = request.request_id.clone();
                let input: Value = serde_json::from_str(&request.json).unwrap();
                let mut response = wire::AdapterResult {
                    request_id: id.clone(),
                    success: true,
                    ..Default::default()
                };
                let value = match request.operation.as_str() {
                    crate::share_reference::OPERATION => {
                        assert!(current && request.grant.is_none());
                        json!({"application_id":"com.example.current-airdrop", "process_id":12345,
                               "content":{"kind":"https_link","url":LINK}})
                    }
                    "execute" => {
                        assert_eq!(effects.fetch_add(1, Ordering::SeqCst), 0);
                        let grant = request.grant.as_ref().unwrap();
                        assert_eq!(grant.worker_session, expected_session);
                        assert_eq!(grant.operations, ["read", "network"]);
                        assert!(
                            request.application_target.is_none()
                                && request.browser_target.is_none()
                        );
                        let review_json = input["review_json"].as_str().unwrap();
                        let digest = format!("{:x}", Sha256::digest(review_json.as_bytes()));
                        assert_eq!(
                            grant.resource,
                            Some(wire::execution_grant::Resource::AirDropReviewDigest(
                                digest.clone()
                            ))
                        );
                        let review: Review = serde_json::from_str(review_json).unwrap();
                        assert_eq!(review.bytes as usize, task_bytes.len());
                        assert_eq!(review.sha256, format!("{:x}", Sha256::digest(task_bytes)));
                        if picker {
                            assert!(review.recipient.saved.is_none());
                        } else {
                            assert_eq!(review.recipient.saved.unwrap().hint, PICKER_HINT);
                        }
                        if file {
                            use std::os::unix::fs::PermissionsExt;
                            let path =
                                std::path::PathBuf::from(input["source"]["path"].as_str().unwrap());
                            assert!(path.canonicalize().unwrap().starts_with(&stage_root));
                            assert_eq!(std::fs::read(&path).unwrap(), task_bytes);
                            assert_eq!(
                                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                                0o600
                            );
                            *captured_stage.lock().unwrap() = Some(path);
                        } else {
                            assert_eq!(input["source"]["url"], LINK);
                        }
                        response.effect_state = wire::AdapterEffectState::Dispatched as i32;
                        let value = json!({"action_id":grant.action_id,"review_digest":digest,"bytes":review.bytes,
                                           "sha256":review.sha256,"reported_at_unix_ms":Utc::now().timestamp_millis()});
                        report = Some(value.clone());
                        if case == Case::Stopped {
                            started.send(()).await.unwrap();
                            let cancel = cancels.recv().await.unwrap();
                            assert_eq!(cancel.request_id, id);
                            adapter.acknowledge_cancel(&session, &id).unwrap();
                            response.json = value.to_string();
                            assert!(
                                adapter
                                    .complete(&session, response)
                                    .await
                                    .unwrap()
                                    .is_some()
                            );
                            break;
                        }
                        value
                    }
                    OBSERVE => {
                        assert!(request.grant.is_none());
                        assert_eq!(observations.fetch_add(1, Ordering::SeqCst), 0);
                        let mut value = report.take().unwrap();
                        assert_eq!(input["action_id"], value["action_id"]);
                        assert_eq!(input["review_digest"], value["review_digest"]);
                        if case == Case::MismatchedReport {
                            value["sha256"] = json!("00".repeat(32));
                        }
                        value
                    }
                    other => panic!("Unexpected native operation {other}"),
                };
                response.json = value.to_string();
                assert!(
                    adapter
                        .complete(&session, response)
                        .await
                        .unwrap()
                        .is_none()
                );
            }
        })
    };

    let mut events = core.events().subscribe();
    let request = if current {
        "Share this to my iPhone.".into()
    } else if picker {
        format!("AirDrop {LINK} and let me choose the recipient in the picker.")
    } else if file {
        format!("AirDrop the file {} to my iPhone.", fixture.display())
    } else {
        format!("AirDrop {LINK} to my iPhone.")
    };
    let task = core
        .submit_scoped(request, None, false, None, vec![scope])
        .await
        .unwrap();
    let (id, action_id, digest, explanation) =
        tokio::time::timeout(Duration::from_secs(if real { 120 } else { 5 }), async {
            loop {
                let event = events.recv().await.unwrap();
                if let CoreEventKind::ApprovalRequested {
                    approval_id,
                    action_id,
                    digest,
                    explanation,
                    ..
                } = event.kind
                {
                    break (approval_id, action_id, digest, explanation);
                }
                let current = core.get_task(task).await.unwrap();
                assert!(
                    current.status.is_active() && current.status != TaskStatus::WaitingForUser,
                    "Expected AirDrop review. {:?} {:?} {:?}",
                    current.status,
                    current.final_outcome,
                    current
                        .actions
                        .values()
                        .map(|action| &action.proposal.action)
                        .collect::<Vec<_>>()
                );
            }
        })
        .await
        .unwrap();
    if !explanation.contains("system picker")
        || !explanation.contains(&format!("{:x}", Sha256::digest(task_bytes)))
    {
        let task = core.get_task(task).await.unwrap();
        let approved = &task.actions[&action_id].proposal.action;
        panic!("Unexpected approval in synthetic trial for {approved:?}: {explanation}");
    }
    assert_eq!(explanation.contains(PICKER_HINT), !picker, "{explanation}");
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    if case == Case::ChangedDefault {
        profile.route = ShareRoute::Airdrop {
            recipient_hint: "Changed device hint".into(),
        };
        core.device_directory_command(save(directory.revision, profile))
            .await
            .unwrap();
    }
    if case == Case::ChangedFile {
        std::fs::write(&fixture, b"I changed after review").unwrap();
    }
    let decision = if case == Case::Denied {
        ApprovalResolution::Denied
    } else {
        ApprovalResolution::Approved {
            native_authentication_satisfied: false,
        }
    };
    core.resolve_approval(id, task, action_id, &digest, decision)
        .await
        .unwrap();
    if case == Case::Stopped {
        tokio::time::timeout(Duration::from_secs(3), start.recv())
            .await
            .unwrap()
            .unwrap();
        core.control_task(task, TaskStatus::Cancelled)
            .await
            .unwrap();
        assert_eq!(settle(&core, task).await.status, TaskStatus::Cancelled);
        tokio::time::timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observations.load(Ordering::SeqCst), 0);
        return;
    }
    let task = settle(&core, task).await;
    let errors = task
        .actions
        .values()
        .map(|action| &action.error)
        .collect::<Vec<_>>();
    match case {
        Case::ChangedFile | Case::ChangedDefault | Case::Denied => {
            assert_eq!(effects.load(Ordering::SeqCst), 0);
            assert_eq!(task.completed_count(), 0);
        }
        Case::MismatchedReport => {
            assert_eq!(effects.load(Ordering::SeqCst), 1, "{errors:?}");
            assert_eq!(observations.load(Ordering::SeqCst), 1);
            assert_eq!(task.completed_count(), 0);
        }
        _ => {
            assert_eq!(
                task.status,
                TaskStatus::Partial,
                "{:?} {errors:?}",
                task.final_outcome
            );
            assert_eq!(task.final_outcome.as_deref(), Some(OS_REPORTED));
            assert_eq!(task.completed_count(), 1);
            if matches!(
                case,
                Case::SubstitutedCurrentLink
                    | Case::SubstitutedPicker
                    | Case::DuplicateShare
                    | Case::RepeatedShare
            ) {
                assert_eq!(task.model_argument_retries, 1);
                assert_eq!(task.actions.len(), 1);
            }
            let result = &task.tool_results[0];
            assert_eq!(result.verdict, Verdict::Confirmed);
            assert_eq!(result.output["macos_reported_completion"], true);
            assert_eq!(result.output["recipient_verified"], false);
            assert_eq!(observations.load(Ordering::SeqCst), 1);
            if file {
                assert!(!captured_stage.lock().unwrap().as_ref().unwrap().exists());
            }
        }
    }
    worker.abort();
    let _ = worker.await;
}
