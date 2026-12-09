use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use sage_protocol::sage::ipc::v2 as wire;
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};

use super::*;
use crate::{
    SageCore,
    config::CoreConfig,
    domain::{ActionGraph, TaskStatus},
    engine::ApprovalResolution,
    events::CoreEventKind,
    execution::bridge::AdapterEndpoint,
    model::{
        ModelProvider, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext, TurnContext,
        UnconfiguredModelProvider,
    },
    secrets::SecretBytes,
};

fn layouts() -> [Layout; 2] {
    let single = Layout {
        line_sha256: "e".repeat(64),
        viewport_width: 2600,
        viewport_height: 1800,
        first_x: 120,
        first_y: 160,
        last_x: 5800,
        last_y: 160,
        glyph_height: 160,
    };
    let multi = Layout {
        last_x: 600,
        last_y: 480,
        ..single.clone()
    };
    [single, multi]
}

#[test]
fn named_requests_bind_direction_and_exclude_compound_instructions() {
    for (text, expected) in [
        (
            "Hey Sage, make VS Code wrap long lines instead of scrolling horizontally.",
            Some(("VS Code", true)),
        ),
        (
            "Please turn off soft wrap in Éditeur.",
            Some(("Éditeur", false)),
        ),
        (
            "Make Crystal Pad stop wrapping lines",
            Some(("Crystal Pad", false)),
        ),
        ("Enable word wrap in Wild Iris", Some(("Wild Iris", true))),
        (
            "Wrap long lines in Slate Paper",
            Some(("Slate Paper", true)),
        ),
        (
            "Switch off line wrapping in Quartz",
            Some(("Quartz", false)),
        ),
        ("Enable word wrap in an editor and erase this line", None),
        ("Make Copper Pad wrap lines, then save everything", None),
        ("Explain word wrap in Copper Pad", None),
    ] {
        assert_eq!(requested(text), expected, "{text}");
    }
}

#[test]
fn only_a_same_line_and_comparable_viewport_prove_a_change_in_rows() {
    let [off, on] = layouts();
    assert!(off.reflow(&on, true) && on.reflow(&off, false));
    for wrong in [
        Layout {
            line_sha256: "d".repeat(64),
            ..on.clone()
        },
        Layout {
            viewport_width: on.viewport_width + 12,
            ..on.clone()
        },
        Layout {
            last_y: on.first_y + on.glyph_height / 3,
            ..on.clone()
        },
        Layout {
            last_x: on.viewport_width + 100,
            ..on.clone()
        },
        Layout {
            glyph_height: 3 * on.glyph_height,
            ..on.clone()
        },
        off.clone(),
    ] {
        assert!(!off.reflow(&wrong, true));
    }
}

struct Planner {
    name: &'static str,
    enabled: bool,
}

#[async_trait]
impl ModelProvider for Planner {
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
            panic!("expected the single reviewed editor operation")
        };
        assert!(context.results.is_empty());
        assert_eq!(tool.name, TOOL);
        let properties = &tool.input_schema["properties"];
        assert_eq!(properties["application"]["const"], self.name);
        assert_eq!(properties["enabled"]["const"], self.enabled);
        crate::model::parse_turn(&json!({"goal":"Set the editor wrapping state","answer":"","actions":[{
            "kind":TOOL,"payload":{"application":self.name,"enabled":self.enabled},"depends_on":[]
        }]}).to_string(), context.planning.task_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    Reflow,
    Already,
    AlreadyChanged,
    MarkOnly,
    ChangedEditor,
    OtherLine,
    Denied,
}

#[tokio::test]
async fn a_reviewed_editor_learns_from_verified_reflow_in_both_directions() {
    exercise(Case::Reflow, "Crystal Pad", true, layouts(), None, None).await;
    exercise(Case::Reflow, "Wild Iris", false, layouts(), None, None).await;
}

#[tokio::test]
async fn an_already_satisfied_request_does_not_toggle_or_teach_a_change() {
    exercise(Case::Already, "Crystal Pad", true, layouts(), None, None).await;
    exercise(
        Case::AlreadyChanged,
        "Crystal Pad",
        true,
        layouts(),
        None,
        None,
    )
    .await;
}

#[tokio::test]
async fn a_checkmark_without_a_visual_change_yields_partial_evidence() {
    exercise(Case::MarkOnly, "Crystal Pad", true, layouts(), None, None).await;
}

#[tokio::test]
async fn denial_a_different_editor_and_unrelated_readback_never_teach_a_change() {
    for case in [Case::Denied, Case::ChangedEditor, Case::OtherLine] {
        exercise(case, "Wild Iris", false, layouts(), None, None).await;
    }
}

#[cfg(feature = "qwen35-worker-generate")]
#[tokio::test]
#[ignore = "requires a signed 2B package, an installed editor identity, and headless TextKit measurements"]
async fn signed_local_2b_requests_the_named_editors_line_wrap() {
    let package = std::env::var_os("SAGE_QWEN35_SIGNED_PACKAGE_DIR").unwrap();
    let helper = std::env::var_os("SAGE_EDITOR_WRAP_IDENTITY_HELPER").unwrap();
    let app = std::env::var_os("SAGE_EDITOR_WRAP_EDITOR_BUNDLE").unwrap();
    let output = std::process::Command::new(helper)
        .arg("--identity")
        .arg(app)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let target = serde_json::from_slice(&output.stdout).unwrap();
    let measured =
        std::fs::read(std::env::var_os("SAGE_EDITOR_WRAP_NATIVE_LAYOUT").unwrap()).unwrap();
    exercise(
        Case::Reflow,
        "VS Code",
        true,
        serde_json::from_slice(&measured).unwrap(),
        Some(target),
        Some(Path::new(&package)),
    )
    .await;
}

async fn exercise(
    case: Case,
    name: &'static str,
    enabled: bool,
    measured: [Layout; 2],
    target: Option<ApplicationTarget>,
    package: Option<&Path>,
) {
    let profile = tempfile::tempdir().unwrap();
    let config = CoreConfig::for_test(profile.path());
    let db_path = config.database_path.clone();
    let provider: Arc<dyn ModelProvider> = if package.is_some() {
        Arc::new(UnconfiguredModelProvider)
    } else {
        Arc::new(Planner { name, enabled })
    };
    let core = SageCore::new(config, provider).unwrap();
    if let Some(package) = package {
        #[cfg(feature = "qwen35-worker-generate")]
        {
            core.unlock_storage().await.unwrap();
            let models = core
                .model_configuration()
                .import_native_package(package.into(), 0)
                .await
                .unwrap();
            assert_eq!(
                models.selection,
                crate::model_configuration::Selection::NativePackage
            );
        }
        #[cfg(not(feature = "qwen35-worker-generate"))]
        panic!("Native package support is required for {package:?}");
    }
    let target = target.unwrap_or_else(|| {
        let code_digests = vec!["a".repeat(40)];
        ApplicationTarget {
            platform: "macos".into(),
            bundle_path: format!("/Applications/{name}.app"),
            identifier: "example.fixture.editor".into(),
            code_digest: ApplicationTarget::code_set_digest(&code_digests),
            code_digests,
            signer: "fixture".into(),
        }
    });
    let already = matches!(case, Case::Already | Case::AlreadyChanged);
    let before = if already { enabled } else { !enabled };
    let menu = if enabled {
        ["View", "Toggle Word Wrap"]
    } else {
        ["Format", "Wrap Lines"]
    };
    let mut anchor = Anchor {
        binding_id: Uuid::new_v4(),
        process_id: 932,
        window_title: "Marsh Notes".into(),
        menu_path: menu.map(str::to_owned).to_vec(),
        before,
        enabled,
        before_layout: (case != Case::MarkOnly).then(|| measured[usize::from(before)].clone()),
        expires_at_unix_ms: Utc::now().timestamp_millis() + 120_000,
    };
    let session = Uuid::new_v4().to_string();
    let (sender, mut receiver) = mpsc::channel(12);
    let (terminate, _) = watch::channel(false);
    let bridge = core.adapters.clone();
    bridge
        .register(
            "native",
            &session,
            wire::ClientKind::Macos as i32,
            AdapterEndpoint {
                requests: sender,
                terminate,
                cancellations: None,
            },
            &[FEATURE.into(), "native_readiness_v1".into()],
        )
        .await
        .unwrap();
    let approval = Arc::new(AtomicBool::new(false));
    let dispatches = Arc::new(AtomicUsize::new(0));
    let observations = Arc::new(AtomicUsize::new(0));
    let native = {
        let (approved, executed, observed) =
            (approval.clone(), dispatches.clone(), observations.clone());
        let target = target.clone();
        tokio::spawn(async move {
            while let Some(request) = receiver.recv().await {
                let payload: Value = serde_json::from_str(&request.json).unwrap();
                let mut reply = wire::AdapterResult {
                    request_id: request.request_id.clone(),
                    success: true,
                    ..Default::default()
                };
                if matches!(
                    request.operation.as_str(),
                    PREPARE | RECHECK | "execute" | OBSERVE
                ) {
                    assert_eq!(request.application_target, Some(target.to_wire()));
                    reply.application_target = Some(target.to_wire());
                    reply.observed_process_id = anchor.process_id;
                }
                if request.operation != "execute" {
                    assert!(request.grant.is_none());
                }
                if matches!(request.operation.as_str(), RECHECK | "execute" | OBSERVE) {
                    assert_eq!(payload["anchor"], json!(anchor));
                }
                let result = match request.operation.as_str() {
                    "readiness" => json!({"accessibility_allowed":true}),
                    "application_identity" => {
                        assert_eq!(payload["application"], name);
                        reply.application_target = Some(target.to_wire());
                        json!({})
                    }
                    PREPARE => {
                        assert!(!approved.load(Ordering::SeqCst));
                        assert_eq!(payload["enabled"], enabled);
                        anchor.expires_at_unix_ms = Utc::now().timestamp_millis() + 120_000;
                        json!({"anchor":anchor})
                    }
                    RECHECK => {
                        assert_eq!(approved.load(Ordering::SeqCst), !already);
                        if matches!(case, Case::ChangedEditor | Case::AlreadyChanged) {
                            reply.observed_process_id += 1;
                        }
                        json!({"bound":true})
                    }
                    "execute" => {
                        assert!(approved.load(Ordering::SeqCst));
                        assert_eq!(executed.fetch_add(1, Ordering::SeqCst), 0);
                        assert_eq!(
                            payload["action"],
                            json!({"type":TOOL,"application":target.identifier,"enabled":enabled})
                        );
                        let grant = request.grant.unwrap();
                        assert_eq!(
                            grant.resource,
                            Some(wire::execution_grant::Resource::Application(
                                target.identifier.clone()
                            ))
                        );
                        assert_eq!(grant.operations, ["observe", "control"]);
                        reply.effect_state = wire::AdapterEffectState::Dispatched as i32;
                        json!({"binding_id":anchor.binding_id})
                    }
                    OBSERVE => {
                        assert_eq!(executed.load(Ordering::SeqCst), 1);
                        assert_eq!(observed.fetch_add(1, Ordering::SeqCst), 0);
                        let mut line = measured[usize::from(enabled)].clone();
                        if case == Case::OtherLine {
                            line.line_sha256 = "3".repeat(64);
                        }
                        json!({"readback":Readback {binding_id:anchor.binding_id,menu_path:anchor.menu_path.clone(),enabled,layout:(case != Case::MarkOnly).then_some(line)}})
                    }
                    op => panic!("Unexpected adapter operation {op}"),
                };
                reply.json = result.to_string();
                bridge.complete(&session, reply).await.unwrap();
            }
        })
    };
    let mut events = core.events().subscribe();
    let request = if enabled {
        format!("Hey Sage, make {name} wrap long lines instead of scrolling horizontally.")
    } else {
        format!("Please turn off soft wrap in {name}.")
    };
    let id = core.submit_task(request).await.unwrap();
    let mut reviews = 0;
    let task = timeout(Duration::from_secs(120), async {
        loop {
            let task = core.get_task(id).await.unwrap();
            if !task.status.is_active() {
                return task;
            }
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
                assert_eq!(dispatches.load(Ordering::SeqCst), 0);
                assert!(
                    explanation.contains("Marsh Notes") && explanation.contains(&menu.join(" › ")),
                    "{explanation}"
                );
                reviews += 1;
                let decision = if case == Case::Denied {
                    ApprovalResolution::Denied
                } else {
                    approval.store(true, Ordering::SeqCst);
                    ApprovalResolution::Approved {
                        native_authentication_satisfied: false,
                    }
                };
                core.resolve_approval(approval_id, id, action_id, &digest, decision)
                    .await
                    .unwrap();
            }
        }
    })
    .await
    .unwrap();
    // Surface adapter assertion failures even when Core handled the disconnect.
    native.abort();
    if let Err(err) = native.await {
        assert!(err.is_cancelled(), "{err}");
    }
    let outcome = task.final_outcome.as_deref().unwrap_or_default();
    assert_eq!(reviews, usize::from(!already), "{case:?}: {outcome}");
    let effected = usize::from(matches!(
        case,
        Case::Reflow | Case::MarkOnly | Case::OtherLine
    ));
    assert_eq!(
        dispatches.load(Ordering::SeqCst),
        effected,
        "{case:?}: {outcome}"
    );
    assert_eq!(
        observations.load(Ordering::SeqCst),
        effected,
        "{case:?}: {outcome}"
    );
    if matches!(case, Case::Reflow | Case::MarkOnly) {
        let result = task
            .tool_results
            .iter()
            .find(|r| r.tool == TOOL && r.verdict == Verdict::Confirmed)
            .unwrap();
        assert_eq!(result.output["enabled"], enabled);
        assert_eq!(result.output["layout_verified"], case == Case::Reflow);
        assert_eq!(
            task.status,
            if case == Case::Reflow {
                TaskStatus::Succeeded
            } else {
                TaskStatus::Partial
            },
            "{outcome}"
        );
    } else {
        assert!(
            !task
                .tool_results
                .iter()
                .any(|r| r.verdict == Verdict::Confirmed && r.tool == TOOL),
            "{case:?}: {outcome}"
        );
        match case {
            Case::Already => {
                assert_eq!(task.status, TaskStatus::Answered, "{outcome}");
                assert!(outcome.contains("already on"));
            }
            Case::OtherLine => assert_eq!(task.status, TaskStatus::Interrupted, "{outcome}"),
            _ => assert!(
                !matches!(task.status, TaskStatus::Succeeded | TaskStatus::Answered),
                "{outcome}"
            ),
        }
    }
    let store = LocalStore::open_encrypted(&db_path, &SecretBytes::new(vec![17; 32])).unwrap();
    let learned = learned_controls(&store).unwrap();
    assert_eq!(learned.len(), usize::from(case == Case::Reflow), "{case:?}");
    if case == Case::Reflow {
        let entry = &learned[0];
        assert_eq!(entry.bundle_identifier, target.identifier);
        assert_eq!(entry.code_digest, target.code_digest);
        assert_eq!(entry.title, menu[1]);
        let detail = entry.detail.as_deref().unwrap();
        assert!(
            detail.contains(menu[0])
                && detail.contains(if enabled {
                    "multiple rows"
                } else {
                    "one editor row"
                }),
            "{detail}"
        );
        if let Some(path) =
            std::env::var_os("SAGE_EDITOR_WRAP_LEARNED_RESULT").filter(|_| package.is_some())
        {
            std::fs::write(path, serde_json::to_vec_pretty(&learned).unwrap()).unwrap();
        }
        let proof: String = store
            .with_connection(|db| {
                Ok(db.query_row(
                    "SELECT verification_json FROM action_journal WHERE run_id=?1",
                    [id.to_string()],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        let record: VerificationRecord = serde_json::from_str(&proof).unwrap();
        let mut evidence = record.evidence;
        let mut other = evidence[0].clone();
        let Evidence::EditorLineWrap { readback, .. } = &mut other else {
            unreachable!()
        };
        readback.binding_id = Uuid::new_v4();
        let Evidence::EditorLineWrap { readback, .. } = &mut evidence[0] else {
            unreachable!()
        };
        readback.layout = None;
        evidence.push(other);
        let observation = Observation {
            evidence,
            summary: String::new(),
            observed_at: record.observed_at,
            provenance: Provenance::external(ProvenanceSource::OperatingSystem, FEATURE),
        };
        crate::verification::Verifier
            .verify_evidence(&record.expected, &observation)
            .unwrap();
        assert!(!layout_verified(&record.expected, &observation));
        store.save_setting("memory.enabled", &false).unwrap();
        assert!(learned_controls(&store).unwrap().is_empty());
        store.save_setting("memory.enabled", &true).unwrap();
        assert_eq!(learned_controls(&store).unwrap(), learned);
        store
            .with_connection(|db| {
                Ok(db.execute(
                    "INSERT INTO retired_task_data VALUES(?1,CURRENT_TIMESTAMP)",
                    [id.to_string()],
                )?)
            })
            .unwrap();
        assert!(learned_controls(&store).unwrap().is_empty());
    }
    if let Some(path) =
        std::env::var_os("SAGE_EDITOR_WRAP_TEST_RESULT").filter(|_| package.is_some())
    {
        std::fs::write(path, serde_json::to_vec_pretty(&task).unwrap()).unwrap();
    }
}
