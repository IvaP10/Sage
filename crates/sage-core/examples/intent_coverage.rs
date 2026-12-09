//! Summary-only routing diagnostic. No model calls or desktop actions.
use anyhow::{Context, Result, ensure};
use sage_core::{
    compiler::{ActionCompiler, ExecutorAvailability},
    features, intent,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, env, fs, path::PathBuf, time::Instant};

#[path = "support/command_corpus.rs"]
mod command_corpus;

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let usage = "usage: intent_coverage <Commands.txt> <output-dir>";
    let input = PathBuf::from(args.next().context(usage)?);
    let output = PathBuf::from(args.next().context(usage)?);
    ensure!(args.next().is_none(), "unexpected extra arguments");
    let source = fs::read_to_string(&input)?;
    let commands = command_corpus::parse_commands(&source)?;
    let availability = ExecutorAvailability {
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
    let mut counts = BTreeMap::<&str, usize>::new();
    let mut latencies = Vec::with_capacity(commands.len());
    for command in &commands {
        let started = Instant::now();
        let parsed = intent::compile(&command.command, &[])
            .map(|plan| ("full_intent", plan))
            .or_else(|| {
                intent::native_playback_request(&command.command)
                    .map(|plan| ("partial_intent", plan))
            });
        let route = if let Some((mut route, plan)) = parsed {
            for node in plan
                .graph(uuid::Uuid::new_v4(), command.command.clone())
                .nodes
            {
                if features::validate(&node.proposal.action).is_err() {
                    route = "invalid_feature_schema";
                    break;
                }
                if ActionCompiler
                    .compile(node.proposal, &availability)
                    .is_err()
                {
                    route = "unavailable_implementation";
                    break;
                }
            }
            route
        } else if sage_core::direct_answers::answer(&command.command).is_some() {
            "direct_answer"
        } else {
            "unsupported"
        };
        *counts.entry(route).or_default() += 1;
        latencies.push(started.elapsed().as_micros());
    }
    latencies.sort_unstable();
    let quantile =
        |fraction: f64| latencies[(latencies.len() as f64 * fraction).ceil() as usize - 1];
    fs::create_dir_all(&output)?;
    fs::write(
        output.join("metrics.json"),
        serde_json::to_vec_pretty(&json!({
            "total_commands":commands.len(), "route_counts":counts,
            "route_latency_p50_us":quantile(0.5),"route_latency_p95_us":quantile(0.95),
            "route_latency_max_us":latencies.last(),"model_calls":0,"execution_attempts":0,
            "command_accuracy_percent":null,
        }))?,
    )?;
    fs::write(
        output.join("manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "evaluated_at_utc":chrono::Utc::now().to_rfc3339(),"command_file":input,
            "command_file_sha256":format!("{:x}",Sha256::digest(source.as_bytes())),
            "command_order":"source file order, one at a time",
            "scope":"Static routing, schema and implementation checks with all adapter capabilities enabled as fixtures. No live targets, permissions or effects verified.",
        }))?,
    )?;
    println!("evaluated={} output={}", commands.len(), output.display());
    Ok(())
}
