use std::{
    fs,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use sage_protocol::sage::ipc::v2 as wire;
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::timeout,
};

use super::*;
use crate::{
    SageCore, config::CoreConfig, contracts::Verdict, domain::TaskStatus,
    execution::bridge::AdapterEndpoint, model::UnconfiguredModelProvider,
    openai_provider::OpenAIResponsesProvider, secrets::SecretBytes,
};

const REQUEST: &str = "Hey Sage, disable cloud models and turn off wake-word listening.";

#[test]
fn privacy_intent_compiles_bounded_settings_as_separate_actions() {
    let plan = crate::intent::compile(REQUEST, &[]).unwrap();
    let settings: Vec<_> = plan.steps.into_iter().map(|step| step.action).collect();
    assert_eq!(
        settings,
        [
            Action::DisableSageFeature {
                feature: Feature::CloudModels
            },
            Action::DisableSageFeature {
                feature: Feature::WakeWordListening
            },
        ]
    );
    for (phrase, expected) in [
        ("Switch hosted inference off", Feature::CloudModels),
        (
            "Please stop listening for the wake word",
            Feature::WakeWordListening,
        ),
        (
            "Turn off Sage's wake phrase detection",
            Feature::WakeWordListening,
        ),
    ] {
        let plan = crate::intent::compile(phrase, &[]).unwrap();
        assert_eq!(
            plan.steps[0].action,
            Action::DisableSageFeature { feature: expected }
        );
    }
    for phrase in [
        "Don't disable cloud models",
        "Disable all models",
        "Turn off cloud models tomorrow",
        "Disable cloud models in another app",
        "Write ‘disable cloud models’ in the draft",
    ] {
        assert!(
            crate::intent::compile(phrase, &[]).is_none_or(|plan| plan
                .steps
                .iter()
                .all(|step| !matches!(step.action, Action::DisableSageFeature { .. }))),
            "{phrase}"
        );
    }
}

#[test]
fn literal_chat_reply_scope_excludes_executable_clauses() {
    for input in [
        "Reply with just the word ready.",
        "Respond with “green light”.",
        "Sage, say 75.",
    ] {
        assert!(crate::intent::literal_chat_reply(input), "{input}");
    }
    for input in [
        "Reply with my newest file",
        "Reply with `ready` and open Calendar",
        "Respond with \"green light\" after searching the web",
    ] {
        assert!(!crate::intent::literal_chat_reply(input), "{input}");
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Normal,
    ChangedBeforeDispatch,
    Unverified,
}

async fn wake_adapter(
    core: &Arc<SageCore>,
    mode: Mode,
) -> (String, Arc<AtomicUsize>, JoinHandle<WakeState>) {
    let session = Uuid::new_v4().to_string();
    let (requests, mut incoming) = mpsc::channel(8);
    let (terminate, _) = watch::channel(false);
    core.adapters
        .register(
            "native",
            &session,
            wire::ClientKind::Macos as i32,
            AdapterEndpoint {
                requests,
                cancellations: None,
                terminate,
            },
            &[NATIVE_FEATURE.into()],
        )
        .await
        .unwrap();
    let execution_count = Arc::new(AtomicUsize::new(0));
    let count = execution_count.clone();
    let bridge = core.adapters.clone();
    let adapter_session = session.clone();
    let worker = tokio::spawn(async move {
        let mut reads = 0;
        let mut state = WakeState {
            revision: Uuid::new_v4(),
            configured: true,
            listening_enabled: true,
            wake_capture_active: true,
        };
        while let Some(request) = incoming.recv().await {
            let mut effect = wire::AdapterEffectState::NotDispatched;
            let response = if request.operation == READ_WAKE_WORD {
                reads += 1;
                assert!(request.grant.is_none() && request.json == "{}");
                if matches!(mode, Mode::ChangedBeforeDispatch) && reads == 2 {
                    state.revision = Uuid::new_v4();
                }
                serde_json::to_string(&state).unwrap()
            } else {
                assert_eq!(request.operation, "execute");
                assert!(request.application_target.is_none() && request.browser_target.is_none());
                let grant = request.grant.unwrap();
                assert_eq!(grant.worker_session, adapter_session);
                assert_eq!(
                    grant.resource,
                    Some(wire::execution_grant::Resource::SageWakeWordRevision(
                        state.revision.to_string()
                    ))
                );
                let payload: serde_json::Value = serde_json::from_str(&request.json).unwrap();
                assert_eq!(
                    payload,
                    json!({"action":{"type":TOOL,"feature":"wake_word_listening"},"before_revision":state.revision})
                );
                assert_eq!(count.fetch_add(1, Ordering::AcqRel), 0);
                effect = wire::AdapterEffectState::Dispatched;
                let revision = Uuid::new_v4();
                let report = WakeState {
                    revision,
                    configured: false,
                    listening_enabled: false,
                    wake_capture_active: false,
                };
                let response = serde_json::to_string(&report).unwrap();
                if !matches!(mode, Mode::Unverified) {
                    state = report;
                }
                response
            };
            bridge
                .complete(
                    &adapter_session,
                    wire::AdapterResult {
                        request_id: request.request_id,
                        success: true,
                        json: response,
                        effect_state: effect as i32,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        state
    });
    (session, execution_count, worker)
}

async fn settle(core: &Arc<SageCore>, request: &str) -> Task {
    let id = core.submit_task(request).await.unwrap();
    timeout(Duration::from_secs(45), async {
        loop {
            let task = core.get_task(id).await.unwrap();
            if !task.status.is_active() {
                return task;
            }
            assert!(!matches!(
                task.status,
                TaskStatus::WaitingForApproval | TaskStatus::WaitingForUser
            ));
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap()
}

fn hosted() -> Arc<OpenAIResponsesProvider> {
    Arc::new(
        OpenAIResponsesProvider::configured(
            SecretBytes::new(b"synthetic-fixture-key".to_vec()),
            "fixture-hosted".into(),
            "https://models.example.invalid/v1",
        )
        .unwrap(),
    )
}

#[tokio::test]
async fn exact_request_turns_both_settings_off_and_revokes_cloud_leases() {
    let data = tempfile::tempdir().unwrap();
    let config = CoreConfig::for_test(data.path());
    let core = SageCore::new(config.clone(), hosted()).unwrap();
    let (session, count, wake) = wake_adapter(&core, Mode::Normal).await;
    let old_lease = core.model_configuration().pin().await.unwrap();
    let task = settle(&core, REQUEST).await;
    assert_eq!(
        task.status,
        TaskStatus::Succeeded,
        "{:?}",
        task.final_outcome
    );
    assert_eq!(task.completed_count(), 2);
    assert!(
        task.tool_results
            .iter()
            .all(|result| result.verdict == Verdict::Confirmed)
    );
    let summary = task.final_outcome.as_deref().unwrap();
    assert!(summary.contains("cloud inference") && summary.contains("wake-word listening"));
    assert!(old_lease.ensure_current().is_err());
    assert!(
        core.model_configuration()
            .view()
            .unwrap()
            .cloud_models_disabled
    );
    assert!(
        matches!(core.model_configuration().pin().await, Err(CoreError::Model(message)) if message.contains("Cloud inference is off"))
    );
    core.adapters.disconnect(&session).await;
    assert!(
        timeout(Duration::from_secs(2), wake)
            .await
            .unwrap()
            .unwrap()
            .disabled()
    );
    assert_eq!(count.load(Ordering::Acquire), 1);

    let cold = SageCore::new(config.clone(), hosted()).unwrap();
    let settings = cold.model_configuration().view().unwrap();
    assert!(settings.cloud_models_disabled);
    assert!(cold.model_configuration().pin().await.is_err());
    assert!(
        cold.model_configuration()
            .set_cloud_models_disabled(false, settings.revision - 1)
            .is_err()
    );

    let loopback_cloud = OpenAIResponsesProvider::configured(
        SecretBytes::new(Vec::new()),
        "fixture:cloud".into(),
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    let relay = SageCore::new(config.clone(), Arc::new(loopback_cloud)).unwrap();
    assert!(
        matches!(relay.model_configuration().pin().await, Err(CoreError::Model(message)) if message.contains("Cloud inference is off"))
    );

    let local_model = OpenAIResponsesProvider::configured(
        SecretBytes::new(Vec::new()),
        "qwen3.5:2b-q4_K_M".into(),
        "http://127.0.0.1:11434/api/chat",
    )
    .unwrap();
    let cold_local = SageCore::new(config, Arc::new(local_model)).unwrap();
    assert!(
        cold_local
            .model_configuration()
            .view()
            .unwrap()
            .cloud_models_disabled
    );
    assert!(
        cold_local
            .model_configuration()
            .pin()
            .await
            .unwrap()
            .provider
            .data_destination()
            .unwrap()
            .is_none()
    );
    let local_answer = if std::env::var_os("SAGE_PREFERENCES_TEST_USE_LOCAL_MODEL").is_some() {
        let answer = settle(&cold_local, "Reply with just the word ready.").await;
        assert_eq!(
            answer.status,
            TaskStatus::Answered,
            "{:?}",
            answer.final_outcome
        );
        let reply = answer.final_outcome.unwrap();
        assert!(reply.trim().eq_ignore_ascii_case("ready"), "{reply}");
        Some(reply)
    } else {
        None
    };
    if let Some(path) = std::env::var_os("SAGE_PREFERENCES_TEST_RESULT") {
        fs::write(
            path,
            serde_json::to_vec_pretty(
                &json!({"task":task,"cold_policy_revision":settings.revision,"local_answer_after_disable":local_answer}),
            )
            .unwrap(),
        )
        .unwrap();
    }
}

#[tokio::test]
async fn wake_change_requires_the_same_configuration_and_independent_readback() {
    for (mode, dispatched) in [(Mode::ChangedBeforeDispatch, 0), (Mode::Unverified, 1)] {
        let data = tempfile::tempdir().unwrap();
        let core = SageCore::new(
            CoreConfig::for_test(data.path()),
            Arc::new(UnconfiguredModelProvider),
        )
        .unwrap();
        let (session, count, worker) = wake_adapter(&core, mode).await;
        let task = settle(&core, "Turn off wake-word listening").await;
        assert_ne!(
            task.status,
            TaskStatus::Succeeded,
            "{:?}",
            task.final_outcome
        );
        assert_eq!(task.completed_count(), 0);
        assert_eq!(count.load(Ordering::Acquire), dispatched);
        core.adapters.disconnect(&session).await;
        assert!(
            !timeout(Duration::from_secs(2), worker)
                .await
                .unwrap()
                .unwrap()
                .disabled()
        );
    }
}
