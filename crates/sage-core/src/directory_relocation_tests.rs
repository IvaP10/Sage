use super::*;
use std::fs;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Relocation {
    Moved,
    NoScope,
    OutsideScope,
    Replaced,
    OldPathReappeared,
    RetiredSource,
}

#[tokio::test]
async fn a_missing_remembered_folder_is_recovered_by_verified_identity() {
    exercise_relocation(Relocation::Moved, None).await;
}

#[tokio::test]
async fn recovery_rejects_out_of_scope_stale_or_retired_directories() {
    for scenario in [
        Relocation::NoScope,
        Relocation::OutsideScope,
        Relocation::Replaced,
        Relocation::OldPathReappeared,
        Relocation::RetiredSource,
    ] {
        exercise_relocation(scenario, None).await;
    }
}

#[tokio::test]
#[ignore = "requires the selected Ollama 2B model; native opening uses a simulator"]
async fn local_2b_recovers_a_moved_remembered_folder() {
    let model = std::env::var("SAGE_LOCAL_ITEM_TEST_MODEL").unwrap();
    assert_eq!(model, "qwen3.5:2b-q4_K_M");
    let provider = crate::openai_provider::OpenAIResponsesProvider::configured(
        crate::secrets::SecretBytes::new(Vec::new()),
        model,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    exercise_relocation(Relocation::Moved, Some(Arc::new(provider))).await;
}

async fn exercise_relocation(scenario: Relocation, provider: Option<Arc<dyn ModelProvider>>) {
    let state = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().canonicalize().unwrap();
    let approved = root.join("Authorized folder");
    let elsewhere = root.join("Outside search");
    let original = root.join("Quartz Workspace");
    let decoy = approved.join("Quartz Workspace");
    let destination = if scenario == Relocation::OutsideScope {
        &elsewhere
    } else {
        &approved
    }
    .join("Projects")
    .join("Renamed Build");
    for path in [&original, &decoy, destination.parent().unwrap()] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(original.join("marker"), b"fixture directory").unwrap();
    let real = provider.is_some();
    let config = CoreConfig::for_test(state.path());
    // Open the synthetic fixture connection before any runs are admitted.
    // It will simulate retirement while Core still has an outstanding review.
    let retirement_store = (scenario == Relocation::RetiredSource).then(|| {
        crate::storage::LocalStore::open_encrypted(
            &config.database_path,
            &crate::secrets::SecretBytes::new(vec![17; 32]),
        )
        .unwrap()
    });
    let core = SageCore::new(
        config,
        provider.unwrap_or_else(|| {
            Arc::new(OpeningPlan(Action::OpenLocalItem {
                path: original.clone(),
                application: None,
            }))
        }),
    )
    .unwrap();
    let session = Uuid::new_v4().to_string();
    let (requests, receiver) = mpsc::channel(8);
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
            &[FEATURE.into(), "native_readiness_v1".into()],
        )
        .await
        .unwrap();
    let launches = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
    let native = tokio::spawn(opening_adapter(
        core.adapters.clone(),
        session,
        receiver,
        launches.clone(),
    ));
    let mut events = core.events().subscribe();
    let initial = core
        .submit_scoped(
            format!("Open the folder \"{}\".", original.display()),
            None,
            false,
            None,
            vec![ResourceScope {
                root: root.clone(),
                effects: [Effect::Read].into(),
            }],
        )
        .await
        .unwrap();
    let before = next_review(&core, &mut events, initial, real)
        .await
        .expect("Initial folder needs review");
    assert!(before.explanation.contains(original.to_str().unwrap()));
    approve(&core, initial, before).await;
    let task = settled(&core, initial, real).await;
    assert_eq!(
        task.status,
        TaskStatus::Succeeded,
        "{:?}",
        task.final_outcome
    );
    assert_eq!(
        launches.lock().unwrap().as_slice(),
        std::slice::from_ref(&original)
    );
    let conversation = task.conversation_id.unwrap();

    let saved = core
        .knowledge_command(wire::KnowledgeCommand {
            operation: "remember".into(),
            content: "Quartz build project".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let memory_id = saved
        .memories
        .iter()
        .find(|record| record.subject == "Quartz build project")
        .unwrap()
        .id;
    core.knowledge_command(wire::KnowledgeCommand {
        operation: "edit".into(),
        id: memory_id.to_string(),
        content: original.to_str().unwrap().into(),
        ..Default::default()
    })
    .await
    .unwrap();
    fs::rename(&original, &destination).unwrap();
    if scenario != Relocation::OutsideScope {
        std::os::unix::fs::symlink(&elsewhere, approved.join("Unapproved link")).unwrap();
    }
    let scopes = if scenario == Relocation::NoScope {
        vec![]
    } else {
        vec![ResourceScope {
            root: approved,
            effects: [Effect::Read].into(),
        }]
    };
    let followup = core
        .submit_scoped(
            "Open my Quartz build project.".to_owned(),
            Some(conversation),
            false,
            None,
            scopes,
        )
        .await
        .unwrap();
    let reviewed = next_review(&core, &mut events, followup, real).await;
    if matches!(scenario, Relocation::NoScope | Relocation::OutsideScope) {
        assert!(
            reviewed.is_none(),
            "The candidate reached approval for {scenario:?}"
        );
        let result = core.get_task(followup).await.unwrap();
        let message = result.final_outcome.unwrap_or_default();
        let expected = if scenario == Relocation::NoScope {
            "Authorize the folders"
        } else {
            "not found in the authorized folders"
        };
        assert!(message.contains(expected), "{message}");
    } else {
        let reviewed = reviewed.expect("The moved folder needs fresh approval");
        assert!(reviewed.explanation.contains(original.to_str().unwrap()));
        assert!(reviewed.explanation.contains(destination.to_str().unwrap()));
        assert!(!reviewed.explanation.contains(decoy.to_str().unwrap()));
        let proposed = core.get_task(followup).await.unwrap();
        let action = &proposed.actions[&reviewed.action].proposal;
        assert_eq!(
            crate::directory_relocation::previous_path(action).unwrap(),
            Some(original.clone())
        );
        assert_eq!(Review::from_proposal(action).unwrap().path, destination);
        assert_eq!(launches.lock().unwrap().len(), 1);
        match scenario {
            Relocation::Replaced => {
                fs::rename(&destination, root.join("Moved again")).unwrap();
                fs::create_dir(&destination).unwrap();
            }
            Relocation::OldPathReappeared => fs::create_dir(&original).unwrap(),
            Relocation::RetiredSource => retirement_store.as_ref().unwrap().with_connection(|db| {
                db.execute("INSERT INTO retired_task_data(task_id,retired_at) VALUES(?1,CURRENT_TIMESTAMP)",
                    [initial.to_string()])?;
                Ok(())
            }).unwrap(),
            _ => {}
        }
        approve(&core, followup, reviewed).await;
        let result = settled(&core, followup, real).await;
        if scenario == Relocation::Moved {
            assert_eq!(
                result.status,
                TaskStatus::Succeeded,
                "{:?}",
                result.final_outcome
            );
            assert_eq!(result.completed_count(), 1);
            assert_eq!(result.tool_results[0].verdict, Verdict::Confirmed);
            assert_eq!(
                launches.lock().unwrap().as_slice(),
                [original.clone(), destination.clone()]
            );
            assert!(result.tool_results[0].summary.contains("same folder"));
            assert_eq!(
                fs::read(destination.join("marker")).unwrap(),
                b"fixture directory"
            );
        } else {
            assert_ne!(result.status, TaskStatus::Succeeded, "{scenario:?}");
        }
    }
    assert_eq!(
        launches.lock().unwrap().len(),
        if scenario == Relocation::Moved { 2 } else { 1 }
    );
    assert!(decoy.is_dir());
    native.abort();
}

async fn opening_adapter(
    adapter: Arc<AdapterBridge>,
    session: String,
    mut requests: mpsc::Receiver<wire::AdapterRequest>,
    launches: Arc<std::sync::Mutex<Vec<PathBuf>>>,
) {
    let app = handler("FinderFixture");
    let mut dispatched = None;
    while let Some(request) = requests.recv().await {
        let input: Value = serde_json::from_str(&request.json).unwrap();
        let mut reply = wire::AdapterResult {
            request_id: request.request_id,
            success: true,
            ..Default::default()
        };
        let output = match request.operation.as_str() {
            "readiness" => json!({"accessibility_allowed":true}),
            "reference" => json!({"available":false}),
            "application_identity" => json!({"resolution":"not_found"}),
            PREPARE => {
                assert!(request.grant.is_none());
                assert!(input["application"].is_null());
                let path = Path::new(input["path"].as_str().unwrap());
                let stamp = ItemStamp::inspect(path).unwrap().0;
                reply.application_target = Some(app.to_wire());
                json!({"stamp":stamp,"content_type":"public.folder"})
            }
            "execute" => {
                let encoded = input["review_json"].as_str().unwrap();
                let review: Review = serde_json::from_str(encoded).unwrap();
                assert_eq!(request.application_target, Some(app.to_wire()));
                assert_eq!(
                    review.directory_id.as_ref(),
                    ItemStamp::inspect(&review.path).unwrap().1.as_ref()
                );
                if let Some(smoke) = std::env::var_os("SAGE_LOCAL_ITEM_TEST_SWIFT_STAMP") {
                    let swift = std::process::Command::new(smoke)
                        .arg("--directory-identity")
                        .arg(&review.path)
                        .output()
                        .unwrap();
                    assert!(
                        swift.status.success(),
                        "{}",
                        String::from_utf8_lossy(&swift.stderr)
                    );
                    let identity: Option<crate::directory_relocation::DirectoryId> =
                        serde_json::from_slice(&swift.stdout).unwrap();
                    assert_eq!(review.directory_id, identity);
                }
                let digest = hash(encoded.as_bytes());
                assert_eq!(
                    request.grant.as_ref().unwrap().resource,
                    Some(wire::execution_grant::Resource::LocalItemReviewDigest(
                        digest.clone()
                    ))
                );
                launches.lock().unwrap().push(review.path.clone());
                dispatched = Some((digest.clone(), review.path_digest()));
                reply.application_target = Some(app.to_wire());
                reply.observed_process_id = 1200;
                reply.effect_state = wire::AdapterEffectState::Dispatched as i32;
                json!({"review_digest":digest})
            }
            OBSERVE => {
                assert!(request.grant.is_none());
                assert_eq!(input["process_id"], 1200);
                let (digest, path) = dispatched.take().unwrap();
                assert_eq!(
                    digest,
                    hash(input["review_json"].as_str().unwrap().as_bytes())
                );
                reply.application_target = Some(app.to_wire());
                reply.observed_process_id = 1200;
                json!({"review_digest":digest,"path_sha256":path})
            }
            operation => panic!("Unexpected adapter operation {operation}"),
        };
        reply.json = output.to_string();
        assert!(adapter.complete(&session, reply).await.unwrap().is_none());
    }
}

struct PendingReview {
    approval: Uuid,
    action: Uuid,
    digest: String,
    explanation: String,
}

async fn next_review(
    core: &SageCore,
    events: &mut tokio::sync::broadcast::Receiver<crate::events::CoreEvent>,
    id: Uuid,
    real: bool,
) -> Option<PendingReview> {
    tokio::time::timeout(Duration::from_secs(if real { 120 } else { 10 }), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.task_id != Some(id) {
                continue;
            }
            if let CoreEventKind::ApprovalRequested {
                approval_id,
                action_id,
                digest,
                explanation,
                ..
            } = event.kind
            {
                return Some(PendingReview {
                    approval: approval_id,
                    action: action_id,
                    digest,
                    explanation,
                });
            }
            let task = core.get_task(id).await.unwrap();
            if !task.status.is_active() {
                return None;
            }
            assert_ne!(
                task.status,
                TaskStatus::WaitingForUser,
                "{:?}",
                task.final_outcome
            );
        }
    })
    .await
    .expect("The folder request did not reach review or settlement")
}

async fn approve(core: &SageCore, task: Uuid, reviewed: PendingReview) {
    core.resolve_approval(
        reviewed.approval,
        task,
        reviewed.action,
        &reviewed.digest,
        ApprovalResolution::Approved {
            native_authentication_satisfied: false,
        },
    )
    .await
    .unwrap();
}

async fn settled(core: &SageCore, id: Uuid, real: bool) -> Task {
    tokio::time::timeout(Duration::from_secs(if real { 80 } else { 10 }), async {
        loop {
            let task = core.get_task(id).await.unwrap();
            if !task.status.is_active() {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("The approved folder request did not settle")
}
