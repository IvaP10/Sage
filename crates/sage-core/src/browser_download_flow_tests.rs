use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use sage_protocol::sage::ipc::v2 as wire;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::{
    CoreResult, SageCore,
    application_target::ApplicationTarget,
    browser_download,
    config::CoreConfig,
    contracts::Verdict,
    domain::{Action, ActionGraph, TaskStatus},
    engine::ApprovalResolution,
    events::CoreEventKind,
    execution::{bridge::AdapterEndpoint, files::PinnedPath},
    local_item_open::{self, ItemStamp},
    model::{
        ModelProvider, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext,
        UnconfiguredModelProvider,
    },
};

struct DownloadPlan {
    selector: Option<browser_download::Selector>,
    metadata_update: Option<PathBuf>,
}

fn update_file_metadata(path: &Path) {
    std::fs::File::open(path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_accessed(SystemTime::now()))
        .unwrap();
}

#[async_trait]
impl ModelProvider for DownloadPlan {
    fn descriptor(&self) -> ProviderDescriptor {
        UnconfiguredModelProvider.descriptor()
    }

    async fn create_plan(&self, _: PlanningContext) -> CoreResult<ActionGraph> {
        unreachable!()
    }

    async fn replan(&self, _: ReplanContext) -> CoreResult<ActionGraph> {
        unreachable!()
    }

    async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
        if let Some(selector) = &self.selector {
            let action = match context.results.as_slice() {
                [] => {
                    assert!(
                        context
                            .planning
                            .available_tools
                            .iter()
                            .any(|tool| tool.name == "watch_browser_download")
                    );
                    if *selector != browser_download::Selector::Active {
                        assert_eq!(context.planning.available_tools.len(), 1);
                    }
                    json!({"kind":"watch_browser_download","payload":{
                        "selector":selector,"wait_seconds":browser_download::MAX_WAIT_SECONDS,
                    },"depends_on":[]})
                }
                [result] => {
                    if let Some(path) = &self.metadata_update {
                        update_file_metadata(path);
                    }
                    assert_eq!(result.tool, "watch_browser_download");
                    assert_eq!(result.verdict, Verdict::Confirmed);
                    assert_eq!(context.planning.available_tools.len(), 1);
                    let tool = context
                        .planning
                        .available_tools
                        .iter()
                        .find(|tool| tool.name == "open_local_item")
                        .unwrap();
                    assert_eq!(
                        tool.input_schema["properties"]["path"]["const"],
                        result.output["path"]
                    );
                    json!({"kind":"open_local_item","payload":{
                        "path":result.output["path"],"application":null,
                    },"depends_on":[]})
                }
                _ => panic!("Only one verified download is needed to open its file"),
            };
            return crate::model::parse_turn(
                &json!({"goal":"Open the matching download","answer":"","actions":[action]})
                    .to_string(),
                context.planning.task_id,
            );
        }
        if !context.results.is_empty() {
            assert_eq!(context.results.len(), 2);
            return Ok(ModelTurn::Answer("The downloaded file is open.".into()));
        }
        for name in ["watch_browser_download", "open_local_item"] {
            assert!(
                context
                    .planning
                    .available_tools
                    .iter()
                    .any(|tool| tool.name == name)
            );
        }
        crate::model::parse_turn(
            &json!({"goal":"Watch the download and open the verified file","answer":"","actions":[
                {"kind":"watch_browser_download","payload":{"selector":{"kind":"active"},"wait_seconds":10},"depends_on":[]},
                {"kind":"open_local_item","payload":{"path":{"from_action":0},"application":null},"depends_on":[0]}
            ]}).to_string(),
            context.planning.task_id,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Opened,
    ResumedAfterReviewExpiry,
    ReplacedBeforeOpen,
    WrongByteCount,
    NewerDownloadBeforeApproval,
    WrongFileType,
    ChangedMetadata,
}

enum Fixture {
    Active,
    ActiveSequential,
    Latest,
    Chrome { relay: url::Url, path: PathBuf },
}

#[tokio::test]
async fn a_verified_chrome_download_can_feed_a_separately_approved_open() {
    for outcome in [
        Outcome::Opened,
        Outcome::ResumedAfterReviewExpiry,
        Outcome::ReplacedBeforeOpen,
        Outcome::WrongByteCount,
    ] {
        exercise(outcome, None, Fixture::Active).await;
    }
}

#[tokio::test]
async fn a_sequential_active_download_open_captures_the_verified_path_dependency() {
    exercise(Outcome::Opened, None, Fixture::ActiveSequential).await;
}

#[tokio::test]
async fn recent_document_open_pins_the_latest_matching_transfer_and_rechecks_before_open() {
    for outcome in [
        Outcome::Opened,
        Outcome::ReplacedBeforeOpen,
        Outcome::NewerDownloadBeforeApproval,
        Outcome::WrongFileType,
        Outcome::ChangedMetadata,
    ] {
        exercise(outcome, None, Fixture::Latest).await;
    }
}

#[tokio::test]
#[ignore = "requires the selected local Ollama model; browser and window operations are simulated"]
async fn local_2b_can_wait_for_chrome_then_open_its_verified_file() {
    exercise(Outcome::Opened, Some(local_2b()), Fixture::Active).await;
}

#[tokio::test]
#[ignore = "requires isolated headless Chrome and the local Ollama 2B; native opening is simulated"]
async fn local_2b_opens_the_latest_document_from_real_chrome_history() {
    let relay: url::Url = std::env::var("SAGE_LATEST_DOWNLOAD_RELAY")
        .unwrap()
        .parse()
        .unwrap();
    assert!(crate::network::exact_loopback(&relay) && relay.scheme() == "http");
    let path = PathBuf::from(std::env::var_os("SAGE_LATEST_DOWNLOAD_FILE").unwrap())
        .canonicalize()
        .unwrap();
    exercise(
        Outcome::Opened,
        Some(local_2b()),
        Fixture::Chrome { relay, path },
    )
    .await;
    println!(
        "Genuine Chrome history selected the newest document. The local 2B planned its reviewed opening and Core verified the simulated handler readback."
    );
}

fn local_2b() -> Arc<dyn ModelProvider> {
    let name = std::env::var("SAGE_DOWNLOAD_TEST_MODEL").unwrap();
    assert_eq!(name, "qwen3.5:2b-q4_K_M");
    let provider = crate::openai_provider::OpenAIResponsesProvider::configured(
        crate::secrets::SecretBytes::new(Vec::new()),
        name,
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    Arc::new(provider)
}

async fn relay_request(
    client: &reqwest::Client,
    endpoint: &url::Url,
    request: wire::AdapterRequest,
    mut payload: Value,
) -> wire::AdapterResult {
    if let Some(grant) = &request.grant {
        payload["capability"] = crate::capability::wire_grant_json(grant).unwrap();
    }
    let reply: Value = client
        .post(endpoint.clone())
        .json(&json!({"operation":request.operation, "payload":payload}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    wire::AdapterResult {
        request_id: request.request_id,
        success: reply["success"] == true,
        json: reply["data"].to_string(),
        error: reply["error"].as_str().unwrap_or("").into(),
        effect_state: wire::AdapterEffectState::NotDispatched as i32,
        ..Default::default()
    }
}

async fn exercise(outcome: Outcome, provider: Option<Arc<dyn ModelProvider>>, fixture: Fixture) {
    let data = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let synthetic_path = directory
        .path()
        .canonicalize()
        .unwrap()
        .join("Review Notes.pdf");
    let active_sequential = matches!(fixture, Fixture::ActiveSequential);
    let (request, path, relay) = match fixture {
        Fixture::Active | Fixture::ActiveSequential => (
            "Wait for the active Chrome download to finish, then open that file with its default app.",
            synthetic_path,
            None,
        ),
        Fixture::Latest => {
            std::fs::write(&synthetic_path, b"Paired fixture").unwrap();
            (
                "Open the most recent PDF I downloaded.",
                synthetic_path,
                None,
            )
        }
        Fixture::Chrome { relay, path } => ("Open my last downloaded document.", path, Some(relay)),
    };
    let selector = browser_download::recent_open_selector(request);
    let latest = selector.is_some();
    assert_eq!(path.exists(), latest);
    let expected_selector = selector
        .clone()
        .unwrap_or(browser_download::Selector::Active);
    let real_model = provider.is_some();
    let core = SageCore::new(
        CoreConfig::for_test(data.path()),
        provider.unwrap_or_else(|| {
            Arc::new(DownloadPlan {
                selector: if active_sequential {
                    Some(expected_selector.clone())
                } else {
                    selector
                },
                metadata_update: (outcome == Outcome::ChangedMetadata).then(|| path.clone()),
            })
        }),
    )
    .unwrap();
    let browser_session = Uuid::new_v4().to_string();
    let native_session = Uuid::new_v4().to_string();
    let (browser_tx, mut browser_rx) = mpsc::channel(8);
    let (native_tx, mut native_rx) = mpsc::channel(8);
    let endpoint = |requests| AdapterEndpoint {
        requests,
        cancellations: None,
        terminate: tokio::sync::watch::channel(false).0,
    };
    core.adapters
        .register(
            "browser",
            &browser_session,
            wire::ClientKind::Browser as i32,
            endpoint(browser_tx),
            &[
                browser_download::FEATURE.into(),
                browser_download::FILTER_FEATURE.into(),
            ],
        )
        .await
        .unwrap();
    core.adapters
        .register(
            "native",
            &native_session,
            wire::ClientKind::Macos as i32,
            endpoint(native_tx),
            &[
                local_item_open::FEATURE.into(),
                "native_readiness_v1".into(),
            ],
        )
        .await
        .unwrap();

    let open_calls = Arc::new(AtomicUsize::new(0));
    let samples = Arc::new(AtomicUsize::new(0));
    let browser = {
        let (adapters, path, samples) = (core.adapters.clone(), path.clone(), samples.clone());
        tokio::spawn(async move {
            let started = chrono::Utc::now().timestamp_millis() - 2000;
            let anchor = json!({"id":27,"path":path,"started_at_unix_ms":started});
            let mut lookups = 0;
            let mut lease = None;
            let mut finished = latest.then(|| chrono::Utc::now().timestamp_millis());
            let relay = relay.map(|endpoint| {
                (
                    endpoint,
                    reqwest::Client::builder()
                        .no_proxy()
                        .redirect(reqwest::redirect::Policy::none())
                        .timeout(Duration::from_secs(7))
                        .build()
                        .unwrap(),
                )
            });
            while let Some(request) = browser_rx.recv().await {
                let input: Value = serde_json::from_str(&request.json).unwrap();
                if let Some((endpoint, client)) = &relay {
                    if request.operation == browser_download::OBSERVE {
                        let count = samples.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(input["final_readback"], count == 1);
                    }
                    let reply = relay_request(client, endpoint, request, input).await;
                    adapters.complete(&browser_session, reply).await.unwrap();
                    continue;
                }
                let output = match request.operation.as_str() {
                    browser_download::READINESS => json!({"allowed":true}),
                    browser_download::PREPARE => {
                        assert_eq!(input, json!({"selector":expected_selector}));
                        if let Some(time) = finished {
                            let mut candidate = anchor.clone();
                            if lookups > 0 && outcome == Outcome::NewerDownloadBeforeApproval {
                                candidate["id"] = json!(99);
                                candidate["path"] = json!(path.with_file_name("New Result.pdf"));
                            } else if outcome == Outcome::WrongFileType {
                                candidate["path"] = json!(path.with_extension("zip"));
                            }
                            lookups += 1;
                            json!({"anchor":candidate,"sample":{"state":"complete",
                                "finished_at_unix_ms":time,"bytes":b"Paired fixture".len()}})
                        } else {
                            json!({"anchor":anchor,"sample":{"state":"in_progress"}})
                        }
                    }
                    browser_download::RECHECK => {
                        assert!(!latest);
                        assert_eq!(input, json!({"anchor":anchor}));
                        json!({"current":true})
                    }
                    "execute" => {
                        assert!(lease.is_none() && request.browser_target.is_none());
                        assert_eq!(input["action"], json!({"type":"watch_browser_download"}));
                        let grant = request.grant.unwrap();
                        let text = input["review_json"].as_str().unwrap();
                        let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
                        assert_eq!(grant.operations, ["observe"]);
                        assert_eq!(
                            grant.resource,
                            Some(
                                wire::execution_grant::Resource::BrowserDownloadReviewDigest(
                                    digest.clone()
                                )
                            )
                        );
                        let review: Value = serde_json::from_str(text).unwrap();
                        assert_eq!(review["anchor"], anchor);
                        let seconds = review["wait_seconds"].as_i64().unwrap();
                        let expiry = chrono::Utc::now().timestamp_millis() + (seconds + 8) * 1000;
                        lease = Some((grant.grant_id.clone(), digest));
                        json!({"lease_id":grant.grant_id,"expires_at_unix_ms":expiry})
                    }
                    browser_download::OBSERVE => {
                        let (lease_id, digest) = lease.as_ref().unwrap();
                        assert_eq!(input["lease_id"], *lease_id);
                        assert_eq!(input["review_digest"], *digest);
                        let count = samples.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(input["final_readback"], count == if latest { 1 } else { 2 });
                        if !latest && count == 0 {
                            json!({"state":"in_progress"})
                        } else {
                            let contents = b"Paired fixture";
                            let time = *finished.get_or_insert_with(|| {
                                std::fs::write(&path, contents).unwrap();
                                chrono::Utc::now().timestamp_millis()
                            });
                            json!({"state":"complete","finished_at_unix_ms":time,
                                "bytes":contents.len()+usize::from(outcome == Outcome::WrongByteCount)})
                        }
                    }
                    other => panic!("Unexpected browser request {other}"),
                };
                let reply = wire::AdapterResult {
                    request_id: request.request_id,
                    success: true,
                    json: output.to_string(),
                    effect_state: wire::AdapterEffectState::NotDispatched as i32,
                    ..Default::default()
                };
                adapters.complete(&browser_session, reply).await.unwrap();
            }
        })
    };
    let native = {
        let (adapters, path, open_calls) =
            (core.adapters.clone(), path.clone(), open_calls.clone());
        tokio::spawn(async move {
            let code_digests = vec!["ab".repeat(20)];
            let target = ApplicationTarget {
                platform: "macos".into(),
                bundle_path: "/Applications/Fixture Reader.app".into(),
                identifier: "com.example.reader".into(),
                signer: "FIXTURE".into(),
                code_digest: ApplicationTarget::code_set_digest(&code_digests),
                code_digests,
            };
            while let Some(request) = native_rx.recv().await {
                let input: Value = serde_json::from_str(&request.json).unwrap();
                let mut reply = wire::AdapterResult {
                    request_id: request.request_id,
                    success: true,
                    ..Default::default()
                };
                let output = match request.operation.as_str() {
                    "readiness" => json!({"accessibility_allowed":true}),
                    "reference" => json!({"available":false}),
                    local_item_open::PREPARE => {
                        assert_eq!(input, json!({"path":path,"application":null}));
                        let stamp =
                            ItemStamp::read_pinned(&PinnedPath::open(&path).unwrap()).unwrap();
                        reply.application_target = Some(target.to_wire());
                        json!({"stamp":stamp,"content_type":"com.adobe.pdf"})
                    }
                    "execute" => {
                        assert_eq!(open_calls.fetch_add(1, Ordering::SeqCst), 0);
                        reply.application_target = Some(target.to_wire());
                        reply.observed_process_id = 840;
                        reply.effect_state = wire::AdapterEffectState::Dispatched as i32;
                        let digest =
                            Sha256::digest(input["review_json"].as_str().unwrap().as_bytes());
                        json!({"review_digest":format!("{digest:x}")})
                    }
                    local_item_open::OBSERVE => {
                        assert_eq!(input["process_id"], 840);
                        reply.application_target = Some(target.to_wire());
                        reply.observed_process_id = 840;
                        let digest =
                            Sha256::digest(input["review_json"].as_str().unwrap().as_bytes());
                        let path_digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
                        json!({"review_digest":format!("{digest:x}"),"path_sha256":format!("{path_digest:x}")})
                    }
                    other => panic!("Unexpected native request {other}"),
                };
                reply.json = output.to_string();
                adapters.complete(&native_session, reply).await.unwrap();
            }
        })
    };
    let mut events = core.events().subscribe();
    let id = core
        .submit_scoped(request.into(), None, false, None, vec![])
        .await
        .unwrap();
    let mut reviews = Vec::new();
    let mut resumed = false;
    let task = loop {
        let event = tokio::time::timeout(
            Duration::from_secs(if real_model { 100 } else { 12 }),
            events.recv(),
        )
        .await
        .unwrap()
        .unwrap();
        let task = core.get_task(id).await.unwrap();
        if let CoreEventKind::ApprovalRequested {
            approval_id,
            action_id,
            digest,
            explanation,
            ..
        } = event.kind
        {
            let state = &task.actions[&action_id];
            assert!(explanation.contains(path.to_str().unwrap()));
            assert_eq!(open_calls.load(Ordering::SeqCst), 0);
            if reviews.is_empty() {
                assert!(matches!(
                    state.proposal.action,
                    Action::WatchBrowserDownload { .. }
                ));
                assert_eq!(samples.load(Ordering::SeqCst), 0);
                if outcome == Outcome::ChangedMetadata {
                    update_file_metadata(&path);
                }
            } else {
                assert_eq!(reviews, ["watch_browser_download"]);
                assert!(
                    matches!(&state.proposal.action, Action::OpenLocalItem {path: item,..} if item == &path)
                );
                assert!(
                    state
                        .proposal
                        .metadata
                        .contains_key(crate::plan_bindings::PATH_RECIPE_KEY),
                    "The opening must use the verified download as a typed dependency"
                );
                println!("Opening uses a typed download dependency: true");
                assert_eq!(samples.load(Ordering::SeqCst), if latest { 2 } else { 3 });
                assert!(
                    task.tool_results
                        .iter()
                        .any(|r| r.tool == "watch_browser_download"
                            && r.verdict == Verdict::Confirmed)
                );
                if outcome == Outcome::ResumedAfterReviewExpiry && !resumed {
                    tokio::task::yield_now().await;
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(301)).await;
                    tokio::time::resume();
                    tokio::time::timeout(Duration::from_secs(5), async {
                        loop {
                            let state = core.get_task(id).await.unwrap();
                            if state.status == TaskStatus::Interrupted {
                                assert!(
                                    state
                                        .final_outcome
                                        .as_deref()
                                        .unwrap()
                                        .contains("Approval expired")
                                );
                                match core.control_task(id, TaskStatus::Running).await {
                                    Ok(()) => break,
                                    Err(crate::CoreError::Busy(_)) => {}
                                    Err(error) => {
                                        panic!("Could not resume the verified download: {error}")
                                    }
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .unwrap();
                    resumed = true;
                    continue;
                }
                if outcome == Outcome::ReplacedBeforeOpen {
                    std::fs::write(&path, b"Changed bytes!").unwrap();
                }
            }
            reviews.push(state.proposal.action.kind());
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
        assert_ne!(
            task.status,
            TaskStatus::WaitingForUser,
            "Unexpected clarification"
        );
        if !task.status.is_active() {
            break task;
        }
    };
    let should_open = matches!(
        outcome,
        Outcome::Opened | Outcome::ResumedAfterReviewExpiry | Outcome::ChangedMetadata
    );
    if should_open {
        assert_eq!(
            task.status,
            TaskStatus::Succeeded,
            "Outcome {:?}. Reviews {:?}. Actions {:?}. Results {:?}.",
            task.final_outcome,
            reviews,
            task.actions
                .values()
                .map(|state| (&state.proposal.action, state.status, &state.error))
                .collect::<Vec<_>>(),
            task.tool_results,
        );
        assert_eq!(reviews, ["watch_browser_download", "open_local_item"]);
        assert_eq!(task.completed_count(), 2);
        if latest || active_sequential || real_model {
            let draft =
                crate::storage::LocalStore::skill_draft(&task, "Open the download").unwrap();
            draft.graph.validate(task.id).unwrap();
            let open = draft
                .graph
                .nodes
                .iter()
                .find(|node| matches!(node.proposal.action, Action::OpenLocalItem { .. }))
                .unwrap();
            assert!(
                open.proposal
                    .metadata
                    .contains_key(crate::plan_bindings::PATH_RECIPE_KEY)
            );
            assert_eq!(open.depends_on.len(), 1);
            assert!(
                !serde_json::to_string(&draft.graph)
                    .unwrap()
                    .contains(path.to_str().unwrap())
            );
        }
    } else {
        assert_eq!(
            task.completed_count(),
            usize::from(outcome == Outcome::ReplacedBeforeOpen),
            "{:?}",
            task.final_outcome
        );
        assert!(
            !task
                .tool_results
                .iter()
                .any(|result| result.tool == "open_local_item"
                    && result.verdict == Verdict::Confirmed)
        );
    }
    assert_eq!(open_calls.load(Ordering::SeqCst), usize::from(should_open));
    if matches!(
        outcome,
        Outcome::NewerDownloadBeforeApproval | Outcome::WrongFileType
    ) {
        assert_eq!(samples.load(Ordering::SeqCst), 0);
        assert_eq!(
            reviews.len(),
            usize::from(outcome == Outcome::NewerDownloadBeforeApproval)
        );
    }
    browser.abort();
    native.abort();
}
