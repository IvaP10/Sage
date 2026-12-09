use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use chrono::Utc;
use sage_protocol::sage::ipc::v2 as wire;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::{
    SageCore,
    application_target::{ApplicationTarget, ApplicationTextEntryAnchor},
    config::CoreConfig,
    contracts::Verdict,
    domain::{Action, TaskStatus},
    engine::ApprovalResolution,
    events::CoreEventKind,
    execution::bridge::AdapterEndpoint,
};

#[test]
fn image_text_receipts_require_complete_bounded_lines_and_digest() {
    let valid = json!({
        "media_kind":"image_text","complete":true,"source_sha256":"a".repeat(64),
        "source_bytes":234,"line_count":2,"text":"First line\nSecond line"
    });
    assert!(super::validate_receipt(&valid).is_ok());
    for (key, value) in [
        ("complete", json!(false)),
        ("source_sha256", json!("forgotten")),
        ("line_count", json!(1)),
        ("text", json!("First line\n")),
        ("text", json!("First line\nSecond\u{0000}line")),
    ] {
        let mut bad = valid.clone();
        bad[key] = value;
        assert!(super::validate_receipt(&bad).is_err(), "{key}");
    }
}

#[test]
fn focused_insertion_accepts_only_current_verified_text_at_a_direct_dependency() {
    use crate::{
        contracts::{DataLabel, ToolResult},
        domain::{ActionStatus, Task},
        model::{ModelTurn, parse_turn},
        secrets::SecretBytes,
        storage::LocalStore,
    };
    let root = tempfile::tempdir().unwrap();
    let store = LocalStore::open_encrypted(
        &root.path().join("test.db"),
        &SecretBytes::new(vec![31; 32]),
    )
    .unwrap();
    let mut task = Task::new("Insert text from the approved local image");
    let mut serialized = json!({"goal":"Insert recognized text","answer":"","actions":[
        {"kind":"read_image_text","payload":{"path":"/tmp/image.png"},"depends_on":[]},
        {"kind":"type_text","payload":{"application":"Editor","text":{"from_action":0},"selector":null,"sensitive":false},"depends_on":[0]}
    ]});
    let ModelTurn::Actions(graph) = parse_turn(&serialized.to_string(), task.id).unwrap() else {
        panic!("Expected a two-step plan");
    };
    let [source, sink] = [graph.nodes[0].proposal.id, graph.nodes[1].proposal.id];
    task.install_plan(graph).unwrap();
    serialized["actions"][1]["depends_on"] = json!([]);
    assert!(parse_turn(&serialized.to_string(), task.id).is_err());
    let task_id = task.id;
    let artifact = |body: &str, complete: bool| {
        json!({"complete":complete,"artifact_ref":store.save_artifact(task_id,body.as_bytes()).unwrap(),
               "artifact_sha256":format!("{:x}",Sha256::digest(body)),"artifact_bytes":body.len()})
    };
    let body = "First line 🧪\nSecond line";
    let label = DataLabel::private(task.id, source.to_string());
    let before = task.actions[&sink].proposal.clone();
    task.actions.get_mut(&source).unwrap().status = ActionStatus::Succeeded;
    task.tool_results.push(ToolResult {
        action_id: source,
        tool: "read_image_text".into(),
        verdict: Verdict::Confirmed,
        summary: "Recognized text".into(),
        output: artifact(body, true),
        label,
        observed_at: Utc::now(),
    });
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let prepared = crate::plan_bindings::materialize(&task, &before, &store, &cancelled).unwrap();
    assert!(matches!(&prepared.action,Action::TypeText {text,..} if text==body));
    assert!(crate::plan_bindings::validate_materialized(&before).is_err());
    assert!(crate::plan_bindings::validate_materialized(&prepared).is_ok());

    let followup = |id: Uuid| {
        let turn = json!({"goal":"Transfer the text from the completed read","answer":"","actions":[
            {"kind":"type_text","payload":{"application":"Editor","text":{"from_result":id},
                "selector":null,"sensitive":false},"depends_on":[]}
        ]});
        let ModelTurn::Actions(graph) = parse_turn(&turn.to_string(), task_id).unwrap() else {
            panic!("Expected an insertion plan");
        };
        graph
    };
    let followup_graph = followup(source);
    let wrong_source = followup(Uuid::new_v4());
    let followup_sink = followup_graph.nodes[0].proposal.id;
    assert!(task.clone().install_plan(followup_graph.clone()).is_err());
    assert!(task.append_plan(wrong_source).is_err());
    assert!(!task.actions.contains_key(&followup_sink));
    let mut unconfirmed = task.clone();
    unconfirmed.tool_results[0].verdict = Verdict::Uncertain;
    assert!(unconfirmed.append_plan(followup_graph.clone()).is_err());
    let mut outside_scope = task.clone();
    outside_scope.tool_results[0].label.scope_id = Uuid::new_v4();
    assert!(outside_scope.append_plan(followup_graph.clone()).is_err());
    task.append_plan(followup_graph).unwrap();
    assert_eq!(task.dependencies[&followup_sink], [source].into());
    let followup = crate::plan_bindings::materialize(
        &task,
        &task.actions[&followup_sink].proposal,
        &store,
        &cancelled,
    )
    .unwrap();
    assert!(matches!(&followup.action,Action::TypeText {text,..} if text==body));

    for output in [artifact(body, false), artifact(&"x".repeat(4097), true)] {
        task.tool_results[0].output = output;
        assert!(crate::plan_bindings::materialize(&task, &before, &store, &cancelled).is_err());
    }
}

fn headless_plan(native: &Path, original: &str, offset: u64, text: &str) -> Value {
    let mut child = Command::new(native)
        .arg("--plan")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            &serde_json::to_vec(&json!({
                "original":original,"offset":offset,"length":0,"text":text
            }))
            .unwrap(),
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
#[ignore = "requires selected Ollama 2B, the signed image-text helper, and an isolated native insertion fixture"]
async fn local_2b_copies_signed_image_text_into_the_reviewed_notes_field() {
    let root = tempfile::tempdir().unwrap();
    let source_root = tempfile::tempdir().unwrap();
    let image = source_root
        .path()
        .canonicalize()
        .unwrap()
        .join("Workshop diagram.png");
    let image_source = PathBuf::from(std::env::var_os("SAGE_IMAGE_TEXT_FIXTURE").unwrap());
    fs::copy(image_source, &image).unwrap();
    let expected_text =
        fs::read_to_string(std::env::var_os("SAGE_IMAGE_TEXT_EXPECTED").unwrap()).unwrap();
    let native = PathBuf::from(std::env::var_os("SAGE_IMAGE_TEXT_NATIVE_FIXTURE").unwrap());
    let target: ApplicationTarget = serde_json::from_slice(
        &fs::read(std::env::var_os("SAGE_IMAGE_TEXT_TARGET").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(target.identifier, "com.apple.Notes");
    target.validate().unwrap();
    let model = std::env::var("SAGE_IMAGE_TEXT_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let provider = crate::openai_provider::OpenAIResponsesProvider::configured(
        crate::secrets::SecretBytes::new(Vec::new()),
        model,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    let core = SageCore::new(CoreConfig::for_test(root.path()), Arc::new(provider)).unwrap();
    let session = Uuid::new_v4().to_string();
    let (requests, mut receiver) = mpsc::channel(8);
    core.adapters
        .register(
            "native",
            &session,
            wire::ClientKind::Macos as i32,
            AdapterEndpoint {
                requests,
                cancellations: None,
                terminate: watch::channel(false).0,
            },
            &[
                "native_readiness_v1".into(),
                "application_text_entry_v1".into(),
            ],
        )
        .await
        .unwrap();

    let approved = Arc::new(AtomicUsize::new(0));
    let dispatched = Arc::new(AtomicUsize::new(0));
    let verified = Arc::new(AtomicUsize::new(0));
    let original = "Workshop 🧪\n\nExisting checklist";
    let selection = "Workshop 🧪\n".encode_utf16().count() as u64;
    let requested_native_plan = headless_plan(&native, original, selection, &expected_text);
    assert_eq!(
        requested_native_plan["text"],
        format!("Workshop 🧪\n{expected_text}\nExisting checklist")
    );
    let anchor = ApplicationTextEntryAnchor {
        binding_id: Uuid::new_v4().to_string(),
        process_id: 42,
        control_id: "c".repeat(64),
        role: "text_area".into(),
        label: "Note body".into(),
        original_value_sha256: format!("{:x}", Sha256::digest(original)),
        expected_value_sha256: requested_native_plan["sha256"].as_str().unwrap().into(),
        selection_location: selection,
        selection_length: 0,
        expected_selection_location: requested_native_plan["caret"].as_u64().unwrap(),
        selection_edit: true,
        window_title: Some("Workshop note".into()),
    };
    let adapter = core.adapters.clone();
    let worker_anchor = anchor.clone();
    let worker_text = expected_text.clone();
    let worker_counters = (approved.clone(), dispatched.clone(), verified.clone());
    let worker = tokio::spawn(async move {
        while let Some(request) = receiver.recv().await {
            let payload: Value = serde_json::from_str(&request.json).unwrap();
            let mut reply = wire::AdapterResult {
                request_id: request.request_id,
                success: true,
                ..Default::default()
            };
            let response = match request.operation.as_str() {
                "readiness" => json!({"accessibility_allowed":true}),
                "reference" => json!({"available":false}),
                "application_identity" => {
                    assert!(
                        ["Notes", "com.apple.Notes"]
                            .contains(&payload["application"].as_str().unwrap())
                    );
                    reply.application_target = Some(target.to_wire());
                    json!({})
                }
                "prepare_application_text_entry" | "refresh_application_text_entry" => {
                    assert_eq!(payload["selection_edit"], true);
                    assert_eq!(payload["text"], worker_text);
                    if request.operation == "refresh_application_text_entry" {
                        assert_eq!(worker_counters.0.load(Ordering::SeqCst), 2);
                        assert_eq!(
                            payload["prior_anchor"],
                            serde_json::to_value(&worker_anchor).unwrap()
                        );
                    } else {
                        assert!(payload["prior_anchor"].is_null());
                        assert_eq!(worker_counters.0.load(Ordering::SeqCst), 1);
                    }
                    reply.application_target = Some(target.to_wire());
                    reply.observed_process_id = worker_anchor.process_id;
                    json!({"text_entry_anchor":worker_anchor})
                }
                "execute" => {
                    assert_eq!(worker_counters.0.load(Ordering::SeqCst), 2);
                    assert_eq!(worker_counters.1.fetch_add(1, Ordering::SeqCst), 0);
                    assert_eq!(payload["action"]["type"], "type_text");
                    assert_eq!(payload["action"]["text"], worker_text);
                    assert_eq!(
                        payload["application_text_entry_anchor"],
                        serde_json::to_value(&worker_anchor).unwrap()
                    );
                    let grant = request.grant.as_ref().unwrap();
                    assert_eq!(grant.worker_session, session);
                    reply.application_target = Some(target.to_wire());
                    reply.observed_process_id = worker_anchor.process_id;
                    reply.effect_state = wire::AdapterEffectState::Dispatched as i32;
                    json!({"control_id":worker_anchor.control_id,"value_sha256":worker_anchor.expected_value_sha256,
                        "selection_location":worker_anchor.expected_selection_location})
                }
                "observe_application_text_entry" => {
                    assert_eq!(worker_counters.1.load(Ordering::SeqCst), 1);
                    assert_eq!(worker_counters.2.fetch_add(1, Ordering::SeqCst), 0);
                    assert_eq!(payload["binding_id"], worker_anchor.binding_id);
                    reply.application_target = Some(target.to_wire());
                    reply.observed_process_id = worker_anchor.process_id;
                    json!({"control_id":worker_anchor.control_id,"role":worker_anchor.role,"label":worker_anchor.label,
                        "value_sha256":worker_anchor.expected_value_sha256,"selection_location":worker_anchor.expected_selection_location,
                        "selection_length":0,"observed_at":Utc::now().to_rfc3339()})
                }
                operation => panic!("Unexpected native operation {operation}"),
            };
            reply.json = response.to_string();
            adapter.complete(&session, reply).await.unwrap();
        }
    });

    let request = format!(
        "Extract the text from the local image \"{}\" and insert the exact recognized text at the cursor in Notes.",
        image.display()
    );
    let mut events = core.events().subscribe();
    let task_id = core.submit_task(request.clone()).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(100), async {
        loop {
            let task = core.get_task(task_id).await.unwrap();
            if task.status.is_terminal() {
                break task;
            }
            if let Ok(Ok(event)) =
                tokio::time::timeout(Duration::from_millis(100), events.recv()).await
                && event.task_id == Some(task_id)
            {
                let (approval_id, action_id, digest) = match event.kind {
                    CoreEventKind::QuestionRequested { question, .. } => {
                        panic!("The request already supplied every operand: {question}");
                    }
                    CoreEventKind::ApprovalRequested {
                        approval_id,
                        action_id,
                        digest,
                        ..
                    } => (approval_id, action_id, digest),
                    _ => continue,
                };
                let task = core.get_task(task_id).await.unwrap();
                let proposal = &task.actions[&action_id].proposal;
                match &proposal.action {
                    Action::ReadImageText { path } => {
                        assert_eq!(path, &image);
                        assert_eq!(approved.fetch_add(1, Ordering::SeqCst), 0);
                    }
                    Action::TypeText { text, .. } => {
                        assert_eq!(text, &expected_text);
                        assert!(crate::plan_bindings::verified_insertion(proposal));
                        assert!(
                            task.tool_results
                                .iter()
                                .any(|item| item.tool == "read_image_text"
                                    && item.verdict == Verdict::Confirmed)
                        );
                        assert_eq!(approved.fetch_add(1, Ordering::SeqCst), 1);
                    }
                    unexpected => panic!("Unexpected approval for {}", unexpected.kind()),
                }
                core.resolve_approval(
                    approval_id,
                    task_id,
                    action_id,
                    &digest,
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    },
                )
                .await
                .unwrap();
            }
        }
    })
    .await
    .unwrap();
    worker.abort();
    if result.status != TaskStatus::Succeeded
        && let Some(output) = std::env::var_os("SAGE_IMAGE_TEXT_TEST_EVIDENCE")
    {
        let failed = PathBuf::from(output).with_extension("failed.json");
        fs::write(failed, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
    }
    assert_eq!(
        result.status,
        TaskStatus::Succeeded,
        "{:?}",
        result.final_outcome
    );
    assert_eq!(approved.load(Ordering::SeqCst), 2);
    assert_eq!(dispatched.load(Ordering::SeqCst), 1);
    assert_eq!(verified.load(Ordering::SeqCst), 1);
    let source = result
        .tool_results
        .iter()
        .find(|item| item.tool == "read_image_text")
        .unwrap();
    let sink = result
        .tool_results
        .iter()
        .find(|item| item.tool == "type_text")
        .unwrap();
    assert_eq!(source.verdict, Verdict::Confirmed);
    assert_eq!(sink.verdict, Verdict::Confirmed);
    assert!(result.dependencies[&sink.action_id].contains(&source.action_id));
    assert_eq!(
        source.output["source_sha256"],
        format!("{:x}", Sha256::digest(fs::read(&image).unwrap()))
    );
    assert_eq!(
        source.output["artifact_sha256"],
        format!("{:x}", Sha256::digest(&expected_text))
    );
    if let Some(output) = std::env::var_os("SAGE_IMAGE_TEXT_TEST_EVIDENCE") {
        fs::write(
            output,
            serde_json::to_vec_pretty(&json!({
                "request":request,"image":source.output,"insertion":sink.output,
                "headless_native_plan":requested_native_plan,"reviewed_window":anchor.window_title
            }))
            .unwrap(),
        )
        .unwrap();
    }
}
