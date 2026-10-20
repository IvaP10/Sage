//! One real, synthetic planner request to the explicitly selected local model.
//! No app/page inspection, files, task execution or fallback is performed.
use anyhow::{Context, Result, ensure};
use sage_core::{
    model::{ModelProvider, PlanningContext, TurnContext},
    openai_provider::OpenAIResponsesProvider,
    secrets::SecretBytes,
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[tokio::main]
async fn main() -> Result<()> {
    let request = std::env::args()
        .nth(1)
        .context("Supply one synthetic request")?;
    let context = TurnContext {
        planning: PlanningContext {
            task_id: Uuid::new_v4(),
            user_request: request,
            current_state: json!({"remaining_steps":8,"interaction_mode":"assist","browser_paired":true}),
            available_tools: sage_core::features::descriptors(),
            trusted_constraints: vec![
                "The paired browser page has not been read. Inspect it before answering questions about its title, text or controls. Do not invent observations.".into(),
            ],
            untrusted_context: Vec::new(),
        },
        results: Vec::new(),
        destination: None,
    };
    let provider = OpenAIResponsesProvider::configured(
        SecretBytes::new(Vec::new()),
        "sage-small".into(),
        "http://127.0.0.1:11434/api/chat",
    )?;
    let body = provider.data_release_payload(&context)?;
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
    let turn = sage_core::model::parse_turn(content, context.planning.task_id)?;
    println!("Validated planner turn: {turn:?}");
    Ok(())
}
