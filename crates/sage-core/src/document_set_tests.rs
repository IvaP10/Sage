use super::*;
use crate::{
    SageCore,
    config::CoreConfig,
    contracts::{Effect, ResourceScope},
    domain::TaskStatus,
    events::CoreEventKind,
    execution::bridge::AdapterEndpoint,
    model::{
        ModelProvider, ModelTurn, ProviderDescriptor, ReplanContext, TurnContext,
        UnconfiguredModelProvider,
    },
};
use async_trait::async_trait;
use sage_protocol::sage::ipc::v2 as wire;
use std::{
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

const PAPERS: [(&str, &str, u32); 5] = [
    ("1 Copper", "DUNE", 17),
    ("2 Granite", "MICA", 23),
    ("3 Harbor", "CEDAR", 9),
    ("4 Silver", "FLINT", 31),
    ("5 Willow", "REED", 14),
];

#[test]
fn file_sets_respect_explicit_counts_and_require_only_real_source_markers() {
    assert!(matches!(
        Request::parse("Analyze these five research papers and compare their contributions."),
        Some(Request::Finder(Some(5)))
    ));
    assert!(
        matches!(Request::parse("Compare \"/tmp/a.pdf\" and \"/tmp/b.pdf\"."), Some(Request::Paths(paths)) if paths.len() == 2)
    );
    assert!(Request::parse("Compare \"/tmp/a.pdf\" and \"/tmp/b.pdf\" byte for byte.").is_none());
    assert!(Request::parse("Explain the example \"Analyze these papers\".").is_none());
    assert!(!standalone_analysis(
        "Compare the selected reports and export the result."
    ));
    let evidence = EvidenceSet {
        results: Vec::new(),
        references: vec!["first".into(), "second".into()],
        incomplete: Vec::new(),
    };
    assert!(evidence.answer("[S1] compared to [S2].").is_ok());
    assert!(evidence.answer("A document [S1].").is_err());
    assert!(evidence.answer("[S1] compared to [S2]; see [S3].").is_err());
    assert!(evidence.answer("[S01] compared to [S2].").is_err());
}

#[tokio::test]
async fn a_document_read_requires_current_matching_source_bytes() {
    use sha2::{Digest, Sha256};
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().canonicalize().unwrap().join("research.txt");
    let content = b"Document evidence.";
    std::fs::write(&path, content).unwrap();
    let identity = PinnedPath::open(&path)
        .unwrap()
        .snapshot_identity()
        .unwrap()
        .unwrap();
    let mut receipt = ExecutionReceipt {
        executor: "native-os-executor".into(),
        summary: "fixture".into(),
        rollback: None,
        transient_data: json!({"source_bytes":content.len(),"source_sha256":format!("{:x}", Sha256::digest(content))}),
    };
    assert!(matches!(
        verify_read(&path, &identity, 1024, &receipt).await.unwrap(),
        Evidence::DocumentRead { .. }
    ));
    receipt.transient_data["source_sha256"] = json!("a".repeat(64));
    assert!(verify_read(&path, &identity, 1024, &receipt).await.is_err());
    receipt.transient_data["source_sha256"] = json!(format!("{:x}", Sha256::digest(content)));
    std::fs::write(&path, b"Same-length input!").unwrap();
    assert!(verify_read(&path, &identity, 1024, &receipt).await.is_err());
}

struct ComparisonPlan;

#[async_trait]
impl ModelProvider for ComparisonPlan {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "fixture-document-review".into(),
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
        if context.results.is_empty() {
            let tool = context
                .planning
                .available_tools
                .iter()
                .find(|tool| tool.name == TOOL)
                .unwrap();
            let sources = &tool.input_schema["properties"]["sources"]["const"];
            assert_eq!(*sources, json!({"source":"finder_selection"}));
            return crate::model::parse_turn(
                &json!({
                    "goal":"Read and compare the selected papers","answer":"",
                    "actions":[{"kind":TOOL,"payload":{"sources":sources},"depends_on":[]}]
                })
                .to_string(),
                context.planning.task_id,
            );
        }
        assert!(context.planning.available_tools.is_empty());
        assert_eq!(context.results.len(), PAPERS.len());
        let mut answer = Vec::new();
        for (index, (result, (_, name, percent))) in context.results.iter().zip(PAPERS).enumerate()
        {
            let citation = format!("[S{}]", index + 1);
            assert_eq!(result.output["citation"], citation);
            let excerpts: Vec<Excerpt> =
                serde_json::from_value(result.output["excerpts"].clone()).unwrap();
            let contribution = excerpts
                .iter()
                .find(|excerpt| excerpt.text.contains(name))
                .unwrap();
            assert_eq!(contribution.location, "page 1");
            assert!(contribution.text.contains(&percent.to_string()));
            answer.push(format!(
                "{name} improved delivery time by {percent}% {citation}."
            ));
        }
        answer.push(
            "FLINT recorded the largest improvement [S4]. CEDAR recorded the smallest [S3].".into(),
        );
        Ok(ModelTurn::Answer(answer.join("\n")))
    }
}

#[tokio::test]
#[ignore = "requires the signed macOS document worker; Finder selection is simulated"]
async fn five_verified_pdf_reads_join_before_one_comparison() {
    exercise(None).await;
}

#[tokio::test]
#[ignore = "requires the signed document worker and the selected Ollama 2B model; Finder selection is simulated"]
async fn local_2b_compares_five_verified_papers() {
    let model = std::env::var("SAGE_DOC_SET_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let provider = crate::openai_provider::OpenAIResponsesProvider::configured(
        crate::secrets::SecretBytes::new(Vec::new()),
        model,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    exercise(Some(Arc::new(provider))).await;
}

async fn exercise(provider: Option<Arc<dyn ModelProvider>>) {
    let fixture = tempfile::tempdir().unwrap();
    let profile = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let paths = PAPERS
        .iter()
        .map(|(name, code, percent)| {
            let path = root.join(format!("{name}.pdf"));
            let text =
                format!("Contribution: {code} shortened delivery time by {percent} percent.");
            std::fs::write(&path, pdf_fixture(&format!("{name} Field Study"), &text)).unwrap();
            path
        })
        .collect::<Vec<_>>();
    let real = provider.is_some();
    let core = SageCore::new(
        CoreConfig::for_test(profile.path()),
        provider.unwrap_or_else(|| Arc::new(ComparisonPlan)),
    )
    .unwrap();
    let session = Uuid::new_v4().to_string();
    let (requests, mut receiver) = tokio::sync::mpsc::channel(8);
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
    let selection_visits = Arc::new(AtomicUsize::new(0));
    let mock = {
        let (adapter, mut paths, visits) = (
            core.adapters.clone(),
            paths.clone(),
            selection_visits.clone(),
        );
        tokio::spawn(async move {
            while let Some(request) = receiver.recv().await {
                let value = match request.operation.as_str() {
                    finder_selection::OPERATION => {
                        assert!(request.grant.is_none());
                        assert!(visits.fetch_add(1, Ordering::SeqCst) < 2);
                        paths.rotate_right(2);
                        json!({"process_id":61,"paths":paths})
                    }
                    "reference" => json!({"available":false}),
                    "readiness" => json!({"accessibility_allowed":true}),
                    operation => panic!("Unexpected native operation {operation}"),
                };
                adapter
                    .complete(
                        &session,
                        wire::AdapterResult {
                            request_id: request.request_id,
                            success: true,
                            json: value.to_string(),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
        })
    };
    let mut events = core.events().subscribe();
    let id = core.submit_scoped(
        "Analyze these five research papers, extract their key contributions, and compare their reported improvement percentages. Include each study's codename.".into(),
        None, false, None, vec![ResourceScope { root, effects: [Effect::Read].into() }],
    ).await.unwrap();
    let mut active = BTreeSet::new();
    let mut peak = 0;
    let task = tokio::time::timeout(Duration::from_secs(if real { 180 } else { 60 }), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.task_id != Some(id) {
                continue;
            }
            match event.kind {
                CoreEventKind::ActionStarted { action_id, .. } => {
                    active.insert(action_id);
                    peak = peak.max(active.len());
                }
                CoreEventKind::ActionSucceeded { action_id, .. } => {
                    active.remove(&action_id);
                }
                CoreEventKind::ApprovalRequested { explanation, .. } => {
                    panic!("Unexpected review {explanation}")
                }
                _ => {}
            }
            let task = core.get_task(id).await.unwrap();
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
    .expect("The document comparison did not settle");
    assert_eq!(
        task.status,
        TaskStatus::Succeeded,
        "{:?}",
        task.final_outcome
    );
    assert_eq!(task.completed_count(), PAPERS.len());
    assert_eq!(selection_visits.load(Ordering::SeqCst), 2);
    assert!(peak >= 2, "Scoped reads did not overlap");
    assert!(task.dependencies.values().all(BTreeSet::is_empty));
    for result in &task.tool_results {
        assert_eq!(result.verdict, Verdict::Confirmed);
        assert_eq!(result.output["document_format"], "pdf");
        assert_eq!(result.output["complete"], true);
    }
    let answer = task.final_outcome.unwrap();
    assert!(answer.contains("Sources"), "{answer}");
    for (index, (_, code, percent)) in PAPERS.iter().enumerate() {
        let marker = format!("[S{}]", index + 1);
        assert!(
            answer.lines().any(|line| line.contains(code)
                && line.contains(&percent.to_string())
                && line.contains(&marker)),
            "Incorrect or ungrounded comparison for {code}\n{answer}"
        );
    }
    if real {
        let (_, analysis) = answer.split_once("\n\n").unwrap();
        let (comparison, _) = analysis.split_once("\n\nSources").unwrap();
        assert!(
            comparison.contains("FLINT")
                && comparison.contains("31")
                && comparison.contains("CEDAR")
                && comparison.contains('9'),
            "The local model missed the measured endpoints in its comparison:\n{answer}"
        );
        println!("{answer}");
    }
    mock.abort();
}

pub(crate) fn pdf_fixture(title: &str, text: &str) -> Vec<u8> {
    let lines = std::iter::once(title).chain(text.lines()).map(|line| {
        let escaped = line.replace('\\', "\\\\").replace('(', "\\(").replace(')', "\\)");
        format!("({escaped}) Tj")
    }).collect::<Vec<_>>().join(" T* ");
    let stream = format!("BT /F1 12 Tf 18 TL 50 730 Td {lines} ET\n");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
    ];
    let mut output = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.into_iter().enumerate() {
        offsets.push(output.len());
        writeln!(output, "{} 0 obj\n{object}\nendobj", index + 1).unwrap();
    }
    let xref = output.len();
    writeln!(output, "xref\n0 6\n0000000000 65535 f ").unwrap();
    for offset in offsets {
        writeln!(output, "{offset:010} 00000 n ").unwrap();
    }
    writeln!(
        output,
        "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
    )
    .unwrap();
    output
}
