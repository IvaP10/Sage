use super::*;
use crate::{
    contracts::{DataLabel, ToolResult, Verdict},
    domain::{ActionStatus, ExpectedOutcome},
    execution::{files::PinnedPath, search::SearchReport},
    model::{ModelTurn, parse_turn},
    secrets::SecretBytes,
    storage::LocalStore,
};
use std::{fs, sync::atomic::AtomicBool};

#[test]
fn relative_creation_windows_are_anchored_and_quoted_commands_are_ignored() {
    let anchor = "2026-09-24T09:00:00Z".parse::<DateTime<Utc>>().unwrap();
    let request = "Hey Sage, find the screenshot I took five minutes ago, open it in Preview, and copy its text into Notes.";
    let intent = SearchIntent::parse(request, anchor).unwrap();
    assert!(intent.single);
    assert_eq!(intent.window.from, anchor - Duration::seconds(330));
    assert_eq!(intent.window.before, anchor - Duration::seconds(270));
    assert_eq!(
        opening_target(request).map(|opening| opening.application),
        Some(Some("Preview".into()))
    );
    assert_eq!(
        text_target(request).and_then(|text| text.application),
        Some("Notes".into())
    );
    let different =
        "Please locate screenshots from the past twenty-five seconds in folder \"/tmp/Pictures\".";
    let intent = SearchIntent::parse(different, anchor).unwrap();
    assert!(!intent.single);
    assert_eq!(intent.window.from, anchor - Duration::seconds(25));
    assert_eq!(intent.window.before, anchor);
    assert_eq!(
        specified_folder(different).unwrap(),
        Some(PathBuf::from("/tmp/Pictures"))
    );
    assert!(
        specified_folder("Locate the screenshot in folder")
            .unwrap()
            .is_none()
    );
    assert!(specified_folder("Find a screenshot in folder relative").is_err());
    assert_eq!(
        opening_target(
            "Find a screenshot you took 4 minutes ago and open it in Preview and copy its text."
        )
        .map(|opening| opening.application),
        Some(Some("Preview".into()))
    );
    assert!(
        opening_target("Find a screenshot ago in folder \"/tmp/notes and open it in Editor\".")
            .is_none()
    );
    for rejected in [
        "Do not find the screenshot from five minutes ago",
        "Find the note that says \"screenshot five minutes ago\"",
        "Find the screenshot from five minutes ago or two hours ago",
        "How do I find the screenshot from five minutes ago?",
    ] {
        assert!(
            SearchIntent::parse(rejected, anchor).is_none(),
            "{rejected}"
        );
    }
}

fn screenshot_marker(object: &[u8]) -> Vec<u8> {
    let mut value = b"bplist00".to_vec();
    value.extend_from_slice(object);
    value.push(8);
    let mut trailer = [0_u8; 32];
    trailer[6] = 1; // Offset and reference widths.
    trailer[7] = 1;
    trailer[15] = 1; // Single root object.
    trailer[31] = 8 + object.len() as u8;
    value.extend(trailer);
    value
}

fn mark(path: &Path, marker: &[u8]) {
    rustix::fs::fsetxattr(
        fs::File::open(path).unwrap(),
        "com.apple.metadata:kMDItemIsScreenCapture",
        marker,
        rustix::fs::XattrFlags::empty(),
    )
    .unwrap();
}

fn filter_at(time: DateTime<Utc>) -> FileSearchFilter {
    FileSearchFilter {
        origin: Some(FileOrigin::Screenshot),
        top_level: true,
        timestamp: Some(TimestampWindow {
            field: FileTimestamp::Created,
            from: time - Duration::seconds(30),
            before: time + Duration::seconds(30),
        }),
        ..Default::default()
    }
}

async fn scan(root: &Path, filter: &FileSearchFilter) -> SearchReport {
    search::inspect(
        None,
        root.to_owned(),
        String::new(),
        2,
        Some(filter.clone()),
    )
    .await
    .unwrap()
}

fn model_graph(task: &Task, actions: serde_json::Value) -> ActionGraph {
    let turn = json!({"goal":"Find and use one exact file", "answer":"", "actions":actions});
    let ModelTurn::Actions(graph) = parse_turn(&turn.to_string(), task.id).unwrap() else {
        panic!("Expected an action plan");
    };
    graph
}

#[tokio::test]
async fn only_one_complete_metadata_match_supplies_a_path_and_the_pin_must_stay_current() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap();
    let chosen = root.join("Untitled canvas.png");
    fs::write(&chosen, b"synthetic screenshot candidate").unwrap();
    mark(&chosen, &screenshot_marker(&[0x09]));
    let unmarked = root.join("Screenshot 2026-09-24.png");
    fs::write(&unmarked, b"filename is the only hint").unwrap();
    let false_marker = root.join("Screenshot edited.tiff");
    fs::write(&false_marker, b"negative marker").unwrap();
    mark(&false_marker, &screenshot_marker(&[0x08]));
    std::os::unix::fs::symlink(&chosen, root.join("Screenshot alias.png")).unwrap();
    let nested = root.join("archive");
    fs::create_dir(&nested).unwrap();
    fs::copy(&chosen, nested.join("nested.png")).unwrap();
    mark(&nested.join("nested.png"), &screenshot_marker(&[0x09]));
    let created = DateTime::from(fs::metadata(&chosen).unwrap().created().unwrap());
    let filter = filter_at(created);
    let report = scan(&root, &filter).await;
    assert_eq!(report, scan(&root, &filter).await);
    assert!(report.complete);
    assert_eq!(report.bytes_examined, 0);
    assert_eq!(report.directories_examined, 1);
    assert_eq!(report.results.len(), 1);
    assert_eq!(report.results[0].path, "Untitled canvas.png");
    assert_eq!(
        report.results[0].screenshot.as_ref().unwrap().created_at,
        created
    );
    let outside = scan(&root, &filter_at(created - Duration::minutes(8))).await;
    assert!(outside.complete && outside.results.is_empty());

    let mut task = Task::new("Use the exact screenshot found by metadata");
    let graph = model_graph(
        &task,
        json!([
            {"kind":"search_files","payload":{"root":root,"query":"","max_results":2,"filter":filter},"depends_on":[]},
            {"kind":"open_local_item","payload":{"path":{"from_action":0},"application":"An Editor"},"depends_on":[0]},
        ]),
    );
    let source = graph.nodes[0].proposal.id;
    let immediate = graph.nodes[1].proposal.id;
    task.append_plan(graph).unwrap();
    let step = task.actions.get_mut(&source).unwrap();
    step.proposal.expected_outcome = ExpectedOutcome::FilesSearched {
        root: root.clone(),
        root_identity: report.root_identity.clone(),
        query_sha256: report.query_sha256.clone(),
        max_results: 2,
    };
    step.status = ActionStatus::Succeeded;
    let key = report.digest().unwrap();
    task.tool_results.push(ToolResult {
        action_id: source,
        tool: "search_files".into(),
        verdict: Verdict::Confirmed,
        summary: key,
        output: serde_json::to_value(&report).unwrap(),
        label: DataLabel::private(task.id, source.to_string()),
        observed_at: Utc::now(),
    });
    let store_root = tempfile::tempdir().unwrap();
    let store = LocalStore::open_encrypted(
        &store_root.path().join("test.db"),
        &SecretBytes::new(vec![13; 32]),
    )
    .unwrap();
    let cancelled = AtomicBool::new(false);
    let prepared = |task: &Task, id| {
        plan_bindings::materialize(task, &task.actions[&id].proposal, &store, &cancelled)
    };
    assert!(
        matches!(prepared(&task, immediate).unwrap().action, Action::OpenLocalItem { path, .. } if path == chosen)
    );

    let followup = model_graph(
        &task,
        json!([
            {"kind":"read_image_text","payload":{"path":{"from_result":source}},"depends_on":[]}
        ]),
    );
    let reading = followup.nodes[0].proposal.id;
    assert!(task.clone().install_plan(followup.clone()).is_err());
    let mut other = task.clone();
    other.tool_results[0].label.scope_id = Uuid::new_v4();
    assert!(other.append_plan(followup.clone()).is_err());
    task.append_plan(followup).unwrap();
    assert_eq!(task.dependencies[&reading], [source].into());
    let image = prepared(&task, reading).unwrap();
    assert!(matches!(&image.action, Action::ReadImageText { path } if path == &chosen));
    plan_bindings::require_verified_image_pin(
        &image,
        &PinnedPath::open(&chosen).unwrap(),
        &cancelled,
    )
    .unwrap();
    mark(&chosen, &screenshot_marker(&[0x08]));
    assert!(prepared(&task, reading).is_err());
    assert!(
        plan_bindings::require_verified_image_pin(
            &image,
            &PinnedPath::open(&chosen).unwrap(),
            &cancelled
        )
        .is_err()
    );
    mark(&chosen, &screenshot_marker(&[0x09]));
    mark(&unmarked, &screenshot_marker(&[0x10, 0x01]));
    let duplicate = scan(&root, &filter).await;
    assert_eq!(duplicate.results.len(), 2);
    assert!(
        VerifiedScreenshot::from_verified(
            &task.actions[&source].proposal,
            &serde_json::to_value(duplicate).unwrap()
        )
        .is_err()
    );
    mark(
        &unmarked,
        &screenshot_marker(&[0x54, b't', b'r', b'u', b'e']),
    );
    let incomplete = scan(&root, &filter).await;
    assert!(!incomplete.complete && incomplete.results.len() == 1);
    assert!(
        VerifiedScreenshot::from_verified(
            &task.actions[&source].proposal,
            &serde_json::to_value(incomplete).unwrap()
        )
        .is_err()
    );
}

#[tokio::test]
#[ignore = "requires the selected local Ollama 2B and the offline signed Preview identity"]
async fn local_2b_finds_a_timed_screenshot_and_opens_only_its_verified_path() {
    exercise_screenshot(false).await;
}

#[tokio::test]
#[ignore = "requires the selected local Ollama 2B, the signed OCR worker and offline Preview and Notes fixtures"]
async fn local_2b_composes_the_full_timed_screenshot_to_editor_handoff() {
    exercise_screenshot(true).await;
}

struct EditorFixture {
    target: ApplicationTarget,
    anchor: crate::application_target::ApplicationTextEntryAnchor,
    text: String,
}

impl EditorFixture {
    fn read() -> Self {
        use sha2::{Digest, Sha256};
        use std::{
            io::Write,
            process::{Command, Stdio},
        };

        let target: ApplicationTarget = serde_json::from_slice(
            &fs::read(std::env::var_os("SAGE_IMAGE_TEXT_TARGET").unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(target.identifier, "com.apple.Notes");
        target.validate().unwrap();
        let text =
            fs::read_to_string(std::env::var_os("SAGE_IMAGE_TEXT_EXPECTED").unwrap()).unwrap();
        let original = "Field note 🧪\n\nOriginal notes remain.";
        let offset = "Field note 🧪\n".encode_utf16().count() as u64;
        let mut child = Command::new(std::env::var_os("SAGE_IMAGE_TEXT_NATIVE_FIXTURE").unwrap())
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
                &serde_json::to_vec(
                    &json!({"original":original,"offset":offset,"length":0,"text":text}),
                )
                .unwrap(),
            )
            .unwrap();
        let mapped = child.wait_with_output().unwrap();
        assert!(mapped.status.success());
        let mapped: serde_json::Value = serde_json::from_slice(&mapped.stdout).unwrap();
        assert_eq!(
            mapped["text"],
            format!("Field note 🧪\n{text}\nOriginal notes remain.")
        );
        let anchor = crate::application_target::ApplicationTextEntryAnchor {
            binding_id: Uuid::new_v4().to_string(),
            process_id: 822,
            control_id: "d".repeat(64),
            role: "text_area".into(),
            label: "Note body".into(),
            original_value_sha256: format!("{:x}", Sha256::digest(original)),
            expected_value_sha256: mapped["sha256"].as_str().unwrap().into(),
            selection_location: offset,
            selection_length: 0,
            expected_selection_location: mapped["caret"].as_u64().unwrap(),
            selection_edit: true,
            window_title: Some("Field note".into()),
        };
        Self {
            target,
            anchor,
            text,
        }
    }
}

async fn exercise_screenshot(copy_text: bool) {
    use crate::{
        SageCore, config::CoreConfig, domain::TaskStatus, engine::ApprovalResolution,
        events::CoreEventKind, execution::bridge::AdapterEndpoint, local_item_open::ItemStamp,
    };
    use sage_protocol::sage::ipc::v2 as wire;
    use sha2::{Digest, Sha256};
    use std::{process::Command, sync::Arc, time::Duration as Timeout};
    use tokio::sync::{mpsc, watch};

    let profile = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    let root = source.path().canonicalize().unwrap();
    let path = root.join("Sketch from the field.png");
    fs::copy(std::env::var_os("SAGE_SCREENSHOT_IMAGE").unwrap(), &path).unwrap();
    let misleading = root.join("Screenshot at the requested time.png");
    fs::copy(&path, &misleading).unwrap();
    let too_old = root.join("An earlier capture.png");
    fs::copy(&path, &too_old).unwrap();
    let birth = Utc::now() - Duration::minutes(5);
    for (file, date) in [
        (&path, birth),
        (&misleading, birth),
        (&too_old, birth - Duration::minutes(3)),
    ] {
        let local = date
            .with_timezone(&chrono::Local)
            .format("%m/%d/%Y %H:%M:%S");
        let status = Command::new("/usr/bin/SetFile")
            .arg("-d")
            .arg(local.to_string())
            .arg(file)
            .status()
            .unwrap();
        assert!(status.success());
    }
    mark(&path, &screenshot_marker(&[0x09]));
    mark(&too_old, &screenshot_marker(&[0x10, 0x01]));
    let stamp = if let Some(native) = std::env::var_os("SAGE_SCREENSHOT_NATIVE_STAMP") {
        let reply = Command::new(native)
            .arg("--stamp")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            reply.status.success(),
            "{}",
            String::from_utf8_lossy(&reply.stderr)
        );
        serde_json::from_slice::<ItemStamp>(&reply.stdout).unwrap()
    } else {
        ItemStamp::read_pinned(&PinnedPath::open(&path).unwrap()).unwrap()
    };
    let observed_path_sha256 = format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()));
    let target: ApplicationTarget = serde_json::from_slice(
        &fs::read(std::env::var_os("SAGE_SCREENSHOT_PREVIEW_IDENTITY").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(target.identifier, "com.apple.Preview");
    target.validate().unwrap();
    let model = std::env::var("SAGE_SCREENSHOT_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let provider = crate::openai_provider::OpenAIResponsesProvider::configured(
        SecretBytes::new(Vec::new()),
        model,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    let core = SageCore::new(CoreConfig::for_test(profile.path()), Arc::new(provider)).unwrap();
    let session = Uuid::new_v4().to_string();
    let (requests, mut rx) = mpsc::channel(8);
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
                FEATURE.into(),
                "native_readiness_v1".into(),
                crate::local_item_open::FEATURE.into(),
                "application_text_entry_v1".into(),
            ],
        )
        .await
        .unwrap();
    let mock_root = root.clone();
    let mock_path = path.clone();
    let mock_target = target.clone();
    let mock_adapter = core.adapters.clone();
    let editor = copy_text.then(EditorFixture::read).map(Arc::new);
    let native_editor = editor.clone();
    let worker = tokio::spawn(async move {
        let mut opened = None;
        let mut editor_active = false;
        let mut editor_edited = false;
        while let Some(request) = rx.recv().await {
            let input: serde_json::Value = serde_json::from_str(&request.json).unwrap();
            let mut reply = wire::AdapterResult {
                request_id: request.request_id,
                success: true,
                ..Default::default()
            };
            let result = match request.operation.as_str() {
                "readiness" => json!({"accessibility_allowed":true}),
                "reference" => json!({"available":false}),
                LOCATION => {
                    assert_eq!(input, json!({}));
                    assert!(request.grant.is_none());
                    json!({"root":mock_root})
                }
                "application_identity" => {
                    let editor = native_editor.as_ref().expect("No editor requested");
                    assert!(
                        ["Notes", "com.apple.Notes"]
                            .contains(&input["application"].as_str().unwrap())
                    );
                    reply.application_target = Some(editor.target.to_wire());
                    json!({})
                }
                "prepare_local_item" => {
                    assert_eq!(input, json!({"path":mock_path,"application":"Preview"}));
                    assert!(request.grant.is_none());
                    reply.application_target = Some(mock_target.to_wire());
                    json!({"stamp":stamp,"content_type":"public.png"})
                }
                "execute" if input["action"]["type"] == "open_local_item" => {
                    assert!(opened.is_none(), "Repeated open effect");
                    let review = input["review_json"].as_str().unwrap();
                    let binding: crate::local_item_open::Review =
                        serde_json::from_str(review).unwrap();
                    assert_eq!(binding.path, mock_path);
                    assert_eq!(binding.application, mock_target);
                    let digest = format!("{:x}", Sha256::digest(review.as_bytes()));
                    let grant = request.grant.as_ref().unwrap();
                    assert_eq!(grant.worker_session, session);
                    assert_eq!(
                        grant.resource,
                        Some(wire::execution_grant::Resource::LocalItemReviewDigest(
                            digest.clone()
                        ))
                    );
                    reply.application_target = Some(mock_target.to_wire());
                    reply.observed_process_id = 725;
                    reply.effect_state = wire::AdapterEffectState::Dispatched as i32;
                    opened = Some(digest.clone());
                    json!({"review_digest":digest})
                }
                "execute" if input["action"]["type"] == "open_application" => {
                    let editor = native_editor.as_ref().expect("No editor requested");
                    assert!(
                        opened.is_some() && !editor_active,
                        "Application activation lacked the confirmed handoff"
                    );
                    assert_eq!(request.application_target, Some(editor.target.to_wire()));
                    assert_eq!(request.grant.as_ref().unwrap().worker_session, session);
                    reply.application_target = Some(editor.target.to_wire());
                    reply.observed_process_id = editor.anchor.process_id;
                    reply.effect_state = wire::AdapterEffectState::Dispatched as i32;
                    editor_active = true;
                    json!({"activated":true})
                }
                "observe_application" => {
                    let editor = native_editor.as_ref().expect("No editor requested");
                    assert!(editor_active);
                    assert_eq!(request.application_target, Some(editor.target.to_wire()));
                    reply.application_target = Some(editor.target.to_wire());
                    reply.observed_process_id = editor.anchor.process_id;
                    json!({})
                }
                "prepare_application_text_entry" | "refresh_application_text_entry" => {
                    let editor = native_editor.as_ref().expect("No editor requested");
                    assert!(editor_active && !editor_edited);
                    assert_eq!(input["selection_edit"], true);
                    assert_eq!(input["text"], editor.text);
                    if request.operation == "refresh_application_text_entry" {
                        assert_eq!(
                            input["prior_anchor"],
                            serde_json::to_value(&editor.anchor).unwrap()
                        );
                    } else {
                        assert!(input["prior_anchor"].is_null());
                    }
                    reply.application_target = Some(editor.target.to_wire());
                    reply.observed_process_id = editor.anchor.process_id;
                    json!({"text_entry_anchor":editor.anchor})
                }
                "execute" if input["action"]["type"] == "type_text" => {
                    let editor = native_editor.as_ref().expect("No editor requested");
                    assert!(editor_active && !editor_edited);
                    assert_eq!(input["action"]["text"], editor.text);
                    assert_eq!(
                        input["application_text_entry_anchor"],
                        serde_json::to_value(&editor.anchor).unwrap()
                    );
                    assert_eq!(request.grant.as_ref().unwrap().worker_session, session);
                    reply.application_target = Some(editor.target.to_wire());
                    reply.observed_process_id = editor.anchor.process_id;
                    reply.effect_state = wire::AdapterEffectState::Dispatched as i32;
                    editor_edited = true;
                    json!({"control_id":editor.anchor.control_id,"value_sha256":editor.anchor.expected_value_sha256,
                        "selection_location":editor.anchor.expected_selection_location})
                }
                "observe_application_text_entry" => {
                    let editor = native_editor.as_ref().expect("No editor requested");
                    assert!(editor_active && editor_edited);
                    assert_eq!(input["binding_id"], editor.anchor.binding_id);
                    reply.application_target = Some(editor.target.to_wire());
                    reply.observed_process_id = editor.anchor.process_id;
                    json!({"control_id":editor.anchor.control_id,"role":editor.anchor.role,"label":editor.anchor.label,
                        "value_sha256":editor.anchor.expected_value_sha256,"selection_location":editor.anchor.expected_selection_location,
                        "selection_length":0,"observed_at":Utc::now().to_rfc3339()})
                }
                "observe_local_item" => {
                    assert!(request.grant.is_none());
                    assert_eq!(input["process_id"], 725);
                    let review = input["review_json"].as_str().unwrap();
                    let digest = format!("{:x}", Sha256::digest(review.as_bytes()));
                    assert_eq!(opened.as_deref(), Some(digest.as_str()));
                    reply.application_target = Some(mock_target.to_wire());
                    reply.observed_process_id = 725;
                    json!({"review_digest":digest,"path_sha256":observed_path_sha256})
                }
                operation => panic!("Unexpected native operation {operation}"),
            };
            reply.json = result.to_string();
            mock_adapter.complete(&session, reply).await.unwrap();
        }
    });
    let mut events = core.events().subscribe();
    let request = if copy_text {
        "Find the screenshot I took five minutes ago, open it in Preview, and copy its text into Notes."
    } else {
        "Find the screenshot I took five minutes ago and open it in Preview."
    };
    let task_id = core.submit_task(request).await.unwrap();
    let mut approvals = Vec::new();
    let task = tokio::time::timeout(Timeout::from_secs(125), async {
        loop {
            let task = core.get_task(task_id).await.unwrap();
            if task.status.is_terminal() {
                break task;
            }
            if let Ok(Ok(event)) =
                tokio::time::timeout(Timeout::from_millis(100), events.recv()).await
                && event.task_id == Some(task_id)
            {
                match event.kind {
                    CoreEventKind::ApprovalRequested {
                        approval_id,
                        action_id,
                        digest,
                        explanation,
                        ..
                    } => {
                        let current = core.get_task(task_id).await.unwrap();
                        let action = &current.actions[&action_id].proposal.action;
                        match action {
                            Action::SearchFiles {
                                root: requested,
                                filter: Some(filter),
                                query,
                                ..
                            } => {
                                assert_eq!(requested, &root);
                                assert_eq!(filter.origin, Some(FileOrigin::Screenshot));
                                assert!(filter.timestamp.as_ref().unwrap().contains(birth));
                                assert!(
                                    query.is_empty() && explanation.contains("reads file metadata")
                                );
                            }
                            Action::OpenLocalItem { path: selected, .. } => {
                                assert_eq!(selected, &path);
                                assert!(explanation.contains("com.apple.Preview"));
                            }
                            Action::ReadImageText { path: selected } if copy_text => {
                                assert_eq!(selected, &path);
                                assert!(
                                    current
                                        .tool_results
                                        .iter()
                                        .any(|result| result.tool == "open_local_item"
                                            && result.verdict == Verdict::Confirmed)
                                );
                            }
                            Action::TypeText { text, .. } if copy_text => {
                                assert_eq!(text, &editor.as_ref().unwrap().text);
                                assert!(
                                    explanation.contains("Field note")
                                        && explanation.contains("Note body")
                                );
                                assert!(plan_bindings::verified_insertion(
                                    &current.actions[&action_id].proposal
                                ));
                            }
                            _ => panic!("Unexpected approval for {}", action.kind()),
                        }
                        approvals.push(action.kind());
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
                    CoreEventKind::QuestionRequested { question, .. } => {
                        panic!("Unexpected question: {question}")
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .unwrap();
    worker.abort();
    if let Some(out) = std::env::var_os("SAGE_SCREENSHOT_TEST_RESULT") {
        fs::write(out, serde_json::to_vec_pretty(&task).unwrap()).unwrap();
    }
    assert_eq!(
        task.status,
        TaskStatus::Succeeded,
        "{:?}",
        task.final_outcome
    );
    let expected_approvals: &[&str] = if copy_text {
        &[
            "search_files",
            "open_local_item",
            "read_image_text",
            "type_text",
        ]
    } else {
        &["search_files", "open_local_item"]
    };
    assert_eq!(approvals, expected_approvals);
    assert_eq!(task.actions.len(), if copy_text { 5 } else { 2 });
    let search = task
        .tool_results
        .iter()
        .find(|result| result.tool == "search_files")
        .unwrap();
    let open = task
        .tool_results
        .iter()
        .find(|result| result.tool == "open_local_item")
        .unwrap();
    assert_eq!(search.verdict, Verdict::Confirmed);
    assert_eq!(open.verdict, Verdict::Confirmed);
    assert_eq!(
        task.dependencies[&open.action_id],
        [search.action_id].into()
    );
    assert_eq!(
        search.output["results"][0]["path"],
        "Sketch from the field.png"
    );
    assert_eq!(search.output["bytes_examined"], 0);
    if let Some(editor) = editor {
        let result = |kind| {
            task.tool_results
                .iter()
                .find(|result| result.tool == kind)
                .unwrap()
        };
        let read = result("read_image_text");
        let focus = result("open_application");
        let typed = result("type_text");
        assert!(
            [read, focus, typed]
                .iter()
                .all(|result| result.verdict == Verdict::Confirmed)
        );
        assert!(task.dependencies[&read.action_id].contains(&open.action_id));
        assert!(task.dependencies[&read.action_id].contains(&search.action_id));
        assert!(task.dependencies[&typed.action_id].contains(&read.action_id));
        assert!(task.dependencies[&typed.action_id].contains(&focus.action_id));
        assert_eq!(
            read.output["source_sha256"],
            format!("{:x}", Sha256::digest(fs::read(path).unwrap()))
        );
        assert_eq!(
            read.output["artifact_sha256"],
            format!("{:x}", Sha256::digest(&editor.text))
        );
        assert_eq!(
            typed.output["value_sha256"],
            editor.anchor.expected_value_sha256
        );
    }
}
