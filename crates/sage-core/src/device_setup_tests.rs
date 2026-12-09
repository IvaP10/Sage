use async_trait::async_trait;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::time::timeout;

use super::*;

#[cfg(target_os = "macos")]
#[path = "device_first_share_tests.rs"]
mod first_share;
use crate::{
    SageCore,
    config::CoreConfig,
    domain::{ActionGraph, TaskStatus},
    engine::ApprovalResolution,
    events::CoreEventKind,
    model::{
        ModelProvider, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext,
        UnconfiguredModelProvider,
    },
    secrets::SecretBytes,
};

struct BoundPlanner;

#[async_trait]
impl ModelProvider for BoundPlanner {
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
        let [tool] = context.planning.available_tools.as_slice() else {
            panic!("Expected one bound device operation")
        };
        let fields = tool.input_schema["properties"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, field)| {
                (
                    key.clone(),
                    field
                        .get("const")
                        .expect("all operands are bound by the request and inspection")
                        .clone(),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        crate::model::parse_turn(
            &json!({"goal":"Update the requested device preference","answer":"","actions":[{
                "kind":tool.name,"payload":fields,"depends_on":[]
            }]})
            .to_string(),
            context.planning.task_id,
        )
    }
}

#[test]
fn settings_requests_keep_device_names_and_default_direction_separate() {
    assert_eq!(
        Request::parse("Please remember my iPad called “Sand & Sky”."),
        Some(Request::Remember {
            kind: DeviceKind::Ipad,
            name: Some("Sand & Sky".into()),
            default: false,
            airdrop: false
        })
    );
    assert_eq!(
        Request::parse("Clear the Mac sharing default."),
        Some(Request::Clear {
            kind: DeviceKind::Mac,
            name: None
        })
    );
    assert_eq!(
        Request::parse("Don’t set Garden iPhone as my default."),
        Some(Request::Clear {
            kind: DeviceKind::Iphone,
            name: Some("Garden iPhone".into())
        })
    );
    assert_eq!(
        Request::parse("Rename my saved Mac from “Studio” to “Library”."),
        Some(Request::Rename {
            kind: DeviceKind::Mac,
            current_name: Some("Studio".into()),
            default_only: false,
            new_name: "Library".into()
        })
    );
    for request in [
        "Don't set Calendar as default",
        "Rename my iPad to Garden then share my files",
        "Remember my MacBook language lessons",
        "Share this link to my iPhone",
        "Please explain how to remove my iPhone default",
    ] {
        assert!(Request::parse(request).is_none(), "{request}");
    }
}

struct Run {
    task: Task,
    questions: usize,
    approvals: usize,
}

async fn request(core: &Arc<SageCore>, text: &str, reply: Option<&str>) -> Run {
    let mut events = core.events().subscribe();
    let id = core.submit_task(text.to_owned()).await.unwrap();
    timeout(Duration::from_secs(180), async {
        let (mut questions, mut approvals) = (0, 0);
        loop {
            let task = core.get_task(id).await.unwrap();
            if !task.status.is_active() {
                return Run {
                    task,
                    questions,
                    approvals,
                };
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
                    ..
                } => {
                    questions += 1;
                    assert_eq!(questions, 1, "The setup asked again");
                    core.answer_question(
                        question_id,
                        id,
                        action_id,
                        reply.expect("unexpected device question").into(),
                    )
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
                    approvals += 1;
                    assert_eq!(approvals, 1, "More than one preference edit was requested");
                    let action = core.get_task(id).await.unwrap().actions[&action_id]
                        .proposal
                        .action
                        .clone();
                    let Action::SaveDevicePreference { device, .. } = action else {
                        panic!("Unexpected approval: {explanation}")
                    };
                    assert!(explanation.contains(&device.name));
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
    .unwrap()
}

fn store(profile: &tempfile::TempDir) -> LocalStore {
    LocalStore::open_encrypted(
        &CoreConfig::for_test(profile.path()).database_path,
        &SecretBytes::new(vec![17; 32]),
    )
    .unwrap()
}

#[tokio::test]
async fn users_can_save_and_rename_devices_without_granting_a_sharing_default() {
    let profile = tempfile::tempdir().unwrap();
    let core = SageCore::new(CoreConfig::for_test(profile.path()), Arc::new(BoundPlanner)).unwrap();
    let result = request(&core, "Remember my iPad named “Copper Tablet”.", None).await;
    assert_eq!(
        (result.task.status, result.questions, result.approvals),
        (TaskStatus::Succeeded, 0, 1),
        "{:?}",
        result.task.final_outcome
    );
    let db = store(&profile);
    let first = db.device_directory().unwrap();
    let tablet = &first.devices[0];
    assert_eq!(tablet.name, "Copper Tablet");
    assert!(first.default_for(DeviceKind::Ipad).is_none());
    let same = request(&core, "Remember my iPad named “Copper Tablet”.", None).await;
    assert_eq!(
        (same.task.status, same.approvals),
        (TaskStatus::Succeeded, 0)
    );
    let other = request(&core, "Remember my iPad called “Basalt Slate”.", None).await;
    assert_eq!(other.task.status, TaskStatus::Succeeded);
    let rename = request(
        &core,
        "Rename my saved iPad to “Tide Tablet”.",
        Some("Copper Tablet"),
    )
    .await;
    assert_eq!(
        (rename.task.status, rename.questions, rename.approvals),
        (TaskStatus::Succeeded, 1, 1),
        "{:?}",
        rename.task.final_outcome
    );
    let after = db.device_directory().unwrap();
    let renamed = after.devices.iter().find(|d| d.id == tablet.id).unwrap();
    assert_eq!(renamed.name, "Tide Tablet");
    assert_eq!(renamed.route, tablet.route);
    assert!(after.default_for(DeviceKind::Ipad).is_none());
    assert_eq!(after.devices.len(), 2);
}

async fn remembered_phone(core: &Arc<SageCore>, profile: &tempfile::TempDir) -> Vec<Task> {
    let configured = request(
        core,
        "Remember my iPhone as my default for sharing.",
        Some("Sandbar handset"),
    )
    .await;
    assert_eq!(
        (
            configured.task.status,
            configured.questions,
            configured.approvals
        ),
        (TaskStatus::Succeeded, 1, 1),
        "{:?}",
        configured.task.final_outcome
    );
    let first = store(profile).device_directory().unwrap();
    let phone = first.default_for(DeviceKind::Iphone).unwrap();
    assert_eq!(phone.name, "Sandbar handset");
    assert_eq!(
        phone.route,
        ShareRoute::Airdrop {
            recipient_hint: "Sandbar handset".into()
        }
    );
    let rename = request(
        core,
        "Rename my saved iPhone from “Sandbar handset” to “Dune iPhone”.",
        None,
    )
    .await;
    assert_eq!(
        (rename.task.status, rename.questions, rename.approvals),
        (TaskStatus::Succeeded, 0, 1),
        "{:?}",
        rename.task.final_outcome
    );
    let renamed = store(profile).device_directory().unwrap();
    assert_eq!(renamed.devices.len(), 1);
    let device = renamed.default_for(DeviceKind::Iphone).unwrap();
    assert_eq!(device.id, phone.id);
    assert_eq!(device.name, "Dune iPhone");
    assert_eq!(device.route, phone.route);
    let other = request(core, "Don’t set Lagoon iPhone as default.", None).await;
    assert_eq!(
        (other.task.status, other.questions, other.approvals),
        (TaskStatus::Succeeded, 0, 0)
    );
    assert_eq!(store(profile).device_directory().unwrap(), renamed);
    let cleared = request(core, "Don’t set Dune iPhone as default.", None).await;
    assert_eq!(
        (cleared.task.status, cleared.questions, cleared.approvals),
        (TaskStatus::Succeeded, 0, 1),
        "{:?}",
        cleared.task.final_outcome
    );
    let last = store(profile).device_directory().unwrap();
    assert!(last.default_for(DeviceKind::Iphone).is_none());
    assert_eq!(last.revision, 3);
    assert_eq!(
        last.devices,
        [DeviceProfile {
            default_for_sharing: false,
            ..device.clone()
        }]
    );
    vec![configured.task, rename.task, other.task, cleared.task]
}

#[tokio::test]
async fn a_default_uses_only_the_answered_name_and_clearing_it_preserves_the_route() {
    let profile = tempfile::tempdir().unwrap();
    let core = SageCore::new(CoreConfig::for_test(profile.path()), Arc::new(BoundPlanner)).unwrap();
    remembered_phone(&core, &profile).await;
}

#[cfg(feature = "qwen35-worker-generate")]
#[tokio::test]
#[ignore = "requires the signed local 2B package"]
async fn signed_local_2b_remembers_renames_and_clears_the_users_device() {
    let profile = tempfile::tempdir().unwrap();
    let core = SageCore::new(
        CoreConfig::for_test(profile.path()),
        Arc::new(UnconfiguredModelProvider),
    )
    .unwrap();
    core.unlock_storage().await.unwrap();
    let package = std::env::var_os("SAGE_QWEN35_SIGNED_PACKAGE_DIR").unwrap();
    let models = core
        .model_configuration()
        .import_native_package(package.into(), 0)
        .await
        .unwrap();
    assert_eq!(
        models.selection,
        crate::model_configuration::Selection::NativePackage
    );
    let tasks = remembered_phone(&core, &profile).await;
    if let Some(path) = std::env::var_os("SAGE_DEVICE_SETUP_TEST_RESULT") {
        let directory = store(&profile).device_directory().unwrap();
        let report = json!({"tasks":tasks,"final_directory":directory});
        std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    }
}
