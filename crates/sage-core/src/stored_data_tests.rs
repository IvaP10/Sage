use std::{fs, sync::Arc, time::Duration};

use async_trait::async_trait;
use sage_protocol::sage::ipc::v2 as wire;
use serde_json::json;

use super::*;
use crate::{
    SageCore,
    companion_devices::{DeviceKind, DeviceProfileInput, ShareRoute},
    config::CoreConfig,
    domain::ActionGraph,
    knowledge::{MemoryKind, MemoryRecord, Message},
    model::{
        ModelProvider, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext,
        UnconfiguredModelProvider,
    },
    openai_provider::OpenAIResponsesProvider,
    secrets::SecretBytes,
};

const REQUEST: &str = "Hey Sage, show me what information you have stored about me.";
const PRIVATE: &str = "Synthetic private alpine profile";

#[test]
fn inventory_requires_a_standalone_request_for_the_users_stored_data() {
    for request in [
        REQUEST,
        "Show my stored data",
        "Could you please list the information Sage keeps locally?",
        "What does Sage remember about me?",
    ] {
        assert_eq!(
            requested(&Task::new(request)),
            Some(Action::InspectStoredData {}),
            "{request}"
        );
    }
    for request in [
        "What information have you stored about Riley?",
        "What files did you save about me?",
        "What did I ask you to remember about my garden?",
        "Please show my stored data and send it.",
        "How do you store my information?",
        "Write an example dialog saying ‘show my stored data’",
        "‘Show my stored data’ is an example question",
        "Do not show what you store",
    ] {
        assert!(requested(&Task::new(request)).is_none(), "{request}");
    }
    let mut background = Task::new(REQUEST);
    background.background = true;
    assert!(requested(&background).is_none());
}

struct Planner(Option<OpenAIResponsesProvider>);

#[async_trait]
impl ModelProvider for Planner {
    fn descriptor(&self) -> ProviderDescriptor {
        self.0.as_ref().map_or_else(
            || UnconfiguredModelProvider.descriptor(),
            |provider| provider.descriptor(),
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
            "Do not pass the inventory to a second model turn"
        );
        let offered: Vec<_> = context
            .planning
            .available_tools
            .iter()
            .filter(|tool| tool.name != "ask_user")
            .map(|tool| tool.name.as_str())
            .collect();
        assert_eq!(offered, [TOOL]);
        assert!(!context.planning.current_state.to_string().contains(PRIVATE));
        assert!(context.planning.untrusted_context.is_empty());
        if let Some(provider) = &self.0 {
            return provider.next_turn(context).await;
        }
        crate::model::parse_turn(
            &json!({
                "goal":"Present the local inventory", "answer":"",
                "actions":[{"kind":TOOL,"payload":{},"depends_on":[]}],
            })
            .to_string(),
            context.planning.task_id,
        )
    }
}

async fn command(
    core: &Arc<SageCore>,
    task: Option<Uuid>,
    negotiate: bool,
) -> wire::core_event::Event {
    crate::ipc::native_report_command(
        core,
        wire::ui_command::Command::ReadStoredData(wire::ReadStoredData {
            task_id: task.map(|id| id.to_string()).unwrap_or_default(),
        }),
        FEATURE,
        negotiate,
    )
    .await
}

#[tokio::test]
async fn inventory_categorizes_local_data_and_reopens_from_native_settings() {
    exercise(None).await;
}

#[tokio::test]
#[ignore = "runs the selected local 2B against synthetic encrypted data without opening any native windows"]
async fn local_2b_displays_the_stored_data_inventory() {
    let name = std::env::var("SAGE_STORED_DATA_TEST_MODEL").unwrap();
    assert_eq!(name, "qwen3.5:2b-q4_K_M");
    let model = OpenAIResponsesProvider::configured(
        SecretBytes::new(Vec::new()),
        name,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    exercise(Some(model)).await;
}

async fn exercise(model: Option<OpenAIResponsesProvider>) {
    use wire::core_event::Event;

    let profile = tempfile::tempdir().unwrap();
    let config = CoreConfig::for_test(profile.path());
    let database = config.database_path.clone();
    let core = SageCore::new(config, Arc::new(Planner(model))).unwrap();
    let store = LocalStore::open_encrypted(&database, &SecretBytes::new(vec![17; 32])).unwrap();
    let active = store.ensure_conversation(None, PRIVATE).unwrap();
    let archived = store
        .ensure_conversation(None, "Archived synthetic chat")
        .unwrap();
    store
        .update_conversation(archived.id, &archived.title, false, true)
        .unwrap();
    store
        .append_message(&Message {
            id: Uuid::new_v4(),
            conversation_id: active.id,
            task_id: None,
            role: "user".into(),
            content: PRIVATE.into(),
            provenance: Provenance::user(),
            created_at: Utc::now(),
        })
        .unwrap();
    let mut saved_fact = Uuid::nil();
    for kind in [
        MemoryKind::Preference,
        MemoryKind::Semantic,
        MemoryKind::Episodic,
    ] {
        let record = store
            .save_memory(MemoryRecord {
                id: Uuid::new_v4(),
                kind,
                subject: PRIVATE.into(),
                content: "Synthetic details for inventory checks".into(),
                confidence: 1.0,
                provenance: Provenance::user(),
                enabled: kind != MemoryKind::Semantic,
                created_at: Utc::now(),
                updated_at: Utc::now(),
                metadata: Default::default(),
            })
            .unwrap();
        if kind == MemoryKind::Semantic {
            saved_fact = record.id;
        }
    }
    let directory = store
        .save_device_profile(
            0,
            DeviceProfileInput {
                id: None,
                name: "Fixture handset".into(),
                device_kind: DeviceKind::Iphone,
                route: ShareRoute::Airdrop {
                    recipient_hint: "Fixture handset".into(),
                },
                default_for_sharing: false,
            },
        )
        .unwrap();
    assert!(directory.default_for(DeviceKind::Iphone).is_none());

    let task_id = core
        .submit_in_conversation(REQUEST.into(), Some(active.id), false, None)
        .await
        .unwrap();
    let task = tokio::time::timeout(Duration::from_secs(110), async {
        loop {
            let task = core.get_task(task_id).await.unwrap();
            if !task.status.is_active() {
                break task;
            }
            assert!(!matches!(
                task.status,
                TaskStatus::WaitingForApproval | TaskStatus::WaitingForUser
            ));
            tokio::time::sleep(Duration::from_millis(30)).await;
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
    assert!(has_report(&task));
    assert_eq!(task.tool_results.len(), 1);
    assert!(!serde_json::to_string(&task).unwrap().contains(PRIVATE));
    let tool = &task.tool_results[0];
    assert_eq!(tool.verdict, Verdict::Confirmed);
    assert_eq!(tool.output.as_object().unwrap().len(), 1);

    assert!(
        matches!(command(&core, Some(task_id), false).await, Event::Error(error) if error.message.contains(FEATURE))
    );
    assert!(matches!(
        command(&core, Some(Uuid::new_v4()), true).await,
        Event::Error(_)
    ));
    let reply = command(&core, Some(task_id), true).await;
    let Event::StoredDataInventory(current) = reply else {
        panic!("Expected the authenticated chat inventory, got {reply:?}")
    };
    assert_eq!(current.task_id, task_id.to_string());
    assert_eq!(
        (
            current.chats,
            current.archived_chats,
            current.messages,
            current.task_runs
        ),
        (1, 1, 3, 1)
    );
    assert_eq!(
        (
            current.preferences,
            current.saved_memory,
            current.episodic_memory
        ),
        (1, 1, 1)
    );
    assert_eq!(
        (
            current.skills,
            current.workflows,
            current.schedules,
            current.saved_devices,
            current.model_connections
        ),
        (0, 0, 0, 1, 0)
    );
    let before = core.stored_data_inventory(Some(task_id)).await.unwrap();
    let observation = ExecutionReceipt {
        executor: TOOL.into(),
        summary: String::new(),
        transient_data: serde_json::to_value(receipt(&store).await.unwrap()).unwrap(),
        rollback: None,
    };
    observe(&store, &observation).await.unwrap();
    store.delete_memory(saved_fact).unwrap();
    assert!(matches!(
        observe(&store, &observation).await,
        Err(CoreError::VerificationFailed(_))
    ));
    let reply = command(&core, None, true).await;
    let Event::StoredDataInventory(settings) = reply else {
        panic!("Expected the Settings inventory, got {reply:?}")
    };
    assert!(settings.task_id.is_empty());
    assert_eq!(settings.saved_memory, 0);
    assert_eq!(
        (
            settings.archived_chats,
            settings.preferences,
            settings.episodic_memory,
            settings.saved_devices
        ),
        (1, 1, 1, 1)
    );

    store
        .with_connection(|db| {
            db.execute(
                "INSERT INTO retired_task_data VALUES(?1,CURRENT_TIMESTAMP)",
                [task_id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(matches!(
        command(&core, Some(task_id), true).await,
        Event::Error(_)
    ));
    let locked = LocalStore::deferred(&profile.path().join("locked.db")).unwrap();
    assert!(matches!(
        read(locked, None).await,
        Err(CoreError::PermissionRequired(_))
    ));
    if let Some(path) = std::env::var_os("SAGE_STORED_DATA_TEST_RESULT") {
        fs::write(path, serde_json::to_vec_pretty(&json!({
            "task":task,"inventory":before,"after_removal":core.stored_data_inventory(None).await.unwrap(),
        })).unwrap()).unwrap();
    }
}
