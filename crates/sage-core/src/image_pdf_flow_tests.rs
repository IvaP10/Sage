use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use sage_protocol::sage::ipc::v2 as wire;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{Review, VerifiedPdf, hash, worker};
use crate::{
    CoreError, CoreResult, SageCore,
    application_target::ApplicationTarget,
    config::CoreConfig,
    contracts::Verdict,
    domain::{Action, ActionGraph, TaskStatus},
    engine::ApprovalResolution,
    events::CoreEventKind,
    execution::{bridge::AdapterEndpoint, files::PinnedPath},
    local_item_open::{self, ItemStamp},
    model::{
        ModelProvider, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext,
        UnconfiguredModelProvider,
    },
};

// The images have identical dimensions and different color patterns.
const FIRST: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAGCAIAAABxZ0isAAAAF0lEQVR4nGP4GqKIjJoU3SCIYQAk4AgApl08UrCTerwAAAAASUVORK5CYII=";
const SECOND: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAGCAIAAABxZ0isAAAAF0lEQVR4nGMQqX2NjKKv7IAghgGQgCMAtgZNhiHyACUAAAAASUVORK5CYII=";

struct ImagePdfPlan {
    images: Value,
    destination: PathBuf,
}

#[async_trait]
impl ModelProvider for ImagePdfPlan {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "image-pdf-fixture".into(),
            ..UnconfiguredModelProvider.descriptor()
        }
    }

    async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
        unreachable!()
    }

    async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
        unreachable!()
    }

    async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
        if !context.results.is_empty() {
            assert_eq!(context.results.len(), 2);
            return Ok(ModelTurn::Answer(
                "Created and opened the verified PDF.".into(),
            ));
        }
        for name in ["compose_image_pdf", "open_local_item"] {
            assert!(
                context
                    .planning
                    .available_tools
                    .iter()
                    .any(|tool| tool.name == name)
            );
        }
        crate::model::parse_turn(
            &json!({"goal":"Assemble and open the verified PDF","answer":"","actions":[
                {"kind":"compose_image_pdf","payload":{"images":self.images,"destination":self.destination},"depends_on":[]},
                {"kind":"open_local_item","payload":{"path":{"from_action":0},"application":null},"depends_on":[0]}
            ]})
            .to_string(),
            context.planning.task_id,
        )
    }
}

#[tokio::test]
#[ignore = "requires the signed macOS PDF worker; opening is simulated"]
async fn a_verified_image_pdf_can_feed_a_separately_approved_open() {
    exercise(None, false).await;
}

#[tokio::test]
#[ignore = "requires the signed macOS PDF worker and the local Ollama 2B model; opening is simulated"]
async fn local_2b_can_compose_and_open_an_ordered_image_pdf() {
    exercise(Some(local_2b()), false).await;
}

#[tokio::test]
#[ignore = "requires the signed macOS PDF worker; Finder and opening are simulated"]
async fn a_finder_selection_can_feed_the_verified_pdf_and_open_plan() {
    exercise(None, true).await;
}

#[tokio::test]
#[ignore = "requires the signed macOS PDF worker and the local Ollama 2B model; Finder and opening are simulated"]
async fn local_2b_can_compose_and_open_a_ten_image_finder_selection() {
    exercise(Some(local_2b()), true).await;
}

fn local_2b() -> Arc<dyn ModelProvider> {
    let model = std::env::var("SAGE_IMAGE_PDF_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let provider = crate::openai_provider::OpenAIResponsesProvider::configured(
        crate::secrets::SecretBytes::new(Vec::new()),
        model,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    Arc::new(provider)
}

async fn exercise(provider: Option<Arc<dyn ModelProvider>>, finder: bool) {
    assert!(
        worker::is_available(),
        "Configure SAGE_PDF_OCR_WORKER_EXECUTABLE"
    );
    let data = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let images = if finder {
        (1..=10)
            .map(|index| root.join(format!("Image {index}.png")))
            .collect::<Vec<_>>()
    } else {
        vec![
            root.join("Z first requested.png"),
            root.join("A second requested.png"),
        ]
    };
    let page_count = images.len() as u32;
    let mut image_bytes = [FIRST, SECOND]
        .into_iter()
        .cycle()
        .take(images.len())
        .map(|encoded| Zeroizing::new(STANDARD.decode(encoded).unwrap()))
        .collect::<Vec<_>>();
    for (path, bytes) in images.iter().zip(&image_bytes) {
        std::fs::write(path, &**bytes).unwrap();
    }
    let existing = root.join("Images.pdf");
    let destination = if finder {
        std::fs::write(&existing, b"Existing file stays intact").unwrap();
        root.join("Images 2.pdf")
    } else {
        root.join("Ordered images.pdf")
    };
    let script = provider.is_none();
    let core = SageCore::new(
        CoreConfig::for_test(data.path()),
        provider.unwrap_or_else(|| {
            Arc::new(ImagePdfPlan {
                images: if finder {
                    json!({"source":"finder_selection"})
                } else {
                    json!(images)
                },
                destination: destination.clone(),
            })
        }),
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
            &[
                local_item_open::FEATURE.into(),
                crate::finder_selection::FEATURE.into(),
                "native_readiness_v1".into(),
            ],
        )
        .await
        .unwrap();
    let launches = Arc::new(AtomicUsize::new(0));
    let observations = Arc::new(AtomicUsize::new(0));
    let selections = Arc::new(AtomicUsize::new(0));
    let native = {
        let (adapters, path, launches, observations) = (
            core.adapters.clone(),
            destination.clone(),
            launches.clone(),
            observations.clone(),
        );
        let (mut selected, selections) = (images.clone(), selections.clone());
        tokio::spawn(async move {
            let code_digests = vec!["ab".repeat(20)];
            let receiver = ApplicationTarget {
                platform: "macos".into(),
                bundle_path: "/Applications/Fixture PDF Reader.app".into(),
                identifier: "com.example.FixturePdfReader".into(),
                signer: "FIXTURE".into(),
                code_digest: ApplicationTarget::code_set_digest(&code_digests),
                code_digests,
            };
            let mut acknowledged = None;
            while let Some(request) = request_rx.recv().await {
                let input: Value = serde_json::from_str(&request.json).unwrap();
                let mut reply = wire::AdapterResult {
                    request_id: request.request_id,
                    success: true,
                    ..Default::default()
                };
                let output = match request.operation.as_str() {
                    crate::finder_selection::OPERATION => {
                        assert!(
                            finder
                                && request.grant.is_none()
                                && request.application_target.is_none()
                        );
                        assert_eq!(input, json!({}));
                        assert!(selections.fetch_add(1, Ordering::SeqCst) < 2);
                        selected.rotate_left(1);
                        json!({"process_id":72, "paths":selected})
                    }
                    "readiness" => json!({"accessibility_allowed":true}),
                    "reference" => json!({"available":false}),
                    "application_identity" => {
                        assert_eq!(input["allow_missing"], true);
                        json!({"resolution":"not_found"})
                    }
                    local_item_open::PREPARE => {
                        assert!(request.grant.is_none());
                        assert_eq!(input, json!({"path":path,"application":null}));
                        let stamp =
                            ItemStamp::read_pinned(&PinnedPath::open(&path).unwrap()).unwrap();
                        reply.application_target = Some(receiver.to_wire());
                        json!({"stamp":stamp,"content_type":"com.adobe.pdf"})
                    }
                    "execute" => {
                        assert_eq!(launches.fetch_add(1, Ordering::SeqCst), 0);
                        assert_eq!(input["action"], json!({"type":"open_local_item"}));
                        assert_eq!(request.application_target, Some(receiver.to_wire()));
                        let grant = request.grant.as_ref().unwrap();
                        assert_eq!(grant.operations, ["observe", "control"]);
                        assert_eq!(grant.worker_session, session);
                        let encoded = input["review_json"].as_str().unwrap();
                        let review: local_item_open::Review =
                            serde_json::from_str(encoded).unwrap();
                        assert_eq!(review.path, path);
                        let stamp =
                            ItemStamp::read_pinned(&PinnedPath::open(&path).unwrap()).unwrap();
                        assert_eq!(review.stamp, stamp);
                        assert_eq!(review.application, receiver);
                        let digest = hash(encoded.as_bytes());
                        assert_eq!(
                            grant.resource,
                            Some(wire::execution_grant::Resource::LocalItemReviewDigest(
                                digest.clone()
                            ))
                        );
                        acknowledged = Some(digest.clone());
                        reply.application_target = Some(receiver.to_wire());
                        reply.observed_process_id = 840;
                        reply.effect_state = wire::AdapterEffectState::Dispatched as i32;
                        json!({"review_digest":digest})
                    }
                    local_item_open::OBSERVE => {
                        assert!(request.grant.is_none());
                        assert_eq!(observations.fetch_add(1, Ordering::SeqCst), 0);
                        assert_eq!(input["process_id"], 840);
                        assert_eq!(request.application_target, Some(receiver.to_wire()));
                        let digest = hash(input["review_json"].as_str().unwrap().as_bytes());
                        assert_eq!(acknowledged.as_deref(), Some(digest.as_str()));
                        reply.application_target = Some(receiver.to_wire());
                        reply.observed_process_id = 840;
                        json!({"review_digest":digest,"path_sha256":hash(path.as_os_str().as_encoded_bytes())})
                    }
                    other => panic!("Unexpected native request {other}"),
                };
                reply.json = output.to_string();
                assert!(adapters.complete(&session, reply).await.unwrap().is_none());
            }
        })
    };

    let mut events = core.events().subscribe();
    let command = if finder {
        "Convert these ten images into one PDF in the correct order.".to_owned()
    } else {
        format!(
            "Combine \"{}\" and \"{}\" into \"{}\" and open it.",
            images[0].display(),
            images[1].display(),
            destination.display(),
        )
    };
    let id = core
        .submit_scoped(command, None, false, None, vec![])
        .await
        .unwrap();
    let mut reviewed = Vec::new();
    let duration = Duration::from_secs(if script { 80 } else { 150 });
    let task = tokio::time::timeout(duration, async {
        loop {
            let event = events.recv().await.unwrap();
            if event.task_id != Some(id) {
                continue;
            }
            let task = core.get_task(id).await.unwrap();
            if let CoreEventKind::ApprovalRequested {
                approval_id,
                action_id,
                digest,
                explanation,
                ..
            } = event.kind
            {
                let proposal = &task.actions[&action_id].proposal;
                assert_eq!(launches.load(Ordering::SeqCst), 0);
                assert!(explanation.contains(destination.to_str().unwrap()));
                if reviewed.is_empty() {
                    assert_eq!(
                        proposal.action,
                        Action::ComposeImagePdf {
                            images: images.to_vec().into(),
                            destination: destination.clone(),
                        }
                    );
                    let review = Review::from_proposal(proposal).unwrap();
                    assert!(review.sources.iter().map(|image| &image.path).eq(&images));
                    assert!(!destination.exists());
                    assert_eq!(review.finder_order.is_some(), finder);
                    for pair in images.windows(2) {
                        let first = explanation.find(pair[0].to_str().unwrap()).unwrap();
                        let second = explanation.find(pair[1].to_str().unwrap()).unwrap();
                        assert!(first < second);
                    }
                } else {
                    assert_eq!(reviewed.len(), 1);
                    assert_eq!(
                        proposal.action,
                        Action::OpenLocalItem {
                            path: destination.clone(),
                            application: None
                        }
                    );
                    if script {
                        assert!(
                            proposal
                                .metadata
                                .contains_key(crate::plan_bindings::PATH_RECIPE_KEY)
                        );
                    }
                    let assembled = task
                        .tool_results
                        .iter()
                        .find(|result| {
                            result.action_id == reviewed[0] && result.verdict == Verdict::Confirmed
                        })
                        .unwrap();
                    let assembly = &task.actions[&assembled.action_id].proposal;
                    let verified =
                        VerifiedPdf::from_verified(assembly, &assembled.output).unwrap();
                    verified.verify_current(&std::sync::atomic::AtomicBool::new(false)).unwrap();
                    assert_eq!(verified.page_count, page_count);
                    assert_eq!(verified.sha256, hash(&std::fs::read(&destination).unwrap()));
                }
                reviewed.push(action_id);
                core.resolve_approval(
                    approval_id,
                    id,
                    action_id,
                    &digest,
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    },
                )
                .await
                .unwrap();
            }
            assert_ne!(
                task.status,
                TaskStatus::WaitingForUser,
                "{:?}",
                task.final_outcome
            );
            if !task.status.is_active() {
                break task;
            }
        }
    })
    .await
    .expect("The PDF workflow did not reach a terminal state");
    assert_eq!(
        task.status,
        TaskStatus::Succeeded,
        "{:#?}",
        task.final_outcome
    );
    assert_eq!(reviewed.len(), 2);
    assert_eq!(task.completed_count(), 2);
    assert_eq!(launches.load(Ordering::SeqCst), 1);
    assert_eq!(observations.load(Ordering::SeqCst), 1);
    assert_eq!(
        selections.load(Ordering::SeqCst),
        if finder { 2 } else { 0 }
    );

    let saved = std::fs::read(&destination).unwrap();
    assert_eq!(
        worker::verify(&image_bytes, &saved).await.unwrap(),
        page_count
    );
    image_bytes.swap(0, 1);
    assert!(worker::verify(&image_bytes, &saved).await.is_err());
    image_bytes.swap(0, 1);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match core.undo_last_action(id, reviewed[0]).await {
                Ok(()) => break,
                Err(CoreError::PermissionRequired(reason))
                    if reason.starts_with("Wait for this task") =>
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("Could not undo the generated PDF: {error}"),
            }
        }
    })
    .await
    .expect("The finished task did not release its effect ownership");
    assert!(!destination.exists());
    if finder {
        assert_eq!(
            std::fs::read(&existing).unwrap(),
            b"Existing file stays intact"
        );
    }
    for (path, bytes) in images.iter().zip(&image_bytes) {
        assert_eq!(std::fs::read(path).unwrap().as_slice(), bytes.as_slice());
    }
    native.abort();
}
