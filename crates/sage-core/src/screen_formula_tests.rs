use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use sage_protocol::sage::ipc::v2 as wire;
use tokio::sync::{mpsc, watch};

use super::*;
use crate::domain::{ActionGraph, Task, TaskStatus};
use crate::execution::bridge::AdapterEndpoint;
use crate::model::{ModelProvider, ModelRole, ProviderDescriptor, ReplanContext};
use crate::{SageCore, config::CoreConfig};

#[test]
fn contextual_formula_grammar_requires_one_current_read_only_request() {
    for request in [
        "Please explain this formula.",
        "What does the equation on my screen do?",
        "Walk me through the visible expression step by step.",
        "What’s the current calculation?",
        "How does the expression in this window work?",
    ] {
        assert_eq!(requested(request), Some(Scope::Current), "{request}");
    }
    for request in [
        "Interpret the equation I highlighted.",
        "What does this selected formula calculate?",
        "Break down the selected expression in simple terms",
    ] {
        assert_eq!(requested(request), Some(Scope::Selection), "{request}");
    }
    for request in [
        "Explain the formula for the area of a circle.",
        "Explain this formula: 2*a+3",
        "Explain this formula and send the answer.",
        "Don't explain this equation.",
        "Explain this equation if I select it.",
        "Show the current equation and change the value.",
        "What did this equation mean yesterday?",
        "Tell me which app is current.",
    ] {
        assert_eq!(requested(request), None, "{request}");
    }
}

fn observation(now: i64) -> Value {
    json!({"status":"found","source":"selection","formula":"P = I * V",
           "definition":"Where I is current and V is voltage.",
           "process_id":42,"observed_at_unix_ms":now})
}

fn model_answer(symbol: &str) -> ModelTurn {
    ModelTurn::Answer(
        json!({
            "purpose":"Calculates electrical power.",
            "terms":[{"symbol":symbol,"meaning":"Electrical current."}],
            "calculation":"Apply the operator V."
        })
        .to_string(),
    )
}

#[test]
fn formula_readback_and_answer_require_fresh_exact_scoped_evidence() {
    let now = 45_000;
    for (field, value) in [
        ("observed_at_unix_ms", json!(now - MAX_AGE_MS - 1)),
        ("observed_at_unix_ms", json!(now + 1)),
        ("process_id", json!(0)),
        ("process_id", json!(u32::MAX)),
        ("source", json!("screen_ocr")),
        ("formula", json!("")),
        ("formula", json!("x = y\nfake line")),
        ("formula", json!("x = y\u{60}")),
        ("definition", json!("Where \u{202e} the secret is hidden")),
        ("unexpected_window_text", json!("Unrelated")),
    ] {
        let mut reply = observation(now);
        reply[field] = value;
        assert!(
            Observation::read(Scope::Selection, reply, now).is_err(),
            "{field}"
        );
    }
    let found = || Observation::read(Scope::Selection, observation(now), now).unwrap();
    let context = found()
        .context(Uuid::new_v4(), "Explain this selected formula.")
        .unwrap();
    let (schema, messages) = structured_explanation(&context).unwrap().unwrap();
    assert_eq!(
        schema["properties"]["terms"]["items"]["additionalProperties"],
        false
    );
    assert_eq!(messages.len(), 2);
    let payload: Value = serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(payload["observed"]["formula"], "P = I * V");
    assert_eq!(payload["observed"].as_object().unwrap().len(), 2);
    assert_eq!(schema["properties"]["terms"]["items"]["properties"]["symbol"]["enum"],
        json!(["P", "I", "V", "=", "*"]));
    assert!(observed_symbols("=SUM(B2:B8)").contains(&"B2:B8"));
    assert!(!observed_symbols("=SUM(B2:B8)").contains(&"Add"));
    assert!(found().answer(model_answer("invented_variable")).is_err());
    let answer = found().answer(model_answer("I")).unwrap();
    assert!(answer.contains("From your selection") && answer.contains("P = I * V"));
    assert!(answer.contains("Multiply `I` by `V`.") && !answer.contains("Apply the operator"));
}

#[test]
fn formula_steps_follow_notation_precedence_and_supported_cell_ranges() {
    use super::steps::calculation;

    assert_eq!(
        calculation("y=3*x+2").as_deref(),
        Some("1. Multiply `3` by `x`.\n2. Add `2` to the result of step 1."),
    );
    assert_eq!(
        calculation("w = (a + b) / c").as_deref(),
        Some("1. Add `b` to `a`.\n2. Divide the result of step 1 by `c`."),
    );
    assert_eq!(
        calculation("z = -x^2^3").as_deref(),
        Some(
            "1. Raise `2` to the power of `3`.\n2. Raise `x` to the power of the result of step 1.\n3. Negate the result of step 2."
        ),
    );
    assert_eq!(
        calculation("=AVERAGE($A$1:B4)").as_deref(),
        Some(
            "Find the arithmetic mean of the numeric values in the cells from `$A$1` through `B4`."
        ),
    );
    assert!(calculation("y = 3x + 2").is_none());
    assert!(calculation("=A2:B4 + 7").is_none());
    assert!(calculation("y = x + f(y)").is_none());
    assert!(calculation("y = (a + b").is_none());
}

struct FormulaModel {
    calls: AtomicUsize,
    local: bool,
}

#[async_trait]
impl ModelProvider for FormulaModel {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "formula-review-fixture".into(),
            display_name: "Formula fixture".into(),
            local: self.local,
            roles: vec![ModelRole::Reasoning],
        }
    }

    async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
        panic!("Formula explanations do not invoke a planner")
    }

    async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
        panic!("Formula explanations do not replan")
    }

    async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert!(self.local && is_analysis(&context));
        assert!(context.planning.available_tools.is_empty() && context.results.is_empty());
        assert!(context.destination.is_none() && context.previous_calls.is_empty());
        let [evidence] = context.planning.untrusted_context.as_slice() else {
            panic!("Only the foreground formula should reach the selected model");
        };
        assert_eq!(
            serde_json::from_str::<Value>(&evidence.content).unwrap(),
            json!({
                "formula":"P = I * V", "definition":"Where I is current and V is voltage."
            })
        );
        Ok(model_answer("I"))
    }
}

async fn connect(
    core: &Arc<SageCore>,
    negotiated: bool,
) -> (String, mpsc::Receiver<wire::AdapterRequest>) {
    let session = Uuid::new_v4().to_string();
    let (requests, receiver) = mpsc::channel(4);
    let (terminate, _) = watch::channel(false);
    let features = if negotiated {
        vec![FEATURE.into()]
    } else {
        vec![]
    };
    core.adapters
        .register(
            "native",
            &session,
            wire::ClientKind::Macos as i32,
            AdapterEndpoint {
                requests,
                terminate,
                cancellations: None,
            },
            &features,
        )
        .await
        .unwrap();
    (session, receiver)
}

async fn read_request(
    receiver: &mut mpsc::Receiver<wire::AdapterRequest>,
    scope: Scope,
) -> wire::AdapterRequest {
    let request = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request.operation, READ);
    assert!(
        request.grant.is_none()
            && request.application_target.is_none()
            && request.browser_target.is_none()
    );
    assert_eq!(
        serde_json::from_str::<Value>(&request.json).unwrap(),
        scope.payload()
    );
    request
}

async fn respond(core: &SageCore, session: &str, request: wire::AdapterRequest, reply: Value) {
    core.adapters
        .complete(
            session,
            wire::AdapterResult {
                request_id: request.request_id,
                success: true,
                json: reply.to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

async fn terminal(core: &SageCore, task_id: Uuid) -> Task {
    tokio::time::timeout(Duration::from_secs(42), async {
        loop {
            let task = core.get_task(task_id).await.unwrap();
            assert!(task.actions.is_empty() && task.tool_results.is_empty());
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
async fn formula_request_reads_once_and_withholds_unavailable_or_stopped_observations() {
    for scenario in [
        "available",
        "ambiguous",
        "stale",
        "missing_feature",
        "cloud",
        "stop",
    ] {
        let root = tempfile::tempdir().unwrap();
        let provider = Arc::new(FormulaModel {
            calls: 0.into(),
            local: scenario != "cloud",
        });
        let core = SageCore::new(CoreConfig::for_test(root.path()), provider.clone()).unwrap();
        let (session, mut receiver) = connect(&core, scenario != "missing_feature").await;
        let task_id = core
            .submit_task("Interpret the selected equation.")
            .await
            .unwrap();
        if !matches!(scenario, "missing_feature" | "cloud") {
            let request = read_request(&mut receiver, Scope::Selection).await;
            let reply = match scenario {
                "ambiguous" => json!({"status":"unavailable","reason":"ambiguous"}),
                "stale" => observation(Utc::now().timestamp_millis() - MAX_AGE_MS - 1),
                "stop" => {
                    core.control_task(task_id, TaskStatus::Cancelled)
                        .await
                        .unwrap();
                    observation(Utc::now().timestamp_millis())
                }
                _ => observation(Utc::now().timestamp_millis()),
            };
            respond(&core, &session, request, reply).await;
        }
        let task = terminal(&core, task_id).await;
        let expected = match scenario {
            "available" => TaskStatus::Answered,
            "stop" => TaskStatus::Cancelled,
            _ => TaskStatus::Failed,
        };
        assert_eq!(
            task.status, expected,
            "{scenario}: {:?}",
            task.final_outcome
        );
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            usize::from(scenario == "available")
        );
        assert!(receiver.try_recv().is_err());
        if scenario == "available" {
            assert!(task.reference_captured);
            assert!(task.final_outcome.unwrap().contains("Multiply `I` by `V`."));
        }
    }
}

#[tokio::test]
#[ignore = "requires the native headless formula reader, synthetic fixtures and the selected local 2B"]
async fn local_2b_explains_selected_visible_and_recognized_formulas() {
    use std::{path::PathBuf, process::Command};
    let signed_package = std::env::var_os("SAGE_QWEN35_SIGNED_PACKAGE_DIR");
    let root = tempfile::tempdir().unwrap();
    let provider: Arc<dyn ModelProvider> = if signed_package.is_some() {
        Arc::new(crate::model::UnconfiguredModelProvider)
    } else {
        let name = std::env::var("SAGE_SCREEN_FORMULA_TEST_MODEL").unwrap();
        assert_eq!(name, "qwen3.5:2b-q4_K_M");
        Arc::new(
            crate::openai_provider::OpenAIResponsesProvider::configured(
                crate::secrets::SecretBytes::new(Vec::new()),
                name,
                "http://127.0.0.1:11434/api/chat",
            )
            .unwrap(),
        )
    };
    let core = SageCore::new(CoreConfig::for_test(root.path()), provider).unwrap();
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
    let (session, mut receiver) = connect(&core, true).await;
    let reader = PathBuf::from(std::env::var_os("SAGE_SCREEN_FORMULA_TEST_READER").unwrap());
    let fixtures = PathBuf::from(std::env::var_os("SAGE_SCREEN_FORMULA_TEST_FIXTURES").unwrap());
    let cases = [
        (
            "selection",
            "power.txt",
            "What does this selected formula do?",
            Scope::Selection,
            "P = I * V",
            "From your selection",
            ["power", "current", "voltage"],
        ),
        (
            "visible_text",
            "spreadsheet.txt",
            "Walk me through the visible expression.",
            Scope::Current,
            "=SUM(B2:B8)",
            "From the visible text",
            ["sum", "b2", "b8"],
        ),
        (
            "screen_ocr",
            "algebra.png",
            "How does the equation in this window work?",
            Scope::Current,
            "y = 3 * x + 2",
            "Recognized on screen",
            ["multiply", "add", "2"],
        ),
    ];
    let mut evidence = Vec::new();
    for (source, name, question, scope, formula, attribution, required) in cases {
        let task_id = core.submit_task(question).await.unwrap();
        let request = read_request(&mut receiver, scope).await;
        let output = Command::new(&reader)
            .arg(source)
            .arg(fixtures.join(name))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        let observed = reply["formula"].as_str().unwrap();
        if source == "screen_ocr" {
            let compact = |value: &str| {
                value
                    .chars()
                    .filter(|ch| !ch.is_whitespace())
                    .collect::<String>()
            };
            assert_eq!(compact(observed), compact(formula));
        } else {
            assert_eq!(observed, formula);
        }
        assert_eq!(reply["source"], source);
        respond(&core, &session, request, reply.clone()).await;
        let task = terminal(&core, task_id).await;
        assert_eq!(
            task.status,
            TaskStatus::Answered,
            "{source}: {:?}",
            task.final_outcome
        );
        let answer = task.final_outcome.unwrap();
        assert!(
            answer.contains(observed) && answer.contains(attribution),
            "{answer}"
        );
        assert!(
            answer.ends_with(&super::steps::calculation(observed).unwrap()),
            "{answer}"
        );
        let lower = answer.to_lowercase();
        for expected in required {
            assert!(lower.contains(expected), "missing {expected} in {answer}");
        }
        assert!(receiver.try_recv().is_err());
        evidence.push(json!({"request":question, "observation":reply, "answer":answer}));
    }
    if let Some(path) = std::env::var_os("SAGE_SCREEN_FORMULA_TEST_EVIDENCE") {
        std::fs::write(path, serde_json::to_vec_pretty(&evidence).unwrap()).unwrap();
    }
}
