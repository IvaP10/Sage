use super::*;
use crate::{
    config::CoreConfig,
    contracts::Verdict,
    document_review,
    document_set::tests::pdf_fixture,
    domain::{ActionGraph, Task, TaskStatus},
    engine::ApprovalResolution,
    events::CoreEventKind,
    generation_queue::Priority,
    model::{
        ModelProvider, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext,
    },
    openai_provider::OpenAIResponsesProvider,
    secrets::SecretBytes,
};
use async_trait::async_trait;
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::sync::{Notify, Semaphore, mpsc};

struct RecordedModel {
    selected: OpenAIResponsesProvider,
    first_excerpt_entered: Notify,
    release_first_excerpt: Semaphore,
    excerpt_calls: AtomicUsize,
    active: AtomicBool,
    calls: Mutex<Vec<(Uuid, &'static str)>>,
}

struct ActiveTurn<'a>(&'a AtomicBool);

impl Drop for ActiveTurn<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl RecordedModel {
    fn enter(&self, context: &TurnContext, stage: &'static str) -> ActiveTurn<'_> {
        assert!(
            !self.active.swap(true, Ordering::AcqRel),
            "Local model turns overlapped"
        );
        self.calls
            .lock()
            .unwrap()
            .push((context.planning.task_id, stage));
        ActiveTurn(&self.active)
    }
}

#[async_trait]
impl ModelProvider for RecordedModel {
    fn descriptor(&self) -> ProviderDescriptor {
        self.selected.descriptor()
    }

    fn tool_schema_limit(&self) -> Option<usize> {
        self.selected.tool_schema_limit()
    }

    fn data_destination(&self) -> CoreResult<Option<String>> {
        self.selected.data_destination()
    }

    fn data_release_payload(&self, context: &TurnContext) -> CoreResult<Vec<u8>> {
        self.selected.data_release_payload(context)
    }

    async fn create_plan(&self, context: PlanningContext) -> CoreResult<ActionGraph> {
        self.selected.create_plan(context).await
    }

    async fn replan(&self, context: ReplanContext) -> CoreResult<ActionGraph> {
        self.selected.replan(context).await
    }

    async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
        assert!(document_review::content::structured_selection(&context)?.is_some());
        let _active = self.enter(&context, "document evidence");
        if self.excerpt_calls.fetch_add(1, Ordering::AcqRel) == 0 {
            self.first_excerpt_entered.notify_one();
            let _hold = self.release_first_excerpt.acquire().await.unwrap();
        }
        self.selected.next_turn(context).await
    }

    async fn next_turn_stream_with_release_payload(
        &self,
        context: TurnContext,
        updates: mpsc::Sender<String>,
        payload: Vec<u8>,
    ) -> CoreResult<ModelTurn> {
        let _active = self.enter(&context, "foreground");
        self.selected
            .next_turn_stream_with_release_payload(context, updates, payload)
            .await
    }
}

async fn wait_for_queue(core: &Arc<SageCore>, priority: Priority, length: usize) {
    timeout(Duration::from_secs(6), async {
        while core.model_configuration().waiting_generations(priority) != length {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("The expected inference queue state never arrived");
}

async fn voice_submit(client: &mut tokio::io::DuplexStream, sequence: u64, text: &str) -> Uuid {
    let request_id = Uuid::new_v4().to_string();
    write_frame(
        client,
        &frame(
            sequence,
            wire::frame::Payload::UiCommand(wire::UiCommand {
                request_id: request_id.clone(),
                command: Some(wire::ui_command::Command::SubmitTask(wire::SubmitTask {
                    source: wire::InputSource::Voice as i32,
                    text: text.into(),
                    conversation_id: Uuid::new_v4().to_string(),
                    ..Default::default()
                })),
            }),
        ),
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(8), async {
        loop {
            if let Some(wire::frame::Payload::CoreEvent(event)) =
                read_frame(client).await.unwrap().payload
                && let Some(wire::core_event::Event::TaskAccepted(receipt)) = event.event
                && receipt.request_id == request_id
            {
                return Uuid::parse_str(&receipt.task_id).unwrap();
            }
        }
    })
    .await
    .expect("The native voice submission was not accepted")
}

async fn terminal(core: &Arc<SageCore>, id: Uuid) -> Task {
    timeout(Duration::from_secs(65), async {
        loop {
            let task = core.get_task(id).await.unwrap();
            assert!(
                !matches!(task.status, TaskStatus::WaitingForUser),
                "Unexpected clarification for synthetic task {id}: {:?}",
                task.actions
                    .values()
                    .map(|state| state.proposal.action.kind())
                    .collect::<Vec<_>>()
            );
            if !task.status.is_active() {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("The synthetic task did not settle")
}

async fn approve(
    core: &Arc<SageCore>,
    events: &mut tokio::sync::broadcast::Receiver<crate::events::CoreEvent>,
    task: Uuid,
    tool: &str,
) {
    timeout(Duration::from_secs(35), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.task_id != Some(task) {
                continue;
            }
            let snapshot = core.get_task(task).await.unwrap();
            if let CoreEventKind::ApprovalRequested {
                approval_id,
                action_id,
                digest,
                ..
            } = event.kind
            {
                assert_eq!(snapshot.actions[&action_id].proposal.action.kind(), tool);
                core.resolve_approval(
                    approval_id,
                    task,
                    action_id,
                    &digest,
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    },
                )
                .await
                .unwrap();
                break;
            }
            assert!(
                snapshot.status.is_active() && snapshot.status != TaskStatus::WaitingForUser,
                "{tool} did not reach review: {:?} {:?}",
                snapshot.status,
                snapshot.final_outcome
            );
        }
    })
    .await
    .expect("No exact review was prepared");
}

#[tokio::test]
#[ignore = "requires the signed PDF helpers and the selected local Ollama 2B"]
async fn native_voice_overtakes_waiting_paper_analysis_on_the_local_2b() {
    let model = std::env::var("SAGE_GENERATION_QUEUE_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let selected = OpenAIResponsesProvider::configured(
        SecretBytes::new(Vec::new()),
        model,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    let provider = Arc::new(RecordedModel {
        selected,
        first_excerpt_entered: Notify::new(),
        release_first_excerpt: Semaphore::new(0),
        excerpt_calls: AtomicUsize::new(0),
        active: AtomicBool::new(false),
        calls: Mutex::new(Vec::new()),
    });
    let data = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let workspace = workspace.path().canonicalize().unwrap();
    let destination = workspace.join("Coastal Study Review.md");
    let limitation = "The trial ran for only seven days, limiting long-term conclusions.";
    for index in 1..=2 {
        let title = format!("Coastal Study {index}");
        let contents = format!(
            "Methodology: Randomized crossover measurements.\nDataset: Four coastal weather stations.\nResults: The study recorded a {index} percent reduction in downtime.\n{limitation}\nReaders can find supplementary diagrams in the archive."
        );
        std::fs::write(
            workspace.join(format!("{title}.pdf")),
            pdf_fixture(&title, &contents),
        )
        .unwrap();
    }
    let voice_files = tempfile::tempdir().unwrap();
    let voice_files = voice_files.path().canonicalize().unwrap();
    let ordered = [voice_files.join("Zeta.pdf"), voice_files.join("Alpha.pdf")];
    for (path, title) in ordered.iter().zip(["Start", "End"]) {
        std::fs::write(path, pdf_fixture(title, title)).unwrap();
    }
    let merged = voice_files.join("Ordered.pdf");
    let core = SageCore::new(CoreConfig::for_test(data.path()), provider.clone()).unwrap();
    let (mut client, server) = tokio::io::duplex(256 * 1024);
    let key = [46; 32];
    let auth = Arc::new(IpcAuthenticator::new(SecretBytes::new(key.to_vec())));
    let connection = tokio::spawn(handle_connection(server, core.clone(), auth));
    super::protocol_v2_tests::handshake(&mut client, wire::ClientKind::Macos, &key).await;

    let mut events = core.events().subscribe();
    let review = core.submit_task(format!(
        "Create a literature review of the 2 research papers in folder \"{}\", comparing their methodologies, datasets, results, and limitations. Save it to \"{}\".",
        workspace.display(), destination.display(),
    )).await.unwrap();
    approve(&core, &mut events, review, document_review::TOOL).await;
    timeout(
        Duration::from_secs(12),
        provider.first_excerpt_entered.notified(),
    )
    .await
    .unwrap();
    wait_for_queue(&core, Priority::Background, 1).await;

    let stopped = voice_submit(
        &mut client,
        2,
        "What is the plural of the English word dog?",
    )
    .await;
    wait_for_queue(&core, Priority::Interactive, 1).await;
    core.control_task(stopped, TaskStatus::Paused)
        .await
        .unwrap();
    wait_for_queue(&core, Priority::Interactive, 0).await;
    core.control_task(stopped, TaskStatus::Running)
        .await
        .unwrap();
    wait_for_queue(&core, Priority::Interactive, 1).await;
    core.control_task(stopped, TaskStatus::Cancelled)
        .await
        .unwrap();
    wait_for_queue(&core, Priority::Interactive, 0).await;
    assert_eq!(terminal(&core, stopped).await.status, TaskStatus::Cancelled);
    let voice = voice_submit(
        &mut client,
        3,
        &format!(
            "Merge the PDFs \"{}\", followed by \"{}\" into \"{}\".",
            ordered[0].display(),
            ordered[1].display(),
            merged.display()
        ),
    )
    .await;
    wait_for_queue(&core, Priority::Interactive, 1).await;
    assert_eq!(
        core.model_configuration()
            .waiting_generations(Priority::Background),
        1
    );
    assert!(!destination.exists());
    provider.release_first_excerpt.add_permits(1);

    approve(&core, &mut events, voice, crate::pdf_assembly::MERGE_TOOL).await;
    let spoken = terminal(&core, voice).await;
    assert_eq!(
        spoken.status,
        TaskStatus::Succeeded,
        "{:?}",
        spoken.final_outcome
    );
    assert_eq!(spoken.tool_results.len(), 1);
    assert_eq!(spoken.tool_results[0].verdict, Verdict::Confirmed);
    assert_eq!(
        spoken.tool_results[0].output["source_page_counts"],
        json!([1, 1])
    );
    assert!(merged.is_file());
    let report = terminal(&core, review).await;
    assert_eq!(
        report.status,
        TaskStatus::Succeeded,
        "{:?}",
        report.final_outcome
    );
    let [result] = report.tool_results.as_slice() else {
        panic!("Expected one verified review")
    };
    assert_eq!(result.verdict, Verdict::Confirmed);
    assert_eq!(result.tool, document_review::TOOL);
    for source in result.output["sources"].as_array().unwrap() {
        assert_eq!(source["citations"], 4);
        assert_eq!(source["used_model"], true);
    }
    let markdown = std::fs::read_to_string(&destination).unwrap();
    assert!(
        markdown.contains(limitation) && markdown.contains("[S1]") && markdown.contains("[S2]")
    );
    let calls = provider.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        [
            (review, "foreground"),
            (review, "document evidence"),
            (voice, "foreground"),
            (review, "document evidence"),
        ]
    );
    if let Some(output) = std::env::var_os("SAGE_GENERATION_QUEUE_TEST_EVIDENCE") {
        let directory = PathBuf::from(output);
        std::fs::write(directory.join("Coastal Study Review.md"), markdown).unwrap();
        std::fs::write(
            directory.join("allocation.json"),
            serde_json::to_vec_pretty(&json!({
                "model": "qwen3.5:2b-q4_K_M",
                "native_voice": voice,
                "native_voice_answer": spoken.final_outcome,
                "native_voice_result": spoken.tool_results[0].output,
                "stopped_voice": stopped,
                "verified_document_review": review,
                "verified_document_result": result.output,
                "turn_order": calls,
                "background_waiting_before_voice": 1,
                "paused_waiter_released_and_requeued": true,
                "overlapping_turns": false,
            }))
            .unwrap(),
        )
        .unwrap();
    }
    drop(client);
    timeout(Duration::from_secs(3), connection)
        .await
        .unwrap()
        .unwrap()
        .ok();
}
