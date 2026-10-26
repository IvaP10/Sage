//! Measure supported read-only answers through an isolated production Core.
//! The report records actual answers and clock bounds for independent checking.
//! No model, application activation, UI input or external action is performed.
use anyhow::{Context, Result, ensure};
use sage_core::{
    SageCore,
    config::{CoreConfig, IpcEndpoint},
    domain::TaskStatus,
    model::UnconfiguredModelProvider,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{os::unix::fs::PermissionsExt, sync::Arc, time::Instant};

#[path = "support/command_corpus.rs"]
mod command_corpus;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    ensure!(
        args.len() == 2,
        "usage: direct_answers_live <Commands.txt> <report.json>"
    );
    let source = std::fs::read_to_string(&args[0])?;
    let commands = command_corpus::parse_commands(&source)?;
    let profile = tempfile::Builder::new()
        .prefix("sage-answer-live-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = profile.path().canonicalize()?;
    let core = SageCore::new(
        CoreConfig {
            data_dir: root.clone(),
            database_path: root.join("sage.db"),
            recovery_dir: root.join("recovery"),
            ipc_endpoint: IpcEndpoint::UnixSocket(root.join("sage-core.sock")),
            maximum_replans: 0,
            protected_paths: vec![],
        },
        Arc::new(UnconfiguredModelProvider),
    )?;
    core.unlock_storage().await?;
    let mut rows = Vec::new();
    for command_corpus::Command {
        number,
        section,
        command,
        source_line,
    } in commands
    {
        if sage_core::direct_answers::answer(&command).is_none() {
            continue;
        }
        let before = chrono::Local::now();
        let start = Instant::now();
        let id = core.submit_task(&command).await?;
        let task = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let task = core
                    .snapshot(true)
                    .await
                    .tasks
                    .into_iter()
                    .find(|task| task.id == id)
                    .context("The read-only fixture task disappeared")?;
                if task.status.is_terminal() {
                    break Ok::<_, anyhow::Error>(task);
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await;
        let total_us = start.elapsed().as_micros();
        let after = chrono::Local::now();
        let mut row = json!({"number":number,"source_line":source_line,"section":section,"command":command,"total_us":total_us,
                            "clock_before":before.to_rfc3339(),"clock_after":after.to_rfc3339()});
        match task {
            Ok(Ok(task)) => {
                row["status"] = json!(task.status);
                row["answer"] = json!(task.final_outcome);
                row["actions_created"] = json!(task.actions.len());
                row["tool_results_created"] = json!(task.tool_results.len());
                println!(
                    "direct_answer_corpus number={number} status={:?} total_us={total_us}",
                    task.status
                );
            }
            failure => {
                let _ = core.control_task(id, TaskStatus::Cancelled).await;
                row["status"] = json!("failed");
                row["error"] = json!(format!("Read-only task did not complete: {failure:?}"));
            }
        }
        rows.push(row);
    }
    let report = json!({"corpus_sha256":format!("{:x}",Sha256::digest(source.as_bytes())),"corpus_rows":rows,
        "model_calls":0,"app_activations":0,"background_only":true,
        "measured_stage":"original direct-answer commands through an isolated production Core; submission through terminal answer; excludes profile startup, app UI and IPC; correctness checked independently by the report aggregator"});
    std::fs::write(&args[1], serde_json::to_vec_pretty(&report)?)?;
    Ok(())
}
