use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

use chrono::{Local, TimeZone, Utc};
use sage_protocol::sage::ipc::v2 as wire;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use super::*;
use crate::{
    browser_download,
    contracts::{Effect, ResourceScope},
    document_set::tests::pdf_fixture,
    download_rename::{self, Record, Window},
    execution::bridge::AdapterEndpoint,
    folder_topics,
    model::ModelRole,
};

const TOPIC: &str = "air quality in classrooms";
const MATCH: &str =
    "The classroom ventilation audit found elevated carbon dioxide during afternoon lectures.";
const UNRELATED: &str =
    "The guide explains techniques for labeling and storing family photographs.";
const NEW_STEM: &str = "School Ventilation Review";

struct LocalDecision;

#[async_trait]
impl ModelProvider for LocalDecision {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "download-fixture".into(),
            display_name: "Fixture topic model".into(),
            local: true,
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
        if !folder_topics::is_classification(&context) {
            return PlanProvider.next_turn(context).await;
        }
        assert!(context.planning.available_tools.is_empty());
        let excerpts = &context.planning.untrusted_context[0].content;
        assert!(!excerpts.contains("private-token") && !excerpts.contains("Other date"));
        Ok(ModelTurn::Answer(
            json!({
                "about":"fixture subject","match":excerpts.contains(MATCH),"topic":1,"excerpt":1,
            })
            .to_string(),
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    Rename,
    DenyRead,
    DenyRename,
    TwoMatches,
    HistoryChanged,
    Occupied,
    Replaced,
}

fn fixture(
    path: &Path,
    text: &str,
    format: &str,
    id: i32,
    in_window: bool,
    birth_matches: bool,
) -> Record {
    let bytes = if format == "pdf" {
        pdf_fixture("Field note", text)
    } else {
        text.as_bytes().to_vec()
    };
    fs::write(path, &bytes).unwrap();
    let timestamp = if in_window {
        let prior = Local::now().date_naive().pred_opt().unwrap();
        Local
            .from_local_datetime(&prior.and_hms_opt(12, 0, 15).unwrap())
            .single()
            .unwrap()
    } else {
        Local::now()
    };
    if in_window && birth_matches {
        let status = Command::new("xcrun")
            .args([
                "SetFile",
                "-d",
                &timestamp.format("%m/%d/%Y %H:%M:%S").to_string(),
            ])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success());
    }
    Record {
        id,
        path: path.to_path_buf(),
        bytes: bytes.len() as u64,
        started_at_unix_ms: timestamp.timestamp_millis() - 2000,
        finished_at_unix_ms: if in_window {
            timestamp.timestamp_millis() + 2000
        } else {
            timestamp.timestamp_millis()
        },
    }
}

struct BrowserFixture {
    reads: Arc<AtomicUsize>,
    observations: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

async fn attach_browser(
    core: &SageCore,
    root: PathBuf,
    format: &str,
    records: Vec<Record>,
    case: Case,
) -> BrowserFixture {
    let session = Uuid::new_v4().to_string();
    let (sender, mut receiver) = mpsc::channel::<wire::AdapterRequest>(8);
    core.adapters
        .register(
            "browser",
            &session,
            wire::ClientKind::Browser as i32,
            AdapterEndpoint {
                requests: sender,
                cancellations: None,
                terminate: tokio::sync::watch::channel(false).0,
            },
            &[
                browser_download::FEATURE.into(),
                browser_download::HISTORY_FEATURE.into(),
            ],
        )
        .await
        .unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let observations = Arc::new(AtomicUsize::new(0));
    let (read_count, observation_count, adapters, format) = (
        reads.clone(),
        observations.clone(),
        core.adapters.clone(),
        format.to_owned(),
    );
    let task = tokio::spawn(async move {
        let mut leases = BTreeMap::new();
        while let Some(request) = receiver.recv().await {
            let input: Value = serde_json::from_str(&request.json).unwrap();
            let data = match request.operation.as_str() {
                browser_download::READINESS => {
                    assert!(request.grant.is_none());
                    json!({"allowed":true})
                }
                "execute" => {
                    assert_eq!(input["action"], json!({"type":download_rename::ACTION}));
                    let grant = request.grant.unwrap();
                    assert_eq!(grant.domain, "native");
                    assert_eq!(grant.worker_session, session);
                    assert_eq!(grant.operations, ["read", "observe"]);
                    let body = input["scope_json"].as_str().unwrap();
                    let digest = format!("{:x}", Sha256::digest(body.as_bytes()));
                    assert_eq!(
                        grant.resource,
                        Some(
                            wire::execution_grant::Resource::BrowserDownloadReviewDigest(
                                digest.clone()
                            )
                        )
                    );
                    let scope: Value = serde_json::from_str(body).unwrap();
                    let window = Window::local_date("yesterday", Utc::now()).unwrap();
                    assert_eq!(
                        scope,
                        json!({
                            "root":root,"extension":format,"browser_session":session,
                            "from_unix_ms":window.from_unix_ms,"before_unix_ms":window.before_unix_ms,
                        })
                    );
                    let count = read_count.fetch_add(1, Ordering::SeqCst);
                    let scoped = records
                        .iter()
                        .filter(|record| {
                            (window.from_unix_ms..window.before_unix_ms)
                                .contains(&record.finished_at_unix_ms)
                                && (record.id != 4 || case != Case::HistoryChanged || count == 1)
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    assert!(
                        leases
                            .insert(grant.grant_id.clone(), (digest, scoped.clone()))
                            .is_none()
                    );
                    json!({"lease_id":grant.grant_id,"records":scoped})
                }
                download_rename::RECHECK => {
                    assert!(request.grant.is_none());
                    let id = input["lease_id"].as_str().unwrap();
                    let (digest, scoped) = leases.remove(id).unwrap();
                    assert_eq!(input["scope_sha256"], digest);
                    observation_count.fetch_add(1, Ordering::SeqCst);
                    json!({"lease_id":id,"records":scoped})
                }
                operation => panic!("Unexpected browser operation {operation}"),
            };
            adapters
                .complete(
                    &session,
                    wire::AdapterResult {
                        request_id: request.request_id,
                        success: true,
                        json: data.to_string(),
                        effect_state: wire::AdapterEffectState::NotDispatched as i32,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
    });
    BrowserFixture {
        reads,
        observations,
        task,
    }
}

async fn exercise(provider: Arc<dyn ModelProvider>, format: &str, case: Case) {
    let profile = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let root = files
        .path()
        .canonicalize()
        .unwrap()
        .join("Downloaded Papers [test]");
    fs::create_dir(&root).unwrap();
    let matching = root.join(format!("Article 91.{format}"));
    let unrelated = root.join(format!("Air Quality Summary.{format}"));
    let today = root.join(format!("Other date.{format}"));
    let target = root.join(format!("{NEW_STEM}.{format}"));
    let competing = root.join(format!("Ventilation Review 2.{format}"));
    let mut records = vec![
        fixture(&matching, MATCH, format, 1, true, case != Case::Replaced),
        fixture(&unrelated, UNRELATED, format, 2, true, true),
        fixture(&today, MATCH, format, 3, false, true),
    ];
    if matches!(case, Case::HistoryChanged | Case::TwoMatches) {
        records.push(fixture(&competing, MATCH, format, 4, true, true));
    }
    if case == Case::Occupied {
        fs::write(&target, b"Preserve this existing file").unwrap();
    }
    let core = core(profile.path(), provider);
    let browser = attach_browser(&core, root.clone(), format, records, case).await;
    drive(&core, browser, &root, format, "yesterday", case).await;
}

async fn drive(
    core: &Arc<SageCore>,
    browser: BrowserFixture,
    root: &Path,
    format: &str,
    date: &str,
    case: Case,
) {
    let matching = root.join(format!("Article 91.{format}"));
    let unrelated = root.join(format!("Air Quality Summary.{format}"));
    let today = root.join(format!("Other date.{format}"));
    let target = root.join(format!("{NEW_STEM}.{format}"));
    let original = fs::read(&matching).unwrap();
    let mut events = core.events().subscribe();
    let request = format!(
        "Find the {} I downloaded {date} about {TOPIC} and rename it to {NEW_STEM}.",
        format.to_ascii_uppercase()
    );
    let id = core
        .submit_scoped(
            request,
            None,
            false,
            None,
            vec![ResourceScope {
                root: root.to_owned(),
                effects: BTreeSet::from([Effect::Read]),
            }],
        )
        .await
        .unwrap();
    let mut approvals = 0;
    let task = tokio::time::timeout(Duration::from_secs(100), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.task_id == Some(id)
                && let CoreEventKind::ApprovalRequested {
                    approval_id,
                    action_id,
                    digest,
                    explanation,
                    ..
                } = event.kind
            {
                approvals += 1;
                assert!(matching.is_file());
                assert!(case == Case::Occupied || !target.exists());
                if approvals == 1 {
                    assert!(
                        explanation.contains("Chrome completion time")
                            && explanation.contains(TOPIC)
                    );
                    assert_eq!(browser.reads.load(Ordering::SeqCst), 0);
                } else {
                    assert_eq!(approvals, 2);
                    assert_eq!(browser.observations.load(Ordering::SeqCst), 1);
                    assert!(explanation.contains("Article 91.") && explanation.contains(NEW_STEM));
                    assert!(explanation.contains(MATCH) && explanation.contains("Chrome finished"));
                    assert!(
                        !explanation.contains("Air Quality Summary")
                            && !explanation.contains("Other date")
                    );
                }
                let resolution = if (approvals == 1 && case == Case::DenyRead)
                    || (approvals == 2 && case == Case::DenyRename)
                {
                    ApprovalResolution::Denied
                } else {
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    }
                };
                core.resolve_approval(approval_id, id, action_id, &digest, resolution)
                    .await
                    .unwrap();
            }
            let task = core.get_task(id).await.unwrap();
            if !task.status.is_active() {
                break task;
            }
        }
    })
    .await
    .expect("download rename did not settle");
    assert_eq!(
        approvals,
        match case {
            Case::Rename | Case::DenyRename | Case::HistoryChanged => 2,
            _ => 1,
        },
        "{:?}: {:?}",
        case,
        task.final_outcome
    );
    if case == Case::Rename {
        assert_eq!(
            task.status,
            TaskStatus::Succeeded,
            "{:?}",
            task.final_outcome
        );
        assert_eq!(task.completed_count(), 3);
        assert_eq!(browser.reads.load(Ordering::SeqCst), 2);
        assert_eq!(browser.observations.load(Ordering::SeqCst), 2);
        assert_eq!(fs::read(&target).unwrap(), original);
        assert!(!matching.exists());
        let rollback = task.rollback_action_id.expect("verified rename has Undo");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match core.undo_last_action(id, rollback).await {
                    Err(CoreError::PermissionRequired(reason))
                        if reason.starts_with("Wait for this task") =>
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
        assert_eq!(fs::read(&matching).unwrap(), original);
        assert!(!target.exists());
    } else {
        assert_ne!(task.status, TaskStatus::Succeeded, "{:?}", case);
        assert!(
            task.actions
                .values()
                .all(|state| !matches!(state.proposal.action, Action::MoveFile { .. }))
        );
        assert_eq!(fs::read(&matching).unwrap(), original);
        if let Some(phrase) = match case {
            Case::TwoMatches => Some("Several Chrome downloads match"),
            Case::HistoryChanged | Case::Replaced => {
                Some("reviewed Chrome downloads or local file changed")
            }
            Case::Occupied => Some("already exists"),
            _ => None,
        } {
            assert!(
                task.final_outcome.as_deref().unwrap().contains(phrase),
                "{:?}",
                task.final_outcome
            );
        }
        if case == Case::Occupied {
            assert_eq!(fs::read(&target).unwrap(), b"Preserve this existing file");
        } else {
            assert!(!target.exists());
        }
    }
    assert!(unrelated.is_file() && today.is_file());
    if case == Case::DenyRead {
        assert_eq!(browser.reads.load(Ordering::SeqCst), 0);
    }
    browser.task.abort();
}

#[tokio::test]
async fn reviewed_download_rename_preserves_extension_and_verified_undo() {
    exercise(Arc::new(LocalDecision), "txt", Case::Rename).await;
}

#[tokio::test]
async fn reviewed_download_rename_requires_unique_current_authority() {
    for case in [
        Case::DenyRead,
        Case::DenyRename,
        Case::TwoMatches,
        Case::HistoryChanged,
        Case::Occupied,
        Case::Replaced,
    ] {
        exercise(Arc::new(LocalDecision), "txt", case).await;
    }
}

#[tokio::test]
#[ignore = "requires the selected local Ollama 2B and signed macOS document worker"]
async fn local_2b_renames_yesterdays_download_by_topic() {
    exercise(local_2b(), "pdf", Case::Rename).await;
    println!(
        "The local 2B chose yesterday's matching PDF. Core verified the same-folder rename and Undo through both reviewed download checks."
    );
}

fn local_2b() -> Arc<dyn ModelProvider> {
    let selected = std::env::var("SAGE_ORGANIZATION_TEST_MODEL").unwrap();
    assert_eq!(selected, "qwen3.5:2b-q4_K_M");
    Arc::new(
        crate::openai_provider::OpenAIResponsesProvider::configured(
            crate::secrets::SecretBytes::new(Vec::new()),
            selected,
            "http://127.0.0.1:11434/api/chat",
        )
        .unwrap(),
    )
}

#[tokio::test]
#[ignore = "requires an isolated headless Chrome history fixture, Ollama 2B and the signed document worker"]
async fn local_2b_renames_real_chrome_download_and_restores_it() {
    let endpoint: url::Url = std::env::var("SAGE_RENAME_CHROME_URL")
        .unwrap()
        .parse()
        .unwrap();
    assert!(crate::network::exact_loopback(&endpoint) && endpoint.scheme() == "http");
    let root = PathBuf::from(std::env::var_os("SAGE_RENAME_CHROME_ROOT").unwrap())
        .canonicalize()
        .unwrap();
    let profile = tempfile::tempdir().unwrap();
    let core = core(profile.path(), local_2b());
    let session = Uuid::new_v4().to_string();
    let (sender, mut receiver) = mpsc::channel::<wire::AdapterRequest>(8);
    core.adapters
        .register(
            "browser",
            &session,
            wire::ClientKind::Browser as i32,
            AdapterEndpoint {
                requests: sender,
                cancellations: None,
                terminate: tokio::sync::watch::channel(false).0,
            },
            &[
                browser_download::FEATURE.into(),
                browser_download::HISTORY_FEATURE.into(),
            ],
        )
        .await
        .unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let observations = Arc::new(AtomicUsize::new(0));
    let (read_count, observation_count, adapters) =
        (reads.clone(), observations.clone(), core.adapters.clone());
    let task = tokio::spawn(async move {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(9))
            .build()
            .unwrap();
        while let Some(request) = receiver.recv().await {
            let mut payload: Value = serde_json::from_str(&request.json).unwrap();
            if let Some(grant) = &request.grant {
                assert_eq!(request.operation, "execute");
                assert_eq!(grant.worker_session, session);
                payload["capability"] = crate::capability::wire_grant_json(grant).unwrap();
                read_count.fetch_add(1, Ordering::SeqCst);
            } else if request.operation == download_rename::RECHECK {
                observation_count.fetch_add(1, Ordering::SeqCst);
            }
            let reply: Value = client
                .post(endpoint.clone())
                .json(&json!({"operation":request.operation,"payload":payload}))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let success = reply["success"] == true;
            adapters
                .complete(
                    &session,
                    wire::AdapterResult {
                        request_id: request.request_id,
                        success,
                        json: reply["data"].to_string(),
                        error: reply["error"].as_str().unwrap_or("").into(),
                        effect_state: wire::AdapterEffectState::NotDispatched as i32,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
    });
    drive(
        &core,
        BrowserFixture {
            reads,
            observations,
            task,
        },
        &root,
        "pdf",
        "today",
        Case::Rename,
    )
    .await;
    println!(
        "Headless Chrome supplied the actual download history and the local 2B chose the PDF by topic. Core verified its rename and Undo."
    );
}
