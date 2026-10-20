//! Runtime checks use the real submission, approval, broker and outcome paths.
use super::*;
use crate::commands::SubmissionKey;
use crate::domain::{ActionGraph, ActionNode, ActionProposal, ExpectedOutcome, Provenance};
use crate::model::{
    PlanningContext, ProviderDescriptor, ReplanContext, TurnContext, UnconfiguredModelProvider,
};
use async_trait::async_trait;
use sage_protocol::sage::ipc::v2 as wire;
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tempfile::tempdir;

#[derive(Clone, Copy)]
enum CheckReply {
    Echo,
    Wrong,
    Actions,
    Wait,
}

struct CheckProvider {
    remote: bool,
    reply: CheckReply,
    calls: Arc<AtomicUsize>,
    captured: Arc<Mutex<Vec<TurnContext>>>,
    output: std::path::PathBuf,
}

#[async_trait]
impl ModelProvider for CheckProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "setup-fixture".into(),
            display_name: "Setup fixture".into(),
            local: !self.remote,
            roles: vec![crate::model::ModelRole::Reasoning],
        }
    }
    fn data_destination(&self) -> CoreResult<Option<String>> {
        Ok(self
            .remote
            .then(|| "https://setup-fixture.example/v1/responses".into()))
    }
    async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
        unreachable!("setup uses answer-only turns")
    }
    async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
        unreachable!("setup does not repair")
    }
    async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.captured.lock().unwrap().push(context.clone());
        Ok(match self.reply {
            CheckReply::Echo => {
                ModelTurn::Answer(crate::setup::challenge(context.planning.task_id))
            }
            CheckReply::Wrong => {
                ModelTurn::Answer("untrusted raw response must not become a success".into())
            }
            CheckReply::Wait => return std::future::pending().await,
            CheckReply::Actions => ModelTurn::Actions(ActionGraph {
                goal: "Unrequested tool call".into(),
                nodes: vec![ActionNode {
                    proposal: ActionProposal {
                        id: Uuid::new_v4(),
                        task_id: context.planning.task_id,
                        action: Action::CreateFolder {
                            path: self.output.clone(),
                        },
                        expected_outcome: ExpectedOutcome::Condition {
                            condition: crate::domain::Condition::FolderExists {
                                path: self.output.clone(),
                            },
                        },
                        target_resource: self.output.to_string_lossy().into_owned(),
                        provenance: Provenance::model(vec![]),
                        metadata: BTreeMap::new(),
                    },
                    depends_on: BTreeSet::new(),
                }],
            }),
        })
    }
    async fn next_turn_stream(
        &self,
        context: TurnContext,
        updates: tokio::sync::mpsc::Sender<String>,
    ) -> CoreResult<ModelTurn> {
        let _ = updates.send("untrusted setup preview".into()).await;
        self.next_turn(context).await
    }
    async fn next_turn_stream_with_release_payload(
        &self,
        context: TurnContext,
        updates: tokio::sync::mpsc::Sender<String>,
        payload: Vec<u8>,
    ) -> CoreResult<ModelTurn> {
        assert_eq!(payload, self.data_release_payload(&context)?);
        self.next_turn_stream(context, updates).await
    }
}

fn check_key(model: bool, revision: u64) -> SubmissionKey {
    SubmissionKey::for_request(
        &Uuid::new_v4().to_string(),
        &wire::SubmitTask {
            model_connection_check: model,
            expected_model_revision: revision,
            setup_folder_check: !model,
            source: wire::InputSource::Typed as i32,
            ..Default::default()
        },
    )
    .unwrap()
}

fn cancel_check(key: &SubmissionKey) -> wire::WorldModelCommand {
    wire::WorldModelCommand {
        operation: "cancel_setup_check".into(),
        id: key.id.to_string(),
        json: json!({"submission_digest": key.digest}).to_string(),
        ..Default::default()
    }
}

#[tokio::test]
async fn setup_cancellation_before_acceptance_fences_late_submissions_without_a_model() {
    let data = tempdir().unwrap();
    let folder = tempdir().unwrap();
    let core = SageCore::new(
        CoreConfig::for_test(data.path()),
        Arc::new(UnconfiguredModelProvider),
    )
    .unwrap();
    for model in [false, true] {
        let key = check_key(model, 0);
        let reply = core.world_model_command(cancel_check(&key)).await.unwrap();
        assert_eq!(reply["setup_check_cancelled"]["id"], key.id.to_string());
        assert_eq!(reply["setup_check_cancelled"]["stop_recorded"], true);
        let result = if model {
            core.submit_model_check_receipted(0, key.clone()).await
        } else {
            core.submit_folder_check_receipted(
                vec![crate::contracts::ResourceScope {
                    root: folder.path().into(),
                    effects: BTreeSet::from([crate::contracts::Effect::Read]),
                }],
                key.clone(),
            )
            .await
        };
        assert!(matches!(result, Err(CoreError::Cancelled)), "{result:?}");
        assert_eq!(
            core.world_model_command(cancel_check(&key)).await.unwrap(),
            reply
        );
    }
    assert!(core.store.load_tasks(true).unwrap().is_empty());
}

#[tokio::test]
async fn setup_cancellation_after_lost_acceptance_stops_local_calls_and_pending_remote_release() {
    for remote in [false, true] {
        let data = tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(CheckProvider {
                remote,
                reply: CheckReply::Wait,
                calls: calls.clone(),
                captured: Arc::default(),
                output: data.path().join("no-effect"),
            }),
        )
        .unwrap();
        core.unlock_storage().await.unwrap();
        let revision = core.model.view().unwrap().revision;
        let key = check_key(true, revision);
        let id = core
            .submit_model_check_receipted(revision, key.clone())
            .await
            .unwrap();
        timeout(Duration::from_secs(10), async {
            loop {
                if (remote && !core.pending_approvals.lock().await.is_empty())
                    || (!remote && calls.load(Ordering::SeqCst) == 1)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // Cancellation carries only the durable request binding, never the lost
        // task id or the original request body.
        let reply = core.world_model_command(cancel_check(&key)).await.unwrap();
        assert_eq!(reply["setup_check_cancelled"]["task_id"], id.to_string());
        assert_eq!(settled(&core, id).await.status, TaskStatus::Cancelled);
        assert_eq!(calls.load(Ordering::SeqCst), usize::from(!remote));
        assert!(core.pending_approvals.lock().await.is_empty());
        assert!(matches!(
            core.submit_model_check_receipted(revision, key.clone())
                .await,
            Err(CoreError::Cancelled)
        ));
        assert_eq!(
            core.world_model_command(cancel_check(&key)).await.unwrap(),
            reply
        );
        assert_eq!(core.store.load_tasks(true).unwrap().len(), 1);
    }
}

async fn settled(core: &Arc<SageCore>, id: Uuid) -> Task {
    timeout(Duration::from_secs(15), async {
        loop {
            let task = core.get_task(id).await.unwrap();
            if !task.status.is_active() && !core.runtime.is_active(id) {
                return task;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("setup task did not settle")
}

fn no_reusable_check_context(core: &SageCore, task: &Task) {
    core.store.with_connection(|db| {
        let id = task.id.to_string();
        let conversation = task.conversation_id.unwrap().to_string();
        for sql in [
            "SELECT COUNT(*) FROM working_memory WHERE conversation_id=?1",
            "SELECT COUNT(*) FROM procedure_samples WHERE task_id=?1",
            "SELECT COUNT(*) FROM memory_records WHERE json_extract(provenance_json,'$.source_id')=?1",
        ] {
            let key = if sql.contains("conversation_id") { &conversation } else { &id };
            assert_eq!(db.query_row(sql, [key], |r| r.get::<_, u32>(0))?, 0, "{sql}");
        }
        assert_eq!(db.query_row("SELECT COUNT(*) FROM excluded_context_messages JOIN messages ON message_id=messages.id WHERE task_id=?1", [&id], |r|r.get::<_,u32>(0))?, 2);
        let summary: String = db.query_row("SELECT summary FROM conversations WHERE id=?1", [&conversation], |r|r.get(0))?;
        assert!(summary.is_empty() || summary == "[]");
        Ok(())
    }).unwrap();
}

#[tokio::test]
async fn setup_model_checks_isolate_context_validate_answers_and_refuse_tools() {
    for reply in [CheckReply::Echo, CheckReply::Wrong, CheckReply::Actions] {
        let data = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let output = workspace.path().join("must-not-exist");
        let calls = Arc::new(AtomicUsize::new(0));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(CheckProvider {
                remote: false,
                reply,
                calls: calls.clone(),
                captured: captured.clone(),
                output: output.clone(),
            }),
        )
        .unwrap();
        core.unlock_storage().await.unwrap();
        core.store
            .memory_command(
                "remember that SETUP-PRIVATE-MEMORY must never leave",
                Uuid::new_v4(),
            )
            .unwrap();
        core.store
            .with_connection(|db| {
                assert_eq!(
                    db.query_row(
                        "SELECT COUNT(*) FROM memory WHERE content LIKE '%SETUP-PRIVATE-MEMORY%'",
                        [],
                        |r| r.get::<_, u32>(0)
                    )?,
                    1
                );
                Ok(())
            })
            .unwrap();
        let mut events = core.events().subscribe();
        let revision = core.model.view().unwrap().revision;
        let key = check_key(true, revision);
        let id = core
            .submit_model_check_receipted(revision, key.clone())
            .await
            .unwrap();
        let task = settled(&core, id).await;
        assert_eq!(
            core.submit_model_check_receipted(revision, key)
                .await
                .unwrap(),
            id
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            task.status == TaskStatus::Answered,
            matches!(reply, CheckReply::Echo),
            "{task:?}"
        );
        assert!(task.actions.is_empty() && task.tool_results.is_empty() && !output.exists());
        if matches!(reply, CheckReply::Echo) {
            assert_eq!(
                task.final_outcome.as_deref(),
                Some(crate::setup::MODEL_CHECK_SUCCESS)
            );
        }
        let contexts = captured.lock().unwrap();
        let context = &contexts[0];
        assert!(context.planning.available_tools.is_empty());
        assert!(context.planning.untrusted_context.is_empty() && context.results.is_empty());
        assert_eq!(
            context.planning.current_state,
            json!({"connection_check":true,"remaining_steps":0})
        );
        assert!(
            context
                .planning
                .user_request
                .contains(&crate::setup::challenge(id))
        );
        assert!(
            !serde_json::to_string(context)
                .unwrap()
                .contains("SETUP-PRIVATE-MEMORY")
        );
        while let Ok(event) = events.try_recv() {
            if let CoreEventKind::ModelResponse { text, .. } = event.kind {
                assert!(!text.contains("untrusted"));
                assert!(!text.contains("sage-connection-check-"));
            }
        }
        no_reusable_check_context(&core, &task);
        assert!(
            core.store
                .capture_skill(&task, "Do not learn setup")
                .is_err()
        );
    }
}

#[tokio::test]
async fn setup_adapter_probes_are_read_only_fresh_and_do_not_persist_observations() {
    for browser in [false, true] {
        for case in 0..8 {
            let data = tempdir().unwrap();
            let core = SageCore::new(
                CoreConfig::for_test(data.path()),
                Arc::new(UnconfiguredModelProvider),
            )
            .unwrap();
            core.unlock_storage().await.unwrap();
            let domain = if browser { "browser" } else { "native" };
            let session = format!("setup-{domain}-{case}");
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            core.adapters
                .register(
                    domain,
                    &session,
                    if browser {
                        wire::ClientKind::Browser as i32
                    } else {
                        wire::ClientKind::Macos as i32
                    },
                    crate::execution::bridge::AdapterEndpoint {
                        requests: tx,
                        cancellations: None,
                        terminate: tokio::sync::watch::channel(false).0,
                    },
                    &[],
                )
                .await
                .unwrap();
            let target = crate::application_target::ApplicationTarget {
                platform: "macos".into(),
                bundle_path: "/Applications/SetupFixture.app".into(),
                identifier: "com.example.SetupFixture".into(),
                signer: "APPLE".into(),
                code_digest: crate::application_target::ApplicationTarget::code_set_digest(&[
                    "a".repeat(40)
                ]),
                code_digests: vec!["a".repeat(40)],
            };
            let worker_core = core.clone();
            let worker_session = session.clone();
            let (finished, until_finished) = tokio::sync::oneshot::channel::<()>();
            let worker = tokio::spawn(async move {
                let request = rx.recv().await.unwrap();
                assert_eq!(
                    request.operation,
                    if browser {
                        "binding"
                    } else {
                        "discover_interface"
                    }
                );
                assert!(request.grant.is_none());
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&request.json).unwrap(),
                    json!({})
                );
                if case == 7 {
                    worker_core.adapters.disconnect(&worker_session).await;
                    return;
                }
                let mut response = if browser {
                    json!({"tab_id":2,"window_id":3,"frame_id":0,"document_id":"DO-NOT-PERSIST-browser-document","navigation_generation":1,
                        "origin":"https://example.com","url":"https://example.com/DO-NOT-PERSIST-private-path"})
                } else {
                    json!({"application_name":"DO-NOT-PERSIST-app-name","bundle_identifier":target.identifier,"active_window":"DO-NOT-PERSIST-window-title",
                        "accessibility_available":true,"truncated":false,
                        "controls":[{"id":"b".repeat(64),"role":"button","label":"Preferences","enabled":true,"ancestors":[]}]})
                };
                if browser {
                    match case {
                        1 => response["origin"] = json!("https://changed.example"),
                        2 => response["document_id"] = json!(""),
                        3 => response["navigation_generation"] = json!(0),
                        4 => response["url"] = json!("https://user:secret@example.com/"),
                        5 => response["frame_id"] = json!(1),
                        6 => response["extra"] = json!("must refuse unknown fields"),
                        _ => {}
                    }
                } else {
                    match case {
                        1 => response["accessibility_available"] = json!(false),
                        3 => response["bundle_identifier"] = json!("wrong.app"),
                        4 => response["truncated"] = json!(true),
                        5 => response["controls"] = json!([]),
                        6 => response["controls"][0]["id"] = json!("bad-control-digest"),
                        _ => {}
                    }
                }
                worker_core
                    .adapters
                    .complete(
                        &worker_session,
                        wire::AdapterResult {
                            request_id: request.request_id,
                            success: true,
                            json: response.to_string(),
                            application_target: (!browser).then(|| target.to_wire()),
                            observed_process_id: if !browser && case == 2 { 0 } else { 42 },
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
                let _ = until_finished.await;
                drop(rx);
            });
            let id = Uuid::new_v4();
            let result = core
                .world_model_command(wire::WorldModelCommand {
                    id: id.to_string(),
                    operation: if browser {
                        "check_setup_browser".into()
                    } else {
                        "check_setup_accessibility".into()
                    },
                    ..Default::default()
                })
                .await;
            let _ = finished.send(());
            worker.await.unwrap();
            assert_eq!(
                result.is_ok(),
                case == 0,
                "browser={browser} case={case}: {result:?}"
            );
            if let Ok(result) = result {
                assert_eq!(result["setup_check"]["id"], id.to_string());
                assert_eq!(
                    result["setup_check"]["kind"],
                    if browser { "browser" } else { "app_controls" }
                );
                assert_eq!(
                    result["setup_check"]["expires_at_unix_ms"]
                        .as_i64()
                        .unwrap()
                        - result["setup_check"]["checked_at_unix_ms"]
                            .as_i64()
                            .unwrap(),
                    60_000
                );
                assert_eq!(
                    result["setup_check"]["binding_sha256"]
                        .as_str()
                        .unwrap()
                        .len(),
                    64
                );
                assert!(!result.to_string().contains("DO-NOT-PERSIST"));
            }
            core.store
                .with_connection(|db| {
                    for table in [
                        "world_systems",
                        "world_observations",
                        "world_capabilities",
                        "world_probe_leases",
                        "tasks",
                    ] {
                        assert_eq!(
                            db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r
                                .get::<_, u32>(0))?,
                            0,
                            "{table}"
                        );
                    }
                    Ok(())
                })
                .unwrap();
        }
    }
}

#[tokio::test]
async fn setup_remote_checks_require_exact_approval_and_obey_denial_stop_and_configuration_changes()
{
    for scenario in 0..4 {
        let data = tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(CheckProvider {
                remote: true,
                reply: CheckReply::Echo,
                calls: calls.clone(),
                captured,
                output: data.path().join("no-effect"),
            }),
        )
        .unwrap();
        core.unlock_storage().await.unwrap();
        let revision = core.model.view().unwrap().revision;
        assert!(
            core.submit_model_check_receipted(revision + 1, check_key(true, revision + 1))
                .await
                .is_err()
        );
        let key = check_key(true, revision);
        let id = core
            .submit_model_check_receipted(revision, key.clone())
            .await
            .unwrap();
        let approval = timeout(Duration::from_secs(10), async {
            loop {
                if let Some(approval) = core
                    .snapshot(true)
                    .await
                    .pending_approvals
                    .into_iter()
                    .find(|a| a.task_id == id)
                {
                    return approval;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(approval.explanation.contains(&crate::setup::challenge(id)));
        assert!(
            approval
                .explanation
                .contains("https://setup-fixture.example/v1/responses")
        );
        match scenario {
            0 | 1 => core
                .resolve_approval(
                    approval.approval_id,
                    id,
                    approval.action_id,
                    &approval.digest,
                    if scenario == 0 {
                        ApprovalResolution::Approved {
                            native_authentication_satisfied: false,
                        }
                    } else {
                        ApprovalResolution::Denied
                    },
                )
                .await
                .unwrap(),
            2 => core.control_task(id, TaskStatus::Cancelled).await.unwrap(),
            _ => {
                core.model_configuration()
                    .select(crate::model_configuration::Selection::Disabled, revision)
                    .await
                    .unwrap();
            }
        }
        let task = settled(&core, id).await;
        assert_eq!(
            task.status == TaskStatus::Answered,
            scenario == 0,
            "scenario={scenario}: {task:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), usize::from(scenario == 0));
        assert!(task.actions.is_empty());
        no_reusable_check_context(&core, &task);
        assert_eq!(
            core.submit_model_check_receipted(revision, key)
                .await
                .unwrap(),
            id,
            "receipt replay must precede current model checks"
        );
    }
}

#[tokio::test]
async fn setup_stop_drops_an_inflight_model_check() {
    let data = tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let core = SageCore::new(
        CoreConfig::for_test(data.path()),
        Arc::new(CheckProvider {
            remote: false,
            reply: CheckReply::Wait,
            calls: calls.clone(),
            captured: Arc::default(),
            output: data.path().join("no-effect"),
        }),
    )
    .unwrap();
    core.unlock_storage().await.unwrap();
    let revision = core.model.view().unwrap().revision;
    let id = core
        .submit_model_check_receipted(revision, check_key(true, revision))
        .await
        .unwrap();
    timeout(Duration::from_secs(10), async {
        while calls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    core.control_task(id, TaskStatus::Cancelled).await.unwrap();
    assert_eq!(settled(&core, id).await.status, TaskStatus::Cancelled);
}

#[tokio::test]
async fn setup_folder_check_is_one_verified_read_page_without_a_model_or_reusable_memory() {
    let data = tempdir().unwrap();
    let folder = tempdir().unwrap();
    for index in 0..20 {
        std::fs::write(
            folder.path().join(format!("document-{index:02}.txt")),
            "private content must not be read",
        )
        .unwrap();
    }
    let core = SageCore::new(
        CoreConfig::for_test(data.path()),
        Arc::new(UnconfiguredModelProvider),
    )
    .unwrap();
    let resources = vec![crate::contracts::ResourceScope {
        root: folder.path().into(),
        effects: BTreeSet::from([crate::contracts::Effect::Read]),
    }];
    let key = check_key(false, 0);
    let id = core
        .submit_folder_check_receipted(resources.clone(), key.clone())
        .await
        .unwrap();
    let task = settled(&core, id).await;
    assert_eq!(task.status, TaskStatus::Succeeded, "{task:?}");
    assert!(task.setup_folder_check && task.model_connection_check.is_none());
    assert_eq!(task.completed_count(), 1);
    assert_eq!(task.actions.len(), 1);
    assert!(matches!(
        task.actions.values().next().unwrap().proposal.action,
        Action::ListDirectory {
            page_size: 16,
            cursor: None,
            ..
        }
    ));
    assert!(
        !serde_json::to_string(&task.tool_results)
            .unwrap()
            .contains("private content must not be read")
    );
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 20);
    no_reusable_check_context(&core, &task);
    assert!(
        core.store
            .capture_skill(&task, "Do not learn setup")
            .is_err()
    );
    assert_eq!(
        core.submit_folder_check_receipted(Vec::new(), key)
            .await
            .unwrap(),
        id
    );
    for scopes in [
        Vec::new(),
        vec![crate::contracts::ResourceScope {
            effects: BTreeSet::from([
                crate::contracts::Effect::Read,
                crate::contracts::Effect::Create,
            ]),
            ..resources[0].clone()
        }],
        vec![resources[0].clone(), resources[0].clone()],
    ] {
        assert!(
            core.submit_folder_check_receipted(scopes, check_key(false, 0))
                .await
                .is_err()
        );
    }
}
