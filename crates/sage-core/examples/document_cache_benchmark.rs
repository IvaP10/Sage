//! Paired Core reads through a real document worker, using temporary encrypted
//! databases and an in-memory vault. No OS credential service, GUI or model is used.
//! Supply an owned fixture and SAGE_DOCUMENT_WORKER_EXECUTABLE in a debug build.
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use sage_core::{
    SageCore,
    config::{CoreConfig, IpcEndpoint},
    contracts::{Effect, ResourceScope, Verdict},
    domain::TaskStatus,
    model::UnconfiguredModelProvider,
    secrets::{SecretBytes, SecretStore},
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

#[derive(Default)]
struct FixtureVault(Mutex<HashMap<String, Zeroizing<Vec<u8>>>>);

impl SecretStore for FixtureVault {
    fn get(&self, account: &str) -> sage_core::CoreResult<Option<SecretBytes>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(account)
            .map(|value| SecretBytes::new(value.to_vec())))
    }
    fn set(&self, account: &str, secret: &SecretBytes) -> sage_core::CoreResult<()> {
        self.0
            .lock()
            .unwrap()
            .insert(account.into(), Zeroizing::new(secret.expose().to_vec()));
        Ok(())
    }
    fn delete(&self, account: &str) -> sage_core::CoreResult<()> {
        self.0.lock().unwrap().remove(account);
        Ok(())
    }
}

async fn read(core: &Arc<SageCore>, path: &Path) -> Result<(u128, String)> {
    let request = format!("read \"{}\"", path.display());
    ensure!(
        sage_core::intent::compile(&request, &[]).is_some(),
        "fixture path is outside the literal read grammar"
    );
    let started = Instant::now();
    let id = core
        .submit_scoped(
            request,
            None,
            false,
            None,
            vec![ResourceScope {
                root: path.parent().context("fixture parent")?.into(),
                effects: BTreeSet::from([Effect::Read]),
            }],
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let snapshot = core.snapshot(true).await;
            ensure!(
                snapshot.pending_approvals.is_empty(),
                "fixture unexpectedly needs approval"
            );
            if let Some(task) = snapshot
                .tasks
                .into_iter()
                .find(|task| task.id == id && task.status.is_terminal())
            {
                ensure!(
                    task.status == TaskStatus::Succeeded,
                    "fixture failed: {:?}",
                    task.final_outcome
                );
                ensure!(
                    task.completed_count() == 1 && task.tool_results.len() == 1,
                    "fixture needs one verified read"
                );
                let result = &task.tool_results[0];
                ensure!(
                    result.verdict == Verdict::Confirmed,
                    "read was not independently confirmed"
                );
                // Persistence assigns a fresh artifact ID to each read. Compare
                // the complete retained text and extraction metadata, excluding
                // only that task-specific reference. Refuse truncated previews.
                ensure!(
                    result.output["truncated"] == false
                        && result.output["complete"] == true
                        && result.output["text"]
                            .as_str()
                            .is_some_and(|text| !text.is_empty()),
                    "benchmark requires a complete nonempty document below the preview limit"
                );
                let mut output = result.output.clone();
                let artifact = output
                    .as_object_mut()
                    .context("document output object")?
                    .remove("artifact_ref")
                    .context("retained document artifact")?;
                uuid::Uuid::parse_str(artifact.as_str().context("artifact ID")?)?;
                let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&output)?));
                return Ok((started.elapsed().as_micros(), digest));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .context("fixture task deadline")?
}

fn percentile(values: &[u128], percent: usize) -> u128 {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted[(sorted.len() * percent).div_ceil(100).saturating_sub(1)]
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut arguments = std::env::args_os().skip(1);
    let fixture = std::path::PathBuf::from(
        arguments
            .next()
            .context("usage: document_cache_benchmark FIXTURE [PAIRS]")?,
    )
    .canonicalize()?;
    let pairs = arguments
        .next()
        .map(|value| value.to_string_lossy().parse::<usize>())
        .transpose()?
        .unwrap_or(21);
    ensure!(
        (1..=31).contains(&pairs) && arguments.next().is_none(),
        "use 1..31 pairs"
    );
    ensure!(
        sage_core::document_worker_process::DocumentFormat::for_path(&fixture).is_some(),
        "use a supported document fixture"
    );
    ensure!(
        std::env::var_os("SAGE_DOCUMENT_WORKER_EXECUTABLE").is_some(),
        "set the real debug document worker path"
    );
    let mut cold = Vec::new();
    let mut warm = Vec::new();
    for _ in 0..pairs {
        let state = tempfile::tempdir()?;
        let config = CoreConfig {
            data_dir: state.path().into(),
            database_path: state.path().join("sage.db"),
            recovery_dir: state.path().join("recovery"),
            ipc_endpoint: IpcEndpoint::UnixSocket(state.path().join("sage.sock")),
            maximum_replans: 1,
            protected_paths: Vec::new(),
        };
        let core = SageCore::new_with_secret_store(
            config,
            Arc::new(UnconfiguredModelProvider),
            Arc::new(FixtureVault::default()),
        )?;
        core.unlock_storage().await?;
        let first = read(&core, &fixture).await?;
        let second = read(&core, &fixture).await?;
        ensure!(
            first.1 == second.1,
            "cold and cached verified output differs"
        );
        let stats = core.document_cache_stats();
        ensure!(
            stats.parser_calls == 1 && stats.hits == 1 && stats.retained_entries == 1,
            "expected one real parse and one cache hit: {stats:?}"
        );
        cold.push(first.0);
        warm.push(second.0);
    }
    let cold_median = percentile(&cold, 50);
    let warm_median = percentile(&warm, 50);
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "scope":"Core submission to verified terminal task; real worker and fresh file reads, fixture vault, no UI/IPC/model or OS credential latency",
            "pairs":pairs,"cold_us":cold,"cached_us":warm,
            "cold_p50_us":cold_median,"cold_p95_us":percentile(&cold,95),
            "cached_p50_us":warm_median,"cached_p95_us":percentile(&warm,95),
            "p50_reduction_percent":100.0*(1.0-warm_median as f64/cold_median.max(1) as f64),
            "real_parser_calls":pairs,"cache_hits":pairs,"verified_reads":pairs*2,
            "normalized_outputs_identical":true,
            "comparison":"complete nontruncated text and extraction metadata; only per-task artifact_ref excluded",
        }))?
    );
    Ok(())
}
