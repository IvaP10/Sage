use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use sage_protocol::sage::ipc::v2 as wire;
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};

use super::*;
use crate::{
    SageCore,
    config::CoreConfig,
    contracts::Verdict,
    domain::{ActionGraph, TaskStatus},
    engine::ApprovalResolution,
    events::CoreEventKind,
    execution::bridge::AdapterEndpoint,
    model::{
        ModelProvider, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext,
        UnconfiguredModelProvider,
    },
};

#[test]
fn a_finder_image_request_names_an_open_document_in_one_application() {
    for (request, name) in [
        (
            "Hey Sage, take the image from this Finder window and insert it into the document I have open in Pages.",
            "Pages",
        ),
        (
            "Please add the highlighted photo in Finder to my open document in Copper Notebook.",
            "Copper Notebook",
        ),
        (
            "Place the selected picture from Finder into the current document in Éditeur.",
            "Éditeur",
        ),
    ] {
        assert_eq!(requested(request), Some(name), "{request}");
    }
    for request in [
        "Insert the selected Finder image into a new Pages document.",
        "Take the image from Finder and send it to my email.",
        "Insert the image from Finder into the document I have open in Pages, then share it.",
        "Insert this image into the current document in Pages.",
    ] {
        assert!(requested(request).is_none(), "{request}");
    }
}

struct Plan(&'static str);

#[async_trait]
impl ModelProvider for Plan {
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
            context.results.is_empty(),
            "Core reports the verified insertion"
        );
        let [tool] = context.planning.available_tools.as_slice() else {
            panic!("expected one named operation")
        };
        assert_eq!(tool.name, TOOL);
        assert_eq!(
            tool.input_schema["properties"]["application"]["const"],
            self.0
        );
        let input = serde_json::to_string(&context.planning.untrusted_context).unwrap();
        assert!(!input.contains("Salt Marsh.pages") && !input.contains("Tide Source.png"));
        crate::model::parse_turn(
            &json!({"goal":"Insert the chosen image","answer":"","actions":[{
                "kind":TOOL,"payload":{"application":self.0},"depends_on":[],
            }]})
            .to_string(),
            context.planning.task_id,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    Confirmed,
    ChangedSource,
    ChangedDocument,
    WrongReadback,
    Denied,
}

#[tokio::test]
async fn one_selected_image_is_inserted_only_with_its_reviewed_destination_and_readback() {
    for case in [
        Case::Confirmed,
        Case::ChangedSource,
        Case::ChangedDocument,
        Case::WrongReadback,
        Case::Denied,
    ] {
        exercise(case, "Copper Notebook", None, None).await;
    }
}

#[cfg(feature = "qwen35-worker-generate")]
#[tokio::test]
#[ignore = "requires a signed local model package and a signed Pages bundle; application events are simulated"]
async fn signed_local_2b_proposes_inserting_a_finder_image_into_the_open_pages_document() {
    let package = std::env::var_os("SAGE_QWEN35_SIGNED_PACKAGE_DIR").unwrap();
    let helper = std::env::var_os("SAGE_DOCUMENT_IMAGE_IDENTITY_HELPER").unwrap();
    let app = std::env::var_os("SAGE_DOCUMENT_IMAGE_EDITOR_BUNDLE").unwrap();
    let output = std::process::Command::new(helper)
        .arg("--identity")
        .arg(app)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let target = serde_json::from_slice(&output.stdout).unwrap();
    exercise(
        Case::Confirmed,
        "Pages",
        Some(target),
        Some(Path::new(&package)),
    )
    .await;
}

async fn exercise(
    case: Case,
    name: &'static str,
    target: Option<ApplicationTarget>,
    package: Option<&Path>,
) {
    let profile = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let root = files.path().canonicalize().unwrap();
    let path = root.join("Tide Source.png");
    let png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a59kAAAAASUVORK5CYII=").unwrap();
    std::fs::write(&path, &png).unwrap();
    let source_sha256 = format!("{:x}", Sha256::digest(png));
    let document = root.join("Salt Marsh.pages");
    std::fs::write(&document, b"Synthetic untouched document").unwrap();
    let actual_target = target.unwrap_or_else(|| {
        let code_digests = vec!["a".repeat(40)];
        ApplicationTarget {
            platform: "macos".into(),
            bundle_path: "/Applications/Copper Notebook.app".into(),
            identifier: "example.copper.notebook".into(),
            code_digest: ApplicationTarget::code_set_digest(&code_digests),
            code_digests,
            signer: "fixture".into(),
        }
    });
    let provider: Arc<dyn ModelProvider> = if package.is_some() {
        Arc::new(UnconfiguredModelProvider)
    } else {
        Arc::new(Plan(name))
    };
    let core = SageCore::new(CoreConfig::for_test(profile.path()), provider).unwrap();
    if let Some(package) = package {
        #[cfg(feature = "qwen35-worker-generate")]
        {
            core.unlock_storage().await.unwrap();
            let models = core
                .model_configuration()
                .import_native_package(package.into(), 0)
                .await
                .unwrap();
            assert_eq!(
                models.selection,
                crate::model_configuration::Selection::NativePackage
            );
        }
        #[cfg(not(feature = "qwen35-worker-generate"))]
        panic!("Native model fixtures require qwen35-worker-generate: {package:?}");
    }
    let session = Uuid::new_v4().to_string();
    let (sender, mut receiver) = mpsc::channel(12);
    let (terminate, _) = watch::channel(false);
    let adapter = core.adapters.clone();
    adapter
        .register(
            "native",
            &session,
            wire::ClientKind::Macos as i32,
            AdapterEndpoint {
                requests: sender,
                terminate,
                cancellations: None,
            },
            &[
                FEATURE.into(),
                finder_selection::FEATURE.into(),
                "native_readiness_v1".into(),
            ],
        )
        .await
        .unwrap();
    let approved = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dispatches = Arc::new(AtomicUsize::new(0));
    let observations = Arc::new(AtomicUsize::new(0));
    let native = {
        let approved = approved.clone();
        let dispatched = dispatches.clone();
        let observations = observations.clone();
        let source = path.clone();
        let target = actual_target.clone();
        let document = document.clone();
        tokio::spawn(async move {
            let mut anchor = None;
            let mut receipt = None;
            while let Some(request) = receiver.recv().await {
                let payload: Value = serde_json::from_str(&request.json).unwrap();
                let mut reply = wire::AdapterResult {
                    request_id: request.request_id.clone(),
                    success: true,
                    ..Default::default()
                };
                let payload = match request.operation.as_str() {
                    "readiness" => json!({"accessibility_allowed":true}),
                    "application_identity" => {
                        assert_eq!(payload["application"], name);
                        reply.application_target = Some(target.to_wire());
                        json!({})
                    }
                    finder_selection::OPERATION => {
                        assert!(request.application_target.is_none() && request.grant.is_none());
                        json!({"process_id":85,"paths":[source]})
                    }
                    PREPARE => {
                        assert!(request.grant.is_none() && !approved.load(Ordering::SeqCst));
                        assert_eq!(request.application_target, Some(target.to_wire()));
                        let binding = Anchor {
                            binding_id: Uuid::new_v4(),
                            process_id: 967,
                            window_id: 194,
                            document_id_sha256: "b".repeat(64),
                            document_name: "Salt Marsh.pages".into(),
                            document_path: Some(document.clone()),
                            dictionary_sha256: "c".repeat(64),
                            before_image_count: 3,
                            expires_at_unix_ms: Utc::now().timestamp_millis() + 120_000,
                        };
                        anchor = Some(binding.clone());
                        reply.application_target = Some(target.to_wire());
                        reply.observed_process_id = binding.process_id;
                        json!({"anchor":binding})
                    }
                    RECHECK => {
                        assert!(request.grant.is_none() && approved.load(Ordering::SeqCst));
                        let binding = anchor.as_ref().unwrap();
                        assert_eq!(payload["anchor"], json!(binding));
                        reply.application_target = Some(target.to_wire());
                        reply.observed_process_id = binding.process_id;
                        json!({"bound":case != Case::ChangedDocument})
                    }
                    "execute" => {
                        assert!(approved.load(Ordering::SeqCst));
                        assert!(matches!(case, Case::Confirmed | Case::WrongReadback));
                        assert_eq!(dispatched.fetch_add(1, Ordering::SeqCst), 0);
                        assert_eq!(payload["action"], json!({"type":TOOL}));
                        assert_eq!(payload["source_sha256"], source_sha256);
                        let raw = payload["review_json"].as_str().unwrap();
                        let digest = format!("{:x}", Sha256::digest(raw));
                        let review: Review = serde_json::from_str(raw).unwrap();
                        assert_eq!(review.path, source);
                        assert_eq!(review.target, target);
                        assert_eq!(Some(&review.anchor), anchor.as_ref());
                        let grant = request.grant.unwrap();
                        assert_eq!(
                            grant.resource,
                            Some(wire::execution_grant::Resource::DocumentImageReviewDigest(
                                digest.clone()
                            ))
                        );
                        assert_eq!(grant.operations, ["read", "observe", "control"]);
                        reply.application_target = Some(target.to_wire());
                        reply.observed_process_id = review.anchor.process_id;
                        reply.effect_state = wire::AdapterEffectState::Dispatched as i32;
                        receipt = Some(digest.clone());
                        json!({"review_digest":digest,"source_sha256":source_sha256})
                    }
                    OBSERVE => {
                        assert_eq!(observations.fetch_add(1, Ordering::SeqCst), 0);
                        assert!(request.grant.is_none());
                        let binding = anchor.as_ref().unwrap();
                        let digest = receipt.as_deref().unwrap();
                        assert_eq!(payload["review_digest"], digest);
                        assert_eq!(payload["anchor"], json!(binding));
                        reply.application_target = Some(target.to_wire());
                        reply.observed_process_id = binding.process_id;
                        let file = if case == Case::WrongReadback {
                            "d".repeat(64)
                        } else {
                            source_sha256.clone()
                        };
                        json!({"review_digest":digest,"source_sha256":file,"document_id_sha256":binding.document_id_sha256,"image_count":4})
                    }
                    other => panic!("Unexpected request {other}: {payload}"),
                };
                reply.json = payload.to_string();
                adapter.complete(&session, reply).await.unwrap();
            }
        })
    };
    let mut events = core.events().subscribe();
    let request = format!(
        "Hey Sage, take the image from this Finder window and insert it into the document I have open in {name}."
    );
    let id = core.submit_task(request).await.unwrap();
    let (task, reviews) = timeout(Duration::from_secs(110), async {
        let mut reviews = 0;
        loop {
            let task = core.get_task(id).await.unwrap();
            if !task.status.is_active() {
                return (task, reviews);
            }
            if let Ok(Ok(event)) = timeout(Duration::from_millis(100), events.recv()).await
                && event.task_id == Some(id)
                && let CoreEventKind::ApprovalRequested {
                    approval_id,
                    action_id,
                    digest,
                    explanation,
                    ..
                } = event.kind
            {
                assert_eq!(dispatches.load(Ordering::SeqCst), 0);
                assert!(
                    explanation.contains(path.to_str().unwrap())
                        && explanation.contains(document.to_str().unwrap()),
                    "{explanation}"
                );
                if case == Case::ChangedSource {
                    std::fs::write(&path, b"changed image").unwrap();
                }
                let decision = if case == Case::Denied {
                    ApprovalResolution::Denied
                } else {
                    approved.store(true, Ordering::SeqCst);
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    }
                };
                core.resolve_approval(approval_id, id, action_id, &digest, decision)
                    .await
                    .unwrap();
                reviews += 1;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(reviews, 1, "{case:?}: {:?}", task.final_outcome);
    let executed = usize::from(matches!(case, Case::Confirmed | Case::WrongReadback));
    assert_eq!(dispatches.load(Ordering::SeqCst), executed, "{case:?}");
    assert_eq!(observations.load(Ordering::SeqCst), executed, "{case:?}");
    assert_eq!(
        task.tool_results
            .iter()
            .filter(|result| result.verdict == Verdict::Confirmed)
            .count(),
        usize::from(case == Case::Confirmed)
    );
    if case == Case::Confirmed {
        assert_eq!(
            task.status,
            TaskStatus::Succeeded,
            "{:?}",
            task.final_outcome
        );
        assert_eq!(
            task.final_outcome.as_deref(),
            Some("Inserted Tide Source.png into Salt Marsh.pages.")
        );
    }
    if case == Case::WrongReadback {
        assert_eq!(
            task.status,
            TaskStatus::Interrupted,
            "{:?}",
            task.final_outcome
        );
    }
    assert_eq!(
        std::fs::read(&document).unwrap(),
        b"Synthetic untouched document"
    );
    if let Some(path) =
        std::env::var_os("SAGE_DOCUMENT_IMAGE_TEST_RESULT").filter(|_| package.is_some())
    {
        std::fs::write(path, serde_json::to_vec_pretty(&task).unwrap()).unwrap();
    }
    native.abort();
}
