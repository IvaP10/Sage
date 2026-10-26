//! One synthetic request through an explicitly selected local planner. No app/page inspection, files, task execution or
//! fallback is performed.
use anyhow::{Context, Result, ensure};
use sage_core::{
    interaction_mode::InteractionMode,
    model::{ModelProvider, PlanningContext, TurnContext, UntrustedContext},
    openai_provider::OpenAIResponsesProvider,
    secrets::SecretBytes,
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[tokio::main]
async fn main() -> Result<()> {
    let mut arguments = std::env::args().skip(1);
    let request = arguments.next().context("Supply one synthetic request")?;
    let model = arguments
        .next()
        .context("Supply an explicit installed local model ID")?;
    let mut request_json = None;
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--request-json" => {
                request_json = Some(
                    arguments
                        .next()
                        .context("--request-json needs an output path")?,
                );
            }
            _ => anyhow::bail!("Unexpected probe option: {argument}"),
        }
    }
    let task_id = Uuid::new_v4();
    let available_tools = sage_core::features::descriptors();
    let trusted_constraints =
        sage_core::context::planner_constraints(&available_tools, InteractionMode::Assist);
    let context = TurnContext {
        planning: PlanningContext {
            task_id,
            user_request: request,
            current_state: json!({
                "conversation_id": null,
                "background": false,
                "recovery": false,
                "remaining_steps": 8,
                "plan_progress": {"verified": 0, "failed_or_skipped": 0, "pending": 0, "uncertain": 0},
                "browser_paired": false,
                "paired_page_observed": false,
                "system_clock": sage_core::context::system_clock_state()
            }),
            available_tools,
            trusted_constraints,
            untrusted_context: vec![
                UntrustedContext {
                    source: "authorized_file_roots".into(),
                    content: r#"{"roots":[],"unavailable":true,"reason":"No current task scope"}"#
                        .into(),
                },
                UntrustedContext {
                    source: "personalization_hints".into(),
                    content: r#"{"interaction_mode":"assist"}"#.into(),
                },
            ],
        },
        results: Vec::new(),
        previous_calls: Vec::new(),
        destination: None,
    };
    let provider = OpenAIResponsesProvider::configured(
        SecretBytes::new(Vec::new()),
        model,
        "http://127.0.0.1:11434/api/chat",
    )?;
    let body = provider.data_release_payload(&context)?;
    if let Some(path) = request_json {
        std::fs::write(&path, &body)?;
        println!("Saved synthetic planner payload to {path}; no model call or action occurred");
        return Ok(());
    }
    println!("route=local_model");
    let started = Instant::now();
    let response = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(90))
        .build()?
        .post("http://127.0.0.1:11434/api/chat")
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    ensure!(
        response.len() <= 512 * 1024,
        "Response exceeded the probe bound"
    );
    let response: Value = serde_json::from_slice(&response)?;
    let content = response["message"]["content"]
        .as_str()
        .context("No model content")?;
    println!(
        "elapsed_ms={} prompt_tokens={} output_tokens={} done_reason={}",
        started.elapsed().as_millis(),
        response["prompt_eval_count"],
        response["eval_count"],
        response["done_reason"]
    );
    println!("{content}");
    ensure!(
        response["done"] == true && response["done_reason"] == "stop",
        "Incomplete model generation"
    );
    let turn = provider.decode_response(&serde_json::to_vec(&response)?, &context)?;
    if let sage_core::model::ModelTurn::Answer(answer) = &turn {
        sage_core::model::reject_action_request_echo(&context.planning.user_request, answer)?;
    }
    println!("Parsed model turn: {turn:?}");
    Ok(())
}
