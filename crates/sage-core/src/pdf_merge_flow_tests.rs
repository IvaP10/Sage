use std::{
    fs,
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use serde_json::json;
use zeroize::Zeroizing;

use super::{MERGE_TOOL, Review, VerifiedPdf, hash, worker};
use crate::{
    CoreError, SageCore,
    config::CoreConfig,
    contracts::Verdict,
    domain::{Action, TaskStatus},
    engine::ApprovalResolution,
    events::CoreEventKind,
};

#[tokio::test]
#[ignore = "requires both signed macOS PDF helpers, synthetic PDFs and the local Ollama 2B model"]
async fn local_2b_merges_existing_pdfs_in_requested_order_and_undoes_the_output() {
    assert!(worker::merge_is_available());
    let fixture = PathBuf::from(std::env::var_os("SAGE_PDF_MERGE_TEST_DIR").unwrap());
    let profile = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let workspace = workspace.path().canonicalize().unwrap();
    let paths = ["Zeta section.pdf", "Alpha section.pdf"].map(|file| {
        let path = workspace.join(file);
        fs::copy(fixture.join(file), &path).unwrap();
        path
    });
    let mut originals = paths
        .iter()
        .map(|path| Zeroizing::new(fs::read(path).unwrap()))
        .collect::<Vec<_>>();
    let destination = workspace.join("Ordered sections.pdf");
    let model = std::env::var("SAGE_PDF_MERGE_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let provider = crate::openai_provider::OpenAIResponsesProvider::configured(
        crate::secrets::SecretBytes::new(Vec::new()),
        model,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    let core = SageCore::new(CoreConfig::for_test(profile.path()), Arc::new(provider)).unwrap();
    let mut events = core.events().subscribe();
    let id = core
        .submit_task(format!(
            "Merge the PDFs \"{}\", followed by \"{}\" into \"{}\".",
            paths[0].display(),
            paths[1].display(),
            destination.display(),
        ))
        .await
        .unwrap();

    let mut approval = None;
    let task = tokio::time::timeout(Duration::from_secs(130), async {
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
                assert!(
                    approval.is_none(),
                    "Expected just the ordered merge approval"
                );
                let proposal = &task.actions[&action_id].proposal;
                assert_eq!(
                    proposal.action,
                    Action::MergePdfDocuments {
                        documents: paths.to_vec(),
                        destination: destination.clone(),
                    }
                );
                let review = Review::from_proposal(proposal).unwrap();
                assert!(review.sources.iter().map(|source| &source.path).eq(&paths));
                assert!(!destination.exists());
                assert!(explanation.contains(destination.to_str().unwrap()));
                let first = explanation.find(paths[0].to_str().unwrap()).unwrap();
                let second = explanation.find(paths[1].to_str().unwrap()).unwrap();
                assert!(first < second);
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
                approval =
                    Some(json!({"action_id": action_id, "review": explanation, "digest": digest}));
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
    .expect("The merge did not settle");
    assert_eq!(
        task.status,
        TaskStatus::Succeeded,
        "{:#?}",
        task.final_outcome
    );
    let [result] = task.tool_results.as_slice() else {
        panic!("Expected one confirmed merge")
    };
    assert_eq!(result.tool, MERGE_TOOL);
    assert_eq!(result.verdict, Verdict::Confirmed);
    let output =
        VerifiedPdf::from_verified(&task.actions[&result.action_id].proposal, &result.output)
            .unwrap();
    output.verify_current(&AtomicBool::new(false)).unwrap();
    assert_eq!(
        output.source_page_counts.as_deref(),
        Some([3, 2].as_slice())
    );
    assert_eq!(output.page_count, 5);
    let saved = fs::read(&destination).unwrap();
    assert_eq!(hash(&saved), output.sha256);
    assert_eq!(
        worker::verify_merge(&originals, &saved).await.unwrap(),
        [3, 2]
    );
    originals.reverse();
    assert!(worker::verify_merge(&originals, &saved).await.is_err());
    originals.reverse();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match core.undo_last_action(id, result.action_id).await {
                Ok(()) => break,
                Err(CoreError::PermissionRequired(reason))
                    if reason.starts_with("Wait for this task") =>
                {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                Err(error) => panic!("Could not undo the merge: {error}"),
            }
        }
    })
    .await
    .unwrap();
    assert!(!destination.exists());
    for (path, expected) in paths.iter().zip(&originals) {
        assert_eq!(fs::read(path).unwrap().as_slice(), expected.as_slice());
    }
    if let Some(root) = std::env::var_os("SAGE_PDF_MERGE_TEST_EVIDENCE") {
        let root = PathBuf::from(root);
        fs::write(root.join("Ordered sections.pdf"), saved).unwrap();
        fs::write(
            root.join("broker.json"),
            serde_json::to_vec_pretty(&json!({
                "approval": approval,
                "verified_result": result.output,
                "answer": task.final_outcome,
                "reversed_sources_rejected": true,
                "undo_removed_output_and_sources_match": true,
                "source_hashes": originals.iter().map(|source| hash(source)).collect::<Vec<_>>(),
            }))
            .unwrap(),
        )
        .unwrap();
    }
}
