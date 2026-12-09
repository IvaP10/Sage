use std::{fs, sync::Arc, time::Duration};

use async_trait::async_trait;
use chrono::{NaiveDate, SecondsFormat};
use tokio::time::timeout;

use super::*;
use crate::{
    SageCore,
    config::CoreConfig,
    contracts::{Effect, ResourceScope},
    domain::{ActionGraph, ActionNode},
    engine::ApprovalResolution,
    events::CoreEventKind,
    model::{
        ModelProvider, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext,
        UnconfiguredModelProvider,
    },
    openai_provider::OpenAIResponsesProvider,
    secrets::SecretBytes,
};

const QUESTION: &str = "Hey Sage, what files did you modify this morning?";

#[test]
fn relative_periods_use_the_request_clock_and_keep_operation_scope() {
    let local_day = NaiveDate::from_ymd_opt(2026, 2, 13).unwrap();
    let now = Local
        .from_local_datetime(&local_day.and_hms_opt(10, 35, 12).unwrap())
        .single()
        .unwrap()
        .with_timezone(&Utc);
    let query = |text: &str| {
        let mut task = Task::new(text);
        task.created_at = now;
        match requested(&task) {
            Some(Action::InspectFileActivity { activity }) => Some(activity),
            _ => None,
        }
    };
    let morning = query(QUESTION).unwrap();
    assert_eq!(morning.before, now);
    assert_eq!(
        morning.from.with_timezone(&Local).naive_local(),
        local_day.and_hms_opt(0, 0, 0).unwrap()
    );
    assert_eq!(morning.operation, None);
    for (request, expected) in [
        ("Which files did you rename yesterday?", Operation::Rename),
        ("What files did you create today?", Operation::CreateFile),
        (
            "Which folders did you create today?",
            Operation::CreateFolder,
        ),
        (
            "Show me the files Sage deleted on 2026-02-01.",
            Operation::Delete,
        ),
        (
            "Which files did you copy in the last 20 minutes?",
            Operation::Copy,
        ),
    ] {
        assert_eq!(query(request).unwrap().operation, Some(expected));
    }
    let recent = query("Show your file activity in the last 2 hours").unwrap();
    assert_eq!(recent.from, now - TimeDelta::hours(2));
    for command in [
        "What files did I modify this morning?",
        "Tell me how I should modify this file today.",
        "What files did you modify this morning in /tmp/specific?",
        "Which file did you rename from example.txt today?",
        "What files did you copy and delete today?",
        "What files did you modify this morning and tomorrow?",
        "What files did you modify this morning and send me the report?",
        "Show the file activity this afternoon.",
        "Repeat ‘what files did you modify this morning?’",
    ] {
        assert!(query(command).is_none(), "{command}");
    }
}

struct Planner(Option<OpenAIResponsesProvider>);

#[async_trait]
impl ModelProvider for Planner {
    fn descriptor(&self) -> ProviderDescriptor {
        self.0.as_ref().map_or_else(
            || UnconfiguredModelProvider.descriptor(),
            |model| model.descriptor(),
        )
    }

    async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
        unreachable!()
    }
    async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
        unreachable!()
    }

    async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
        assert!(
            context.results.is_empty(),
            "The model should never be asked to summarize a retained journal page"
        );
        let mut offered = context
            .planning
            .available_tools
            .iter()
            .filter(|tool| tool.name != "ask_user");
        let tool = offered.next().unwrap();
        assert_eq!(tool.name, TOOL);
        assert!(offered.next().is_none());
        let scope = &tool.input_schema["properties"]["activity"]["const"];
        let _: Query = serde_json::from_value(scope.clone()).unwrap();
        assert!(
            !context
                .planning
                .current_state
                .to_string()
                .contains("fixture-report-")
        );
        if let Some(model) = &self.0 {
            return model.next_turn(context).await;
        }
        crate::model::parse_turn(
            &json!({"goal":"Show verified file history","answer":"","actions":[
                {"kind":TOOL,"payload":{"activity":scope},"depends_on":[]}
            ]})
            .to_string(),
            context.planning.task_id,
        )
    }
}

fn plan(actions: Vec<Action>) -> ActionGraph {
    let task_id = Uuid::new_v4();
    let mut previous = None;
    let nodes = actions
        .into_iter()
        .map(|action| {
            let id = Uuid::new_v4();
            let node = ActionNode {
                proposal: ActionProposal {
                    id,
                    task_id,
                    action,
                    target_resource: "fixture file".into(),
                    expected_outcome: ExpectedOutcome::UserAnswered,
                    provenance: Provenance::user(),
                    metadata: Default::default(),
                },
                depends_on: previous.into_iter().collect(),
            };
            previous = Some(id);
            node
        })
        .collect();
    ActionGraph {
        goal: "Carry out the fixture file changes".into(),
        nodes,
    }
}

async fn settle(
    core: &Arc<SageCore>,
    id: Uuid,
    allow_approvals: bool,
    mut events: tokio::sync::broadcast::Receiver<crate::events::CoreEvent>,
) -> Task {
    timeout(Duration::from_secs(110), async {
        loop {
            let task = core.get_task(id).await.unwrap();
            if !task.status.is_active() {
                return task;
            }
            assert_ne!(task.status, TaskStatus::WaitingForUser);
            if let Ok(Ok(event)) = timeout(Duration::from_millis(75), events.recv()).await
                && event.task_id == Some(id)
                && let CoreEventKind::ApprovalRequested {
                    approval_id,
                    action_id,
                    digest,
                    ..
                } = event.kind
            {
                assert!(
                    allow_approvals,
                    "An exact historical query should run without another review"
                );
                core.resolve_approval(
                    approval_id,
                    id,
                    action_id,
                    &digest,
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: true,
                    },
                )
                .await
                .unwrap();
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn file_activity_paginates_verified_mutations_and_follows_exact_undo() {
    exercise(None).await;
}

#[tokio::test]
#[ignore = "requires the selected local 2B on loopback; uses real synthetic file effects and no native windows"]
async fn local_2b_answers_the_morning_file_activity_request() {
    let name = std::env::var("SAGE_FILE_ACTIVITY_TEST_MODEL").unwrap();
    assert_eq!(name, "qwen3.5:2b-q4_K_M");
    let provider = OpenAIResponsesProvider::configured(
        SecretBytes::new(Vec::new()),
        name,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    exercise(Some(provider)).await;
}

async fn exercise(model: Option<OpenAIResponsesProvider>) {
    let profile = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let root = files.path().canonicalize().unwrap();
    let config = CoreConfig::for_test(profile.path());
    let store =
        LocalStore::open_encrypted(&config.database_path, &SecretBytes::new(vec![17; 32])).unwrap();
    let core = SageCore::new(config, Arc::new(Planner(model))).unwrap();
    let resources = vec![ResourceScope {
        root: root.clone(),
        effects: [Effect::Read, Effect::Create].into(),
    }];
    let mut actions: Vec<_> = (0..19)
        .map(|index| Action::WriteFile {
            path: root.join(format!("fixture-report-{index:02}.txt")),
            content: format!("Synthetic data {index}\n"),
            overwrite: false,
        })
        .collect();
    let original = root.join("fixture-report-08.txt");
    let moved = root.join("Renamed field report.txt");
    let copied = root.join("Copied report.txt");
    actions.extend([
        Action::CopyFile {
            source: original.clone(),
            destination: copied.clone(),
        },
        Action::MoveFile {
            source: original.clone(),
            destination: moved.clone(),
        },
    ]);
    let events = core.events().subscribe();
    let source = core
        .submit_scoped(
            "Run approved synthetic file operations".into(),
            None,
            false,
            Some(plan(actions)),
            resources,
        )
        .await
        .unwrap();
    let source = settle(&core, source, true, events).await;
    assert_eq!(
        source.status,
        TaskStatus::Succeeded,
        "{:?}",
        source.final_outcome
    );
    assert_eq!(source.completed_count(), 21);
    assert!(!original.exists());
    assert!(moved.is_file() && copied.is_file());

    let Action::InspectFileActivity { activity: query } = requested(&Task::new(QUESTION)).unwrap()
    else {
        unreachable!()
    };
    let noon = Local
        .from_local_datetime(
            &query
                .from
                .with_timezone(&Local)
                .date_naive()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
        )
        .earliest()
        .unwrap()
        .with_timezone(&Utc);
    let scratch = source.tool_results.clone();
    store.with_connection(|db| {
        let origin = query.from + TimeDelta::seconds(1);
        for (index, result) in scratch.iter().enumerate() {
            let at = match index {
                0 => query.from - TimeDelta::nanoseconds(1),
                1 => noon,
                2 => query.from,
                3 => origin,
                _ => origin + TimeDelta::nanoseconds(index as i64),
            };
            assert_eq!(db.execute("UPDATE action_journal SET verification_json=json_set(verification_json,'$.observed_at',?1)
                WHERE action_id=?2 AND state='confirmed'",params![at.to_rfc3339_opts(SecondsFormat::AutoSi,index%2==0),result.action_id.to_string()])?,1);
        }
        // A receipt with a mismatched proof cannot become a displayed effect.
        db.execute("UPDATE action_journal SET verification_json=json_set(verification_json,'$.action_digest',?1) WHERE action_id=?2",
            params!["00".repeat(32),scratch[5].action_id.to_string()])?;
        Ok(())
    }).unwrap();

    let events = core.events().subscribe();
    let report_id = core.submit_task(QUESTION).await.unwrap();
    let report_task = settle(&core, report_id, false, events).await;
    assert_eq!(
        report_task.status,
        TaskStatus::Succeeded,
        "{:?}",
        report_task.final_outcome
    );
    assert!(has_report(&report_task));
    assert_eq!(report_task.completed_count(), 1);
    assert!(
        report_task
            .tool_results
            .iter()
            .all(|result| result.verdict == Verdict::Confirmed)
    );
    assert!(
        !serde_json::to_string(&report_task)
            .unwrap()
            .contains("fixture-report-")
    );
    assert!(
        core.file_activity_page(source.id, None).await.is_err(),
        "A mutation task isn't a file activity query"
    );

    let first = core.file_activity_page(report_id, None).await.unwrap();
    let next = first.next.clone().expect("first page is bounded");
    let second = core
        .file_activity_page(report_id, Some(next.clone()))
        .await
        .unwrap();
    assert_eq!(first.entries.len(), 16);
    assert_eq!(
        second.entries.len(),
        2,
        "The report excludes two out-of-range effects and a mismatched proof"
    );
    assert!(second.next.is_none());
    let all = first
        .entries
        .iter()
        .chain(&second.entries)
        .collect::<Vec<_>>();
    assert!(all.windows(2).all(|pair| pair[0].when >= pair[1].when));
    assert_eq!(all.last().unwrap().when, query.from);
    assert!(all.iter().all(|row| row.run == source.id));
    let newest = &first.entries[0];
    assert_eq!(newest.label, "Renamed");
    assert_eq!(newest.source.as_ref(), Some(&original));
    assert_eq!(newest.path, moved);
    assert_eq!(newest.undo, "available");
    assert!(all.iter().skip(1).all(|entry| entry.undo.is_empty()));
    use sage_protocol::sage::ipc::v2::core_event::Event as WireEvent;
    let denied = crate::ipc::file_activity_command(&core, report_id, "", false).await;
    assert!(matches!(denied, WireEvent::Error(error) if error.message.contains(FEATURE)));
    let wire = crate::ipc::file_activity_command(&core, report_id, "", true).await;
    let WireEvent::FileActivityPage(wire_page) = wire else {
        panic!("Expected authenticated file activity page, got {wire:?}");
    };
    assert_eq!(wire_page.task_id, report_id.to_string());
    assert_eq!(wire_page.entries.len(), first.entries.len());
    assert_eq!(wire_page.next_cursor, next);
    assert_eq!(wire_page.entries[0].source_task_id, newest.run.to_string());
    assert_eq!(wire_page.entries[0].action_id, newest.action.to_string());
    assert_eq!(wire_page.entries[0].path, moved.to_str().unwrap());
    let mut cursor: Cursor = serde_json::from_str(&next).unwrap();
    cursor.query_sha256 = "f".repeat(64);
    let wrong_cursor = serde_json::to_string(&cursor).unwrap();
    assert!(
        core.file_activity_page(report_id, Some(wrong_cursor))
            .await
            .is_err()
    );

    core.undo_last_action(newest.run, newest.action)
        .await
        .unwrap();
    assert!(original.is_file() && !moved.exists());
    let refreshed = core.file_activity_page(report_id, None).await.unwrap();
    assert!(refreshed.entries[0].undone && refreshed.entries[0].undo.is_empty());
    assert_eq!(refreshed.entries[1].label, "Copied");
    assert_eq!(refreshed.entries[1].undo, "available");
    if let Some(path) = std::env::var_os("SAGE_FILE_ACTIVITY_TEST_RESULT") {
        fs::write(path,serde_json::to_vec_pretty(&json!({"activity_task":report_task,"first_page":first,"next_page":second,"after_undo":refreshed})).unwrap()).unwrap();
    }
    // Retiring a source removes access on a subsequent page read. Retiring the
    // query itself also prevents a previously issued cursor from reviving it.
    store
        .with_connection(|db| {
            db.execute(
                "INSERT INTO retired_task_data VALUES(?1,CURRENT_TIMESTAMP)",
                [source.id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(
        core.file_activity_page(report_id, None)
            .await
            .unwrap()
            .entries
            .is_empty()
    );
    store
        .with_connection(|db| {
            db.execute(
                "INSERT INTO retired_task_data VALUES(?1,CURRENT_TIMESTAMP)",
                [report_id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(
        core.file_activity_page(report_id, Some(next))
            .await
            .is_err()
    );
}
