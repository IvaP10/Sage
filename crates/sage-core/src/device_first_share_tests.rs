use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::{
    airdrop, companion_devices::CompanionRecipient, execution::bridge::AdapterEndpoint,
    share_reference,
};
use chrono::Utc;
use sage_protocol::sage::ipc::v2 as wire;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

const LINK: &str = "https://example.com/shoreline-map";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Choice {
    New,
    Remembered,
    SavedOnce,
    Picker,
    Decline,
    Changed,
}

async fn first_transfer(core: &Arc<SageCore>, profile: &tempfile::TempDir, choice: Choice) -> Task {
    let db = store(profile);
    if matches!(choice, Choice::SavedOnce | Choice::Changed) {
        db.save_device_profile(
            0,
            DeviceProfileInput {
                id: None,
                device_kind: DeviceKind::Iphone,
                name: "Harbor phone".into(),
                route: ShareRoute::Airdrop {
                    recipient_hint: "Dockside".into(),
                },
                default_for_sharing: false,
            },
        )
        .unwrap();
    }
    let before = db.device_directory().unwrap();
    let session = Uuid::new_v4().to_string();
    let (requests, mut receiver) = mpsc::channel(8);
    let bridge = core.adapters.clone();
    bridge
        .register(
            "native",
            &session,
            wire::ClientKind::Macos as i32,
            AdapterEndpoint {
                requests,
                terminate: watch::channel(false).0,
                cancellations: None,
            },
            &[airdrop::FEATURE.into(), share_reference::FEATURE.into()],
        )
        .await
        .unwrap();
    let effects = Arc::new(AtomicUsize::new(0));
    let observed = Arc::new(AtomicUsize::new(0));
    let approved = Arc::new(AtomicUsize::new(0));
    let native = {
        let (effects, observed, approved) = (effects.clone(), observed.clone(), approved.clone());
        tokio::spawn(async move {
            let mut report = None;
            while let Some(request) = receiver.recv().await {
                let input: serde_json::Value = serde_json::from_str(&request.json).unwrap();
                let mut response = wire::AdapterResult {
                    request_id: request.request_id,
                    success: true,
                    ..Default::default()
                };
                let value = match request.operation.as_str() {
                    share_reference::OPERATION => {
                        assert!(request.grant.is_none());
                        json!({"application_id":"com.example.harbor","process_id":444,"content":{"kind":"https_link","url":LINK}})
                    }
                    "execute" => {
                        assert_eq!(approved.load(Ordering::SeqCst), 1);
                        assert_eq!(effects.fetch_add(1, Ordering::SeqCst), 0);
                        let grant = request.grant.unwrap();
                        let raw = input["review_json"].as_str().unwrap();
                        let review: serde_json::Value = serde_json::from_str(raw).unwrap();
                        let digest = format!("{:x}", Sha256::digest(raw));
                        assert_eq!(
                            grant.resource,
                            Some(wire::execution_grant::Resource::AirDropReviewDigest(
                                digest.clone()
                            ))
                        );
                        assert_eq!(grant.operations, ["read", "network"]);
                        let expected_hint = match choice {
                            Choice::New | Choice::Remembered => Some("Gull handset"),
                            Choice::SavedOnce => Some("Dockside"),
                            Choice::Picker => None,
                            _ => panic!("Unexpected transfer"),
                        };
                        assert_eq!(review["recipient"]["saved"]["hint"].as_str(), expected_hint);
                        assert_eq!(input["source"]["url"], LINK);
                        assert_eq!(review["sha256"], format!("{:x}", Sha256::digest(LINK)));
                        response.effect_state = wire::AdapterEffectState::Dispatched as i32;
                        let receipt = json!({"action_id":grant.action_id,"review_digest":digest,"bytes":LINK.len(),
                            "sha256":review["sha256"],"reported_at_unix_ms":Utc::now().timestamp_millis()});
                        report = Some(receipt.clone());
                        receipt
                    }
                    airdrop::OBSERVE => {
                        assert!(request.grant.is_none());
                        assert_eq!(observed.fetch_add(1, Ordering::SeqCst), 0);
                        report.clone().unwrap()
                    }
                    op => panic!("Unexpected fixture operation {op}"),
                };
                response.json = value.to_string();
                bridge.complete(&session, response).await.unwrap();
            }
        })
    };
    let mut events = core.events().subscribe();
    let request = if matches!(choice, Choice::New | Choice::Remembered) {
        "Share this to my iPhone.".into()
    } else {
        format!("Share {LINK} to my iPhone.")
    };
    let id = core.submit_task(request).await.unwrap();
    let (mut questions, mut saves, mut shares) = (0, 0, 0);
    let task = timeout(Duration::from_secs(180), async {
        loop {
            let task = core.get_task(id).await.unwrap();
            if !task.status.is_active() {
                return task;
            }
            let Ok(Ok(event)) = timeout(Duration::from_millis(100), events.recv()).await else {
                continue;
            };
            if event.task_id != Some(id) {
                continue;
            }
            match event.kind {
                CoreEventKind::QuestionRequested {
                    question_id,
                    action_id,
                    question,
                    ..
                } => {
                    questions += 1;
                    assert_eq!(questions, 1);
                    assert!(question.contains("iPhone") && question.contains("once"));
                    let answer = match choice {
                        Choice::New => "Gull handset",
                        Choice::SavedOnce | Choice::Changed => "Harbor phone",
                        Choice::Picker => "AirDrop once",
                        Choice::Decline => "Never mind",
                        Choice::Remembered => panic!("An opted-in default was already saved"),
                    };
                    core.answer_question(question_id, id, action_id, answer.into())
                        .await
                        .unwrap();
                }
                CoreEventKind::ApprovalRequested {
                    approval_id,
                    action_id,
                    digest,
                    explanation,
                    ..
                } => {
                    assert_eq!(effects.load(Ordering::SeqCst), 0);
                    match &core.get_task(id).await.unwrap().actions[&action_id]
                        .proposal
                        .action
                    {
                        Action::SaveDevicePreference { device, .. } => {
                            saves += 1;
                            assert_eq!(choice, Choice::New);
                            assert!(
                                device.default_for_sharing && explanation.contains("Gull handset")
                            );
                        }
                        Action::ShareWithDevice { recipient, .. } => {
                            shares += 1;
                            assert!(
                                explanation.contains(LINK) && explanation.contains("system picker"),
                                "{explanation}"
                            );
                            if choice == Choice::Picker {
                                assert!(recipient.is_none());
                            } else if choice == Choice::Remembered {
                                assert!(matches!(
                                    recipient,
                                    Some(CompanionRecipient::Default {
                                        device_kind: DeviceKind::Iphone
                                    })
                                ));
                            } else {
                                assert!(matches!(
                                    recipient,
                                    Some(CompanionRecipient::Saved { .. })
                                ));
                            }
                            if choice == Choice::Changed {
                                let mut edit = saved_input(&before.devices[0]);
                                edit.route = ShareRoute::Airdrop {
                                    recipient_hint: "New destination".into(),
                                };
                                db.save_device_profile(before.revision, edit).unwrap();
                            }
                            approved.fetch_add(1, Ordering::SeqCst);
                        }
                        other => panic!("Unexpected approval for {other:?}"),
                    }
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
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    native.abort();
    if let Err(e) = native.await {
        assert!(e.is_cancelled(), "{e}");
    }
    let expected_dispatch = usize::from(matches!(
        choice,
        Choice::New | Choice::Remembered | Choice::SavedOnce | Choice::Picker
    ));
    assert_eq!(
        questions,
        usize::from(choice != Choice::Remembered),
        "{choice:?}: {:?}",
        task.final_outcome
    );
    assert_eq!(
        saves,
        usize::from(choice == Choice::New),
        "{choice:?}: {:?}",
        task.final_outcome
    );
    assert_eq!(
        shares,
        usize::from(choice != Choice::Decline),
        "{choice:?}: {:?}",
        task.final_outcome
    );
    assert_eq!(
        effects.load(Ordering::SeqCst),
        expected_dispatch,
        "{choice:?}: {:?}",
        task.final_outcome
    );
    assert_eq!(observed.load(Ordering::SeqCst), expected_dispatch);
    if expected_dispatch == 1 {
        assert_eq!(task.status, TaskStatus::Partial);
        assert_eq!(task.final_outcome.as_deref(), Some(airdrop::OS_REPORTED));
        let effect = task
            .tool_results
            .iter()
            .find(|r| r.tool == "share_with_device")
            .unwrap();
        assert_eq!(effect.output["recipient_verified"], false);
    }
    let after = store(profile).device_directory().unwrap();
    if matches!(choice, Choice::New | Choice::Remembered) {
        let selected = after.default_for(DeviceKind::Iphone).unwrap();
        assert_eq!(selected.name, "Gull handset");
        let lookup = crate::companion_share::RequestedRecipient::from_request(
            "Share this to my iPhone.",
            &after,
        )
        .unwrap();
        assert_eq!(after.resolve(&lookup.selector()).unwrap().id, selected.id);
    } else {
        assert!(after.default_for(DeviceKind::Iphone).is_none());
    }
    task
}

#[tokio::test]
async fn first_share_resolves_once_and_keeps_onetime_devices_out_of_defaults() {
    for choice in [
        Choice::New,
        Choice::SavedOnce,
        Choice::Picker,
        Choice::Decline,
        Choice::Changed,
    ] {
        let profile = tempfile::tempdir().unwrap();
        let core =
            SageCore::new(CoreConfig::for_test(profile.path()), Arc::new(BoundPlanner)).unwrap();
        first_transfer(&core, &profile, choice).await;
    }
}

#[cfg(feature = "qwen35-worker-generate")]
#[tokio::test]
#[ignore = "requires the signed local 2B package; native AirDrop callbacks use a fixture"]
async fn signed_local_2b_sets_up_a_new_recipient_during_the_first_share() {
    let profile = tempfile::tempdir().unwrap();
    let core = SageCore::new(
        CoreConfig::for_test(profile.path()),
        Arc::new(UnconfiguredModelProvider),
    )
    .unwrap();
    core.unlock_storage().await.unwrap();
    let model = std::env::var_os("SAGE_QWEN35_SIGNED_PACKAGE_DIR").unwrap();
    core.model_configuration()
        .import_native_package(model.into(), 0)
        .await
        .unwrap();
    let task = first_transfer(&core, &profile, Choice::New).await;
    let second = first_transfer(&core, &profile, Choice::Remembered).await;
    if let Some(path) = std::env::var_os("SAGE_FIRST_SHARE_TEST_RESULT") {
        std::fs::write(
            path,
            serde_json::to_vec_pretty(
                &json!({"task":task,"repeat":second,"directory":store(&profile).device_directory().unwrap()}),
            )
            .unwrap(),
        )
        .unwrap();
    }
}
