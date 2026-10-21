//! Model-free coverage pass for the numbered command corpus.
//!
//! This evaluates the deterministic intent grammar and bounded direct answers
//! against the numbered corpus. It does not call a model, inspect the desktop,
//! or execute actions.

use anyhow::{Context, Result, bail, ensure};
use sage_core::{features, intent};
use serde::Serialize;
use std::{collections::BTreeMap, env, fs, path::PathBuf, time::Instant};

#[derive(Debug, Clone, Serialize)]
struct Row {
    number: u16,
    section: String,
    command: String,
    route: String,
    action_count: usize,
    actions: String,
    response: String,
    feature_schema_valid: Option<bool>,
    issue: String,
    route_eval_latency_us: u64,
}

#[derive(Debug, Clone, Serialize)]
struct Metrics {
    section: String,
    total_commands: usize,
    full_intent_compiled: usize,
    partial_intent_only: usize,
    direct_answers: usize,
    unsupported_by_deterministic_routes: usize,
    feature_schema_invalid: usize,
    route_test_success_count: usize,
    route_test_failure_count: usize,
    route_test_success_percent: f64,
    route_test_failure_percent: f64,
    command_accuracy_percent: Option<f64>,
    model_evaluation_count: usize,
    execution_attempt_count: usize,
    execution_success_percent: Option<f64>,
    execution_failure_percent: Option<f64>,
    deterministic_resolution_count: usize,
    deterministic_resolution_percent: f64,
    full_intent_coverage_percent: f64,
    route_latency_p50_us: u64,
    route_latency_p95_us: u64,
    route_latency_max_us: u64,
    route_decisions_under_500ms: usize,
    route_decisions_under_500ms_percent: f64,
}

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let input = PathBuf::from(
        args.next()
            .context("usage: intent_coverage <Commands.txt> <output-dir>")?,
    );
    let output = PathBuf::from(
        args.next()
            .context("usage: intent_coverage <Commands.txt> <output-dir>")?,
    );
    ensure!(args.next().is_none(), "unexpected extra arguments");

    let source =
        fs::read_to_string(&input).with_context(|| format!("reading {}", input.display()))?;
    let rows = parse_commands(&source)?;
    ensure!(
        rows.len() == 250,
        "expected 250 numbered commands, found {}",
        rows.len()
    );
    for (index, row) in rows.iter().enumerate() {
        ensure!(
            usize::from(row.number) == index + 1,
            "command numbering is not contiguous at {}",
            row.number
        );
    }
    ensure!(
        rows.iter().filter(|r| r.section == "BASIC").count() == 100,
        "BASIC heading must contain 100 commands"
    );
    ensure!(
        rows.iter().filter(|r| r.section == "MEDIUM").count() == 100,
        "MEDIUM heading must contain 100 commands"
    );
    ensure!(
        rows.iter().filter(|r| r.section == "HARD").count() == 50,
        "HARD heading must contain 50 commands"
    );

    let mut evaluated = Vec::with_capacity(rows.len());
    for row in rows {
        let route_started = Instant::now();
        let parsed = intent::compile(&row.command, &[])
            .map(|compiled| ("full_intent", compiled))
            .or_else(|| {
                intent::native_playback_request(&row.command)
                    .map(|partial| ("partial_intent", partial))
            });

        let (route, action_names, action_count, response, feature_schema_valid, issue) =
            match parsed {
                Some((route, compiled)) => {
                    let mut valid = true;
                    let mut first_error = String::new();
                    let mut names = Vec::with_capacity(compiled.steps.len());
                    for step in &compiled.steps {
                        names.push(step.action.kind().to_owned());
                        if let Err(error) = features::validate(&step.action) {
                            valid = false;
                            if first_error.is_empty() {
                                first_error = error.to_string();
                            }
                        }
                    }
                    let route = if valid {
                        route
                    } else {
                        "invalid_feature_schema"
                    };
                    (
                        route,
                        names.join(";"),
                        compiled.steps.len(),
                        String::new(),
                        Some(valid),
                        first_error,
                    )
                }
                None => match sage_core::direct_answers::answer(&row.command) {
                    Some(answer) => (
                        "direct_answer",
                        String::new(),
                        0,
                        answer,
                        None,
                        String::new(),
                    ),
                    None => (
                        "unsupported",
                        String::new(),
                        0,
                        String::new(),
                        None,
                        "no deterministic action or answer matched".to_owned(),
                    ),
                },
            };
        let route_eval_latency_us =
            route_started.elapsed().as_micros().min(u64::MAX as u128) as u64;
        evaluated.push(Row {
            number: row.number,
            section: row.section,
            command: row.command,
            route: route.to_owned(),
            action_count,
            actions: action_names,
            response,
            feature_schema_valid,
            issue,
            route_eval_latency_us,
        });
    }

    fs::create_dir_all(&output).with_context(|| format!("creating {}", output.display()))?;
    let mut sections = BTreeMap::new();
    for name in ["BASIC", "MEDIUM", "HARD", "COMBINED"] {
        let selected = if name == "COMBINED" {
            evaluated.iter().collect::<Vec<_>>()
        } else {
            evaluated
                .iter()
                .filter(|row| row.section == name)
                .collect::<Vec<_>>()
        };
        let metrics = summarize(name, &selected);
        let stem = name.to_ascii_lowercase();
        fs::write(output.join(format!("{stem}.csv")), csv(&selected))?;
        fs::write(
            output.join(format!("{stem}_metrics.json")),
            serde_json::to_vec_pretty(&metrics)?,
        )?;
        sections.insert(name.to_owned(), metrics);
    }
    fs::write(
        output.join("metrics.json"),
        serde_json::to_vec_pretty(&sections)?,
    )?;
    println!(
        "evaluated={} sections=BASIC:100,MEDIUM:100,HARD:50 output={}",
        evaluated.len(),
        output.display()
    );
    Ok(())
}

struct ParsedCommand {
    number: u16,
    section: String,
    command: String,
}

fn parse_commands(source: &str) -> Result<Vec<ParsedCommand>> {
    let mut section = String::new();
    let mut commands = Vec::new();
    for (line_index, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("===") && trimmed.ends_with("===") {
            section = trimmed
                .trim_matches('=')
                .trim()
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned();
            ensure!(
                ["BASIC", "MEDIUM", "HARD"].contains(&section.as_str()),
                "unknown section heading on line {}: {trimmed}",
                line_index + 1
            );
            continue;
        }
        let bytes = trimmed.as_bytes();
        if bytes.len() >= 5
            && bytes[..3].iter().all(u8::is_ascii_digit)
            && bytes[3] == b'.'
            && bytes[4].is_ascii_whitespace()
        {
            ensure!(
                !section.is_empty(),
                "numbered command before a section heading on line {}",
                line_index + 1
            );
            let number = trimmed[..3]
                .parse::<u16>()
                .with_context(|| format!("invalid command number on line {}", line_index + 1))?;
            let command = trimmed[5..].trim().to_owned();
            ensure!(
                !command.is_empty(),
                "empty command on line {}",
                line_index + 1
            );
            commands.push(ParsedCommand {
                number,
                section: section.clone(),
                command,
            });
        }
    }
    if commands.is_empty() {
        bail!("no numbered commands found");
    }
    Ok(commands)
}

fn summarize(section: &str, rows: &[&Row]) -> Metrics {
    let full = rows.iter().filter(|row| row.route == "full_intent").count();
    let partial = rows
        .iter()
        .filter(|row| row.route == "partial_intent")
        .count();
    let unsupported = rows.iter().filter(|row| row.route == "unsupported").count();
    let invalid = rows
        .iter()
        .filter(|row| row.route == "invalid_feature_schema")
        .count();
    let route_success = full
        + rows
            .iter()
            .filter(|row| row.route == "direct_answer")
            .count();
    let route_failure = rows.len().saturating_sub(route_success);
    let mut latencies = rows
        .iter()
        .map(|row| row.route_eval_latency_us)
        .collect::<Vec<_>>();
    latencies.sort_unstable();
    let percentile = |fraction: f64| {
        if latencies.is_empty() {
            0
        } else {
            let index = (latencies.len() as f64 * fraction).ceil() as usize - 1;
            latencies[index]
        }
    };
    let under_500ms = latencies
        .iter()
        .filter(|latency| **latency < 500_000)
        .count();
    Metrics {
        section: section.to_owned(),
        total_commands: rows.len(),
        full_intent_compiled: full,
        partial_intent_only: partial,
        direct_answers: rows
            .iter()
            .filter(|row| row.route == "direct_answer")
            .count(),
        unsupported_by_deterministic_routes: unsupported,
        feature_schema_invalid: invalid,
        route_test_success_count: route_success,
        route_test_failure_count: route_failure,
        route_test_success_percent: percent(route_success, rows.len()),
        route_test_failure_percent: percent(route_failure, rows.len()),
        command_accuracy_percent: None,
        model_evaluation_count: 0,
        execution_attempt_count: 0,
        execution_success_percent: None,
        execution_failure_percent: None,
        deterministic_resolution_count: full
            + rows
                .iter()
                .filter(|row| row.route == "direct_answer")
                .count(),
        deterministic_resolution_percent: percent(
            full + rows
                .iter()
                .filter(|row| row.route == "direct_answer")
                .count(),
            rows.len(),
        ),
        full_intent_coverage_percent: percent(full, rows.len()),
        route_latency_p50_us: percentile(0.50),
        route_latency_p95_us: percentile(0.95),
        route_latency_max_us: latencies.last().copied().unwrap_or_default(),
        route_decisions_under_500ms: under_500ms,
        route_decisions_under_500ms_percent: percent(under_500ms, rows.len()),
    }
}

fn percent(count: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        (count as f64 * 100.0 / total as f64 * 100.0).round() / 100.0
    }
}

fn csv(rows: &[&Row]) -> String {
    let mut output = String::from(
        "number,section,command,route,action_count,actions,response,feature_schema_valid,issue,route_eval_latency_us\n",
    );
    for row in rows {
        let fields = [
            row.number.to_string(),
            row.section.clone(),
            row.command.clone(),
            row.route.clone(),
            row.action_count.to_string(),
            row.actions.clone(),
            row.response.clone(),
            row.feature_schema_valid
                .map_or_else(String::new, |valid| valid.to_string()),
            row.issue.clone(),
            row.route_eval_latency_us.to_string(),
        ];
        output.push_str(
            &fields
                .iter()
                .map(|field| csv_field(field))
                .collect::<Vec<_>>()
                .join(","),
        );
        output.push('\n');
    }
    output
}

fn csv_field(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}
