//! Sequential, resumable production-planner evaluation. Never executes actions.
//! A valid plan or refusal is not evidence that a desktop command succeeded.
use anyhow::{Context, Result, bail, ensure};
use sage_core::{
    compiler::{ActionCompiler, ExecutorAvailability},
    interaction_mode::InteractionMode,
    model::{ModelProvider, ModelTurn, PlanningContext, TurnContext, UntrustedContext},
    openai_provider::OpenAIResponsesProvider,
    secrets::SecretBytes,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::PathBuf,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[path = "support/command_corpus.rs"]
mod command_corpus;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: command_corpus_probe <Commands.txt> <output-dir> <model-id> [--resume] [--limit N] [--fallback-model MODEL]";
    let input = PathBuf::from(args.next().context(usage)?);
    let output = PathBuf::from(args.next().context(usage)?);
    let model = args.next().context(usage)?;
    let mut fallback_model = None;
    let mut resume = false;
    let mut limit = usize::MAX;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--fallback-model" => {
                fallback_model = Some(args.next().context("--fallback-model needs an ID")?)
            }
            "--resume" => resume = true,
            "--limit" => limit = args.next().context("--limit needs a count")?.parse()?,
            _ => bail!("Unknown option {arg}: {usage}"),
        }
    }
    ensure!(limit > 0, "--limit must be positive");
    let source = fs::read_to_string(&input)?;
    let cases = command_corpus::parse_commands(&source)?;
    let provider = OpenAIResponsesProvider::configured(
        SecretBytes::new(Vec::new()),
        model.clone(),
        "http://127.0.0.1:11434/api/chat",
    )?;
    let fallback = fallback_model
        .as_ref()
        .map(|model| {
            OpenAIResponsesProvider::configured(
                SecretBytes::new(Vec::new()),
                model.clone(),
                "http://127.0.0.1:11434/api/chat",
            )
        })
        .transpose()?;
    ensure!(
        fallback
            .as_ref()
            .is_none_or(|provider| provider.descriptor().local),
        "Fallback must be an explicitly selected on-device model"
    );
    fs::create_dir_all(&output)?;
    let identity = json!({
        "version":3,
        "command_file_sha256": format!("{:x}", Sha256::digest(source.as_bytes())),
        "probe_sha256": format!("{:x}", Sha256::digest(fs::read(std::env::current_exe()?)?)),
        "model_id":model,
        "fallback_model_id":fallback_model,
        "primary_data_destination":provider.data_destination()?,
        "mode":"model_only",
        "total_commands":cases.len(),
        "endpoint":"http://127.0.0.1:11434/api/chat",
        "context":"isolated first turn; no live app, browser, document, file roots or account context",
        "execution_attempt_count":0,
        "order":"source file order, one request at a time",
    });
    let manifest_path = output.join("manifest.json");
    let result_path = output.join("results.jsonl");
    let mut rows: Vec<Value> = Vec::new();
    if resume {
        let manifest: Value = serde_json::from_slice(&fs::read(&manifest_path)?)?;
        ensure!(
            manifest["identity"] == identity,
            "Corpus, model, mode or executable changed; use a new output directory"
        );
        for line in fs::read_to_string(&result_path)?.lines() {
            let row: Value = serde_json::from_str(line).context(
                "Incomplete/corrupt result line; preserve it and repair before resuming",
            )?;
            let case = cases
                .get(rows.len())
                .context("More saved results than commands")?;
            ensure!(
                row["number"] == case.number && row["source_line"] == case.source_line,
                "Saved command identity/order differs from the corpus"
            );
            rows.push(row);
        }
    } else {
        // Never overwrite evidence from a previous run.
        let mut manifest = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&manifest_path)?;
        serde_json::to_writer_pretty(
            &mut manifest,
            &json!({"identity":identity,"started_at_utc":chrono::Utc::now().to_rfc3339()}),
        )?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&result_path)?;
    }
    let mut results = fs::OpenOptions::new().append(true).open(&result_path)?;
    let attempts_path = output.join("attempts.jsonl");
    let mut request_count = fs::read_to_string(&attempts_path)
        .unwrap_or_default()
        .lines()
        .count();
    let mut attempts = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&attempts_path)?;
    let start_index = rows.len();
    let fallback_marker = output.join("quota-fallback.json");
    let mut use_fallback = fallback_marker.exists();
    ensure!(
        !use_fallback || fallback.is_some(),
        "A saved fallback requires --fallback-model"
    );
    for case in cases.iter().skip(start_index).take(limit) {
        let started = Instant::now();
        let task_id = Uuid::new_v4();
        // The corpus hash and source line identify the input; do not duplicate
        // every command in generated reports.
        let mut row = json!({"number":case.number,"source_line":case.source_line});
        row["model_called"] = json!(true);
        row["execution_status"] = json!("not_run");
        row["semantic_status"] = json!("not_reviewed");
        row["route"] = json!("model");
        let result = {
            let available_tools = sage_core::features::descriptors();
            let context = TurnContext {
                planning: PlanningContext {
                    task_id,
                    user_request: case.command.clone(),
                    current_state: json!({"conversation_id":null,"background":false,"recovery":false,
                        "remaining_steps":8,"plan_progress":{"verified":0,"failed_or_skipped":0,"pending":0,"uncertain":0},
                        "browser_paired":false,"paired_page_observed":false,"system_clock":sage_core::context::system_clock_state()}),
                    trusted_constraints: sage_core::context::planner_constraints(&available_tools, InteractionMode::Assist),
                    available_tools,
                    untrusted_context: vec![
                        UntrustedContext {source:"authorized_file_roots".into(),content:r#"{"roots":[],"unavailable":true,"reason":"No current task scope"}"#.into()},
                        UntrustedContext {source:"personalization_hints".into(),content:r#"{"interaction_mode":"assist"}"#.into()},
                    ],
                }, results:Vec::new(), previous_calls:Vec::new(), user_clarifications:Vec::new(), destination:None,
            };
            loop {
                let selected = if use_fallback {
                    fallback.as_ref().expect("selected fallback")
                } else {
                    &provider
                };
                let selected_id = if use_fallback {
                    fallback_model.as_ref().expect("selected fallback ID")
                } else {
                    &model
                };
                row["model_id"] = json!(selected_id);
                row["model_local"] = json!(selected.descriptor().local);
                request_count += 1;
                serde_json::to_writer(
                    &mut attempts,
                    &json!({"attempt":request_count,"number":case.number,
                    "model_id":selected_id,"started_at_utc":chrono::Utc::now().to_rfc3339()}),
                )?;
                writeln!(attempts)?;
                attempts.flush()?;
                let result = match tokio::time::timeout(
                    Duration::from_secs(90),
                    selected.next_turn(context.clone()),
                )
                .await
                {
                    Ok(turn) => turn.map_err(anyhow::Error::from),
                    Err(_) => Err(anyhow::anyhow!(
                        "Planner exceeded 90 second per-command deadline"
                    )),
                };
                if let Err(error) = &result {
                    let message = error.to_string();
                    let quota = message.contains("HTTP 402.") || message.contains("HTTP 429.");
                    if quota && !use_fallback && fallback.is_some() {
                        let evidence = json!({"number":case.number,"source_line":case.source_line,
                            "primary_model":model,"fallback_model":fallback_model,"reason":message,
                            "recorded_at_utc":chrono::Utc::now().to_rfc3339()});
                        fs::write(&fallback_marker, serde_json::to_vec_pretty(&evidence)?)?;
                        use_fallback = true;
                        row["primary_attempt_error"] = json!(message);
                        continue;
                    }
                    // Do not mislabel account/server outages as thousands of command failures.
                    if quota || message.contains("HTTP 401.") || message.contains("HTTP 404.") {
                        fs::write(
                            output.join("blocked.json"),
                            serde_json::to_vec_pretty(&json!({
                            "next_command":case.number,"model_id":selected_id,"reason":message,
                            "fallback_selected":use_fallback,"completed_commands":rows.len(),
                            "recorded_at_utc":chrono::Utc::now().to_rfc3339()}))?,
                        )?;
                        bail!(
                            "Evaluation checkpointed before command {}: {message}",
                            case.number
                        );
                    }
                }
                break result;
            }
        };
        match result {
            Ok(ModelTurn::Answer(answer)) => {
                row["answer"] = json!(answer);
                row["planner_status"] = json!(if sage_core::model::reject_action_request_echo(
                    &case.command,
                    &answer
                )
                .is_err()
                {
                    "request_echo"
                } else if sage_core::model::is_safe_action_deferral(&answer) {
                    "capability_deferral"
                } else {
                    "answer_needs_review"
                });
            }
            Ok(ModelTurn::Actions(graph)) => {
                let validation = graph
                    .validate(task_id)
                    .map_err(anyhow::Error::msg)
                    .and_then(|()| {
                        let available = ExecutorAvailability {
                            accessibility: true,
                            learned_application_control: true,
                            native_text_entry: true,
                            native_editing: true,
                            native_window_control: true,
                            native_activation: true,
                            native_toggle: true,
                            browser_tab_opening: true,
                            native_inspection: true,
                            application_capabilities: true,
                            conversation_navigation: true,
                            local_item_opening: true,
                            open_document_image: true,
                            editor_line_wrap: true,
                            pdf_navigation: true,
                            image_pdf: true,
                            image_text: true,
                            pdf_merge: true,
                            pdf_tables: true,
                            editor_watch: true,
                            browser_download_watch: true,
                            browser_form_continuation: true,
                            browser_dom: true,
                        };
                        for node in &graph.nodes {
                            sage_core::features::validate(&node.proposal.action)?;
                            ActionCompiler.compile(node.proposal.clone(), &available)?;
                        }
                        Ok(())
                    });
                row["actions"] = json!(
                    graph
                        .nodes
                        .iter()
                        .map(|node| &node.proposal.action)
                        .collect::<Vec<_>>()
                );
                row["planner_status"] = json!(if validation.is_ok() {
                    "plan_valid_unexecuted"
                } else {
                    "plan_invalid"
                });
                if let Err(error) = validation {
                    row["error"] = json!(error.to_string());
                }
            }
            Ok(ModelTurn::Skills(_)) | Ok(ModelTurn::SkillDraft(_)) => {
                row["planner_status"] = json!("skill_requires_broker_validation");
            }
            Ok(ModelTurn::ToolSelection(_)) => {
                row["planner_status"] = json!("tool_schema_selection_only");
            }
            Err(error) => {
                row["planner_status"] = json!("planner_error");
                row["error"] = json!(error.to_string());
            }
        }
        row["elapsed_ms"] = json!(started.elapsed().as_secs_f64() * 1000.0);
        row["recorded_at_utc"] = json!(chrono::Utc::now().to_rfc3339());
        serde_json::to_writer(&mut results, &row)?;
        writeln!(results)?;
        results.flush()?;
        println!(
            "[{}/{}] {} {} ({:.0} ms)",
            case.number,
            cases.len(),
            row["route"].as_str().unwrap_or(""),
            row["planner_status"].as_str().unwrap_or(""),
            started.elapsed().as_secs_f64() * 1000.0
        );
        rows.push(row);
        if rows.len().is_multiple_of(10)
            || rows.len() == cases.len()
            || rows.len() == start_index.saturating_add(limit)
        {
            let mut counts = BTreeMap::<String, usize>::new();
            for row in &rows {
                *counts
                    .entry(
                        row["planner_status"]
                            .as_str()
                            .unwrap_or("unknown")
                            .to_owned(),
                    )
                    .or_default() += 1;
            }
            let summary = json!({"total_commands":cases.len(),"evaluated":rows.len(),"remaining":cases.len()-rows.len(),
                "run_complete":rows.len()==cases.len(),"model_calls":request_count,"evaluated_model_commands":rows.len(),
                "planner_status_counts":counts,
                "model_call_counts": rows.iter().filter_map(|row| row["model_id"].as_str()).fold(BTreeMap::<String,usize>::new(), |mut counts, id| { *counts.entry(id.to_owned()).or_default() += 1; counts }),
                "execution_attempt_count":0,"verified_command_success_count":0,
                "command_accuracy_percent":null,"updated_at_utc":chrono::Utc::now().to_rfc3339()});
            fs::write(
                output.join("summary.tmp"),
                serde_json::to_vec_pretty(&summary)?,
            )?;
            fs::rename(output.join("summary.tmp"), output.join("summary.json"))?;
        }
    }
    Ok(())
}
