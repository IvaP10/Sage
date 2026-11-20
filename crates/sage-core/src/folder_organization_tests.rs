use std::{fs, path::Path, sync::Arc, time::Duration};

use async_trait::async_trait;
use serde_json::json;
use uuid::Uuid;

use crate::{
    CoreError, CoreResult, SageCore,
    config::CoreConfig,
    domain::{Action, ActionGraph, Task, TaskStatus},
    engine::ApprovalResolution,
    events::CoreEventKind,
    model::{
        ModelProvider, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext,
        UnconfiguredModelProvider,
    },
    secrets::testing::MemorySecretStore,
};

use super::TOOL;

#[cfg(target_os = "macos")]
#[path = "download_rename_flow_tests.rs"]
mod download_rename_flows;
#[path = "folder_topics_tests.rs"]
mod topic_flows;

pub(crate) struct PlanProvider;

#[async_trait]
impl ModelProvider for PlanProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "isolated-folder-plan".into(),
            ..UnconfiguredModelProvider.descriptor()
        }
    }

    async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
        unreachable!()
    }

    async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
        unreachable!()
    }

    async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
        assert!(context.results.is_empty());
        let [tool] = context.planning.available_tools.as_slice() else {
            panic!("The literal request must bind only one action");
        };
        assert!(matches!(tool.name.as_str(), TOOL | "create_schedule"));
        let arguments = tool.input_schema["properties"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, value)| (name.clone(), value.get("const").unwrap().clone()))
            .collect::<serde_json::Map<_, _>>();
        crate::model::parse_turn(
            &json!({"goal":"Prepare the folder organization","answer":"",
                "actions":[{"kind":tool.name,"payload":arguments,"depends_on":[]}]})
            .to_string(),
            context.planning.task_id,
        )
    }
}

#[derive(Clone, Copy)]
enum Decision {
    Approve,
    Deny,
    ReplaceRoot,
    AddFile,
}

#[derive(Clone, Copy)]
enum Operation {
    Preview,
    Organize,
    Apply(Uuid),
}

async fn review(
    core: &Arc<SageCore>,
    root: &Path,
    operation: Operation,
    decision: Decision,
) -> Task {
    let mut events = core.events().subscribe();
    let (request, conversation_id) = match operation {
        Operation::Preview => (
            format!("Preview organizing files in {root:?} by extension."),
            None,
        ),
        Operation::Organize => (format!("Organize files in {root:?} by extension."), None),
        Operation::Apply(conversation_id) => ("Apply this preview.".into(), Some(conversation_id)),
    };
    let task_id = core
        .submit_in_conversation(request, conversation_id, false, None)
        .await
        .unwrap();
    let preview = matches!(operation, Operation::Preview);
    let mut approvals = 0;
    let task = tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.task_id == Some(task_id)
                && let CoreEventKind::ApprovalRequested {
                    approval_id,
                    action_id,
                    digest,
                    explanation,
                    ..
                } = event.kind
            {
                approvals += 1;
                assert_eq!(
                    approvals, 1,
                    "one folder review covers its verified child operations"
                );
                let waiting = core.get_task(task_id).await.unwrap();
                assert!(matches!(&waiting.actions[&action_id].proposal.action,
                    Action::OrganizeFolder { organization }
                        if organization.root == root && organization.preview == preview));
                assert!(explanation.contains(root.to_str().unwrap()));
                if matches!(operation, Operation::Apply(_)) {
                    assert!(explanation.contains("Approve the exact moves from the preview"));
                    assert!(explanation.contains("TXT/alpha.txt"));
                    assert!(!explanation.contains("TXT/new.txt"));
                }
                assert!(fs::exists(root.join("alpha.txt")).unwrap());
                assert!(!root.join("TXT/alpha.txt").exists());
                let resolution = match decision {
                    Decision::Approve | Decision::ReplaceRoot | Decision::AddFile => {
                        match decision {
                            Decision::ReplaceRoot => {
                                fs::rename(root, root.with_file_name("original")).unwrap();
                                fs::create_dir(root).unwrap();
                                fs::write(root.join("alpha.txt"), "replacement").unwrap();
                            }
                            Decision::AddFile => {
                                fs::write(root.join("new.txt"), "unreviewed").unwrap();
                            }
                            _ => {}
                        }
                        ApprovalResolution::Approved {
                            native_authentication_satisfied: false,
                        }
                    }
                    Decision::Deny => ApprovalResolution::Denied,
                };
                core.resolve_approval(approval_id, task_id, action_id, &digest, resolution)
                    .await
                    .unwrap();
            }
            let task = core.get_task(task_id).await.unwrap();
            if !task.status.is_active() {
                break task;
            }
        }
    })
    .await
    .expect("folder task did not settle");
    assert_eq!(approvals, 1, "{:?}", task.final_outcome);
    task
}

fn core(profile: &Path, provider: Arc<dyn ModelProvider>) -> Arc<SageCore> {
    SageCore::new_with_secret_store(
        CoreConfig::for_test(profile),
        provider,
        Arc::new(MemorySecretStore::default()),
    )
    .unwrap()
}

async fn exercise(provider: Arc<dyn ModelProvider>) {
    let profile = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let root = files.path().canonicalize().unwrap();
    fs::write(root.join("alpha.txt"), "alpha evidence").unwrap();
    fs::write(root.join("chart.png"), [0u8, 1, 255]).unwrap();
    fs::write(root.join("conflict.png"), "original").unwrap();
    fs::write(root.join(".hidden.txt"), "hidden").unwrap();
    fs::create_dir(root.join("PNG")).unwrap();
    fs::write(root.join("PNG/conflict.png"), "already present").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("alpha.txt"), root.join("link.txt")).unwrap();
    let core = core(profile.path(), provider);
    let preview = review(&core, &root, Operation::Preview, Decision::Approve).await;
    assert_eq!(
        preview.status,
        TaskStatus::Succeeded,
        "{:?}",
        preview.final_outcome
    );
    assert_eq!(preview.completed_count(), 1);
    let answer = preview.final_outcome.as_deref().unwrap();
    assert!(answer.contains("TXT/alpha.txt") && answer.contains("PNG/chart.png"));
    assert!(root.join("alpha.txt").is_file() && root.join("chart.png").is_file());
    assert!(!root.join("TXT").exists());

    let applied = review(&core, &root, Operation::Organize, Decision::Approve).await;
    assert_eq!(
        applied.status,
        TaskStatus::Succeeded,
        "{:?}",
        applied.final_outcome
    );
    assert_eq!(applied.completed_count(), 4);
    assert!(
        applied
            .final_outcome
            .as_ref()
            .unwrap()
            .contains("Moved and verified 2 files")
    );
    assert!(!root.join("alpha.txt").exists() && !root.join("chart.png").exists());
    assert_eq!(
        fs::read_to_string(root.join("TXT/alpha.txt")).unwrap(),
        "alpha evidence"
    );
    assert_eq!(fs::read(root.join("PNG/chart.png")).unwrap(), [0u8, 1, 255]);
    assert_eq!(
        fs::read_to_string(root.join("conflict.png")).unwrap(),
        "original"
    );
    assert_eq!(
        fs::read_to_string(root.join("PNG/conflict.png")).unwrap(),
        "already present"
    );
    assert!(root.join(".hidden.txt").is_file());
    #[cfg(unix)]
    assert!(
        fs::symlink_metadata(root.join("link.txt"))
            .unwrap()
            .is_symlink()
    );
    let draft = crate::storage::LocalStore::skill_draft(&applied, "Review folder rules").unwrap();
    let [node] = draft.graph.nodes.as_slice() else {
        panic!("A captured organization should retain only its grouping rule");
    };
    assert!(
        matches!(&node.proposal.action, Action::OrganizeFolder { organization }
        if organization.root == root && !organization.preview)
    );
    assert!(node.proposal.metadata.is_empty());
    for remaining in (0..3).rev() {
        let task = core.get_task(applied.id).await.unwrap();
        let action = task.rollback_action_id.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match core.undo_last_action(applied.id, action).await {
                    Err(CoreError::PermissionRequired(reason))
                        if reason.starts_with("Wait for this task, its continuations") =>
                    {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    result => break result,
                }
            }
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            core.get_task(applied.id).await.unwrap().rollback_available,
            remaining > 0
        );
    }
    assert_eq!(
        fs::read_to_string(root.join("alpha.txt")).unwrap(),
        "alpha evidence"
    );
    assert_eq!(fs::read(root.join("chart.png")).unwrap(), [0u8, 1, 255]);
    assert!(!root.join("TXT").exists());
    assert!(root.join("PNG/conflict.png").is_file());
    println!(
        "Read-only preview, two verified moves, collision preservation and all three Undo steps passed."
    );
}

#[tokio::test]
async fn folder_organization_uses_one_review_and_verified_undo() {
    exercise(Arc::new(PlanProvider)).await;
}

#[tokio::test]
async fn denied_or_replaced_organization_folders_do_not_move_files() {
    for decision in [Decision::Deny, Decision::ReplaceRoot] {
        let profile = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let root = files.path().canonicalize().unwrap().join("selected");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("alpha.txt"), "submitted").unwrap();
        let core = core(profile.path(), Arc::new(PlanProvider));
        let task = review(&core, &root, Operation::Organize, decision).await;
        assert_ne!(
            task.status,
            TaskStatus::Succeeded,
            "{:?}",
            task.final_outcome
        );
        assert!(!root.join("TXT").exists());
        assert!(root.join("alpha.txt").is_file());
        if matches!(decision, Decision::ReplaceRoot) {
            let old = root.with_file_name("original");
            assert!(old.join("alpha.txt").is_file() && !old.join("TXT").exists());
        }
    }
}

async fn exercise_retained_preview(provider: Arc<dyn ModelProvider>) {
    let profile = tempfile::tempdir().unwrap();
    let secret = Arc::new(MemorySecretStore::default());
    let core = SageCore::new_with_secret_store(
        CoreConfig::for_test(profile.path()),
        provider,
        secret.clone(),
    )
    .unwrap();
    let files = tempfile::tempdir().unwrap();
    let root = files.path().canonicalize().unwrap();
    fs::write(root.join("alpha.txt"), "previewed text").unwrap();
    fs::write(root.join("figure.png"), [0, 1, 2]).unwrap();
    let preview = review(&core, &root, Operation::Preview, Decision::Approve).await;
    assert_eq!(
        preview.status,
        TaskStatus::Succeeded,
        "{:?}",
        preview.final_outcome
    );
    assert!(
        preview
            .final_outcome
            .unwrap()
            .contains("Apply this preview")
    );
    assert!(!root.join("TXT").exists() && !root.join("PNG").exists());
    let conversation_id = preview.conversation_id.unwrap();
    drop(core);

    let reopened = SageCore::new_with_secret_store(
        CoreConfig::for_test(profile.path()),
        Arc::new(UnconfiguredModelProvider),
        secret,
    )
    .unwrap();
    let other = reopened
        .submit_task("Show the current date.")
        .await
        .unwrap();
    let other_conversation = reopened.get_task(other).await.unwrap().conversation_id;
    let error = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if !reopened.get_task(other).await.unwrap().status.is_active() {
                break reopened
                    .submit_in_conversation(
                        "Apply the folder preview.".into(),
                        other_conversation,
                        false,
                        None,
                    )
                    .await
                    .unwrap_err();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        error.to_string().contains("in this conversation first"),
        "{error}"
    );
    let operation = Operation::Apply(conversation_id);
    let denied = review(&reopened, &root, operation, Decision::Deny).await;
    assert_ne!(denied.status, TaskStatus::Succeeded);
    let stale = review(&reopened, &root, operation, Decision::AddFile).await;
    assert_eq!(
        stale.status,
        TaskStatus::Failed,
        "{:?}",
        stale.final_outcome
    );
    assert!(
        stale
            .final_outcome
            .as_deref()
            .unwrap()
            .contains("preview no longer matches"),
        "{:?}",
        stale.final_outcome
    );
    assert_eq!(
        stale.actions.len(),
        1,
        "a stale preview must stop before any child is added"
    );
    assert!(root.join("alpha.txt").is_file() && root.join("figure.png").is_file());
    assert!(!root.join("TXT").exists() && !root.join("PNG").exists());
    assert_eq!(
        fs::read_to_string(root.join("new.txt")).unwrap(),
        "unreviewed"
    );
    fs::remove_file(root.join("new.txt")).unwrap();

    let applied = review(&reopened, &root, operation, Decision::Approve).await;
    assert_eq!(
        applied.status,
        TaskStatus::Succeeded,
        "{:?}",
        applied.final_outcome
    );
    assert_eq!(applied.completed_count(), 5);
    assert_eq!(
        fs::read_to_string(root.join("TXT/alpha.txt")).unwrap(),
        "previewed text"
    );
    assert_eq!(fs::read(root.join("PNG/figure.png")).unwrap(), [0, 1, 2]);
    assert!(!root.join("alpha.txt").exists() && !root.join("figure.png").exists());
    let draft =
        crate::storage::LocalStore::skill_draft(&applied, "Sort the selected folder").unwrap();
    assert_eq!(draft.graph.nodes.len(), 1);
    assert!(draft.graph.nodes[0].proposal.metadata.is_empty());
    println!(
        "The reviewed preview reopened, rejected an unrelated conversation and an added file, then applied the two exact routes after approval."
    );
}

#[tokio::test]
async fn retained_folder_preview_requires_exact_current_same_chat_plan() {
    exercise_retained_preview(Arc::new(PlanProvider)).await;
}

#[test]
fn preview_lifecycle_requires_a_complete_request() {
    let request = crate::folder_organization_request::parse(
        "Show me what \"/tmp/any folder\" would look like if you grouped the files by extension, but don't change anything yet.",
        &[],
    ).unwrap();
    assert_eq!(request.root, Path::new("/tmp/any folder"));
    assert!(request.preview);
    assert!(crate::folder_organization_request::applies_preview(
        "Please apply that organization preview."
    ));
    assert!(!crate::folder_organization_request::applies_preview(
        "Apply the preview and email it."
    ));
}

#[tokio::test]
#[ignore = "requires the selected Ollama 2B model on loopback"]
async fn local_2b_previews_and_organizes_a_folder() {
    let model = std::env::var("SAGE_ORGANIZATION_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let provider = Arc::new(
        crate::openai_provider::OpenAIResponsesProvider::configured(
            crate::secrets::SecretBytes::new(Vec::new()),
            model,
            "http://127.0.0.1:11434/api/chat",
        )
        .unwrap(),
    );
    exercise(provider).await;
}

#[tokio::test]
#[ignore = "requires the selected Ollama 2B model on loopback"]
async fn local_2b_creates_a_retained_folder_preview() {
    let model = std::env::var("SAGE_ORGANIZATION_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let provider = Arc::new(
        crate::openai_provider::OpenAIResponsesProvider::configured(
            crate::secrets::SecretBytes::new(Vec::new()),
            model,
            "http://127.0.0.1:11434/api/chat",
        )
        .unwrap(),
    );
    exercise_retained_preview(provider).await;
}
