use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use sage_protocol::sage::ipc::v2 as wire;
use tokio::{io::AsyncWriteExt, sync::mpsc};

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

const PHRASE: &str = "sampling method";
const PAGE: u32 = 7;
const SUBJECT: &str = "the authors explain how participants were randomly assigned";
const MISSING_SUBJECT: &str = "the authors describe measuring seawater acidity";
const MISSING_DETAIL: &str = "the authors explain how volunteers were divided by household income";

struct PdfPlan(Action);

#[async_trait]
impl ModelProvider for PdfPlan {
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
        if let [result] = context.results.as_slice() {
            assert_eq!(result.tool, "show_pdf_match");
            assert_eq!(result.verdict, Verdict::Confirmed);
            assert_eq!(result.output, json!({"page":PAGE}));
            return Ok(ModelTurn::Answer(format!(
                "I highlighted the match on page {PAGE}."
            )));
        }
        assert!(context.results.is_empty());
        assert!(
            context
                .planning
                .available_tools
                .iter()
                .any(|tool| tool.name == "show_pdf_match")
        );
        Ok(ModelTurn::Actions(ActionGraph {
            goal: "Find and show the reviewed passage".into(),
            nodes: vec![ActionNode {
                proposal: ActionProposal {
                    id: Uuid::new_v4(),
                    task_id: context.planning.task_id,
                    action: self.0.clone(),
                    target_resource: "untrusted path hint".into(),
                    expected_outcome: ExpectedOutcome::UserAnswered,
                    provenance: Provenance::model(vec![]),
                    metadata: Default::default(),
                },
                depends_on: Default::default(),
            }],
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    Explicit,
    Foreground,
    ChangedForeground,
    ReplacementBeforeApproval,
    ReplacementAfterDispatch,
    WrongPage,
    WrongView,
    Unsent,
    Denied,
    Subject,
    SubjectMissing,
    SubjectMissingDetail,
    SubjectDenied,
    ScanLiteral,
    ScanLaterText,
    ScanSubject,
    ScanMissing,
    ScanWrongDigest,
}

impl Case {
    fn foreground(self) -> bool {
        self.semantic() || matches!(self, Self::Foreground | Self::ChangedForeground)
    }

    fn semantic(self) -> bool {
        matches!(
            self,
            Self::Subject
                | Self::SubjectMissing
                | Self::SubjectMissingDetail
                | Self::SubjectDenied
                | Self::ScanSubject
        )
    }

    fn scan_enabled(self) -> bool {
        matches!(
            self,
            Self::ScanLiteral
                | Self::ScanLaterText
                | Self::ScanSubject
                | Self::ScanMissing
                | Self::ScanWrongDigest
        )
    }

    fn recognized_text(self) -> bool {
        matches!(
            self,
            Self::ScanLiteral | Self::ScanSubject | Self::ScanWrongDigest
        )
    }

    fn occurrence(self) -> u32 {
        match self {
            Self::ScanLiteral | Self::ScanWrongDigest => 2,
            Self::ScanLaterText => 4,
            _ => 1,
        }
    }

    fn query(self) -> &'static str {
        match self {
            Self::SubjectMissing => MISSING_SUBJECT,
            Self::SubjectMissingDetail => MISSING_DETAIL,
            Self::Subject | Self::SubjectDenied | Self::ScanSubject => SUBJECT,
            Self::ScanMissing => "unrelated butterfly migration",
            _ => PHRASE,
        }
    }

    fn page(self) -> u32 {
        match self {
            Self::ScanLiteral | Self::ScanSubject | Self::ScanWrongDigest => 2,
            Self::ScanLaterText => 3,
            _ if self.semantic() => 1,
            _ => PAGE,
        }
    }

    fn denies(self) -> bool {
        matches!(self, Self::Denied | Self::SubjectDenied)
    }

    fn dispatch(self) -> bool {
        !matches!(
            self,
            Self::ChangedForeground
                | Self::ReplacementBeforeApproval
                | Self::Denied
                | Self::SubjectMissing
                | Self::SubjectMissingDetail
                | Self::SubjectDenied
                | Self::ScanMissing
        )
    }

    fn confirm(self) -> bool {
        matches!(
            self,
            Self::Explicit
                | Self::Foreground
                | Self::Subject
                | Self::ScanLiteral
                | Self::ScanLaterText
                | Self::ScanSubject
        )
    }
}

#[derive(Default)]
struct Counters {
    resolves: AtomicUsize,
    dispatches: AtomicUsize,
    observations: AtomicUsize,
}

#[tokio::test]
async fn pdf_navigation_requires_one_exact_review_and_a_distinct_visible_readback() {
    for case in [
        Case::Explicit,
        Case::Foreground,
        Case::WrongPage,
        Case::WrongView,
        Case::Unsent,
    ] {
        exercise(case, None).await;
    }
}

#[tokio::test]
async fn pdf_navigation_rejects_replaced_files_a_changed_selection_and_denied_reviews() {
    for case in [
        Case::ReplacementBeforeApproval,
        Case::ReplacementAfterDispatch,
        Case::ChangedForeground,
        Case::Denied,
        Case::SubjectDenied,
    ] {
        exercise(case, None).await;
    }
}

#[tokio::test]
#[ignore = "requires the selected 2B Ollama model; the native viewer is simulated"]
async fn local_2b_can_propose_a_reviewed_pdf_highlight() {
    let provider = local_2b();
    for case in [Case::Explicit, Case::Foreground] {
        exercise(case, Some(provider.clone())).await;
    }
}

#[tokio::test]
#[ignore = "requires the selected 2B Ollama model, the signed PDF reader and the headless PDFKit matcher"]
async fn local_2b_finds_a_reviewed_pdf_passage_by_subject() {
    let provider = local_2b();
    for case in [
        Case::Subject,
        Case::SubjectMissing,
        Case::SubjectMissingDetail,
    ] {
        exercise(case, Some(provider.clone())).await;
    }
    println!(
        "The local 2B selected a methodological passage from the approved text layer and reported an absent subject without dispatching the viewer."
    );
}

#[tokio::test]
#[ignore = "requires the signed PDF helpers, isolated scan fixtures and selected local Ollama 2B"]
async fn local_2b_navigates_scanned_passages_and_mixed_pdf_occurrences() {
    let provider = local_2b();
    for case in [Case::ScanLiteral, Case::ScanLaterText, Case::ScanSubject] {
        exercise(case, Some(provider.clone())).await;
    }
    exercise(Case::ScanMissing, None).await;
    exercise(Case::ScanWrongDigest, None).await;
}

fn local_2b() -> Arc<dyn ModelProvider> {
    let model = std::env::var("SAGE_PDF_TEST_MODEL").unwrap();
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

async fn match_headlessly(input: &Value) -> Value {
    let matcher = std::env::var_os("SAGE_PDF_HEADLESS_MATCHER").unwrap();
    let mut child = tokio::process::Command::new(matcher)
        .arg("--match-reviewed-passage")
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .await
        .unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(
        output.status.success(),
        "The native matcher could not locate the selected excerpt"
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn replace_pdf_fixture(path: &Path) {
    let replacement = path.with_extension("replacement");
    fs::write(&replacement, b"%PDF-1.4\n% same-size synthetic fixture B\n").unwrap();
    fs::rename(replacement, path).unwrap();
}

struct ApprovedStep {
    id: Uuid,
    task_id: Uuid,
    digest: String,
}

async fn exercise(case: Case, provider: Option<Arc<dyn ModelProvider>>) {
    let data = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let root = files.path().canonicalize().unwrap();
    let path = root.join("Charts and Results.PDF");
    let other_path = root.join("Another Study.pdf");
    let contents = if case.scan_enabled() {
        fs::read(std::env::var_os("SAGE_PDF_SCAN_TEST_FIXTURE").unwrap()).unwrap()
    } else if case.semantic() {
        crate::document_set::tests::pdf_fixture(
            "The introduction lists group assignment as a subject discussed elsewhere.",
            "An independent computer algorithm randomly assigned volunteers in blocks of eight.",
        )
    } else {
        b"%PDF-1.4\n% same-size synthetic fixture A\n".to_vec()
    };
    fs::write(&path, &contents).unwrap();
    fs::write(&other_path, &contents).unwrap();
    let selected = (!case.foreground()).then(|| path.clone());
    let action = Action::ShowPdfMatch {
        path: selected.clone(),
        query: case.query().into(),
        occurrence: case.occurrence(),
        semantic: case.semantic(),
    };
    let real_model = provider.is_some();
    let core = SageCore::new(
        CoreConfig::for_test(data.path()),
        provider.unwrap_or_else(|| Arc::new(PdfPlan(action.clone()))),
    )
    .unwrap();
    let session = Uuid::new_v4().to_string();
    let (requests, mut requests_rx) = mpsc::channel(8);
    let (approved, mut approved_rx) = mpsc::channel::<ApprovedStep>(1);
    let mut features = vec![
        FEATURE.into(),
        PASSAGE_FEATURE.into(),
        "native_readiness_v1".into(),
    ];
    if case.scan_enabled() {
        features.push(SCAN_FEATURE.into());
    }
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
            &features,
        )
        .await
        .unwrap();

    let counters = Arc::new(Counters::default());
    let worker = {
        let (path, counters, adapter) = (path.clone(), counters.clone(), core.adapters.clone());
        tokio::spawn(async move {
            let mut shown = None;
            let mut matcher_input = None;
            while let Some(request) = requests_rx.recv().await {
                let input: Value = serde_json::from_str(&request.json).unwrap();
                let mut reply = wire::AdapterResult {
                    request_id: request.request_id.clone(),
                    success: true,
                    ..Default::default()
                };
                let output = match request.operation.as_str() {
                    "readiness" => json!({"accessibility_allowed":true}),
                    "reference" => json!({"available":false}),
                    "application_identity" => {
                        assert_eq!(input["allow_missing"], true);
                        json!({"resolution":"not_found"})
                    }
                    RESOLVE => {
                        assert!(case.foreground());
                        assert_eq!(input, json!({}));
                        assert!(request.grant.is_none() && request.application_target.is_none());
                        let count = counters.resolves.fetch_add(1, Ordering::SeqCst);
                        assert!(count < 2, "Unexpected repeated foreground PDF lookup");
                        if case == Case::ChangedForeground && count == 1 {
                            json!({"path":other_path})
                        } else {
                            json!({"path":path})
                        }
                    }
                    "execute" => {
                        assert_eq!(counters.dispatches.fetch_add(1, Ordering::SeqCst), 0);
                        assert_eq!(input["action"], json!({"type":"show_pdf_match"}));
                        assert_eq!(
                            input.as_object().unwrap().len(),
                            2 + usize::from(case.semantic()) + usize::from(case.scan_enabled())
                        );
                        assert!(
                            request.application_target.is_none()
                                && request.browser_target.is_none()
                        );
                        let approved = approved_rx
                            .try_recv()
                            .expect("Dispatch requires an exact approval");
                        let grant = request
                            .grant
                            .as_ref()
                            .expect("Missing typed one-use PDF grant");
                        assert_eq!(grant.action_id, approved.id.to_string());
                        assert_eq!(grant.run_id, approved.task_id.to_string());
                        assert_eq!(grant.action_digest, approved.digest);
                        assert_eq!(grant.worker_session, session);
                        assert_eq!(grant.operations, ["observe", "control"]);
                        let text = input["review_json"].as_str().unwrap();
                        let review: Review = serde_json::from_str(text).unwrap();
                        assert_eq!(review.path, path);
                        assert_eq!(review.query, case.query());
                        assert_eq!(review.occurrence, case.occurrence());
                        assert_eq!(review.semantic, case.semantic());
                        assert_eq!(review.search_scans, case.scan_enabled());
                        assert_eq!(review.stamp, inspect(&path).unwrap());
                        if case.semantic() {
                            let passage = &input["semantic_passage"];
                            assert_eq!(passage["passage"]["page"], case.page());
                            assert!(
                                passage["passage"]["text"]
                                    .as_str()
                                    .unwrap()
                                    .contains("independent computer algorithm")
                            );
                            assert_eq!(
                                passage["source_sha256"],
                                format!("{:x}", Sha256::digest(&contents))
                            );
                        }
                        if case.scan_enabled() {
                            let located: LocatedMatch =
                                serde_json::from_value(input["located_match"].clone()).unwrap();
                            assert_eq!(located.page, case.page());
                            assert_eq!(
                                located.highlight_digest().is_some(),
                                case.recognized_text()
                            );
                            assert_eq!(
                                located.source_sha256,
                                format!("{:x}", Sha256::digest(&contents))
                            );
                            if case == Case::ScanSubject {
                                assert!(
                                    input["located_match"]["regions"].as_array().unwrap().len()
                                        >= 2
                                );
                            }
                        }
                        let match_digest = if case.semantic() || case.scan_enabled() {
                            let native_selection = match_headlessly(&input).await;
                            assert_eq!(native_selection["page"], case.page());
                            matcher_input = Some(input.clone());
                            if case.scan_enabled()
                                && let Some(root) = std::env::var_os("SAGE_PDF_SCAN_TEST_EVIDENCE")
                            {
                                let evidence = json!({"target":input,"native":native_selection});
                                fs::write(
                                    PathBuf::from(root).join(format!("{case:?}.json")),
                                    serde_json::to_vec_pretty(&evidence).unwrap(),
                                )
                                .unwrap();
                            }
                            if case == Case::ScanWrongDigest {
                                "0".repeat(64)
                            } else {
                                native_selection["match_sha256"]
                                    .as_str()
                                    .unwrap()
                                    .to_owned()
                            }
                        } else {
                            "a".repeat(64)
                        };
                        let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
                        assert_eq!(
                            grant.resource,
                            Some(wire::execution_grant::Resource::PdfNavigationReviewDigest(
                                digest.clone()
                            ))
                        );
                        let view_id = Uuid::new_v4();
                        let reply_fields = json!({"review_digest":digest,"view_id":view_id,
                            "page":case.page(),"match_sha256":match_digest});
                        shown = Some(reply_fields.clone());
                        reply.effect_state = if case == Case::Unsent {
                            wire::AdapterEffectState::NotDispatched
                        } else {
                            wire::AdapterEffectState::Dispatched
                        } as i32;
                        reply_fields
                    }
                    OBSERVE => {
                        assert!(request.grant.is_none() && request.application_target.is_none());
                        assert_eq!(counters.observations.fetch_add(1, Ordering::SeqCst), 0);
                        let mut displayed = shown.clone().expect("No window was dispatched");
                        assert_eq!(
                            input,
                            json!({"review_digest":displayed["review_digest"],"view_id":displayed["view_id"]})
                        );
                        if case == Case::ReplacementAfterDispatch {
                            replace_pdf_fixture(&path);
                        }
                        if case == Case::WrongPage {
                            displayed["page"] = json!(PAGE + 1);
                        }
                        if case == Case::WrongView {
                            displayed["view_id"] = json!(Uuid::new_v4());
                        }
                        if let Some(input) = &matcher_input {
                            let current = match_headlessly(input).await;
                            assert_eq!(displayed["page"], current["page"]);
                            assert_eq!(displayed["match_sha256"], current["match_sha256"]);
                        }
                        displayed["visible"] = json!(true);
                        displayed["highlighted"] = json!(true);
                        displayed
                    }
                    other => panic!("Unexpected native operation {other}"),
                };
                reply.json = output.to_string();
                assert!(adapter.complete(&session, reply).await.unwrap().is_none());
            }
        })
    };

    let mut events = core.events().subscribe();
    let request = if case.semantic() {
        format!("Find the part in this PDF where {}.", case.query())
    } else if case.foreground() {
        format!("Find \"{PHRASE}\" in this PDF and highlight the first match.")
    } else {
        let match_description = match case.occurrence() {
            2 => "the second match",
            4 => "match 4",
            _ => "the first match",
        };
        format!(
            "Find \"{}\" in \"{}\" and highlight {match_description}.",
            case.query(),
            path.display()
        )
    };
    let task_id = core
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
    let deadline = Duration::from_secs(if real_model { 100 } else { 10 });
    let (approval_id, action_id, digest) = tokio::time::timeout(deadline, async {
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
                let task = core.get_task(task_id).await.unwrap();
                let proposal = &task.actions[&action_id].proposal;
                assert_eq!(proposal.action, action);
                let reviewed = Review::from_proposal(proposal).unwrap();
                assert_eq!(reviewed.path, path);
                assert!(
                    explanation.contains(path.to_str().unwrap())
                        && explanation.contains(case.query())
                );
                assert_eq!(digest, crate::policy::approval_digest(proposal).unwrap());
                break (approval_id, action_id, digest);
            }
            let task = core.get_task(task_id).await.unwrap();
            assert!(
                task.status.is_active() && task.status != TaskStatus::WaitingForUser,
                "Expected a PDF approval for {case:?}: {:?}, {:?}",
                task.status,
                task.final_outcome
            );
        }
    })
    .await
    .unwrap();
    assert_eq!(
        counters.resolves.load(Ordering::SeqCst),
        usize::from(case.foreground())
    );
    assert_eq!(counters.dispatches.load(Ordering::SeqCst), 0);
    assert_eq!(counters.observations.load(Ordering::SeqCst), 0);
    let approve = ApprovalResolution::Approved {
        native_authentication_satisfied: false,
    };
    assert!(
        core.resolve_approval(approval_id, task_id, action_id, &"0".repeat(64), approve)
            .await
            .is_err()
    );
    if case == Case::ReplacementBeforeApproval {
        replace_pdf_fixture(&path);
    }
    approved
        .send(ApprovedStep {
            id: action_id,
            task_id,
            digest: digest.clone(),
        })
        .await
        .unwrap();
    core.resolve_approval(
        approval_id,
        task_id,
        action_id,
        &digest,
        if case.denies() {
            ApprovalResolution::Denied
        } else {
            approve
        },
    )
    .await
    .unwrap();

    let task = tokio::time::timeout(deadline, async {
        loop {
            let task = core.get_task(task_id).await.unwrap();
            if !task.status.is_active() {
                return task;
            }
            assert!(
                task.status != TaskStatus::WaitingForUser && task.actions.len() == 1,
                "Unexpected continuation for {case:?}: {:?}, {} actions",
                task.status,
                task.actions.len()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    if case.confirm() {
        assert_eq!(
            task.status,
            TaskStatus::Succeeded,
            "{:?}",
            task.final_outcome
        );
        assert_eq!(task.completed_count(), 1);
        let [result] = task.tool_results.as_slice() else {
            panic!("Only one exact PDF tool result is expected");
        };
        assert_eq!(result.verdict, Verdict::Confirmed);
        assert_eq!(result.tool, "show_pdf_match");
        let expected = if case.recognized_text() {
            json!({"page":case.page(),"recognized_text":true})
        } else {
            json!({"page":case.page()})
        };
        assert_eq!(result.output, expected);
    } else {
        assert_eq!(
            task.completed_count(),
            0,
            "{case:?}: {:?}",
            task.final_outcome
        );
        assert!(
            !task
                .tool_results
                .iter()
                .any(|result| result.verdict == Verdict::Confirmed)
        );
        if matches!(case, Case::SubjectMissing | Case::SubjectMissingDetail) {
            assert_eq!(
                task.status,
                TaskStatus::Failed,
                "{case:?}: {:?}",
                task.final_outcome
            );
            assert!(
                task.final_outcome
                    .as_deref()
                    .is_some_and(|summary| summary.contains("No matching passage")),
                "{case:?}: {:?}",
                task.final_outcome
            );
        }
        if case == Case::ScanMissing {
            assert_eq!(task.status, TaskStatus::Failed);
            assert!(
                task.final_outcome.as_deref().is_some_and(
                    |summary| summary.contains("The requested match could not be found")
                ),
                "{:?}",
                task.final_outcome
            );
        }
    }
    assert_eq!(
        counters.resolves.load(Ordering::SeqCst),
        usize::from(case.foreground()) * if case.denies() { 1 } else { 2 }
    );
    assert_eq!(
        counters.dispatches.load(Ordering::SeqCst),
        usize::from(case.dispatch())
    );
    assert_eq!(
        counters.observations.load(Ordering::SeqCst),
        usize::from(case.dispatch() && !matches!(case, Case::Unsent | Case::ScanWrongDigest))
    );
    worker.abort();
    let _ = worker.await;
}
