use super::*;
use crate::{
    SageCore,
    config::CoreConfig,
    contracts::Verdict,
    document_set::tests::pdf_fixture,
    domain::{ActionGraph, TaskStatus},
    engine::ApprovalResolution,
    events::CoreEventKind,
    execution::bridge::AdapterEndpoint,
    model::{
        ModelProvider, ModelRole, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext,
        TurnContext,
    },
};
use async_trait::async_trait;
use sage_protocol::sage::ipc::v2 as wire;
use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use uuid::Uuid;

const DIMENSIONS: [&str; 4] = ["methodologies", "datasets", "results", "limitations"];
#[derive(Clone)]
enum Response {
    Select,
    Invalid,
    Modify(PathBuf),
    Remote,
}

struct FixtureModel(Response);

#[async_trait]
impl ModelProvider for FixtureModel {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "document-review-fixture".into(),
            display_name: "Document fixture".into(),
            local: !matches!(self.0, Response::Remote),
            roles: vec![ModelRole::Reasoning],
        }
    }
    async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
        unreachable!()
    }
    async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
        Err(changed())
    }
    async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
        if let Some((schema, messages)) = content::structured_selection(&context)? {
            assert!(context.planning.available_tools.is_empty());
            assert!(context.destination.is_none());
            assert_eq!(schema["properties"]["ids"]["minItems"], 1);
            let user: Value =
                serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
            let matching = user["excerpts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|value| value["text"].as_str().unwrap().contains("seven days"))
                .unwrap()["id"]
                .as_u64()
                .unwrap();
            if let Response::Modify(path) = &self.0 {
                fs::write(
                    path,
                    "The report input changed after the model received the excerpt.",
                )
                .unwrap();
            }
            return Ok(ModelTurn::Answer(
                json!({"ids":[if matches!(self.0, Response::Invalid) { 99 } else { matching }]})
                    .to_string(),
            ));
        }
        let [tool] = context.planning.available_tools.as_slice() else {
            panic!("Expected one bound review tool")
        };
        assert_eq!(tool.name, TOOL);
        let review = &tool.input_schema["properties"]["review"]["const"];
        assert_eq!(review["dimensions"], json!(DIMENSIONS));
        crate::model::parse_turn(
            &json!({"goal":"Write a cited review", "answer":"", "actions":[
            {"kind":TOOL,"payload":{"review":review},"depends_on":[]}]})
            .to_string(),
            context.planning.task_id,
        )
    }
}

struct Collection {
    _folder: tempfile::TempDir,
    root: PathBuf,
    destination: PathBuf,
    expected: Vec<[String; 4]>,
    selected_in_finder: bool,
}

impl Collection {
    fn new(count: usize, pdf: bool) -> Self {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        let destination = root.join("Field Study Literature Review.md");
        let mut expected = Vec::new();
        for index in 1..=count {
            let method = [
                "Randomized crossover measurements.",
                "Matched control cohorts.",
                "Prospective panel surveys.",
                "Repeated bench experiments.",
            ][index % 4];
            let dataset = [
                "Four coastal weather stations.",
                "Six inland weather stations.",
                "Five mountain weather stations.",
            ][index % 3];
            let result = format!("The study recorded a {index} percent reduction in downtime.");
            let limit = if index == count {
                "The trial ran for only seven days, limiting long-term conclusions."
            } else {
                [
                    "Only one season was observed.",
                    "Sampling omitted weekend measurements.",
                ][index % 2]
            };
            let mut text =
                format!("Methodology: {method}\nDataset: {dataset}\nResults: {result}\n");
            if index != count {
                text.push_str("Limitations: ");
            }
            text.push_str(limit);
            if index == count {
                text.push_str("\nReaders can find supplementary diagrams in the archive.");
            }
            let bytes = if pdf {
                pdf_fixture(&format!("Field Study {index}"), &text)
            } else {
                text.into_bytes()
            };
            fs::write(
                root.join(format!(
                    "Field Study {index}.{}",
                    if pdf { "pdf" } else { "txt" }
                )),
                bytes,
            )
            .unwrap();
            expected.push([method.into(), dataset.into(), result, limit.into()]);
        }
        fs::write(root.join("photo.jpeg"), b"non-document attachment").unwrap();
        Self {
            _folder: folder,
            root,
            destination,
            expected,
            selected_in_finder: false,
        }
    }

    fn request(&self) -> String {
        let folder = if self.selected_in_finder {
            "this folder".into()
        } else {
            format!("folder \"{}\"", self.root.display())
        };
        format!(
            "Create a literature review of the {} research papers in {folder}, comparing their methodologies, datasets, results, and limitations. Save it to \"{}\".",
            self.expected.len(),
            self.destination.display()
        )
    }

    fn source(&self, index: usize, pdf: bool) -> PathBuf {
        self.root.join(format!(
            "Field Study {index}.{}",
            if pdf { "pdf" } else { "txt" }
        ))
    }
}

async fn run(
    core: &Arc<SageCore>,
    collection: &Collection,
    approval: ApprovalResolution,
    before_approval: impl FnOnce(),
) -> (Uuid, Task) {
    let mut events = core.events().subscribe();
    let id = core.submit_task(collection.request()).await.unwrap();
    let (approval_id, action_id, digest) = tokio::time::timeout(Duration::from_secs(36), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.task_id != Some(id) {
                continue;
            }
            if let CoreEventKind::ApprovalRequested {
                approval_id,
                action_id,
                digest,
                explanation,
                ..
            } = event.kind
            {
                assert!(explanation.contains(collection.destination.to_str().unwrap()));
                assert!(
                    explanation.contains(&format!("Read {} documents", collection.expected.len()))
                );
                for dimension in DIMENSIONS {
                    assert!(explanation.contains(dimension));
                }
                assert!(
                    explanation.contains(&format!("Field Study {}.", collection.expected.len()))
                );
                assert!(!collection.destination.exists());
                break (approval_id, action_id, digest);
            }
            let task = core.get_task(id).await.unwrap();
            assert!(
                task.status.is_active(),
                "Planning failed before approval: {:?}",
                task.final_outcome
            );
        }
    })
    .await
    .unwrap();
    before_approval();
    core.resolve_approval(approval_id, id, action_id, &digest, approval)
        .await
        .unwrap();
    let task = tokio::time::timeout(Duration::from_secs(160), async {
        loop {
            let task = core.get_task(id).await.unwrap();
            if !task.status.is_active() {
                break task;
            }
            events.recv().await.unwrap();
        }
    })
    .await
    .unwrap();
    (action_id, task)
}

fn approved() -> ApprovalResolution {
    ApprovalResolution::Approved {
        native_authentication_satisfied: false,
    }
}

fn validate_report(task: &Task, collection: &Collection, pdf: bool) -> String {
    assert_eq!(
        task.status,
        TaskStatus::Succeeded,
        "{:?}",
        task.final_outcome
    );
    let [verified] = task.tool_results.as_slice() else {
        panic!("Expected a single verified review")
    };
    assert_eq!(verified.verdict, Verdict::Confirmed);
    assert_eq!(verified.tool, TOOL);
    let artifact = fs::read_to_string(&collection.destination).unwrap();
    assert_eq!(verified.output["report_sha256"], hash(artifact.as_bytes()));
    assert_eq!(verified.output["dimensions"], 4);
    assert_eq!(verified.output["bytes"], artifact.len());
    let proofs = verified.output["sources"].as_array().unwrap();
    assert_eq!(proofs.len(), collection.expected.len());
    for (dimension, expected_name) in DIMENSIONS.iter().enumerate() {
        let heading = format!("## {expected_name}\n");
        let section = artifact
            .split_once(&heading)
            .unwrap_or_else(|| panic!("Missing {heading:?}"))
            .1
            .split("\n## ")
            .next()
            .unwrap();
        for (index, facts) in collection.expected.iter().enumerate() {
            let source = index + 1;
            let evidence = &facts[dimension];
            let line = section
                .lines()
                .find(|line| line.starts_with(&format!("- “{evidence}”")))
                .unwrap_or_else(|| {
                    panic!("Missing source {source} evidence {evidence:?} in {section}")
                });
            let location = if pdf { "page 1" } else { "paragraph 1" };
            assert!(
                line.contains(&format!("[S{source}] ({location})")),
                "{line}"
            );
        }
    }
    let sources = artifact.split_once("## Sources\n").unwrap().1;
    assert!(artifact.contains(&format!(
        "ranged from 1 [S1] to {} [S{}]",
        proofs.len(),
        proofs.len()
    )));
    assert_eq!(
        sources
            .lines()
            .filter(|line| line.starts_with("- [S"))
            .count(),
        proofs.len()
    );
    for (index, proof) in proofs.iter().enumerate() {
        let source = collection.source(index + 1, pdf);
        let digest = hash(&fs::read(&source).unwrap());
        assert_eq!(proof["sha256"], digest);
        assert_eq!(proof["citations"], 4);
        assert_eq!(proof["used_model"], index + 1 == proofs.len());
        assert!(sources.contains(&format!(
            "[S{}] {} · SHA-256 \x60{digest}\x60",
            index + 1,
            source.file_name().unwrap().to_str().unwrap()
        )));
    }
    artifact
}

async fn undo(
    core: &Arc<SageCore>,
    task_id: Uuid,
    action_id: Uuid,
    collection: &Collection,
    pdf: bool,
) {
    let hashes = (1..=collection.expected.len())
        .map(|i| {
            let path = collection.source(i, pdf);
            let digest = hash(&fs::read(&path).unwrap());
            (path, digest)
        })
        .collect::<Vec<_>>();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match core.undo_last_action(task_id, action_id).await {
                Ok(()) => break,
                Err(CoreError::PermissionRequired(reason))
                    if reason.starts_with("Wait for this task") =>
                {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                Err(error) => panic!("Review Undo failed: {error}"),
            }
        }
    })
    .await
    .unwrap();
    assert!(!collection.destination.exists());
    for (path, digest) in hashes {
        assert_eq!(hash(&fs::read(path).unwrap()), digest);
    }
    assert_eq!(
        fs::read(collection.root.join("photo.jpeg")).unwrap(),
        b"non-document attachment"
    );
}

#[tokio::test]
async fn a_review_uses_verified_excerpts_and_undo_removes_only_the_report() {
    let mut collection = Collection::new(4, false);
    collection.selected_in_finder = true;
    let profile = tempfile::tempdir().unwrap();
    let core = SageCore::new(
        CoreConfig::for_test(profile.path()),
        Arc::new(FixtureModel(Response::Select)),
    )
    .unwrap();
    let session = Uuid::new_v4().to_string();
    let (requests, mut received) = tokio::sync::mpsc::channel::<wire::AdapterRequest>(8);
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
            &[finder_selection::FEATURE.into()],
        )
        .await
        .unwrap();
    let observations = Arc::new(AtomicUsize::new(0));
    let adapter = core.adapters.clone();
    let counter = observations.clone();
    let folder = collection.root.clone();
    let finder = tokio::spawn(async move {
        while let Some(request) = received.recv().await {
            assert!(request.grant.is_none());
            let response = match request.operation.as_str() {
                finder_selection::OPERATION => {
                    counter.fetch_add(1, Ordering::SeqCst);
                    json!({"process_id":40,"paths":[folder]})
                }
                "reference" => json!({"available":false}),
                other => panic!("Unexpected native adapter request {other}"),
            };
            adapter
                .complete(
                    &session,
                    wire::AdapterResult {
                        request_id: request.request_id,
                        success: true,
                        json: response.to_string(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
    });
    let (action_id, task) = run(&core, &collection, approved(), || {}).await;
    assert_eq!(observations.load(Ordering::SeqCst), 2);
    finder.abort();
    validate_report(&task, &collection, false);
    undo(&core, task.id, action_id, &collection, false).await;
}

#[tokio::test]
async fn review_refuses_denial_replacement_and_unverified_model_selections() {
    for scenario in 0..6 {
        let collection = Collection::new(2, false);
        let profile = tempfile::tempdir().unwrap();
        let provider = match scenario {
            3 => Response::Invalid,
            4 => Response::Modify(collection.source(1, false)),
            5 => Response::Remote,
            _ => Response::Select,
        };
        let core = SageCore::new(
            CoreConfig::for_test(profile.path()),
            Arc::new(FixtureModel(provider)),
        )
        .unwrap();
        let approval = if scenario == 0 {
            ApprovalResolution::Denied
        } else {
            approved()
        };
        let (_, task) = run(&core, &collection, approval, || {
            if scenario == 1 {
                fs::write(
                    collection.source(1, false),
                    b"Replaced while asking for approval.",
                )
                .unwrap();
            }
            if scenario == 2 {
                fs::write(&collection.destination, b"Existing output must stay.").unwrap();
            }
        })
        .await;
        assert_ne!(task.status, TaskStatus::Succeeded, "{scenario}");
        assert!(
            task.tool_results
                .iter()
                .all(|result| result.verdict != Verdict::Confirmed)
        );
        if scenario == 2 {
            assert_eq!(
                fs::read(&collection.destination).unwrap(),
                b"Existing output must stay."
            );
        } else {
            assert!(!collection.destination.exists(), "{scenario}");
        }
    }
}

#[tokio::test]
#[ignore = "requires the selected local Qwen 2B and the signed packaged PDF worker"]
async fn local_2b_saves_a_review_with_evidence_from_forty_pdfs() {
    let model = std::env::var("SAGE_DOC_REVIEW_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let provider = crate::openai_provider::OpenAIResponsesProvider::configured(
        crate::secrets::SecretBytes::new(Vec::new()),
        model,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    let collection = Collection::new(40, true);
    let profile = tempfile::tempdir().unwrap();
    let core = SageCore::new(CoreConfig::for_test(profile.path()), Arc::new(provider)).unwrap();
    let (action_id, task) = run(&core, &collection, approved(), || {}).await;
    let report = validate_report(&task, &collection, true);
    let verified = task.tool_results[0].output.clone();
    undo(&core, task.id, action_id, &collection, true).await;
    if let Some(path) = std::env::var_os("SAGE_DOC_REVIEW_TEST_EVIDENCE") {
        let path = PathBuf::from(path);
        fs::write(path.join("literature-review.md"), report).unwrap();
        fs::write(
            path.join("review-readback.json"),
            serde_json::to_vec_pretty(&json!({
                "result":verified,"undo_preserved_all_sources":true,"task_answer":task.final_outcome
            }))
            .unwrap(),
        )
        .unwrap();
    }
}
