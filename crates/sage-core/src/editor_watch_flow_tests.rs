use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use sage_protocol::sage::ipc::v2 as wire;
use tokio::sync::mpsc;

use super::*;
use crate::{
    SageCore,
    config::CoreConfig,
    contracts::Verdict,
    domain::{ActionGraph, TaskStatus},
    engine::ApprovalResolution,
    execution::bridge::AdapterEndpoint,
    model::{ModelProvider, ModelRole, ProviderDescriptor, ReplanContext},
};

const INITIAL: &str = "fn limit() -> i32 {\n    let mut count = 0;\n    while count < 5 { count -= 1; }\n    count\n}";
const EDITED: &str = "fn adjusted_score() -> i32 {\n    let divisor = 0;\n    42 / divisor\n}";

struct FixtureModel;

#[test]
fn editor_feedback_requires_an_exact_quote_on_the_reported_excerpt_line() {
    let response = |line, quote| {
        json!({"issues":[{
            "line":line, "quote":quote, "finding":"The divisor is zero.",
            "suggestion":"Check the divisor value before dividing."
        }]})
        .to_string()
    };
    assert!(render_advice(&response(2, "    let divisor = 0;"), EDITED).is_ok());
    assert!(render_advice(&response(1, "let divisor = 0;"), EDITED).is_err());
    assert!(render_advice(&response(2, "let divisor = 8;"), EDITED).is_err());
}

#[async_trait]
impl ModelProvider for FixtureModel {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "fixture-editor-model".into(),
            display_name: "Isolated fixture model".into(),
            local: true,
            roles: vec![ModelRole::Reasoning],
        }
    }

    async fn create_plan(&self, _context: PlanningContext) -> CoreResult<ActionGraph> {
        panic!("Expected a typed watch turn")
    }

    async fn replan(&self, _context: ReplanContext) -> CoreResult<ActionGraph> {
        panic!("Editor watch must not retry a different target")
    }

    async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
        if is_advice(&context) {
            let (schema, messages) = structured_advice(&context)?.unwrap();
            assert!(context.planning.available_tools.is_empty());
            assert_eq!(schema["additionalProperties"], false);
            assert!(
                messages[1]["content"]
                    .as_str()
                    .unwrap()
                    .contains("visible_editor_excerpt")
            );
            let contents = &context.planning.untrusted_context[0].content;
            let issue = if contents == INITIAL {
                json!({"line":3,"quote":"count -= 1","finding":"The count moves away from the loop limit.","suggestion":"Increment the count to reach the loop limit."})
            } else {
                assert_eq!(contents, EDITED);
                json!({"line":3,"quote":"42 / divisor","finding":"The zero divisor causes division to panic.","suggestion":"Guard against a zero divisor before dividing."})
            };
            return Ok(ModelTurn::Answer(json!({"issues":[issue]}).to_string()));
        }
        assert!(
            context.results.is_empty(),
            "Core should conclude from the verified watch report"
        );
        assert!(
            context
                .planning
                .available_tools
                .iter()
                .any(|tool| tool.name == TOOL)
        );
        crate::model::parse_turn(
            &json!({"goal":"Review the current editor","answer":"","actions":[{
                "kind":TOOL,"payload":{"seconds":30,"focus":"correctness"},"depends_on":[]
            }]})
            .to_string(),
            context.planning.task_id,
        )
    }
}

#[tokio::test]
async fn reviewed_editor_rechecks_revisions_and_clears_advice() {
    exercise(Arc::new(FixtureModel), Scenario::EditorSwitch).await;
}

#[tokio::test]
async fn stop_clears_the_editor_advice_and_settles_without_more_reads() {
    exercise(Arc::new(FixtureModel), Scenario::Stop).await;
}

#[tokio::test]
async fn holding_an_editor_watch_suspends_reads_until_resume() {
    exercise(Arc::new(FixtureModel), Scenario::HoldThenSwitch).await;
}

#[tokio::test]
#[ignore = "requires the selected local 2B and a loopback Ollama endpoint"]
async fn selected_local_2b_plans_and_advises_on_the_reviewed_editor() {
    let model = std::env::var("SAGE_EDITOR_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let provider = crate::openai_provider::OpenAIResponsesProvider::configured(
        crate::secrets::SecretBytes::new(Vec::new()),
        model,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    exercise(Arc::new(provider), Scenario::EditorSwitch).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    EditorSwitch,
    HoldThenSwitch,
    Stop,
}

async fn exercise(provider: Arc<dyn ModelProvider>, scenario: Scenario) {
    let stop_on_advice = scenario == Scenario::Stop;
    let profile = tempfile::tempdir().unwrap();
    let core = SageCore::new(CoreConfig::for_test(profile.path()), provider).unwrap();
    let session = Uuid::new_v4().to_string();
    let mut target = crate::preparation::tests::target();
    target.identifier = "org.example.FixtureEditor".into();
    target.bundle_path = "/Applications/Fixture Editor.app".into();
    let anchor = Anchor {
        binding_id: Uuid::new_v4(),
        process_id: 4134,
        document_path: "/Users/test/Projects/estimator.rs".into(),
        application_name: "Fixture Editor".into(),
    };
    let watch_id = Uuid::new_v4();
    let (requests, mut rx) = mpsc::channel::<wire::AdapterRequest>(8);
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
            &["native_readiness_v1".into(), FEATURE.into()],
        )
        .await
        .unwrap();
    let samples = Arc::new(AtomicUsize::new(0));
    let approved = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let native = {
        let bridge = core.adapters.clone();
        let session = session.clone();
        let anchor = anchor.clone();
        let target = target.clone();
        let samples = Arc::clone(&samples);
        let approved = Arc::clone(&approved);
        tokio::spawn(async move {
            let mut started = false;
            while let Some(request) = rx.recv().await {
                let payload: Value = serde_json::from_str(&request.json).unwrap();
                let mut reply = wire::AdapterResult {
                    request_id: request.request_id.clone(),
                    success: true,
                    ..Default::default()
                };
                let reply_body = match request.operation.as_str() {
                    "readiness" => json!({"accessibility_allowed":true}),
                    PREPARE => {
                        assert!(!started && request.grant.is_none() && payload == json!({}));
                        reply.application_target = Some(target.to_wire());
                        reply.observed_process_id = anchor.process_id;
                        json!({"anchor":anchor})
                    }
                    REFRESH => {
                        assert!(approved.load(Ordering::Acquire) && request.grant.is_none());
                        assert_eq!(request.application_target, Some(target.to_wire()));
                        assert_eq!(payload, json!({"anchor":anchor}));
                        json!({"bound":true})
                    }
                    "execute" => {
                        assert!(approved.load(Ordering::Acquire) && !started);
                        let grant = request.grant.unwrap();
                        assert_eq!(grant.worker_session, session);
                        assert_eq!(grant.operations, ["observe"]);
                        assert_eq!(
                            grant.resource,
                            Some(wire::execution_grant::Resource::Application(
                                target.identifier.clone()
                            ))
                        );
                        assert_eq!(request.application_target, Some(target.to_wire()));
                        assert_eq!(payload["action"]["type"], TOOL);
                        assert_eq!(payload["anchor"], json!(anchor));
                        started = true;
                        reply.application_target = Some(target.to_wire());
                        reply.observed_process_id = anchor.process_id;
                        reply.effect_state = wire::AdapterEffectState::Dispatched as i32;
                        json!({"watch_id":watch_id})
                    }
                    SAMPLE => {
                        assert!(
                            started
                                && request.grant.is_none()
                                && request.application_target.is_none()
                        );
                        assert_eq!(payload, json!({"watch_id":watch_id}));
                        let count = samples.fetch_add(1, Ordering::SeqCst) + 1;
                        match count {
                            1..=6 => json!({"state":"visible","offset":17,
                                "observed_at_unix_ms":Utc::now().timestamp_millis(),
                                "text":if count <= 2 { INITIAL } else { EDITED }}),
                            7 => json!({"state":"paused"}),
                            _ => json!({"state":"ended"}),
                        }
                    }
                    FINISH => {
                        assert_eq!(payload, json!({"watch_id":watch_id}));
                        bridge
                            .complete(
                                &session,
                                wire::AdapterResult {
                                    json: "{}".into(),
                                    ..reply
                                },
                            )
                            .await
                            .unwrap();
                        return;
                    }
                    other => panic!("Unexpected native operation {other}"),
                };
                reply.json = reply_body.to_string();
                bridge.complete(&session, reply).await.unwrap();
            }
        })
    };
    let mut events = core.events().subscribe();
    let task_id = core
        .submit_task("Watch this editor while I write and point out mistakes in the code.")
        .await
        .unwrap();
    let (approval_id, action_id, digest) = tokio::time::timeout(Duration::from_secs(65), async {
        loop {
            let event = events.recv().await.unwrap();
            if let CoreEventKind::ApprovalRequested {
                approval_id,
                action_id,
                digest,
                explanation,
                resource,
                ..
            } = event.kind
            {
                assert_eq!(event.task_id, Some(task_id));
                assert_eq!(resource, anchor.document_path);
                assert!(explanation.contains(&anchor.document_path));
                assert!(explanation.contains("local model"));
                return (approval_id, action_id, digest);
            }
            let task = core.get_task(task_id).await.unwrap();
            assert!(task.status.is_active(), "{:?}", task.final_outcome);
        }
    })
    .await
    .unwrap();
    assert_eq!(samples.load(Ordering::SeqCst), 0);
    approved.store(true, Ordering::Release);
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
    let mut notes = Vec::new();
    let terminal = tokio::time::timeout(Duration::from_secs(75), async {
        loop {
            let event = events.recv().await.unwrap();
            if let CoreEventKind::EditorGuidance {
                action_id: note_action,
                text,
                worker_session,
                ..
            } = event.kind
            {
                assert_eq!(note_action, action_id);
                assert_eq!(worker_session, session);
                let first_advice = notes.is_empty() && !text.is_empty();
                notes.push(text);
                if stop_on_advice && first_advice {
                    core.control_task(task_id, TaskStatus::Cancelled)
                        .await
                        .unwrap();
                } else if first_advice && scenario == Scenario::HoldThenSwitch {
                    core.control_task(task_id, TaskStatus::Paused)
                        .await
                        .unwrap();
                    let held_sample_count = samples.load(Ordering::SeqCst);
                    tokio::time::sleep(POLL * 2).await;
                    assert_eq!(samples.load(Ordering::SeqCst), held_sample_count);
                    core.control_task(task_id, TaskStatus::Running)
                        .await
                        .unwrap();
                }
            }
            let task = core.get_task(task_id).await.unwrap();
            if !task.status.is_active() && notes.last().is_some_and(String::is_empty) {
                return task;
            }
            assert!(
                task.status.is_active() || (stop_on_advice && !notes.is_empty()),
                "{:?} {notes:?}",
                task.final_outcome
            );
        }
    })
    .await
    .unwrap();
    assert_eq!(notes.len(), 2);
    assert!(
        notes[0].contains("Excerpt line 3.") || notes[0].contains("Excerpt line 2."),
        "{notes:?}"
    );
    let note = notes[0].to_lowercase();
    assert!(note.contains("zero") || note.contains("divisor"), "{note}");
    assert!(
        !note.contains("remove the division by zero check"),
        "{note}"
    );
    assert!(!notes[0].contains("loop limit"));
    assert_eq!(notes[1], "");
    assert!(
        !serde_json::to_string(&terminal)
            .unwrap()
            .contains("fn adjusted_score()")
    );
    assert_eq!(
        crate::storage::LocalStore::open_encrypted(
            &profile.path().join("sage.db"),
            &crate::secrets::SecretBytes::new(vec![17; 32]),
        )
        .unwrap()
        .with_connection(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM events WHERE kind='editor_guidance'",
                [],
                |row| row.get::<_, u32>(0),
            )?)
        })
        .unwrap(),
        0
    );
    if stop_on_advice {
        assert_eq!(terminal.status, TaskStatus::Cancelled);
        assert!(
            terminal
                .tool_results
                .iter()
                .all(|result| result.verdict != Verdict::Confirmed)
        );
        let prior = samples.load(Ordering::SeqCst);
        tokio::time::sleep(POLL * 2).await;
        assert_eq!(samples.load(Ordering::SeqCst), prior);
        native.abort();
    } else {
        assert_eq!(
            terminal.status,
            TaskStatus::Succeeded,
            "{:?}",
            terminal.final_outcome
        );
        let [result] = terminal.tool_results.as_slice() else {
            panic!("Expected one watch result")
        };
        assert_eq!(result.tool, TOOL);
        assert_eq!(result.verdict, Verdict::Confirmed);
        assert_eq!(result.output["reviewed_revisions"], 1);
        assert_eq!(result.output["editor_changed"], true);
        assert_eq!(samples.load(Ordering::SeqCst), 8);
        tokio::time::timeout(Duration::from_secs(2), native)
            .await
            .unwrap()
            .unwrap();
    }
    println!(
        "The reviewed editor discarded stale advice, showed {:?}, and cleared the guidance. The editor text and guidance were absent from storage.",
        notes[0]
    );
}
