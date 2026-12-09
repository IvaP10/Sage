use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use sage_protocol::sage::ipc::v2 as wire;
use tokio::sync::mpsc;

use super::*;
use crate::{
    SageCore,
    config::CoreConfig,
    domain::{ActionGraph, TaskStatus},
    engine::ApprovalResolution,
    events::CoreEventKind,
    execution::bridge::AdapterEndpoint,
    model::{
        ModelProvider, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext,
    },
};

const PORTFOLIO: &str = "https://example.com/field-notes";
const AVAILABILITY: &str = "Available on Saturdays";
const SCHEDULE: &str = "Weekends";
const CATALOG: &str =
    "I have filled out half of the workshop application. Help me complete the remaining fields.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Success,
    Clarification,
    Invented,
    Stale,
}

fn answers() -> Vec<Answer> {
    [(2, PORTFOLIO), (3, AVAILABILITY), (4, SCHEDULE)]
        .into_iter()
        .map(|(field_id, value)| Answer {
            field_id,
            value: value.into(),
        })
        .collect()
}

struct FormModel(Scenario);

#[async_trait]
impl ModelProvider for FormModel {
    fn descriptor(&self) -> ProviderDescriptor {
        crate::model::UnconfiguredModelProvider.descriptor()
    }

    async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
        unreachable!()
    }
    async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
        unreachable!("A rejected form entry must not retry another control")
    }

    async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
        let action = if context.results.is_empty() {
            assert!(
                context
                    .planning
                    .available_tools
                    .iter()
                    .any(|tool| tool.name == INSPECT)
            );
            json!({"kind":INSPECT,"payload":{},"depends_on":[]})
        } else if self.0 == Scenario::Clarification && context.user_clarifications.is_empty() {
            assert_eq!(context.results[0].tool, INSPECT);
            json!({"kind":"ask_user","payload":{"question":"What availability note should I use?"},"depends_on":[]})
        } else {
            assert_eq!(context.results[0].tool, INSPECT);
            assert_eq!(
                context.results[0].output["snapshot"]["fields"][0]["empty"],
                false
            );
            assert!(
                !context.results[0]
                    .output
                    .to_string()
                    .contains("existing-private-test-value")
            );
            let mut answers = answers();
            if self.0 == Scenario::Invented {
                answers[1].value = "Some invented availability".into();
            }
            json!({"kind":FILL,"payload":{"answers":answers},"depends_on":[]})
        };
        crate::model::parse_turn(
            &json!({"goal":"Continue filling the form","answer":"","actions":[action]}).to_string(),
            context.planning.task_id,
        )
    }
}

#[test]
fn source_values_require_exact_text_and_word_boundaries() {
    assert!(contains_literal(
        "Use “Weekends” for the schedule.",
        "Weekends"
    ));
    assert!(!contains_literal("The weekday is Mondays.", "Monday"));
    assert!(!contains_literal("Paste 1039 into the field.", "103"));
    assert!(!contains_literal("Use weekdays.", "Weekends"));
}

#[test]
fn form_routing_is_scoped_to_requests_for_field_entry() {
    for request in [
        "Help finish the blank fields in this form.",
        "I've completed part of this application. Fill the remaining sections.",
        "Enter my answers in the current browser form.",
    ] {
        assert!(requests_form_entry(request), "{request}");
    }
    for request in [
        "Inspect this form and list the blank fields.",
        "Complete the project in the current application.",
        "Don't fill the form yet. Just read its layout.",
        "Help fill out this PDF form.",
    ] {
        assert!(!requests_form_entry(request), "{request}");
    }
}

#[tokio::test]
async fn approved_form_uses_a_real_clarification_and_preserves_occupied_fields() {
    exercise(
        Arc::new(FormModel(Scenario::Clarification)),
        Scenario::Clarification,
        None,
    )
    .await;
}

#[tokio::test]
async fn invented_values_and_stale_fields_never_dispatch_a_form_write() {
    for scenario in [Scenario::Invented, Scenario::Stale] {
        exercise(Arc::new(FormModel(scenario)), scenario, None).await;
    }
}

#[tokio::test]
#[ignore = "requires the selected local 2B and the isolated headless Chrome form fixture"]
async fn selected_2b_continues_a_real_chrome_form() {
    let name = std::env::var("SAGE_FORM_TEST_MODEL").unwrap();
    assert_eq!(name, "qwen3.5:2b-q4_K_M");
    let provider = crate::openai_provider::OpenAIResponsesProvider::configured(
        crate::secrets::SecretBytes::new(Vec::new()),
        name,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    let relay = url::Url::parse(&std::env::var("SAGE_FORM_TEST_RELAY").unwrap()).unwrap();
    assert_eq!(relay.host_str(), Some("127.0.0.1"));
    exercise(Arc::new(provider), Scenario::Success, Some(relay)).await;
}

async fn exercise(provider: Arc<dyn ModelProvider>, scenario: Scenario, relay: Option<url::Url>) {
    let profile = tempfile::tempdir().unwrap();
    let core = SageCore::new(CoreConfig::for_test(profile.path()), provider).unwrap();
    let session = Uuid::new_v4().to_string();
    let (requests, mut rx) = mpsc::channel::<wire::AdapterRequest>(8);
    core.adapters
        .register(
            "browser",
            &session,
            wire::ClientKind::Browser as i32,
            AdapterEndpoint {
                requests,
                cancellations: None,
                terminate: tokio::sync::watch::channel(false).0,
            },
            &["browser_tab_opening_v2".into(), FEATURE.into()],
        )
        .await
        .unwrap();
    let write_count = Arc::new(AtomicUsize::new(0));
    let browser = {
        let bridge = core.adapters.clone();
        let writes = write_count.clone();
        tokio::spawn(async move {
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap();
            let target = BrowserTarget {
                tab_id: 7,
                window_id: 31,
                frame_id: 0,
                document_id: Uuid::new_v4().to_string(),
                navigation_generation: 1,
                origin: "https://example.com".into(),
                url: "https://example.com/workshop".into(),
            };
            let snapshot_id = Uuid::new_v4();
            let snapshot = json!({"id":snapshot_id,"label":"Workshop application","unsupported_fields":2,"fields":[
                {"id":1,"label":"Applicant name","kind":"text","required":true,"empty":false,"choices":[]},
                {"id":2,"label":"Portfolio website","kind":"text","required":true,"empty":true,"choices":[]},
                {"id":3,"label":"Availability note","kind":"textarea","required":true,"empty":true,"choices":[]},
                {"id":4,"label":"Preferred schedule","kind":"choice","required":true,"empty":true,"choices":["Weekdays","Weekends"]}
            ]});
            let mut checks = 0;
            while let Some(request) = rx.recv().await {
                let mut payload: Value = serde_json::from_str(&request.json).unwrap();
                if let Some(target) = request.browser_target.as_ref() {
                    payload["browser_target"] =
                        serde_json::to_value(BrowserTarget::from_wire(target).unwrap()).unwrap();
                }
                let mut dispatched = wire::AdapterEffectState::NotDispatched;
                if let Some(grant) = request.grant.as_ref() {
                    assert_eq!(grant.worker_session, session);
                    payload["capability"] = crate::capability::wire_grant_json(grant).unwrap();
                }
                let filling = request.operation == "execute" && payload["action"]["type"] == FILL;
                if filling {
                    writes.fetch_add(1, Ordering::SeqCst);
                    assert!(scenario != Scenario::Invented && scenario != Scenario::Stale);
                    assert_eq!(
                        request.grant.as_ref().unwrap().operations,
                        ["observe", "control", "network"]
                    );
                }
                let reply = if let Some(relay) = relay.as_ref() {
                    client.post(relay.clone()).json(&json!({
                        "request_id":request.request_id, "expires_at_unix_ms":request.expires_at_unix_ms,
                        "operation":request.operation, "payload":payload,
                    })).send().await.unwrap().error_for_status().unwrap().json::<Value>().await.unwrap()
                } else {
                    let data = match request.operation.as_str() {
                        "binding" => json!(target),
                        VERIFY => json!({"snapshot":snapshot,"browser_target":target}),
                        FENCE => {
                            checks += 1;
                            if scenario == Scenario::Stale && checks == 2 {
                                json!({"snapshot_id":snapshot_id,"browser_target":target,"blank_fields":[3,4]})
                            } else {
                                json!({"snapshot_id":snapshot_id,"browser_target":target,"blank_fields":payload["field_ids"]})
                            }
                        }
                        "execute" if filling => {
                            assert_eq!(payload["action"]["snapshot_id"], snapshot_id.to_string());
                            assert_eq!(payload["action"]["answers"], json!(answers()));
                            assert_eq!(checks, 2);
                            dispatched = wire::AdapterEffectState::Dispatched;
                            json!({"snapshot_id":snapshot_id,"browser_target":target,"changed_fields":3})
                        }
                        "execute" => {
                            assert_eq!(payload["action"]["type"], INSPECT);
                            assert_eq!(request.grant.as_ref().unwrap().operations, ["observe"]);
                            json!({"snapshot":snapshot,"browser_target":target})
                        }
                        READBACK => {
                            json!({"snapshot_id":snapshot_id,"browser_target":target,"preserved":true,"submission_requested":false,
                            "verified":answers().iter().map(|answer|json!({"field_id":answer.field_id,
                                "sha256":hash(answer.value.as_bytes())})).collect::<Vec<_>>(),"remaining_required":0,"unsupported_fields":2})
                        }
                        other => panic!("Unexpected form operation {other}"),
                    };
                    json!({"success":true,"data":data})
                };
                if reply["effect_state"] == "dispatched" {
                    dispatched = wire::AdapterEffectState::Dispatched;
                }
                bridge
                    .complete(
                        &session,
                        wire::AdapterResult {
                            request_id: request.request_id,
                            success: reply["success"] == true,
                            json: reply["data"].to_string(),
                            error: reply["error"].as_str().unwrap_or("").into(),
                            effect_state: dispatched as i32,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
        })
    };

    let mut request = format!(
        "{CATALOG} Set Portfolio website to \"{PORTFOLIO}\". Set Preferred schedule to \"{SCHEDULE}\"."
    );
    if scenario != Scenario::Clarification {
        request.push_str(&format!(" Set Availability note to \"{AVAILABILITY}\"."));
    }
    let mut events = core.events().subscribe();
    let task_id = core.submit_task(request).await.unwrap();
    let mut approvals = 0;
    let result = tokio::time::timeout(Duration::from_secs(85), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.task_id != Some(task_id) {
                continue;
            }
            match event.kind {
                CoreEventKind::ApprovalRequested {
                    approval_id,
                    action_id,
                    digest,
                    explanation,
                    ..
                } => {
                    approvals += 1;
                    assert_eq!(write_count.load(Ordering::SeqCst), 0);
                    if approvals == 1 {
                        assert!(explanation.contains("blank fields"), "{explanation}");
                        assert!(!explanation.contains(PORTFOLIO), "{explanation}");
                    } else {
                        assert_eq!(approvals, 2);
                        for value in [
                            "Portfolio website",
                            PORTFOLIO,
                            "Availability note",
                            AVAILABILITY,
                            "Preferred schedule",
                            SCHEDULE,
                        ] {
                            assert!(
                                explanation.contains(value),
                                "Approval omitted {value}: {explanation}"
                            );
                        }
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
                CoreEventKind::QuestionRequested {
                    question_id,
                    action_id,
                    question,
                    ..
                } => {
                    assert!(
                        scenario == Scenario::Clarification
                            && question.contains("availability note"),
                        "Unexpected question after {approvals} approvals: {question}"
                    );
                    core.answer_question(question_id, task_id, action_id, AVAILABILITY.into())
                        .await
                        .unwrap();
                }
                _ => (),
            }
            let result = core.get_task(task_id).await.unwrap();
            if !result.status.is_active() {
                break result;
            }
        }
    })
    .await
    .unwrap();
    let output = serde_json::to_string(&result.tool_results).unwrap();
    assert!(!output.contains("existing-private-test-value"));
    match scenario {
        Scenario::Success | Scenario::Clarification => {
            assert_eq!(
                result.status,
                TaskStatus::Succeeded,
                "{:?}",
                result.final_outcome
            );
            let completed = result.tool_results.last().unwrap();
            assert_eq!(completed.tool, FILL);
            assert_eq!(completed.verdict, Verdict::Confirmed);
            assert!(
                completed.summary.contains("Entered 3 reviewed fields"),
                "{}",
                completed.summary
            );
            assert!(
                completed
                    .summary
                    .contains("Review the form in Chrome before submitting"),
                "{}",
                completed.summary
            );
            assert_eq!(write_count.load(Ordering::SeqCst), 1);
            assert_eq!(approvals, 2);
        }
        Scenario::Invented | Scenario::Stale => {
            assert_eq!(
                result.status,
                TaskStatus::Partial,
                "{:?}",
                result.final_outcome
            );
            assert_eq!(write_count.load(Ordering::SeqCst), 0);
            assert_eq!(
                approvals,
                if scenario == Scenario::Invented { 1 } else { 2 }
            );
        }
    }
    browser.abort();
}
