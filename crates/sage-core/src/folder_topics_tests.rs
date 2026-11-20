use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::{document_set::tests::pdf_fixture, folder_topics, model::ModelRole};

const TARGET: &str =
    "Air-source heat pumps used 30 percent less electricity for winter space heating.";
const ALSO_TARGET: &str =
    "Household efficiency improved when variable-speed heat pumps replaced electric furnaces.";
const OTHER: &str =
    "Orchard owners cultivated heirloom apples and sold their fruit at a harvest market.";
const SUBJECT: &str = "residential heat pump efficiency";
const BUCKET: &str = "Energy Readings";

struct TopicProvider {
    local: bool,
    invalid: bool,
    calls: AtomicUsize,
}

#[async_trait]
impl ModelProvider for TopicProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "folder-topic-fixture".into(),
            display_name: "Fixture topic model".into(),
            local: self.local,
            roles: vec![ModelRole::Reasoning],
        }
    }

    async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
        unreachable!()
    }

    async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
        unreachable!()
    }

    async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
        let Some((_, messages)) = folder_topics::structured_classification(&context)? else {
            return PlanProvider.next_turn(context).await;
        };
        assert!(context.planning.available_tools.is_empty());
        assert!(context.results.is_empty() && context.previous_calls.is_empty());
        self.calls.fetch_add(1, Ordering::SeqCst);
        let input = messages[1]["content"].as_str().unwrap();
        assert!(
            input.contains(SUBJECT)
                && !input.contains("report-a")
                && !input.contains("heat-pump-index")
        );
        let excerpts: Vec<serde_json::Value> =
            serde_json::from_str(&context.planning.untrusted_context[0].content).unwrap();
        let excerpt = excerpts
            .iter()
            .position(|entry| [TARGET, ALSO_TARGET].contains(&entry["text"].as_str().unwrap()))
            .map(|index| index + 1)
            .unwrap_or(0);
        let decision = if self.invalid {
            json!({"about":"fixture","match":true,"topic":1,"excerpt":99})
        } else {
            json!({"about":"fixture","match":excerpt > 0,"topic":1,"excerpt":excerpt})
        };
        Ok(ModelTurn::Answer(decision.to_string()))
    }
}

#[derive(Clone, Copy)]
enum Reply {
    Accept,
    DenyRead,
    DenyMoves,
    ChangeSource,
}

async fn reviews(
    core: &Arc<SageCore>,
    root: &Path,
    request: String,
    conversation: Option<Uuid>,
    reply: Reply,
    preview: bool,
) -> (Task, usize) {
    let mut events = core.events().subscribe();
    let task_id = core
        .submit_in_conversation(request, conversation, false, None)
        .await
        .unwrap();
    let mut count = 0;
    let task = tokio::time::timeout(Duration::from_secs(160), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.task_id == Some(task_id)
                && let CoreEventKind::ApprovalRequested { approval_id, action_id, digest, explanation, .. } = event.kind
            {
                count += 1;
                let task = core.get_task(task_id).await.unwrap();
                let proposal = &task.actions[&action_id].proposal;
                assert!(matches!(&proposal.action,Action::OrganizeFolder { organization }
                    if organization.root == root && organization.is_topic_based() && organization.preview == preview));
                assert!(!root.join(BUCKET).exists());
                let apply = super::super::applies_retained_preview(proposal);
                if apply {
                    assert!(explanation.contains("report-a."));
                    assert!(explanation.contains("report-b."));
                    assert!(explanation.contains(TARGET) && explanation.contains(ALSO_TARGET), "{explanation}");
                    assert!(!explanation.contains("heat-pump-index."));
                    assert!(!explanation.contains(OTHER));
                    if matches!(reply, Reply::ChangeSource) {
                        let source = root.join("report-a.txt");
                        let bytes = fs::metadata(&source).unwrap().len();
                        fs::write(source, "R".repeat(bytes as usize)).unwrap();
                    }
                } else {
                    assert!(explanation.contains("selected local model"));
                    assert!(explanation.contains(SUBJECT));
                    assert!(!explanation.contains(TARGET) && !explanation.contains(OTHER));
                }
                let deny = (!apply && matches!(reply, Reply::DenyRead)) || (apply && matches!(reply, Reply::DenyMoves));
                let resolution = if deny {
                    ApprovalResolution::Denied
                } else {
                    ApprovalResolution::Approved { native_authentication_satisfied: false }
                };
                core.resolve_approval(approval_id, task_id, action_id, &digest, resolution).await.unwrap();
            }
            let task = core.get_task(task_id).await.unwrap();
            if !task.status.is_active() {
                break task;
            }
        }
    }).await.expect("folder topic task did not settle");
    (task, count)
}

fn contents(extension: &str, text: &str) -> Vec<u8> {
    if extension == "pdf" {
        pdf_fixture("Field note", text)
    } else {
        text.as_bytes().to_vec()
    }
}

fn fixture(root: &Path, extension: &str) {
    for (name, text) in [
        ("report-a", TARGET),
        ("report-b", ALSO_TARGET),
        ("heat-pump-index", OTHER),
    ] {
        fs::write(
            root.join(format!("{name}.{extension}")),
            contents(extension, text),
        )
        .unwrap();
    }
}

fn assert_applied(task: &Task, root: &Path, extension: &str) {
    assert_eq!(
        task.status,
        TaskStatus::Succeeded,
        "{:?}",
        task.final_outcome
    );
    for (name, text) in [("report-a", TARGET), ("report-b", ALSO_TARGET)] {
        let file = format!("{name}.{extension}");
        assert_eq!(
            fs::read(root.join(BUCKET).join(&file)).unwrap(),
            contents(extension, text)
        );
        assert!(!root.join(file).exists());
    }
    assert_eq!(
        fs::read(root.join(format!("heat-pump-index.{extension}"))).unwrap(),
        contents(extension, OTHER)
    );
    assert!(task.rollback_available);
    let draft =
        crate::storage::LocalStore::skill_draft(task, "Sort the reviewed study notes").unwrap();
    let [node] = draft.graph.nodes.as_slice() else {
        panic!("The reusable rule is one action.");
    };
    assert!(
        matches!(&node.proposal.action, Action::OrganizeFolder { organization }
        if organization.topic_rules[0].topic == SUBJECT)
    );
    assert!(node.proposal.metadata.is_empty());
}

#[tokio::test]
async fn organization_topics_waits_for_scope_and_exact_move_reviews() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path().canonicalize().unwrap();
    fixture(&root, "txt");
    let profile = tempfile::tempdir().unwrap();
    let provider = Arc::new(TopicProvider {
        local: true,
        invalid: false,
        calls: AtomicUsize::new(0),
    });
    let core = core(profile.path(), provider.clone());
    let request =
        format!("Collect TXT files about {SUBJECT} from {root:?} into a folder called {BUCKET:?}.");

    let (denied, approvals) =
        reviews(&core, &root, request.clone(), None, Reply::DenyRead, false).await;
    assert_eq!(denied.status, TaskStatus::Failed);
    assert_eq!(approvals, 1);
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        0,
        "read refusal must precede classification"
    );

    let (denied, approvals) =
        reviews(&core, &root, request.clone(), None, Reply::DenyMoves, false).await;
    assert_ne!(denied.status, TaskStatus::Succeeded);
    assert_eq!(approvals, 2, "{:?}", denied.final_outcome);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
    assert!(!root.join(BUCKET).exists());

    let (stale, approvals) = reviews(
        &core,
        &root,
        request.clone(),
        None,
        Reply::ChangeSource,
        false,
    )
    .await;
    assert_eq!(approvals, 2, "{:?}", stale.final_outcome);
    assert_ne!(stale.status, TaskStatus::Succeeded);
    assert!(
        stale
            .final_outcome
            .as_deref()
            .unwrap()
            .contains("preview no longer matches")
    );
    assert_eq!(stale.actions.len(), 2);
    assert!(!root.join(BUCKET).exists());
    assert!(root.join("report-a.txt").exists() && root.join("report-b.txt").exists());

    fs::write(root.join("report-a.txt"), TARGET).unwrap();
    let (applied, approvals) = reviews(&core, &root, request, None, Reply::Accept, false).await;
    assert_eq!(approvals, 2, "{:?}", applied.final_outcome);
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        9,
        "each approved read checks three documents once"
    );
    assert_applied(&applied, &root, "txt");
}

#[tokio::test]
async fn organization_topics_rejects_remote_models_and_invented_evidence() {
    for (local, invalid) in [(false, false), (true, true)] {
        let files = tempfile::tempdir().unwrap();
        let root = files.path().canonicalize().unwrap();
        fixture(&root, "txt");
        let profile = tempfile::tempdir().unwrap();
        let provider = Arc::new(TopicProvider {
            local,
            invalid,
            calls: AtomicUsize::new(0),
        });
        let core = core(profile.path(), provider.clone());
        let request = format!("Move TXT files about {SUBJECT} in {root:?} into {BUCKET:?}.");
        let (task, approvals) = reviews(&core, &root, request, None, Reply::Accept, false).await;
        assert_eq!(task.status, TaskStatus::Failed);
        assert_eq!(approvals, 1);
        assert_eq!(provider.calls.load(Ordering::SeqCst), usize::from(local));
        assert!(!root.join(BUCKET).exists() && root.join("report-a.txt").exists());
    }
}

#[tokio::test]
async fn organization_topics_reopens_and_applies_exact_preview_without_another_model_call() {
    let files = tempfile::tempdir().unwrap();
    let root = files.path().canonicalize().unwrap();
    fixture(&root, "txt");
    let profile = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::default());
    let provider = Arc::new(TopicProvider {
        local: true,
        invalid: false,
        calls: AtomicUsize::new(0),
    });
    let core = SageCore::new_with_secret_store(
        CoreConfig::for_test(profile.path()),
        provider.clone(),
        secrets.clone(),
    )
    .unwrap();
    let request =
        format!("Preview organizing TXT files about {SUBJECT} from {root:?} into {BUCKET:?}.");
    let (view, approvals) = reviews(&core, &root, request, None, Reply::Accept, true).await;
    assert_eq!(
        view.status,
        TaskStatus::Succeeded,
        "{:?}",
        view.final_outcome
    );
    assert_eq!(approvals, 1);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
    assert!(view.final_outcome.as_deref().unwrap().contains(ALSO_TARGET));
    assert!(!root.join(BUCKET).exists());
    drop(core);

    let reopened = SageCore::new_with_secret_store(
        CoreConfig::for_test(profile.path()),
        Arc::new(UnconfiguredModelProvider),
        secrets,
    )
    .unwrap();
    let (task, approvals) = reviews(
        &reopened,
        &root,
        "Apply this preview.".into(),
        view.conversation_id,
        Reply::Accept,
        false,
    )
    .await;
    assert_eq!(approvals, 1);
    assert_applied(&task, &root, "txt");
}

#[tokio::test]
#[ignore = "requires the signed macOS document worker and local Ollama 2B"]
async fn local_2b_organizes_pdfs_by_content() {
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
    let profile = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let root = files
        .path()
        .canonicalize()
        .unwrap()
        .join("Evidence in July");
    fs::create_dir(&root).unwrap();
    fixture(&root, "pdf");
    fs::write(root.join("keep.txt"), TARGET).unwrap();
    let core = core(profile.path(), provider);
    let request = format!(
        "Create a folder called {BUCKET:?}, find all my {SUBJECT} PDFs in {root:?}, and organize them inside it."
    );
    let (applied, approvals) = reviews(&core, &root, request, None, Reply::Accept, false).await;
    assert_eq!(approvals, 2, "{:?}", applied.final_outcome);
    assert_applied(&applied, &root, "pdf");
    assert_eq!(fs::read_to_string(root.join("keep.txt")).unwrap(), TARGET);
    println!(
        "The local 2B selected two PDFs from their contents. Core preserved the misleadingly named PDF and the out-of-scope text file, then independently verified both moves."
    );
}
