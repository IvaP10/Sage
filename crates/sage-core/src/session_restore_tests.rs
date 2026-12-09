use std::{
    fs,
    path::Path,
    process::Command,
    sync::{Arc, Mutex, atomic::AtomicUsize},
    time::Duration,
};

use async_trait::async_trait;
use sage_protocol::sage::ipc::v2 as wire;
use tokio::{sync::mpsc, task::JoinHandle, time::timeout};

use super::*;
use crate::{
    SageCore,
    config::CoreConfig,
    domain::TaskStatus,
    engine::ApprovalResolution,
    events::CoreEventKind,
    execution::bridge::AdapterEndpoint,
    model::{
        ModelProvider, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext,
        UnconfiguredModelProvider,
    },
    openai_provider::OpenAIResponsesProvider,
    secrets::SecretBytes,
};

const PROJECT: &str = "Field Atlas Project";
const REQUEST: &str = "Hey Sage, I'm going to start working on my Field Atlas project. Open everything I was using yesterday.";
const ADDRESS: &str = "https://example.com/reference#field-atlas";
const CODE: &str = "com.microsoft.VSCode";
const FINDER: &str = "com.apple.finder";
const PREVIEW: &str = "com.apple.Preview";
const CHROME: &str = "com.google.Chrome";
const CALCULATOR: &str = "com.apple.calculator";
const SAVE_WORKSPACE: &str = "Save my current workspace and Chrome tabs as ‘Field Atlas Project’.";
const RESTORE_SAVED: &str = "Restore the saved working session for “Field Atlas Project”.";
const WORKSPACE_TAB: &str = "https://example.org/reading#chapter-two";
const OPEN_SETUP: &str = "Hey Sage, open my Field Atlas setup.";

#[test]
fn requested_dates_and_project_names_have_explicit_scope() {
    let requested_session = |text: &str| match requested(&Task::new(text)) {
        Some(Action::RestoreWorkSession { session }) => Some(session),
        _ => None,
    };
    let task = Task::new(REQUEST);
    assert_eq!(
        requested(&task),
        Some(Action::RestoreWorkSession {
            session: SessionRequest {
                day: Some(
                    task.created_at
                        .with_timezone(&Local)
                        .date_naive()
                        .pred_opt()
                        .unwrap()
                ),
                project: Some("field atlas project".into()),
                usual_setup: false,
            }
        })
    );
    for (request, project) in [
        ("Please restore my work session from 2026-03-02.", None),
        (
            "Could you restore my work session from 2026-03-02 for the atlas?",
            Some("the atlas"),
        ),
        (
            "Restore the working session for “Atlas for Plants” from 2026-03-02.",
            Some("Atlas for Plants"),
        ),
        (
            "Restore the working session for Life on Mars on 2026-03-02.",
            Some("life on mars"),
        ),
    ] {
        assert_eq!(
            requested_session(request),
            Some(SessionRequest {
                day: NaiveDate::from_ymd_opt(2026, 3, 2),
                project: project.map(str::to_owned),
                usual_setup: false,
            }),
            "{request}"
        );
    }
    for text in [
        "Why does the assistant open everything I used yesterday?",
        "Write ‘Open everything you used yesterday’ as a sample title.",
        "Explain the command \"Restore the working session from yesterday.\"",
        "Do not open everything I used yesterday.",
        "Open everything from yesterday except the tabs.",
        "Open yesterday's working session and today's.",
        "Restore everything for the project from yesterday.",
        "Reopen the project from yesterday.",
        "Open the workspace we created yesterday.",
        "Open everything in Downloads from yesterday.",
        "Open everything I used tomorrow.",
    ] {
        assert!(requested_session(text).is_none(), "{text}");
    }
    let mut background = task;
    background.background = true;
    assert!(requested(&background).is_none());
    assert_eq!(
        requested_session(OPEN_SETUP),
        Some(SessionRequest {
            day: None,
            project: Some("field atlas".into()),
            usual_setup: true,
        })
    );
    assert!(requested_session("Open my Field Atlas setup and send the link.").is_none());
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

    async fn next_turn(&self, turn: TurnContext) -> CoreResult<ModelTurn> {
        assert!(
            turn.results.is_empty(),
            "Restore should summarize only the verified effects itself"
        );
        let [tool] = turn
            .planning
            .available_tools
            .iter()
            .filter(|tool| tool.name != "ask_user")
            .collect::<Vec<_>>()[..]
        else {
            panic!("Expected only the grounded restore tool");
        };
        let property = match tool.name.as_str() {
            TOOL => "session",
            crate::workspace_capture::TOOL => "capture",
            _ => panic!("Unexpected working-session operation {}", tool.name),
        };
        let scope = &tool.input_schema["properties"][property]["const"];
        assert_eq!(
            project_key(scope["project"].as_str().unwrap()),
            project_key(PROJECT)
        );
        if property == "session" {
            assert!(scope.get("day").is_some());
        } else {
            assert_eq!(scope["scope"], "application_and_chrome");
        }
        assert!(!turn.planning.current_state.to_string().contains(ADDRESS));
        assert!(
            !turn
                .planning
                .current_state
                .to_string()
                .contains(WORKSPACE_TAB)
        );
        if let Some(model) = &self.0 {
            return model.next_turn(turn).await;
        }
        crate::model::parse_turn(
            &json!({
                "goal":"Restore the recorded working session","answer":"","actions":[
                {"kind":tool.name,"payload":{(property):scope},"depends_on":[]}
                ]
            })
            .to_string(),
            turn.planning.task_id,
        )
    }
}

fn signed_targets(helper: Option<&Path>) -> BTreeMap<String, ApplicationTarget> {
    [
        (CODE, "/Applications/Visual Studio Code.app"),
        (FINDER, "/System/Library/CoreServices/Finder.app"),
        (PREVIEW, "/System/Applications/Preview.app"),
        (CHROME, "/Applications/Google Chrome.app"),
        (CALCULATOR, "/System/Applications/Calculator.app"),
    ]
    .into_iter()
    .map(|(identifier, path)| {
        let target = if let Some(helper) = helper {
            let output = Command::new(helper)
                .args(["--identity", path])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice::<ApplicationTarget>(&output.stdout).unwrap()
        } else {
            let digest = format!("{:x}", Sha256::digest(identifier));
            let code_digests = vec![digest[..40].to_owned()];
            ApplicationTarget {
                platform: "macos".into(),
                bundle_path: path.into(),
                identifier: identifier.into(),
                signer: "FIXTURE".into(),
                code_digest: ApplicationTarget::code_set_digest(&code_digests),
                code_digests,
            }
        };
        assert_eq!(target.identifier, identifier);
        (identifier.to_owned(), target)
    })
    .collect()
}

async fn connect(
    core: &SageCore,
    kind: wire::ClientKind,
    features: &[&str],
) -> (String, mpsc::Receiver<wire::AdapterRequest>) {
    let session = Uuid::new_v4().to_string();
    let (requests, receiver) = mpsc::channel(8);
    let domain = if kind == wire::ClientKind::Browser {
        "browser"
    } else {
        "native"
    };
    core.adapters
        .register(
            domain,
            &session,
            kind as i32,
            AdapterEndpoint {
                requests,
                cancellations: None,
                terminate: tokio::sync::watch::channel(false).0,
            },
            &features
                .iter()
                .copied()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
    (session, receiver)
}

type Dispatches = Arc<Mutex<Vec<(String, String)>>>;

#[derive(Clone)]
struct WorkspaceFixture {
    path: PathBuf,
    window: Arc<Mutex<Value>>,
    reads: Arc<AtomicUsize>,
}

async fn native_observations(
    core: &SageCore,
    targets: BTreeMap<String, ApplicationTarget>,
    done: Dispatches,
    workspace: Option<WorkspaceFixture>,
) -> JoinHandle<()> {
    let mut features = vec![crate::local_item_open::FEATURE, "native_readiness_v1"];
    if workspace.is_some() {
        features.push(crate::workspace_capture::NATIVE_FEATURE);
    }
    let (session, mut requests) = connect(core, wire::ClientKind::Macos, &features).await;
    let adapter = core.adapters.clone();
    tokio::spawn(async move {
        let mut opened_items = BTreeSet::new();
        let mut open_apps = BTreeSet::from([CHROME.to_owned()]);
        while let Some(request) = requests.recv().await {
            let input: Value = serde_json::from_str(&request.json).unwrap();
            let mut reply = wire::AdapterResult {
                request_id: request.request_id,
                success: true,
                ..Default::default()
            };
            let reviewed = |input: &Value| {
                serde_json::from_str::<Review>(input["review_json"].as_str().unwrap()).unwrap()
            };
            let selection = match request.operation.as_str() {
                "readiness" => json!({"accessibility_allowed":true}),
                crate::workspace_capture::NATIVE_READ => {
                    assert!(request.grant.is_none() && input == json!({}));
                    let workspace = workspace.as_ref().unwrap();
                    reply.application_target = Some(targets[CODE].to_wire());
                    reply.observed_process_id = 1030;
                    json!({"paths":[workspace.path],"omitted":0})
                }
                "application_identity" => {
                    let name = input["application"].as_str().unwrap();
                    if let Some(target) = targets.get(name) {
                        reply.application_target = Some(target.to_wire());
                        json!({})
                    } else {
                        assert_eq!(input["allow_missing"], true, "{name}");
                        json!({"resolution":"not_found"})
                    }
                }
                "observe_application" => {
                    let target =
                        ApplicationTarget::from_wire(request.application_target.as_ref().unwrap())
                            .unwrap();
                    assert_eq!(targets.get(&target.identifier), Some(&target));
                    if open_apps.contains(&target.identifier) {
                        reply.application_target = request.application_target;
                        reply.observed_process_id = 1024;
                    } else {
                        reply.success = false;
                        reply.error = "Fixture application has not been opened".into();
                    }
                    json!({})
                }
                crate::local_item_open::PREPARE => {
                    assert!(request.grant.is_none());
                    let path = Path::new(input["path"].as_str().unwrap());
                    let stamp = ItemStamp::read_pinned(&PinnedPath::open(path).unwrap()).unwrap();
                    let folder = stamp.regular_file_bytes().is_none();
                    let handler = input["application"].as_str().unwrap_or(if folder {
                        FINDER
                    } else {
                        PREVIEW
                    });
                    reply.application_target = Some(targets[handler].to_wire());
                    let content_type = if folder {
                        "public.folder"
                    } else if path.extension().is_some_and(|ext| ext == "pdf") {
                        "com.adobe.pdf"
                    } else {
                        "public.plain-text"
                    };
                    json!({"stamp":stamp,"content_type":content_type})
                }
                crate::local_item_open::OBSERVE => {
                    let review = reviewed(&input);
                    let digest = format!(
                        "{:x}",
                        Sha256::digest(input["review_json"].as_str().unwrap())
                    );
                    assert!(opened_items.remove(&digest));
                    reply.application_target = Some(review.application.to_wire());
                    reply.observed_process_id = 1024;
                    json!({"review_digest":digest,"path_sha256":review.path_digest()})
                }
                "execute" => {
                    let grant = request.grant.as_ref().expect("one-use native grant");
                    assert_eq!(grant.worker_session, session);
                    let target =
                        ApplicationTarget::from_wire(request.application_target.as_ref().unwrap())
                            .unwrap();
                    assert_eq!(targets.get(&target.identifier), Some(&target));
                    reply.application_target = request.application_target;
                    reply.effect_state = wire::AdapterEffectState::Dispatched as i32;
                    let kind = input["action"]["type"].as_str().unwrap();
                    if kind == "open_local_item" {
                        let review = reviewed(&input);
                        let digest = format!(
                            "{:x}",
                            Sha256::digest(input["review_json"].as_str().unwrap())
                        );
                        assert_eq!(review.application, target);
                        assert_eq!(
                            grant.resource,
                            Some(wire::execution_grant::Resource::LocalItemReviewDigest(
                                digest.clone()
                            ))
                        );
                        assert!(opened_items.insert(digest.clone()));
                        done.lock()
                            .unwrap()
                            .push((kind.into(), review.path.display().to_string()));
                        reply.observed_process_id = 1024;
                        json!({"review_digest":digest})
                    } else {
                        assert_eq!(kind, "open_application");
                        assert_eq!(input["action"]["application"], target.identifier);
                        open_apps.insert(target.identifier.clone());
                        done.lock().unwrap().push((kind.into(), target.identifier));
                        json!({})
                    }
                }
                unexpected => panic!("Unexpected native fixture operation {unexpected}"),
            };
            reply.json = selection.to_string();
            adapter.complete(&session, reply).await.unwrap();
        }
    })
}

async fn browser_observations(
    core: &SageCore,
    done: Dispatches,
    workspace: Option<WorkspaceFixture>,
) -> JoinHandle<()> {
    let mut features = vec![crate::browser_launch::FEATURE];
    if workspace.is_some() {
        features.push(crate::workspace_capture::BROWSER_FEATURE);
    }
    let (session, mut requests) = connect(core, wire::ClientKind::Browser, &features).await;
    let adapter = core.adapters.clone();
    tokio::spawn(async move {
        let mut opened = BTreeMap::new();
        while let Some(request) = requests.recv().await {
            let input: Value = serde_json::from_str(&request.json).unwrap();
            let mut reply = wire::AdapterResult {
                request_id: request.request_id.clone(),
                success: true,
                ..Default::default()
            };
            let observed = match request.operation.as_str() {
                crate::workspace_capture::BROWSER_READ => {
                    assert!(request.grant.is_none() && input == json!({}));
                    let workspace = workspace.as_ref().unwrap();
                    workspace.reads.fetch_add(1, Ordering::SeqCst);
                    workspace.window.lock().unwrap().clone()
                }
                "execute" => {
                    assert_eq!(request.grant.as_ref().unwrap().worker_session, session);
                    let action = &input["action"];
                    let url = action["url"].as_str().unwrap();
                    assert_eq!(action["type"], "open_browser_tab");
                    assert_eq!(action["application"], CHROME);
                    opened.insert(
                        request.request_id.clone(),
                        (url.to_owned(), action["new_window"].as_bool().unwrap()),
                    );
                    done.lock()
                        .unwrap()
                        .push(("open_browser_tab".into(), url.to_owned()));
                    reply.effect_state = wire::AdapterEffectState::Dispatched as i32;
                    json!({"binding_id":request.request_id,"dispatch_ms":1})
                }
                "observe_open_tab" => {
                    let (url, window) = opened
                        .remove(input["binding_id"].as_str().unwrap())
                        .unwrap();
                    assert_eq!(input["url"], url);
                    assert_eq!(input["new_window"], window);
                    json!({"binding_id":input["binding_id"],"url":url,"new_tab":true,"new_window":window,
                          "window_id":10,"tab_id":12,"navigation_verified_ms":3})
                }
                unexpected => panic!("Unexpected browser fixture operation {unexpected}"),
            };
            reply.json = observed.to_string();
            adapter.complete(&session, reply).await.unwrap();
        }
    })
}

fn opening_plan(actions: Vec<Action>) -> ActionGraph {
    let pending = Uuid::new_v4();
    let mut previous = None;
    let nodes = actions
        .into_iter()
        .map(|action| {
            let id = Uuid::new_v4();
            let proposal = ActionProposal {
                id,
                task_id: pending,
                action,
                target_resource: "fixture action".into(),
                expected_outcome: ExpectedOutcome::UserAnswered,
                provenance: crate::domain::Provenance::user(),
                metadata: Default::default(),
            };
            let depends_on = previous.into_iter().collect();
            previous = Some(id);
            ActionNode {
                proposal,
                depends_on,
            }
        })
        .collect();
    ActionGraph {
        goal: "Open the recorded project resources".into(),
        nodes,
    }
}

async fn submit(
    core: &Arc<SageCore>,
    request: &str,
    conversation: Option<Uuid>,
    graph: Option<ActionGraph>,
    mut review: impl FnMut(&ActionProposal, &str),
) -> Task {
    let mut events = core.events().subscribe();
    let id = core
        .submit_in_conversation(request.into(), conversation, false, graph)
        .await
        .unwrap();
    timeout(Duration::from_secs(120), async {
        loop {
            let task = core.get_task(id).await.unwrap();
            if !task.status.is_active() {
                return task;
            }
            assert_ne!(
                task.status,
                TaskStatus::WaitingForUser,
                "Unexpected question: {task:?}"
            );
            if let Ok(Ok(event)) = timeout(Duration::from_millis(100), events.recv()).await
                && event.task_id == Some(id)
                && let CoreEventKind::ApprovalRequested {
                    approval_id,
                    action_id,
                    digest,
                    explanation,
                    ..
                } = event.kind
            {
                review(&task.actions[&action_id].proposal, &explanation);
                core.resolve_approval(
                    approval_id,
                    id,
                    action_id,
                    &digest,
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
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

fn date_recordings(store: &LocalStore, task: &Task, at: DateTime<Utc>) {
    store.with_connection(|db| {
        let mut time = at;
        for result in &task.tool_results {
            assert_eq!(result.verdict, Verdict::Confirmed);
            assert_eq!(db.execute("UPDATE action_journal SET verification_json=json_set(verification_json,'$.observed_at',?1)
                WHERE action_id=?2 AND run_id=?3 AND state='confirmed'", params![time.to_rfc3339(),result.action_id.to_string(),task.id.to_string()])?, 1);
            time += chrono::TimeDelta::seconds(1);
        }
        Ok(())
    }).unwrap();
}

#[test]
fn a_saved_session_requires_explicit_sources_and_an_exact_name() {
    use crate::workspace_capture::{Request, Scope};
    for (command, scope, project) in [
        (
            "Remember this workspace as Canyon Tools",
            Scope::Application,
            "Canyon Tools",
        ),
        (
            "Please save the paired Chrome window as \"Solar Field\"",
            Scope::ChromeWindow,
            "Solar Field",
        ),
        (SAVE_WORKSPACE, Scope::ApplicationAndChrome, PROJECT),
    ] {
        assert_eq!(
            crate::workspace_capture::requested(&Task::new(command)),
            Some(Action::SaveWorkSession {
                capture: Request {
                    project: project.into(),
                    scope
                }
            }),
            "{command}"
        );
    }
    for command in [
        "Can you tell me how to save this app as Workspace?",
        "Remember that I like this Chrome workspace",
        "Save all Chrome windows as Browsing",
        "Save the workspace without tabs as Browsing",
        "Save this document as Final Report on my Desktop",
        "Save this spreadsheet tab as Accounts",
        "Save the current Chrome tab as Reading",
        "Save the previous Chrome tabs as Reading",
        "Remember yesterday's workspace as Canyon Tools",
        "Save my current workspace",
        "Explain ‘save this workspace as Solar Field’",
    ] {
        assert!(
            crate::workspace_capture::requested(&Task::new(command)).is_none(),
            "{command}"
        );
    }
    assert_eq!(
        requested(&Task::new(RESTORE_SAVED)),
        Some(Action::RestoreWorkSession {
            session: SessionRequest {
                day: None,
                project: Some(PROJECT.into()),
                usual_setup: false,
            },
        })
    );
}

#[tokio::test]
async fn a_named_workspace_captures_current_sources_and_reopens_the_latest_verified_snapshot() {
    capture_workspace(None, None).await;
}

#[tokio::test]
#[ignore = "requires the selected local 2B, installed signed app identities, and isolated workspace adapters"]
async fn local_2b_saves_and_restores_a_named_workspace() {
    let name = std::env::var("SAGE_SESSION_RESTORE_TEST_MODEL").unwrap();
    assert_eq!(name, "qwen3.5:2b-q4_K_M");
    let provider = OpenAIResponsesProvider::configured(
        SecretBytes::new(Vec::new()),
        name,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    let helper = PathBuf::from(std::env::var_os("SAGE_SESSION_RESTORE_NATIVE_IDENTITY").unwrap());
    capture_workspace(Some(provider), Some(&helper)).await;
}

async fn capture_workspace(model: Option<OpenAIResponsesProvider>, helper: Option<&Path>) {
    let profile = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let selected = files
        .path()
        .canonicalize()
        .unwrap()
        .join("Field notebook.md");
    fs::write(
        &selected,
        "Synthetic workspace file that the owner opened outside Sage\n",
    )
    .unwrap();
    let fixture = WorkspaceFixture {
        path: selected.clone(),
        window: Arc::new(Mutex::new(json!({
            "window_id":61,"paired_tab_id":10,"document_id":"fixture-doc-61","navigation_generation":3,
            "tabs":[{"id":10,"url":WORKSPACE_TAB},{"id":20,"url":ADDRESS},
                    {"id":30,"url":"https://example.com/callback#access_token=synthetic-oauth-private-value"}],"omitted":1
        }))),
        reads: Arc::new(AtomicUsize::new(0)),
    };
    let config = CoreConfig::for_test(profile.path());
    let store =
        LocalStore::open_encrypted(&config.database_path, &SecretBytes::new(vec![17; 32])).unwrap();
    let core = SageCore::new(config, Arc::new(Planner(model))).unwrap();
    let dispatches = Arc::new(Mutex::new(Vec::new()));
    let native = native_observations(
        &core,
        signed_targets(helper),
        dispatches.clone(),
        Some(fixture.clone()),
    )
    .await;
    let browser = browser_observations(&core, dispatches.clone(), Some(fixture.clone())).await;
    let session = SessionRequest {
        day: None,
        project: Some(PROJECT.into()),
        usual_setup: false,
    };

    if helper.is_none() {
        let changed = submit(&core, SAVE_WORKSPACE, None, None, |_, _| {
            assert_eq!(fixture.reads.load(Ordering::SeqCst), 1);
            fixture.window.lock().unwrap()["navigation_generation"] = json!(4);
        })
        .await;
        assert_eq!(
            changed.status,
            TaskStatus::Failed,
            "{:?}",
            changed.final_outcome
        );
        assert!(
            changed
                .final_outcome
                .as_deref()
                .is_some_and(|text| text.contains("changed"))
        );
        assert!(
            store
                .work_history(&session, Uuid::new_v4(), &AtomicBool::new(false))
                .is_err()
        );
        assert!(dispatches.lock().unwrap().is_empty());
        fixture.reads.store(0, Ordering::SeqCst);
    }
    let saved = submit(&core, SAVE_WORKSPACE, None, None, |proposal, approval| {
        assert_eq!(proposal.action.kind(), crate::workspace_capture::TOOL);
        assert!(
            approval.contains(PROJECT)
                && approval.contains("4 eligible destinations")
                && approval.contains("2 entries")
        );
        assert!(
            !approval.contains(WORKSPACE_TAB) && !approval.contains(selected.to_str().unwrap())
        );
        assert_eq!(fixture.reads.load(Ordering::SeqCst), 1);
    })
    .await;
    assert_eq!(
        saved.status,
        TaskStatus::Succeeded,
        "{:?}",
        saved.final_outcome
    );
    assert_eq!(saved.completed_count(), 1);
    assert_eq!(
        fixture.reads.load(Ordering::SeqCst),
        3,
        "Capture reviews, executes, and independently reads metadata"
    );
    assert!(
        dispatches.lock().unwrap().is_empty(),
        "Remembering an existing workspace never dispatches an open"
    );
    assert!(
        saved
            .final_outcome
            .as_deref()
            .unwrap()
            .contains("with 4 destinations")
    );
    let source_action = saved.tool_results[0].action_id;
    let Action::RestoreWorkSession { session: alias } = requested(&Task::new(OPEN_SETUP)).unwrap()
    else {
        unreachable!()
    };
    let matching_alias = store
        .work_history(&alias, Uuid::new_v4(), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(matching_alias.len(), 4);
    assert!(
        matching_alias
            .iter()
            .all(|row| row.source.action_id == source_action)
    );
    let readback = store.with_connection(|db| Ok(db.query_row(
        "SELECT prepared_json,verification_json FROM action_journal WHERE action_id=?1 AND state='confirmed'",
        [source_action.to_string()], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )?)).unwrap();
    assert!(
        !readback.0.contains(selected.to_str().unwrap()) && !readback.0.contains(WORKSPACE_TAB)
    );
    assert!(readback.1.contains(selected.to_str().unwrap()) && readback.1.contains(WORKSPACE_TAB));
    assert!(!readback.1.contains("synthetic-oauth-private-value"));
    assert!(
        !serde_json::to_string(&saved.tool_results)
            .unwrap()
            .contains(WORKSPACE_TAB)
    );
    let yesterday = saved
        .created_at
        .with_timezone(&Local)
        .date_naive()
        .pred_opt()
        .unwrap();
    let distant = SessionRequest {
        day: Some(yesterday),
        ..session.clone()
    };
    let (day_start, _) = distant.window().unwrap().unwrap();
    date_recordings(&store, &saved, day_start);
    let dated = store
        .work_history(&distant, Uuid::new_v4(), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(dated.len(), 4);
    assert!(dated.iter().all(
        |row| row.source.action_id == source_action && row.project.as_deref() == Some(PROJECT)
    ));

    let mut reviews = Vec::new();
    let restored = submit(&core, RESTORE_SAVED, None, None, |proposal, approval| {
        match &proposal.action {
            Action::OpenLocalItem { path, .. } => assert_eq!(path, &selected),
            Action::OpenBrowserTab { url, .. } => assert!(approval.contains(url)),
            action => panic!("Unexpected restore approval {action:?}"),
        }
        reviews.push(proposal.action.kind());
    })
    .await;
    assert_eq!(
        restored.status,
        TaskStatus::Succeeded,
        "{:?}",
        restored.final_outcome
    );
    assert_eq!(restored.completed_count(), 4);
    assert_eq!(
        reviews,
        ["open_local_item", "open_browser_tab", "open_browser_tab"]
    );
    let actual = dispatches.lock().unwrap().clone();
    assert_eq!(
        actual,
        [
            ("open_application".into(), CODE.into()),
            ("open_local_item".into(), selected.display().to_string()),
            ("open_browser_tab".into(), WORKSPACE_TAB.into()),
            ("open_browser_tab".into(), ADDRESS.into()),
        ]
    );
    store
        .with_connection(|db| {
            db.execute(
                "INSERT INTO retired_task_data VALUES(?1,CURRENT_TIMESTAMP)",
                [saved.id.to_string()],
            )?;
            let retained = db.query_row(
                "SELECT verification_json FROM action_journal WHERE action_id=?1",
                [source_action.to_string()],
                |row| row.get::<_, String>(0),
            )?;
            assert!(
                !retained.contains(WORKSPACE_TAB) && !retained.contains(selected.to_str().unwrap())
            );
            assert!(
                serde_json::from_str::<VerificationRecord>(&retained).is_ok(),
                "Retirement preserves the content-free outcome"
            );
            Ok(())
        })
        .unwrap();
    assert!(
        store
            .work_history(&session, Uuid::new_v4(), &AtomicBool::new(false))
            .is_err()
    );
    if let Some(path) = std::env::var_os("SAGE_WORKSPACE_CAPTURE_RESULT") {
        fs::write(
            path,
            serde_json::to_vec_pretty(
                &json!({"capture":saved,"restore":restored,"reviews":reviews,"dispatches":actual}),
            )
            .unwrap(),
        )
        .unwrap();
    }
    native.abort();
    browser.abort();
}

#[tokio::test]
async fn a_project_restore_revalidates_verified_opens_and_reviews_exact_browser_and_local_targets()
{
    exercise(None, None, None, false).await;
}

#[tokio::test]
async fn a_forgotten_source_cannot_cross_dispatch_while_awaiting_approval() {
    exercise(None, None, None, true).await;
}

#[tokio::test]
#[ignore = "requires the selected local 2B, installed signed app identities and an isolated headless adapter fixture"]
async fn local_2b_restores_yesterdays_working_session() {
    let signed_package = std::env::var_os("SAGE_QWEN35_SIGNED_PACKAGE_DIR");
    let model = signed_package.is_none().then(|| {
        let name = std::env::var("SAGE_SESSION_RESTORE_TEST_MODEL").unwrap();
        assert_eq!(name, "qwen3.5:2b-q4_K_M");
        OpenAIResponsesProvider::configured(
            SecretBytes::new(Vec::new()),
            name,
            "http://127.0.0.1:11434/api/chat",
        )
        .unwrap()
    });
    let helper =
        std::path::PathBuf::from(std::env::var_os("SAGE_SESSION_RESTORE_NATIVE_IDENTITY").unwrap());
    exercise(
        model,
        signed_package.as_deref().map(Path::new),
        Some(&helper),
        false,
    )
    .await;
}

async fn exercise(
    model: Option<OpenAIResponsesProvider>,
    signed_package: Option<&Path>,
    helper: Option<&Path>,
    retire_during_review: bool,
) {
    let profile = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let folder = files.path().canonicalize().unwrap().join("Field Atlas");
    fs::create_dir(&folder).unwrap();
    let document = folder.join("Synthetic field notes.pdf");
    fs::write(&document, b"Synthetic file for route and identity checks").unwrap();
    let configuration = CoreConfig::for_test(profile.path());
    let store = LocalStore::open_encrypted(
        &configuration.database_path,
        &SecretBytes::new(vec![17; 32]),
    )
    .unwrap();
    let core = SageCore::new(configuration, Arc::new(Planner(model))).unwrap();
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
    let dispatches = Arc::new(Mutex::new(Vec::new()));
    let native = native_observations(&core, signed_targets(helper), dispatches.clone(), None).await;
    let browser = browser_observations(&core, dispatches.clone(), None).await;
    let project = store.ensure_conversation(None, PROJECT).unwrap();
    let unrelated = store
        .ensure_conversation(None, "Other calculation project")
        .unwrap();
    let day = Utc::now()
        .with_timezone(&Local)
        .date_naive()
        .pred_opt()
        .unwrap();
    let request = SessionRequest {
        day: Some(day),
        project: Some(PROJECT.into()),
        usual_setup: false,
    };
    let (earliest, before) = request.window().unwrap().unwrap();
    let unrelated_source = submit(
        &core,
        "Open an unrelated calculator",
        Some(unrelated.id),
        Some(opening_plan(vec![Action::OpenApplication {
            application: CALCULATOR.into(),
        }])),
        |_, _| panic!("Unrelated app has routine scope"),
    )
    .await;
    assert_eq!(
        unrelated_source.completed_count(),
        1,
        "{unrelated_source:?}"
    );
    date_recordings(&store, &unrelated_source, earliest);

    let source = submit(
        &core,
        "Open the project and its documentation",
        Some(project.id),
        Some(opening_plan(vec![
            Action::OpenApplication {
                application: CODE.into(),
            },
            Action::OpenLocalItem {
                path: folder.clone(),
                application: Some(FINDER.into()),
            },
            Action::OpenLocalItem {
                path: document.clone(),
                application: None,
            },
            Action::OpenBrowserTab {
                application: CHROME.into(),
                url: ADDRESS.into(),
                new_window: true,
            },
            Action::OpenApplication {
                application: CODE.into(),
            },
        ])),
        |proposal, explanation| {
            assert!(matches!(proposal.action, Action::OpenLocalItem { .. }));
            assert!(explanation.contains(folder.to_str().unwrap()));
        },
    )
    .await;
    assert_eq!(
        source.status,
        TaskStatus::Succeeded,
        "{:?}",
        source.final_outcome
    );
    assert_eq!(source.completed_count(), 5);
    date_recordings(&store, &source, earliest);

    let today = submit(
        &core,
        "Open the latest helper app",
        Some(project.id),
        Some(opening_plan(vec![Action::OpenApplication {
            application: CALCULATOR.into(),
        }])),
        |_, _| panic!("Latest setup uses routine scope"),
    )
    .await;
    assert_eq!(today.completed_count(), 1, "{today:?}");
    date_recordings(&store, &today, before);

    let lookup = |request: &SessionRequest| {
        store
            .work_history(request, Uuid::new_v4(), &AtomicBool::new(false))
            .unwrap()
    };
    let matching = lookup(&request);
    assert_eq!(matching.len(), 4);
    assert!(
        matching
            .iter()
            .all(|row| row.conversation == project.id && row.source.task_id == source.id)
    );
    assert_eq!(
        lookup(&SessionRequest {
            day: Some(day),
            project: None,
            usual_setup: false,
        })
        .len(),
        5
    );
    assert_eq!(
        lookup(&SessionRequest {
            day: Some(day),
            project: Some("Field Atlas".into()),
            usual_setup: false,
        })
        .len(),
        4
    );
    let latest_id = source.tool_results.last().unwrap().action_id;
    assert_eq!(
        matching.last().unwrap().source.action_id,
        latest_id,
        "Keep the latest verified open of an identical target"
    );
    let tab = matching
        .iter()
        .find(|row| matches!(row.item, Item::Tab { .. }))
        .unwrap();
    let proof = store.with_connection(|db| {
        let proof = db.query_row("SELECT verification_json FROM action_journal WHERE action_id=?1", [tab.source.action_id.to_string()], |row| row.get::<_, String>(0))?;
        db.execute("UPDATE action_journal SET verification_json=json_set(verification_json,'$.action_digest',?1) WHERE action_id=?2", params!["0".repeat(64), tab.source.action_id.to_string()])?;
        Ok(proof)
    }).unwrap();
    assert_eq!(
        lookup(&request).len(),
        3,
        "A mismatched verification digest cannot supply a target"
    );
    store
        .with_connection(|db| {
            db.execute(
                "UPDATE action_journal SET verification_json=?1 WHERE action_id=?2",
                params![proof, tab.source.action_id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    dispatches.lock().unwrap().clear();

    let mut reviewed = Vec::new();
    let restored = submit(&core, REQUEST, None, None, |proposal, explanation| {
        match &proposal.action {
            Action::OpenLocalItem { path, application } => {
                assert!(explanation.contains(path.to_str().unwrap()));
                assert!(application.as_deref().is_some_and(|app| [FINDER, PREVIEW].contains(&app)));
            }
            Action::OpenBrowserTab { url, new_window, .. } => {
                assert_eq!(url, ADDRESS);
                assert!(!new_window);
                assert!(explanation.contains(ADDRESS));
                if retire_during_review {
                    store.with_connection(|db| {
                        db.execute("INSERT INTO excluded_context_messages SELECT message_id FROM conversation_tasks WHERE task_id=?1", [source.id.to_string()])?;
                        Ok(())
                    }).unwrap();
                }
            }
            action => panic!("Unexpected review {action:?}"),
        }
        reviewed.push(proposal.action.kind());
    }).await;
    assert_eq!(
        reviewed,
        ["open_local_item", "open_local_item", "open_browser_tab"],
        "{:?}",
        restored.final_outcome,
    );

    if retire_during_review {
        assert_eq!(
            restored.status,
            TaskStatus::Partial,
            "{:?}",
            restored.final_outcome
        );
        assert_eq!(restored.completed_count(), 2);
    } else {
        assert_eq!(
            restored.status,
            TaskStatus::Succeeded,
            "{:?}",
            restored.final_outcome
        );
        assert_eq!(restored.completed_count(), 4);
        assert_eq!(
            restored.final_outcome.as_deref(),
            Some(
                format!("Reopened 1 application, 2 local items, 1 browser tab from {day}.")
                    .as_str()
            )
        );
        fs::rename(&document, folder.join("Original entry.pdf")).unwrap();
        fs::write(&document, b"Different item at the same path").unwrap();
        assert!(
            matching
                .iter()
                .find(|row| matches!(&row.item, Item::Local(review) if review.path == document))
                .unwrap()
                .item
                .available_file()
                .is_err()
        );
    }
    let mut expected = vec![
        ("open_local_item", folder.to_str().unwrap()),
        ("open_local_item", document.to_str().unwrap()),
    ];
    if !retire_during_review {
        expected.extend([("open_browser_tab", ADDRESS), ("open_application", CODE)]);
    }
    let actual = dispatches.lock().unwrap().clone();
    assert_eq!(
        actual
            .iter()
            .map(|(action, target)| (action.as_str(), target.as_str()))
            .collect::<Vec<_>>(),
        expected
    );
    if let Some(path) = std::env::var_os("SAGE_SESSION_RESTORE_TEST_RESULT") {
        fs::write(path, serde_json::to_vec_pretty(&json!({"source":source,"restored":restored,"reviews":reviewed,"dispatches":actual})).unwrap()).unwrap();
    }
    if !retire_during_review && helper.is_none() {
        dispatches.lock().unwrap().clear();
        let partial = submit(&core, REQUEST, None, None, |proposal, _| {
            assert!(
                !matches!(&proposal.action, Action::OpenLocalItem { path, .. } if *path == document)
            );
        })
        .await;
        assert_eq!(
            partial.status,
            TaskStatus::Partial,
            "{:?}",
            partial.final_outcome
        );
        assert_eq!(partial.completed_count(), 3);
        assert!(
            partial
                .final_outcome
                .as_deref()
                .is_some_and(|text| text.ends_with("One recorded destination was unavailable."))
        );
        assert_eq!(dispatches.lock().unwrap().len(), 3);
    }
    native.abort();
    browser.abort();
}

#[tokio::test]
async fn a_usual_setup_requires_three_verified_days_and_keeps_its_supporting_sources() {
    exercise_usual_setup(None, None).await;
}

#[tokio::test]
#[ignore = "requires the selected local 2B and signed application identity helper; desktop effects are simulated"]
async fn local_2b_restores_the_usual_setup_from_repeated_verified_work() {
    let model = std::env::var("SAGE_SESSION_RESTORE_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let model = OpenAIResponsesProvider::configured(
        SecretBytes::new(Vec::new()),
        model,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    let helper = PathBuf::from(std::env::var_os("SAGE_SESSION_RESTORE_NATIVE_IDENTITY").unwrap());
    exercise_usual_setup(Some(model), Some(&helper)).await;
}

async fn exercise_usual_setup(model: Option<OpenAIResponsesProvider>, helper: Option<&Path>) {
    let start = "Hey Sage, I’m starting my Field Atlas session.";
    let profile = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let folder = files.path().canonicalize().unwrap().join("Field Atlas");
    fs::create_dir(&folder).unwrap();
    let configuration = CoreConfig::for_test(profile.path());
    let store = LocalStore::open_encrypted(
        &configuration.database_path,
        &SecretBytes::new(vec![17; 32]),
    )
    .unwrap();
    let core = SageCore::new(configuration, Arc::new(Planner(model))).unwrap();
    let dispatches = Arc::new(Mutex::new(Vec::new()));
    let native = native_observations(&core, signed_targets(helper), dispatches.clone(), None).await;
    let project = store.ensure_conversation(None, PROJECT).unwrap();
    let Action::RestoreWorkSession { session } = requested(&Task::new(OPEN_SETUP)).unwrap() else {
        unreachable!()
    };
    let lookup = || store.work_history(&session, Uuid::new_v4(), &AtomicBool::new(false));
    assert!(lookup().is_err());
    assert!(
        core.contextual_routine_suggestion(start)
            .await
            .unwrap()
            .is_none()
    );
    let mut sources = Vec::new();
    let now = Utc::now();
    let local_day = now.with_timezone(&Local).date_naive();
    for offset in [4, 3, 2, 1] {
        let run = submit(
            &core,
            "Open the synthetic project resources",
            Some(project.id),
            Some(opening_plan(vec![
                Action::OpenLocalItem {
                    path: folder.clone(),
                    application: Some(FINDER.into()),
                },
                Action::OpenApplication {
                    application: if offset == 1 { CALCULATOR } else { CODE }.into(),
                },
            ])),
            |proposal, _| assert!(matches!(proposal.action, Action::OpenLocalItem { .. })),
        )
        .await;
        assert_eq!(run.status, TaskStatus::Succeeded, "{:?}", run.final_outcome);
        assert_eq!(run.completed_count(), 2);
        let day = local_day - TimeDelta::days(offset);
        // Synthetic past days retain the receipt order and independent effect proofs.
        let at = Local
            .from_local_datetime(&day.and_hms_opt(12, 0, 0).unwrap())
            .earliest()
            .unwrap()
            .with_timezone(&Utc);
        date_recordings(&store, &run, at);
        sources.push(run.id);
        if offset == 3 {
            store
                .save_setting("routine_learning.enabled", &true)
                .unwrap();
            assert!(
                lookup().is_err(),
                "Two days cannot establish a usual arrangement"
            );
            assert!(
                core.contextual_routine_suggestion(start)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }
    let records = lookup().unwrap();
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|item| item.source.task_id == sources[2] && item.supporting_days.len() == 2)
    );
    assert_eq!(records[1].item.destination().identifier, CODE);
    assert!(records.iter().all(|item| {
        item.supporting_days
            .iter()
            .any(|source| source.task_id == sources[0])
    }));
    let mut reviewed = 0;
    dispatches.lock().unwrap().clear();
    let preview = core
        .contextual_routine_suggestion(start)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(preview.requests, ["Open my field atlas setup."]);
    let suggestion = submit(&core, start, None, None, |_, _| {
        panic!("Suggestions have no effects")
    })
    .await;
    assert_eq!(suggestion.status, TaskStatus::Answered);
    assert_eq!(
        suggestion.setup_suggestion.as_deref(),
        Some("Open my field atlas setup.")
    );
    assert!(suggestion.actions.is_empty());
    assert!(dispatches.lock().unwrap().is_empty());
    let opened = submit(&core, OPEN_SETUP, None, None, |proposal, explanation| {
        assert!(matches!(proposal.action, Action::OpenLocalItem { .. }));
        assert!(explanation.contains(folder.to_str().unwrap()));
        reviewed += 1;
    })
    .await;
    assert_eq!(
        opened.status,
        TaskStatus::Succeeded,
        "{:?}",
        opened.final_outcome
    );
    assert_eq!(opened.completed_count(), 2);
    assert_eq!(reviewed, 1);
    assert!(
        opened
            .final_outcome
            .as_deref()
            .unwrap()
            .contains("usual setup")
    );
    assert!(
        lookup()
            .unwrap()
            .iter()
            .all(|item| item.source.task_id == sources[2]),
        "Restoration is not a new learning example"
    );

    dispatches.lock().unwrap().clear();
    let stopped = submit(&core,OPEN_SETUP,None,None,|proposal,_| {
        assert!(matches!(proposal.action,Action::OpenLocalItem { .. }));
        // The newest recording is intact, but deriving the routine from three
        // days is no longer authorized after its older evidence is retired.
        store.with_connection(|db| {
            db.execute("INSERT INTO excluded_context_messages SELECT message_id FROM conversation_tasks WHERE task_id=?1", [sources[0].to_string()])?;
            Ok(())
        }).unwrap();
    }).await;
    assert_ne!(stopped.status, TaskStatus::Succeeded);
    assert_eq!(stopped.completed_count(), 0);
    assert!(dispatches.lock().unwrap().is_empty());
    assert!(lookup().is_err());
    assert!(
        core.contextual_routine_suggestion(start)
            .await
            .unwrap()
            .is_none()
    );
    if let Some(path) = std::env::var_os("SAGE_USUAL_SETUP_RESULT") {
        fs::write(path,serde_json::to_vec_pretty(&json!({"suggestion":suggestion,"opened":opened,"source_retired":stopped,"repeated_days":sources[..3],"different_day":sources[3]})).unwrap()).unwrap();
    }
    native.abort();
}
