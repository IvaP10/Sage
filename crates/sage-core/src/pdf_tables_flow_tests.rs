use std::{fs, sync::Arc, time::Duration as StdDuration};

use sage_protocol::sage::ipc::v2 as wire;
use serde_json::json;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::*;
use crate::{
    SageCore,
    config::CoreConfig,
    contracts::Verdict,
    domain::{ExpectedOutcome, TaskStatus},
    engine::ApprovalResolution,
    events::CoreEventKind,
    execution::bridge::AdapterEndpoint,
};

#[tokio::test]
async fn pdf_tables_review_fences_replaced_input_and_occupied_destination() {
    let data = tempfile::tempdir().unwrap();
    let root = data.path().canonicalize().unwrap();
    let source = root.join("Survey.pdf");
    let output = root.join("Survey Tables.xlsx");
    fs::write(&source, b"%PDF-1.4\n% synthetic review fixture A\n").unwrap();
    let mut proposal = ActionProposal {
        id: Uuid::new_v4(),
        task_id: Uuid::new_v4(),
        action: Action::ExportPdfTables {
            source: Some(source.clone()),
            destination: None,
        },
        target_resource: String::new(),
        expected_outcome: ExpectedOutcome::UserAnswered,
        provenance: Provenance::model(vec![]),
        metadata: Default::default(),
    };
    let resolver = ResourceResolver::new(vec![]).unwrap();
    let (_profile, core) = crate::preparation::tests::core();
    let bridge = &core.adapters;
    prepare(bridge, &resolver, &mut proposal).await.unwrap();
    let review = Review::from_proposal(&proposal).unwrap();
    assert_eq!(review.destination, output);
    assert!(
        preview(&proposal)
            .unwrap()
            .contains(output.to_str().unwrap())
    );
    refresh(bridge, &resolver, &proposal).await.unwrap();

    fs::write(&output, b"existing workbook").unwrap();
    assert!(refresh(bridge, &resolver, &proposal).await.is_err());
    assert_eq!(fs::read(&output).unwrap(), b"existing workbook");
    fs::remove_file(&output).unwrap();
    let other = root.join("Replacement.pdf");
    fs::write(&other, b"%PDF-1.4\n% synthetic review fixture B\n").unwrap();
    fs::rename(other, &source).unwrap();
    assert!(refresh(bridge, &resolver, &proposal).await.is_err());
    assert!(!output.exists());
}

#[tokio::test]
#[ignore = "requires the local 2B, signed document helpers and a deterministic PDF fixture"]
async fn selected_pdf_tables_export_with_the_local_2b_and_signed_workers() {
    let model = std::env::var("SAGE_PDF_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let provider = Arc::new(
        crate::openai_provider::OpenAIResponsesProvider::configured(
            crate::secrets::SecretBytes::new(Vec::new()),
            model,
            "http://127.0.0.1:11434/api/chat",
        )
        .unwrap(),
    );
    let profile = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let root = files.path().canonicalize().unwrap();
    let source = root.join("Field Surveys.pdf");
    let workbook = root.join("Field Surveys Tables.xlsx");
    fs::copy(
        std::env::var_os("SAGE_PDF_TABLES_TEST_SOURCE").unwrap(),
        &source,
    )
    .unwrap();
    let expected = std::env::var_os("SAGE_PDF_TABLES_TEST_COVERAGE").map_or_else(
        || Coverage {
            pages: 200,
            text_layer_tables: 198,
            ocr_tables: 2,
            ..Coverage::default()
        },
        |path| serde_json::from_slice(&fs::read(path).unwrap()).unwrap(),
    );
    assert!(expected.is_valid());
    let source_digest = hash(&fs::read(&source).unwrap());
    let core = SageCore::new(CoreConfig::for_test(profile.path()), provider).unwrap();
    let session = Uuid::new_v4().to_string();
    let (requests, mut requests_rx) = mpsc::channel(8);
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
                crate::pdf_navigation::FEATURE.into(),
                "native_readiness_v1".into(),
            ],
        )
        .await
        .unwrap();
    let mut native = {
        let bridge = core.adapters.clone();
        let source = source.clone();
        tokio::spawn(async move {
            let mut resolves = 0u8;
            while let Some(request) = requests_rx.recv().await {
                let response = match request.operation.as_str() {
                    "readiness" => json!({"accessibility_allowed":true}),
                    crate::pdf_navigation::RESOLVE => {
                        assert!(request.grant.is_none());
                        resolves += 1;
                        json!({"path":source})
                    }
                    operation => panic!("Unexpected display or native operation {operation}"),
                };
                bridge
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
                if resolves == 2 {
                    return resolves;
                }
            }
            resolves
        })
    };
    let mut events = core.events().subscribe();
    let task_id = core
        .submit_task(format!(
            "Extract all the tables from this {}-page PDF into Excel.",
            expected.pages
        ))
        .await
        .unwrap();
    let (action_id, approval_digest, approval_id) =
        tokio::time::timeout(StdDuration::from_secs(90), async {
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
                    assert!(explanation.contains(source.to_str().unwrap()));
                    assert!(explanation.contains(workbook.to_str().unwrap()));
                    assert!(!workbook.exists());
                    break (action_id, digest, approval_id);
                }
                let task = core.get_task(task_id).await.unwrap();
                assert!(task.status.is_active(), "{:?}", task.final_outcome);
            }
        })
        .await
        .unwrap();
    core.resolve_approval(
        approval_id,
        task_id,
        action_id,
        &approval_digest,
        ApprovalResolution::Approved {
            native_authentication_satisfied: false,
        },
    )
    .await
    .unwrap();
    let task = tokio::time::timeout(StdDuration::from_secs(225), async {
        loop {
            let task = core.get_task(task_id).await.unwrap();
            if !task.status.is_active() {
                break task;
            }
            events.recv().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(
        task.status,
        TaskStatus::Succeeded,
        "{:?}",
        task.final_outcome
    );
    assert_eq!(task.actions.len(), 1);
    let [result] = task.tool_results.as_slice() else {
        panic!("One verified result expected")
    };
    assert_eq!(result.verdict, Verdict::Confirmed, "{}", result.summary);
    assert_eq!(result.tool, "export_pdf_tables");
    assert_eq!(result.output["source_sha256"], source_digest);
    let bytes = fs::read(&workbook).unwrap();
    assert_eq!(result.output["path"], json!(workbook));
    assert_eq!(result.output["sha256"], hash(&bytes));
    let coverage: Coverage = serde_json::from_value(result.output["coverage"].clone()).unwrap();
    assert_eq!(coverage, expected);
    if expected.merged_ranges != 0 {
        assert!(
            result
                .summary
                .contains(&format!("Preserved {} merged", expected.merged_ranges))
        );
    }
    if expected.ocr_tables + expected.mixed_tables != 0 {
        assert!(result.summary.contains(&format!(
            "Check OCR text in {} tables",
            expected.ocr_tables + expected.mixed_tables
        )));
    }
    if expected.borderless_tables != 0 {
        assert!(result.summary.contains(&format!(
            "Check inferred columns in {} borderless tables",
            expected.borderless_tables
        )));
    }
    let draft = LocalStore::skill_draft(&task, "Export surveyed tables").unwrap();
    assert!(!draft.graph.nodes[0].proposal.metadata.contains_key(REVIEW));

    if let Some(evidence_path) = std::env::var_os("SAGE_PDF_TABLES_TEST_WORKBOOK") {
        use std::io::Write;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(evidence_path)
            .unwrap()
            .write_all(&bytes)
            .unwrap();
    }
    tokio::time::timeout(StdDuration::from_secs(3), async {
        loop {
            match core.undo_last_action(task_id, action_id).await {
                Ok(()) => break,
                Err(CoreError::PermissionRequired(reason))
                    if reason.starts_with("Wait for this task") =>
                {
                    tokio::time::sleep(StdDuration::from_millis(10)).await;
                }
                Err(error) => panic!("Workbook Undo failed: {error}"),
            }
        }
    })
    .await
    .unwrap();
    assert!(!workbook.exists());
    assert_eq!(hash(&fs::read(source).unwrap()), source_digest);
    assert_eq!(
        tokio::time::timeout(StdDuration::from_secs(3), &mut native)
            .await
            .unwrap()
            .unwrap(),
        2
    );
    println!(
        "The selected 2B proposed the exact export. The signed helpers verified {} table matrices and {} merged ranges. Undo removed only the generated workbook.",
        coverage.table_count(),
        coverage.merged_ranges,
    );
}
