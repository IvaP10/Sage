use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;

use super::*;
use crate::SageCore;
use crate::config::CoreConfig;
use crate::contracts::Verdict;
use crate::domain::{ActionGraph, TaskStatus};
use crate::engine::ApprovalResolution;
use crate::events::CoreEventKind;
use crate::model::{ModelRole, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext};
use crate::openai_provider::OpenAIResponsesProvider;
use crate::secrets::SecretBytes;

#[test]
fn explicit_privacy_scope_is_durable_and_only_local_tools_are_offered() {
    assert_eq!(
        directive("Hey Sage, please work completely offline and summarize this document."),
        Some("summarize this document.")
    );
    assert_eq!(
        directive("Don't send anything to the cloud. Read this agreement."),
        Some("Read this agreement.")
    );
    assert!(current_document(
        "Stay offline and analyze the selected PDF."
    ));
    assert_eq!(
        directive("Review this file entirely offline."),
        Some("Review this file")
    );
    assert_eq!(
        directive("Review this file, but don't send anything to the cloud."),
        Some("Review this file")
    );
    assert!(!current_document("Review this filename"));
    for ordinary in [
        "Explain offline caching",
        "Work offline-ish if it is faster",
        "Write ‘work offline’ in the report",
    ] {
        assert!(directive(ordinary).is_none());
    }
    let mut task = Task::new("Work offline and summarize this document.");
    assert!(task.requires_local_processing());
    assert!(enforce_document_evidence(&task).is_err());
    assert!(
        enforce_action(
            &task,
            &Action::FetchPublic {
                url: "https://example.org/".into(),
                max_bytes: 128
            }
        )
        .is_err()
    );
    assert!(
        enforce_action(
            &task,
            &Action::ReadFile {
                path: "/tmp/fixture.txt".into(),
                max_bytes: 1024
            }
        )
        .is_ok()
    );
    assert!(
        bound_read(
            &task,
            Some(&ContextObservation {
                source: "current_reference_browser".into(),
                observed_at_unix_ms: 0,
                state: json!({"available":true,"current_resource":"/tmp/fixture.txt"}),
            })
        )
        .is_none()
    );
    task.request = "Continue using the previously selected file".into();
    let restored: Task = serde_json::from_value(serde_json::to_value(&task).unwrap()).unwrap();
    assert!(restored.requires_local_processing());
}

#[derive(Default)]
struct HostedProbe {
    calls: AtomicUsize,
}

#[async_trait]
impl ModelProvider for HostedProbe {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "fixture-hosted".into(),
            display_name: "Hosted fixture".into(),
            local: false,
            roles: vec![ModelRole::Reasoning],
        }
    }

    fn data_destination(&self) -> CoreResult<Option<String>> {
        Ok(Some("https://inference.example.invalid/v1".into()))
    }

    fn data_release_payload(&self, _: &TurnContext) -> CoreResult<Vec<u8>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Vec::new())
    }

    async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
        panic!("An offline task must never call a hosted model")
    }

    async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
        panic!("An offline task must never replan on a hosted model")
    }
}

async fn settle(core: &SageCore, id: uuid::Uuid) -> Task {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let task = core.get_task(id).await.unwrap();
            assert_ne!(task.status, TaskStatus::WaitingForApproval);
            if task.status.is_terminal() {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn explicit_local_request_stops_before_hosted_payload_or_network_workflow() {
    let profile = tempfile::tempdir().unwrap();
    let hosted = Arc::new(HostedProbe::default());
    let core = SageCore::new(CoreConfig::for_test(profile.path()), hosted.clone()).unwrap();
    let task_id = core
        .submit_task("Work offline and explain the properties of this fixture.")
        .await
        .unwrap();
    let task = settle(&core, task_id).await;
    assert_eq!(task.status, TaskStatus::Failed);
    assert!(
        task.final_outcome
            .unwrap()
            .contains("requires an available local model")
    );
    assert_eq!(hosted.calls.load(Ordering::SeqCst), 0);

    let intent =
        crate::intent::compile("Research today’s parking rules with sources", &[]).unwrap();
    let graph = intent.graph(uuid::Uuid::new_v4(), "Look up public parking rules".into());
    let id = core
        .submit_in_conversation(
            "Stay offline and look up parking rules".into(),
            None,
            false,
            Some(graph),
        )
        .await
        .unwrap();
    let task = settle(&core, id).await;
    assert_eq!(task.status, TaskStatus::Failed);
    assert!(
        task.final_outcome
            .as_deref()
            .unwrap()
            .contains("outside its permitted local file and Sage data tools")
    );
    assert_eq!(task.completed_count(), 0);
    assert_eq!(hosted.calls.load(Ordering::SeqCst), 0);
}

struct LocalReadReviewProbe;

#[async_trait]
impl ModelProvider for LocalReadReviewProbe {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "local-review-probe".into(),
            display_name: "Local review probe".into(),
            local: true,
            roles: vec![ModelRole::Reasoning],
        }
    }

    async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
        panic!("The exact document read should reach review without a model proposal")
    }

    async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
        panic!("A denied document read must not be replanned")
    }
}

#[tokio::test]
async fn exact_offline_read_reaches_review_without_model_planning() {
    let profile = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let document = files.path().canonicalize().unwrap().join("Local report.txt");
    std::fs::write(&document, "Evidence for the local review.").unwrap();
    let core = SageCore::new(
        CoreConfig::for_test(profile.path()),
        Arc::new(LocalReadReviewProbe),
    )
    .unwrap();
    let mut events = core.events().subscribe();
    let id = core
        .submit_task(format!("Summarize \"{}\" entirely offline.", document.display()))
        .await
        .unwrap();
    let (approval_id, action_id, digest) = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.task_id == Some(id)
                && let CoreEventKind::ApprovalRequested {
                    approval_id, action_id, digest, explanation, ..
                } = event.kind
            {
                assert!(explanation.contains(document.to_str().unwrap()));
                break (approval_id, action_id, digest);
            }
        }
    })
    .await
    .unwrap();
    let task = core.get_task(id).await.unwrap();
    assert!(matches!(
        &task.actions[&action_id].proposal.action,
        Action::ReadFile { path, .. } if path == &document
    ));
    assert!(task.tool_results.is_empty());
    core.resolve_approval(approval_id, id, action_id, &digest, ApprovalResolution::Denied)
        .await
        .unwrap();
    let task = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let task = core.get_task(id).await.unwrap();
            if task.status.is_terminal() {
                break task;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(task.completed_count(), 0);
    assert!(task.tool_results.iter().all(|result| result.verdict != Verdict::Confirmed));
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires a local model and the signed document worker for PDF acceptance"]
async fn local_model_summarizes_the_verified_pdf() {
    let profile = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let plain = std::env::var_os("SAGE_LOCAL_ONLY_USE_PLAIN").is_some();
    let source = "The service costs 240 dollars each month. Either party may terminate with 37 days of written notice.";
    let filename = if plain {
        "Fixture agreement.txt"
    } else {
        "Fixture agreement.pdf"
    };
    let document = files.path().canonicalize().unwrap().join(filename);
    let bytes = if plain {
        source.as_bytes().to_vec()
    } else {
        crate::document_set::tests::pdf_fixture("Harbor Cedar agreement", source)
    };
    std::fs::write(&document, bytes).unwrap();
    let signed_package = std::env::var_os("SAGE_QWEN35_SIGNED_PACKAGE_DIR");
    let provider: Arc<dyn ModelProvider> = if signed_package.is_some() {
        Arc::new(crate::model::UnconfiguredModelProvider)
    } else {
        Arc::new(
            OpenAIResponsesProvider::configured(
                SecretBytes::new(Vec::new()),
                std::env::var("SAGE_LOCAL_ONLY_TEST_MODEL").unwrap(),
                "http://127.0.0.1:11434/api/chat",
            )
            .unwrap(),
        )
    };
    let core = SageCore::new(CoreConfig::for_test(profile.path()), provider).unwrap();
    if let Some(package) = signed_package {
        #[cfg(feature = "qwen35-worker-generate")]
        {
            core.unlock_storage().await.unwrap();
            let view = core
                .model_configuration()
                .import_native_package(package.into(), 0)
                .await
                .unwrap();
            assert_eq!(
                view.selection,
                crate::model_configuration::Selection::NativePackage
            );
        }
        #[cfg(not(feature = "qwen35-worker-generate"))]
        panic!("Native test model requires qwen35-worker-generate: {package:?}");
    }
    let mut events = core.events().subscribe();
    let selection = if std::env::var_os("SAGE_LOCAL_ONLY_USE_CURRENT").is_some() {
        Some(current_document_adapter(&core, document.clone()).await)
    } else {
        None
    };
    let request = if selection.is_some() {
        String::from(
            "Hey Sage, work completely offline and summarize this document, including the monthly cost and termination notice.",
        )
    } else {
        format!(
            "Don't send anything to the cloud. Read \"{}\" and explain the monthly cost and termination notice.",
            document.display()
        )
    };
    let id = core.submit_task(request).await.unwrap();
    let (task, reviews) = tokio::time::timeout(Duration::from_secs(120), async {
        let mut reviews = 0;
        let mut last = None;
        loop {
            let task = core.get_task(id).await.unwrap();
            if last != Some(task.status) {
                eprintln!("fixture status {:?}, action states {:?}", task.status,
                    task.current_actions().map(|(_, state)| state.status).collect::<Vec<_>>());
                last = Some(task.status);
            }
            if !task.status.is_active() { return (task, reviews); }
            if let Ok(Ok(event)) = tokio::time::timeout(Duration::from_millis(100), events.recv()).await
                && event.task_id == Some(id) {
                eprintln!("fixture event {:?}", event.kind);
                match event.kind {
                    CoreEventKind::ApprovalRequested { approval_id, action_id, digest, explanation, .. } => {
                        assert!(explanation.contains(document.to_str().unwrap()));
                        assert!(matches!(&core.get_task(id).await.unwrap().actions[&action_id].proposal.action, Action::ReadFile { path, .. } if path == &document));
                        core.resolve_approval(approval_id, id, action_id, &digest, ApprovalResolution::Approved {
                            native_authentication_satisfied:false,
                        }).await.unwrap();
                        reviews += 1;
                    }
                    CoreEventKind::QuestionRequested { question, .. } => panic!("Unexpected local read question {question}"),
                    _ => {}
                }
            }
        }
    }).await.unwrap();
    if let Some(path) = std::env::var_os("SAGE_LOCAL_ONLY_TEST_RESULT") {
        std::fs::write(path, serde_json::to_vec_pretty(&task).unwrap()).unwrap();
    }
    assert_eq!(
        task.status,
        TaskStatus::Succeeded,
        "{:?}",
        task.final_outcome
    );
    assert_eq!(reviews, 1);
    let [read] = task.tool_results.as_slice() else {
        panic!("expected one verified document read");
    };
    assert_eq!(read.verdict, Verdict::Confirmed);
    if !plain {
        assert_eq!(read.output["complete"], true);
    }
    let answer = task.final_outcome.unwrap();
    assert!(
        answer.contains("240")
            && answer.contains("37")
            && answer.contains("Either party")
            && !answer.to_lowercase().contains("both parties")
            && answer.contains(filename),
        "{answer}"
    );
    if let Some((session, reads)) = selection {
        assert!(reads.load(Ordering::SeqCst) > 0);
        core.adapters.disconnect(&session).await;
    }
}

#[cfg(target_os = "macos")]
async fn current_document_adapter(core: &SageCore, path: PathBuf) -> (String, Arc<AtomicUsize>) {
    use crate::execution::bridge::AdapterEndpoint;
    use sage_protocol::sage::ipc::v2 as wire;
    use tokio::sync::{mpsc, watch};
    let session = uuid::Uuid::new_v4().to_string();
    let (requests, mut incoming) = mpsc::channel(8);
    let (terminate, _) = watch::channel(false);
    core.adapters
        .register(
            "native",
            &session,
            wire::ClientKind::Macos as i32,
            AdapterEndpoint {
                requests,
                cancellations: None,
                terminate,
            },
            &[],
        )
        .await
        .unwrap();
    let bridge = core.adapters.clone();
    let adapter_session = session.clone();
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    tokio::spawn(async move {
        while let Some(request) = incoming.recv().await {
            let output = match request.operation.as_str() {
                "reference" => {
                    assert!(request.grant.is_none());
                    let payload: serde_json::Value = serde_json::from_str(&request.json).unwrap();
                    assert_eq!(payload["reference_kind"], "file");
                    assert_eq!(payload["include_page_text"], false);
                    assert!(payload.get("highlight_query").is_none());
                    count.fetch_add(1, Ordering::SeqCst);
                    json!({"available":true,"active_application":"com.apple.finder","current_resource":path})
                }
                "readiness" => json!({"accessibility_allowed":false}),
                operation => panic!("Unexpected native operation {operation}"),
            };
            bridge
                .complete(
                    &adapter_session,
                    wire::AdapterResult {
                        request_id: request.request_id,
                        success: true,
                        json: output.to_string(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
    });
    (session, reads)
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn offline_search_skips_provider_folders_and_aliases_inside_the_reviewed_root() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let managed = root.join("Library/CloudStorage");
    std::fs::create_dir_all(&managed).unwrap();
    std::fs::write(managed.join("private.txt"), "search-signal").unwrap();
    let public = root.join("available.txt");
    std::fs::write(&public, "search-signal").unwrap();
    let alias = root.join("shortcut.txt");
    std::os::unix::fs::symlink(managed.join("private.txt"), &alias).unwrap();

    super::files::scope(true, async {
        let alias = alias.clone();
        crate::execution::io::bounded_read(move |_| {
            assert!(super::files::active());
            assert!(crate::execution::files::PinnedPath::open(&alias).is_err());
            Ok(())
        })
        .await?;
        let found =
            crate::execution::search::inspect(None, root.clone(), "search-signal".into(), 16, None)
                .await?;
        assert!(!found.complete && found.skipped_entries > 0);
        let paths: Vec<_> = found.results.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, ["available.txt"]);
        Ok(())
    })
    .await
    .unwrap();
    assert!(!super::files::active());
    assert!(std::fs::read(alias).is_ok());
}
