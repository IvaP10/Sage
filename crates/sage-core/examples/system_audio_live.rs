//! Opt-in hardware check. No app activation, UI input, IPC, or model calls.
//! Exercises prepared production audio controls and restores the starting
//! state only while the current output still matches this runner's last state.
use anyhow::{Result, ensure};
use sage_core::{
    SageCore,
    capability::CapabilityBroker,
    compiler::{ActionCompiler, ExecutorAvailability},
    config::{CoreConfig, IpcEndpoint},
    contracts::PreparedAction,
    domain::{Action, ActionProposal, ExecutionDomain, ExpectedOutcome, Provenance},
    engine::ApprovalResolution,
    events::CoreEventKind,
    model::UnconfiguredModelProvider,
    observation::{DeterministicObserver, Observer},
    system_audio::{AudioAnchor, AudioObserver, AudioRequest, AudioService, AudioState},
    verification::{Verifier, bind_required_outcome},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Instant,
};
use uuid::Uuid;

#[path = "support/command_corpus.rs"]
mod command_corpus;

async fn task_snapshot(core: &SageCore, id: Uuid) -> Result<sage_core::domain::Task> {
    core.snapshot(true)
        .await
        .tasks
        .into_iter()
        .find(|task| task.id == id)
        .ok_or_else(|| anyhow::anyhow!("Fixture task disappeared"))
}

async fn corpus_operation(
    core: &Arc<SageCore>,
    audio: &AudioService,
    command: &str,
    number: usize,
    section: &str,
    before: &AudioState,
) -> Result<(Value, AudioState)> {
    ensure!(
        audio.snapshot().await?.matches(before),
        "The output changed outside this fixture before command {number}"
    );
    let mut events = core.events().subscribe();
    let start = Instant::now();
    let id = core.submit_task(command).await?;
    let result:Result<(Value,AudioState)>=async {
    let approval = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let event = events.recv().await?;
            if event.task_id != Some(id) {
                continue;
            }
            if let CoreEventKind::ApprovalRequested {
                approval_id,
                action_id,
                digest,
                ..
            } = event.kind
            {
                break Ok::<_, anyhow::Error>((approval_id, action_id, digest));
            }
        }
    })
    .await??;
    let approval_us = start.elapsed().as_micros();
    let task = task_snapshot(core,id).await?;
    let anchor = AudioAnchor::from_proposal(&task.actions[&approval.1].proposal)?;
    if !anchor.before.matches(before) {
        core.resolve_approval(
            approval.0,
            id,
            approval.1,
            &approval.2,
            ApprovalResolution::Denied,
        )
        .await?;
        anyhow::bail!(
            "The output changed before command {number} approval; no command was dispatched"
        );
    }
    let dispatch_start = Instant::now();
    core.resolve_approval(
        approval.0,
        id,
        approval.1,
        &approval.2,
        ApprovalResolution::Approved {
            native_authentication_satisfied: false,
        },
    )
    .await?;
    let task = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let task = task_snapshot(core,id).await?;
            if !task.status.is_active() {
                break Ok::<_, anyhow::Error>(task);
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await??;
    let approval_to_terminal_us = dispatch_start.elapsed().as_micros();
    ensure!(
        task.status == sage_core::domain::TaskStatus::Succeeded,
        "Command {number} did not succeed: {:?}",
        task.status
    );
    ensure!(
        audio.snapshot().await?.matches(&anchor.expected),
        "Output changed after command {number} verification"
    );
    let total_us = start.elapsed().as_micros();
    println!("system_audio_corpus number={number} verified=true total_us={total_us}");
    Ok((
        json!({"number":number,"section":section,"command":command,"verified":true,"status":task.status,
        "submit_to_approval_us":approval_us,"approval_to_terminal_us":approval_to_terminal_us,"total_us":total_us,
        "before_volume_percent":anchor.before.peak_percent(),"after_volume_percent":anchor.expected.peak_percent(),
        "before_muted":anchor.before.mutes[0].value,"after_muted":anchor.expected.mutes[0].value}),
        anchor.expected,
    ))
    }.await;
    if result.is_err() {
        let _ = core
            .control_task(id, sage_core::domain::TaskStatus::Cancelled)
            .await;
    }
    result
}

async fn operation(
    audio: &Arc<AudioService>,
    request: AudioRequest,
    label: &str,
    expected_before: &AudioState,
) -> Result<(Value, AudioState)> {
    let start = Instant::now();
    let action = request.action();
    let Action::ChangeSetting { namespace, key, .. } = &action else {
        unreachable!()
    };
    let mut proposal = ActionProposal {
        id: Uuid::new_v4(),
        task_id: Uuid::new_v4(),
        target_resource: format!("{namespace}.{key}"),
        action,
        expected_outcome: ExpectedOutcome::UserAnswered,
        provenance: Provenance::user(),
        metadata: BTreeMap::new(),
    };
    ActionCompiler.compile(proposal.clone(), &ExecutorAvailability::default())?;
    audio.prepare(&mut proposal).await?;
    bind_required_outcome(&mut proposal)?;
    let anchor = AudioAnchor::from_proposal(&proposal)?;
    ensure!(
        anchor.before.matches(expected_before),
        "The output changed outside this fixture; no new audio change was dispatched"
    );
    let prepared = PreparedAction::new(&proposal, BTreeSet::new())?;
    let broker = CapabilityBroker::default();
    let granted = broker.issue(&prepared, ExecutionDomain::Native).await?;
    audio.refresh(&proposal).await?;
    // --exercise is the explicit authorization for this controlled fixture.
    let grant = broker
        .consume(
            granted.id,
            proposal.task_id,
            proposal.id,
            ExecutionDomain::Native,
        )
        .await?;
    let prepared_us = start.elapsed().as_micros();
    let dispatch = Instant::now();
    let receipt = audio.execute(&proposal, &grant).await?;
    let dispatch_us = dispatch.elapsed().as_micros();
    let observe = Instant::now();
    let observation = AudioObserver {
        audio: audio.clone(),
        inner: Arc::new(DeterministicObserver),
    }
    .observe(&proposal, &receipt)
    .await?;
    Verifier.verify(&proposal.expected_outcome, &observation)?;
    let readback_us = observe.elapsed().as_micros();
    let total_us = start.elapsed().as_micros();
    Ok((
        json!({"operation":label,"action":proposal.action,"verified":true,"preparation_and_grant_us":prepared_us,
        "dispatch_us":dispatch_us,"readback_us":readback_us,"total_us":total_us,
        "before_volume_percent":anchor.before.peak_percent(),"after_volume_percent":anchor.expected.peak_percent(),
        "before_muted":anchor.before.mutes[0].value,"after_muted":anchor.expected.mutes[0].value}),
        anchor.expected,
    ))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    ensure!(
        (2..=3).contains(&args.len()) && args[0] == "--exercise",
        "usage: system_audio_live --exercise <report.json> [Commands.txt]"
    );
    let audio = Arc::new(AudioService::default());
    let original = audio.snapshot().await?;
    ensure!(
        original.volumes.len() == 1 && original.mutes.len() == 1,
        "This reversible hardware fixture requires one output volume and mute control; no property was changed"
    );
    let level = f64::from(original.peak_percent().unwrap());
    let muted = original.mutes[0].value;
    let delta = if level <= 98.0 { 1.0 } else { -1.0 };
    let target = (level + delta).clamp(0.0, 100.0);
    let mut last = original.clone();
    let mut rows = Vec::new();
    let mut corpus_rows = Vec::new();
    let mut corpus_sha256 = None;
    let mut error = None;
    for (label, request) in [
        ("relative_volume", AudioRequest::Delta(delta)),
        ("reverse_relative_volume", AudioRequest::Delta(-delta)),
        ("toggle_mute", AudioRequest::Muted(!muted)),
        ("restore_mute", AudioRequest::Muted(muted)),
        ("set_arbitrary_volume", AudioRequest::Volume(target)),
        ("set_original_volume", AudioRequest::Volume(level)),
    ] {
        match operation(&audio, request, label, &last).await {
            Ok((row, expected)) => {
                println!(
                    "system_audio_live operation={label} verified=true total_us={}",
                    row["total_us"]
                );
                rows.push(row);
                last = expected;
            }
            Err(failure) => {
                error = Some(failure.to_string());
                break;
            }
        }
    }
    if error.is_none()
        && let Some(path) = args.get(2)
    {
        let corpus_result:Result<()>=async {
        let source = std::fs::read_to_string(path)?;
        corpus_sha256 = Some(format!("{:x}", Sha256::digest(source.as_bytes())));
        let parsed = command_corpus::parse_commands(&source)?;
        let profile = tempfile::Builder::new()
            .prefix("sage-audio-live-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let root = profile.path().canonicalize()?;
        let config = CoreConfig {
            data_dir: root.clone(),
            database_path: root.join("sage.db"),
            recovery_dir: root.join("recovery"),
            ipc_endpoint: IpcEndpoint::UnixSocket(root.join("sage-core.sock")),
            maximum_replans: 0,
            protected_paths: vec![],
        };
        let core = SageCore::new(config, Arc::new(UnconfiguredModelProvider))?;
        core.unlock_storage().await?;
        for command_corpus::Command {number, section, command, ..} in parsed {
            let Some(intent) = sage_core::intent::compile(&command, &[]) else {
                continue;
            };
            if intent.steps.len() != 1
                || !matches!(intent.steps[0].action, Action::ChangeSetting { .. })
            {
                continue;
            }
            match corpus_operation(&core, &audio, &command, number, &section, &last).await {
                Ok((row, expected)) => {
                    corpus_rows.push(row);
                    last = expected;
                }
                Err(failure) => {
                    corpus_rows.push(json!({"number":number,"section":section,"command":command,"verified":false,"error":failure.to_string()}));
                    error = Some(failure.to_string());
                    break;
                }
            }
        }
        Ok(())
        }.await;
        if let Err(failure) = corpus_result {
            error = Some(failure.to_string());
        }
    }
    let mut restoration = Vec::new();
    let restored = match audio.snapshot().await {
        Ok(current) if current.matches(&last) => {
            let mut okay = true;
            for (label, request) in [
                ("cleanup_volume", AudioRequest::Volume(level)),
                ("cleanup_mute", AudioRequest::Muted(muted)),
            ] {
                match operation(&audio, request, label, &last).await {
                    Ok((row, expected)) => {
                        restoration.push(row);
                        last = expected;
                    }
                    Err(failure) => {
                        error.get_or_insert(failure.to_string());
                        okay = false;
                        break;
                    }
                }
            }
            okay && audio
                .snapshot()
                .await
                .is_ok_and(|state| state.matches(&original))
        }
        Ok(current) if current.matches(&original) => true,
        _ => false,
    };
    let all_six_verified = rows.len() == 6;
    let success = all_six_verified && error.is_none() && restored;
    let report = json!({"measured_stage":"production compiler, live audio preparation, capability broker, controller and independent verification; excludes Core task lifecycle, IPC, model and human approval time",
        "background_only":true,"app_activations":0,"model_calls":0,"starting_volume_percent":level,"starting_muted":muted,
        "rows":rows,"restoration":restoration,"starting_state_restored":restored,"error":error,"all_six_verified":all_six_verified,"complete":success,
        "corpus_sha256":corpus_sha256,"corpus_rows":corpus_rows,
        "corpus_stage":"original commands selected in file order by their typed audio action; isolated production Core profile, real output hardware, programmatic fixture approval; excludes app UI, IPC, human approval time and profile startup"});
    std::fs::write(&args[1], serde_json::to_vec_pretty(&report)?)?;
    ensure!(
        success,
        "Audio hardware check incomplete; inspect the report for exact results and restoration state"
    );
    Ok(())
}
