use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use sage_protocol::sage::ipc::v2 as wire;
use serde_json::Value;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::*;
use crate::{
    SageCore,
    config::CoreConfig,
    contracts::{Effect, ResourceScope, Verdict},
    domain::{ActionGraph, ActionNode, ExpectedOutcome, TaskStatus},
    engine::ApprovalResolution,
    events::CoreEventKind,
    execution::bridge::AdapterEndpoint,
    model::{
        ModelProvider, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext,
        UnconfiguredModelProvider,
    },
};

struct OpeningPlan(Action);

#[async_trait]
impl ModelProvider for OpeningPlan {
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
        if !context.results.is_empty() {
            assert_eq!(context.results[0].verdict, Verdict::Confirmed);
            return Ok(ModelTurn::Answer(
                "The requested local item is open.".into(),
            ));
        }
        assert!(
            context
                .planning
                .available_tools
                .iter()
                .any(|tool| tool.name == "open_local_item")
        );
        Ok(ModelTurn::Actions(ActionGraph {
            goal: "Open the exact local item".into(),
            nodes: vec![ActionNode {
                proposal: ActionProposal {
                    id: Uuid::new_v4(),
                    task_id: context.planning.task_id,
                    action: self.0.clone(),
                    target_resource: "untrusted model hint".into(),
                    expected_outcome: ExpectedOutcome::UserAnswered,
                    provenance: Provenance::model(vec![]),
                    metadata: Default::default(),
                },
                depends_on: Default::default(),
            }],
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    File,
    Folder,
    ChangedFile,
    ChangedHandler,
    WrongWindow,
    WrongProcess,
    NotDispatched,
    Denied,
}

#[test]
fn a_single_explicit_open_preserves_the_exact_path_and_handler() {
    for (request, path, application) in [
        (
            "Open \"/work/Report from May.txt\".",
            "/work/Report from May.txt",
            None,
        ),
        (
            "Please open the folder `/work/Design assets` in Fixture Editor.",
            "/work/Design assets",
            Some("Fixture Editor"),
        ),
        (
            "Open the document '/work/note.txt' in \"Studio and Editor\".",
            "/work/note.txt",
            Some("Studio and Editor"),
        ),
        (
            "Open '/work/facts.pdf' with the default handler.",
            "/work/facts.pdf",
            None,
        ),
    ] {
        let operands = RequestedOpen::parse(request).unwrap();
        assert_eq!(operands.path.as_os_str(), path);
        assert_eq!(operands.application.as_deref(), application);
    }
    for request in [
        "Do not open \"/work/Private.txt\".",
        "Find \"/work/Reports\" and open its latest document.",
        "Open \"/work/a.txt\" and \"/work/b.txt\".",
        "Open \"/work/a.txt\" in First App or Second App.",
        "Open \"/work/a.txt\" in First App after searching the folder.",
        "Open \"relative.txt\".",
    ] {
        assert!(RequestedOpen::parse(request).is_none(), "{request}");
    }
}

#[tokio::test]
async fn exact_local_opens_need_a_signed_handler_and_fresh_window_evidence() {
    for case in [
        Case::File,
        Case::Folder,
        Case::WrongWindow,
        Case::WrongProcess,
        Case::NotDispatched,
    ] {
        exercise(case, None).await;
    }
}

#[tokio::test]
async fn changed_or_unapproved_local_items_never_reach_launch_services() {
    for case in [Case::ChangedFile, Case::ChangedHandler, Case::Denied] {
        exercise(case, None).await;
    }
}

#[tokio::test]
#[ignore = "requires the selected local 2B model on Ollama; no native application is opened"]
async fn local_2b_can_propose_a_reviewed_local_item_open() {
    let model = std::env::var("SAGE_LOCAL_ITEM_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let case = match std::env::var("SAGE_LOCAL_ITEM_TEST_KIND").as_deref() {
        Ok("file") => Case::File,
        Ok("folder") => Case::Folder,
        _ => panic!("Choose file or folder for SAGE_LOCAL_ITEM_TEST_KIND"),
    };
    let provider = crate::openai_provider::OpenAIResponsesProvider::configured(
        crate::secrets::SecretBytes::new(Vec::new()),
        model,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    exercise(case, Some(Arc::new(provider))).await;
}

fn handler(identifier: &str) -> ApplicationTarget {
    let code_digests = vec!["ab".repeat(20)];
    ApplicationTarget {
        platform: "macos".into(),
        bundle_path: format!("/Applications/{identifier}.app"),
        identifier: format!("com.example.{identifier}"),
        signer: "FIXTURE".into(),
        code_digest: ApplicationTarget::code_set_digest(&code_digests),
        code_digests,
    }
}

#[path = "directory_relocation_tests.rs"]
mod relocation;

async fn exercise(case: Case, provider: Option<Arc<dyn ModelProvider>>) {
    let data = tempfile::tempdir().unwrap();
    let selected = tempfile::tempdir().unwrap();
    let root = selected.path().canonicalize().unwrap();
    let directory = case == Case::Folder;
    let path = root.join(if directory {
        "Fixture Workspace"
    } else {
        "Example report.txt"
    });
    if directory {
        std::fs::create_dir(&path).unwrap();
    } else {
        std::fs::write(
            &path,
            b"Harmless fixture. This file is never opened by the OS during this test.\n",
        )
        .unwrap();
    }
    let application = directory.then(|| "Fixture Editor".to_owned());
    let action = Action::OpenLocalItem {
        path: path.clone(),
        application: application.clone(),
    };
    let real = provider.is_some();
    let core = SageCore::new(
        CoreConfig::for_test(data.path()),
        provider.unwrap_or_else(|| Arc::new(OpeningPlan(action))),
    )
    .unwrap();
    let session = Uuid::new_v4().to_string();
    let (requests, mut request_rx) = mpsc::channel(8);
    core.adapters
        .register(
            "native",
            &session,
            wire::ClientKind::Macos as i32,
            AdapterEndpoint {
                requests,
                cancellations: None,
                terminate: tokio::sync::watch::channel(false).0,
            },
            &[FEATURE.into(), "native_readiness_v1".into()],
        )
        .await
        .unwrap();
    let effects = Arc::new(AtomicUsize::new(0));
    let observations = Arc::new(AtomicUsize::new(0));
    let swift_stamp = std::env::var_os("SAGE_LOCAL_ITEM_TEST_SWIFT_STAMP");
    let worker = {
        let (session, path, effects, observations, adapter) = (
            session.clone(),
            path.clone(),
            effects.clone(),
            observations.clone(),
            core.adapters.clone(),
        );
        tokio::spawn(async move {
            let app = handler(if directory { "Editor" } else { "Reader" });
            let mut preparations = 0;
            let mut acknowledged = None;
            while let Some(request) = request_rx.recv().await {
                let input: Value = serde_json::from_str(&request.json).unwrap();
                let mut reply = wire::AdapterResult {
                    request_id: request.request_id,
                    success: true,
                    ..Default::default()
                };
                let output = match request.operation.as_str() {
                    "readiness" => json!({"accessibility_allowed":true}),
                    "application_identity" => {
                        assert_eq!(input["allow_missing"], true);
                        json!({"resolution":"not_found"})
                    }
                    PREPARE => {
                        assert!(request.grant.is_none());
                        assert_eq!(input, json!({"path":path,"application":application}));
                        preparations += 1;
                        reply.application_target =
                            Some(if case == Case::ChangedHandler && preparations > 1 {
                                handler("OtherReader").to_wire()
                            } else {
                                app.to_wire()
                            });
                        let stamp = if let Some(executable) = &swift_stamp {
                            let output = std::process::Command::new(executable)
                                .arg("--stamp")
                                .arg(&path)
                                .output()
                                .unwrap();
                            assert!(
                                output.status.success(),
                                "Swift stamp: {}",
                                String::from_utf8_lossy(&output.stderr)
                            );
                            serde_json::from_slice::<ItemStamp>(&output.stdout).unwrap()
                        } else {
                            ItemStamp::inspect(&path).unwrap().0
                        };
                        json!({"stamp":stamp,"content_type": if directory {"public.folder"} else {"public.plain-text"}})
                    }
                    "execute" => {
                        assert_eq!(
                            effects.fetch_add(1, Ordering::SeqCst),
                            0,
                            "Repeated launch dispatch"
                        );
                        let grant = request.grant.as_ref().unwrap();
                        assert_eq!(grant.operations, ["observe", "control"]);
                        assert_eq!(grant.worker_session, session);
                        assert_eq!(request.application_target, Some(app.to_wire()));
                        assert_eq!(input["action"], json!({"type":"open_local_item"}));
                        let encoded = input["review_json"].as_str().unwrap();
                        let review: Review = serde_json::from_str(encoded).unwrap();
                        assert_eq!(review.path, path);
                        assert_eq!(review.stamp, ItemStamp::inspect(&path).unwrap().0);
                        assert_eq!(review.default_handler, !directory);
                        assert_eq!(review.application, app);
                        let digest = hash(encoded.as_bytes());
                        assert_eq!(
                            grant.resource,
                            Some(wire::execution_grant::Resource::LocalItemReviewDigest(
                                digest.clone()
                            ))
                        );
                        reply.application_target = Some(app.to_wire());
                        reply.observed_process_id = 1200;
                        reply.effect_state = if case == Case::NotDispatched {
                            wire::AdapterEffectState::NotDispatched
                        } else {
                            wire::AdapterEffectState::Dispatched
                        } as i32;
                        acknowledged = Some(digest.clone());
                        json!({"review_digest":digest})
                    }
                    OBSERVE => {
                        assert!(request.grant.is_none());
                        assert_eq!(observations.fetch_add(1, Ordering::SeqCst), 0);
                        assert_eq!(request.application_target, Some(app.to_wire()));
                        assert_eq!(input["process_id"], 1200);
                        let encoded = input["review_json"].as_str().unwrap();
                        let digest = hash(encoded.as_bytes());
                        assert_eq!(acknowledged.as_deref(), Some(digest.as_str()));
                        reply.application_target = Some(app.to_wire());
                        reply.observed_process_id = if case == Case::WrongProcess {
                            1300
                        } else {
                            1200
                        };
                        let readback = if case == Case::WrongWindow {
                            hash(b"another focused item")
                        } else {
                            hash(path.as_os_str().as_encoded_bytes())
                        };
                        json!({"review_digest":digest,"path_sha256":readback})
                    }
                    other => panic!("Unexpected native operation {other}"),
                };
                reply.json = output.to_string();
                assert!(adapter.complete(&session, reply).await.unwrap().is_none());
            }
        })
    };

    let mut events = core.events().subscribe();
    let request = if directory {
        format!("Open the folder \"{}\" in Fixture Editor.", path.display())
    } else {
        format!(
            "Please open the local document at \"{}\" using its default application.",
            path.display()
        )
    };
    let id = core
        .submit_scoped(
            request,
            None,
            false,
            None,
            vec![ResourceScope {
                root,
                effects: [Effect::Read].into(),
            }],
        )
        .await
        .unwrap();
    let (approval, action_id, digest) = tokio::time::timeout(Duration::from_secs(if real { 100 } else { 10 }), async {
        loop {
            let event = events.recv().await.unwrap();
            if let CoreEventKind::ApprovalRequested { approval_id, action_id, digest, explanation, .. } = event.kind {
                let task = core.get_task(id).await.unwrap();
                let state = &task.actions[&action_id];
                assert!(matches!(&state.proposal.action, Action::OpenLocalItem { path: chosen, .. } if chosen == &path), "Unexpected approval for {:?}", state.proposal.action);
                assert!(explanation.contains(path.to_str().unwrap()) && explanation.contains("com.example."));
                break (approval_id, action_id, digest);
            }
            let task = core.get_task(id).await.unwrap();
            assert!(task.status.is_active() && task.status != TaskStatus::WaitingForUser,
                "Expected an exact local item review for {case:?}: {:?}, {:?}", task.status, task.final_outcome);
        }
    }).await.unwrap();
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    if case == Case::ChangedFile {
        std::fs::write(&path, b"Replacement bytes after exact review").unwrap();
    }
    let resolution = if case == Case::Denied {
        ApprovalResolution::Denied
    } else {
        ApprovalResolution::Approved {
            native_authentication_satisfied: false,
        }
    };
    core.resolve_approval(approval, id, action_id, &digest, resolution)
        .await
        .unwrap();
    let task = tokio::time::timeout(Duration::from_secs(if real { 60 } else { 10 }), async {
        loop {
            let task = core.get_task(id).await.unwrap();
            if !task.status.is_active() {
                return task;
            }
            assert!(
                !matches!(task.status, TaskStatus::WaitingForUser) && task.actions.len() == 1,
                "Unexpected work after the reviewed open"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    if matches!(case, Case::File | Case::Folder) {
        assert_eq!(
            task.status,
            TaskStatus::Succeeded,
            "{:?}",
            task.final_outcome
        );
        assert_eq!(task.completed_count(), 1);
        assert_eq!(task.tool_results[0].tool, "open_local_item");
        assert_eq!(task.tool_results[0].verdict, Verdict::Confirmed);
    } else {
        assert_eq!(task.completed_count(), 0, "{case:?}");
    }
    assert_eq!(
        effects.load(Ordering::SeqCst),
        usize::from(!matches!(
            case,
            Case::ChangedFile | Case::ChangedHandler | Case::Denied
        ))
    );
    assert_eq!(
        observations.load(Ordering::SeqCst),
        usize::from(matches!(
            case,
            Case::File | Case::Folder | Case::WrongWindow | Case::WrongProcess
        ))
    );
    worker.abort();
    let _ = worker.await;
}
