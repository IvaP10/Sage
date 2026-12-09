use super::*;
use std::{path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use sage_protocol::sage::ipc::v2 as wire;
use tokio::{io::AsyncWriteExt, sync::mpsc};
use uuid::Uuid;

use crate::{
    config::CoreConfig,
    contracts::Verdict,
    domain::{ActionGraph, TaskStatus},
    engine::SageCore,
    events::CoreEventKind,
    execution::bridge::AdapterEndpoint,
    model::{ModelProvider, ModelTurn, ProviderDescriptor, ReplanContext, TurnContext},
};

fn filter() -> Query {
    Query {
        operations: vec!["crop".into(), "trim".into()],
        subjects: vec!["photo".into()],
        application: None,
    }
}

fn model_row(title: &str, source: Source) -> Match {
    Match {
        application: "Fixture Image Tool".into(),
        bundle_identifier: "org.example.image-tool".into(),
        code_digest: "1".repeat(64),
        source,
        title: title.into(),
        detail: None,
    }
}

#[test]
fn lookup_respects_a_named_app_and_distinguishes_a_verb_from_a_capability_label() {
    let verb_first = "Does the Workshop Studio app offer a command to export audio?";
    assert_eq!(
        named_application(verb_first).as_deref(),
        Some("Workshop Studio")
    );
    assert_eq!(
        operation_clause(verb_first),
        (vec!["export".into(), "audio".into()], true)
    );
    assert_eq!(
        operation_clause("Does Workshop Studio app support audio export?"),
        (vec!["audio".into(), "export".into()], false)
    );
    assert_eq!(
        named_application("Does any installed app support audio export?"),
        None
    );
}

#[test]
fn catalog_rejects_out_of_query_rows_and_rebound_learned_evidence() {
    let record = |row| {
        json!(Report {
            matches: vec![row],
            more_matches: false
        })
    };
    let query = filter();
    assert!(query.valid());
    let service = model_row("Crop photos", Source::MacosService);
    assert!(Report::from_value(record(service.clone()), &query, &[]).is_ok());
    assert!(
        Report::from_value(
            record(model_row("List photo transfers", Source::MacosService)),
            &query,
            &[]
        )
        .is_err()
    );
    assert!(
        Report::from_value(
            json!(Report {
                matches: vec![service.clone(), service],
                more_matches: false
            }),
            &query,
            &[]
        )
        .is_err()
    );
    let learned = model_row("Trim photos", Source::TestedControl);
    assert!(Report::from_value(record(learned.clone()), &query, &[]).is_err());
    let mut stored = Learned {
        bundle_identifier: learned.bundle_identifier.clone(),
        code_digest: "2".repeat(64),
        title: learned.title.clone(),
        detail: learned.detail.clone(),
    };
    assert!(Report::from_value(record(learned.clone()), &query, &[stored.clone()]).is_err());
    stored.code_digest = learned.code_digest.clone();
    assert!(Report::from_value(record(learned.clone()), &query, &[stored.clone()]).is_ok());
    let mut substituted = learned;
    substituted.detail = Some("An unrelated historical effect.".into());
    assert!(Report::from_value(record(substituted), &query, &[stored]).is_err());
}

struct LookupPlanner;

#[async_trait]
impl ModelProvider for LookupPlanner {
    fn descriptor(&self) -> ProviderDescriptor {
        crate::model::UnconfiguredModelProvider.descriptor()
    }
    async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
        unreachable!()
    }
    async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
        Err(changed())
    }

    async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
        assert!(context.planning.current_state["installed_app_lookup"] == true);
        assert!(
            context
                .planning
                .available_tools
                .iter()
                .all(|tool| tool.name == TOOL)
        );
        assert!(
            context.results.is_empty(),
            "Installed metadata must stay in the local task"
        );
        crate::model::parse_turn(
            &json!({"goal":"Find an installed photo tool","answer":"",
            "actions":[{"kind":TOOL,"payload":{"operations":["trim"],"subjects":["image files"],"application":null},"depends_on":[]}]})
            .to_string(),
            context.planning.task_id,
        )
    }
}

#[derive(Clone)]
enum Backend {
    Fixed,
    Updated,
    Installed(PathBuf),
}

async fn exercise(
    provider: Arc<dyn ModelProvider>,
    request: &str,
    backend: Backend,
) -> (Task, Vec<(String, Value)>) {
    let profile = tempfile::tempdir().unwrap();
    let core = SageCore::new(CoreConfig::for_test(profile.path()), provider).unwrap();
    let session = Uuid::new_v4().to_string();
    let (requests, mut rx) = mpsc::channel::<wire::AdapterRequest>(4);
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
            &[FEATURE.into()],
        )
        .await
        .unwrap();
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let collector = observed.clone();
    let worker = {
        let core = core.clone();
        tokio::spawn(async move {
            while let Some(request) = rx.recv().await {
                assert!(
                    matches!(request.operation.as_str(), READ | VERIFY),
                    "{}",
                    request.operation
                );
                assert!(
                    request.grant.is_none()
                        && request.application_target.is_none()
                        && request.browser_target.is_none()
                );
                let payload: Value = serde_json::from_str(&request.json).unwrap();
                assert_eq!(payload["learned"], json!([]));
                let reply = match &backend {
                    Backend::Installed(path) => {
                        let mut child = tokio::process::Command::new(path)
                            .stdin(std::process::Stdio::piped())
                            .stdout(std::process::Stdio::piped())
                            .kill_on_drop(true)
                            .spawn()
                            .unwrap();
                        {
                            let mut stdin = child.stdin.take().unwrap();
                            stdin.write_all(request.json.as_bytes()).await.unwrap();
                        }
                        let output = child.wait_with_output().await.unwrap();
                        assert!(output.status.success(), "{:?}", output.status);
                        serde_json::from_slice::<Value>(&output.stdout).unwrap()
                    }
                    _ => {
                        let title =
                            if matches!(backend, Backend::Updated) && request.operation == VERIFY {
                                "Trim a Photo"
                            } else {
                                "Crop a Photo"
                            };
                        json!(Report {
                            matches: vec![model_row(title, Source::MacosService)],
                            more_matches: false
                        })
                    }
                };
                collector.lock().unwrap().push((request.operation, payload));
                core.adapters
                    .complete(
                        &session,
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
        })
    };
    let mut events = core.events().subscribe();
    let id = core.submit_task(request.to_string()).await.unwrap();
    let run = tokio::time::timeout(Duration::from_secs(35), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.task_id != Some(id) {
                continue;
            }
            assert!(
                !matches!(
                    event.kind,
                    CoreEventKind::ApprovalRequested { .. }
                        | CoreEventKind::QuestionRequested { .. }
                ),
                "{:?}",
                event.kind
            );
            let task = core.get_task(id).await.unwrap();
            if task.status.is_terminal() {
                break task;
            }
        }
    })
    .await;
    worker.abort();
    let requests = observed.lock().unwrap().clone();
    let task = match run {
        Ok(task) => task,
        Err(error) => {
            let task = core.get_task(id).await.unwrap();
            panic!(
                "Lookup did not settle ({error}): {:?}, {:?}, {:?}, adapter {requests:?}",
                task.status,
                task.final_outcome,
                task.actions
                    .values()
                    .map(|state| (&state.status, &state.summary, &state.error))
                    .collect::<Vec<_>>()
            );
        }
    };
    (task, requests)
}

#[tokio::test]
async fn catalog_lookup_finishes_from_independent_evidence_and_refuses_changed_results() {
    let request = "Which installed apps can crop photos?";
    let (task, requests) = exercise(Arc::new(LookupPlanner), request, Backend::Fixed).await;
    assert_eq!(
        task.status,
        TaskStatus::Succeeded,
        "{:?}",
        task.final_outcome
    );
    assert_eq!(
        requests
            .iter()
            .map(|(operation, _)| operation.as_str())
            .collect::<Vec<_>>(),
        [READ, VERIFY]
    );
    assert_eq!(requests[0].1, requests[1].1);
    assert_eq!(
        requests[0].1["query"]["operations"],
        json!(["crop", "trim"])
    );
    assert_eq!(requests[0].1["query"]["subjects"], json!(["photo"]));
    assert_eq!(task.tool_results[0].verdict, Verdict::Confirmed);
    assert!(
        task.final_outcome
            .as_ref()
            .is_some_and(|text| format!("{text:?}").contains("Crop a Photo"))
    );

    let (changed, requests) = exercise(Arc::new(LookupPlanner), request, Backend::Updated).await;
    assert_ne!(changed.status, TaskStatus::Succeeded);
    assert!(
        changed
            .tool_results
            .iter()
            .all(|result| result.verdict != Verdict::Confirmed)
    );
    assert_eq!(
        requests
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        [READ, VERIFY]
    );
    assert_eq!(changed.status, TaskStatus::Failed);
}

#[tokio::test]
#[ignore = "requires the selected local 2B and a native metadata scanner compiled from Sage's Swift source"]
async fn selected_2b_finds_declared_capabilities_in_installed_apps() {
    let scanner = PathBuf::from(std::env::var_os("SAGE_APP_CAPABILITY_SCANNER").unwrap());
    assert!(scanner.is_absolute());
    let model = std::env::var("SAGE_APP_CAPABILITY_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let provider = Arc::new(
        crate::openai_provider::OpenAIResponsesProvider::configured(
            crate::secrets::SecretBytes::new(Vec::new()),
            model,
            "http://127.0.0.1:11434/api/chat",
        )
        .unwrap(),
    );
    let mut evidence = Vec::new();
    for (request, source, expected) in [
        (
            "Which of my installed apps can combine multiple PDFs into one?",
            "system_automator_action",
            "Combine PDF Pages",
        ),
        (
            "What installed application offers a service to open images?",
            "macos_service",
            "Open images",
        ),
        (
            "Does the Numbers app support a command to merge cells?",
            "scripting_dictionary",
            "merge",
        ),
    ] {
        let (task, requests) = exercise(
            provider.clone(),
            request,
            Backend::Installed(scanner.clone()),
        )
        .await;
        assert_eq!(
            task.status,
            TaskStatus::Succeeded,
            "{:?}\n{requests:?}",
            task.final_outcome
        );
        assert_eq!(
            requests
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            [READ, VERIFY]
        );
        assert_eq!(requests[0].1, requests[1].1);
        if source == "scripting_dictionary" {
            assert_eq!(requests[0].1["query"]["application"], "Numbers");
        }
        let offered_merge = task.final_outcome.as_deref().is_some_and(|answer|
            answer.contains("I can merge your static PDFs"));
        assert_eq!(offered_merge, source == "system_automator_action"
            && crate::document_worker_process::pdf_assembly::merge_is_available());
        assert_eq!(task.tool_results.len(), 1);
        let result = &task.tool_results[0];
        assert_eq!(result.verdict, Verdict::Confirmed);
        assert!(
            result.output["matches"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["title"] == expected && row["source"] == source),
            "{}\n{requests:?}",
            result.output
        );
        evidence.push(json!({"request":request, "operations":requests, "verified_result":result.output, "answer":task.final_outcome}));
    }
    if let Some(output) = std::env::var_os("SAGE_APP_CAPABILITY_EVIDENCE") {
        std::fs::write(output, serde_json::to_vec_pretty(&evidence).unwrap()).unwrap();
    }
}
