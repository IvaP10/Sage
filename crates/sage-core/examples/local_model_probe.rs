//! One synthetic request through Sage's model-free intent compiler or explicitly
//! selected local planner. No app/page inspection, files, task execution or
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
    let model = arguments.next().unwrap_or_else(|| "sage-small".into());
    let task_id = Uuid::new_v4();
    let local_intent = sage_core::intent::compile(&request, &[])
        .map(|intent| (intent, "deterministic_intent"))
        .or_else(|| {
            sage_core::intent::native_playback_request(&request)
                .map(|intent| (intent, "deterministic_partial_intent"))
        });
    if let Some((intent, route)) = local_intent {
        let graph = intent.graph(task_id, request.clone());
        graph.validate(task_id).map_err(anyhow::Error::msg)?;
        for node in &graph.nodes {
            sage_core::features::validate(&node.proposal.action)?;
        }
        println!("route={route} action_count={}", graph.nodes.len());
        println!("Compiled intent: {graph:?}");
        return Ok(());
    }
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
                "browser_paired": true,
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
        destination: None,
    };
    let provider = OpenAIResponsesProvider::configured(
        SecretBytes::new(Vec::new()),
        model,
        "http://127.0.0.1:11434/api/chat",
    )?;
    let body = provider.data_release_payload(&context)?;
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
    let turn = sage_core::model::parse_turn(content, context.planning.task_id)?;
    let turn = sage_core::model::guard_browser_plan(&context.planning.user_request, turn);
    if let sage_core::model::ModelTurn::Answer(answer) = &turn {
        sage_core::model::reject_action_request_echo(&context.planning.user_request, answer)?;
    }
    let effective = match &turn {
        sage_core::model::ModelTurn::Answer(answer) => json!({
            "goal": context.planning.user_request,
            "answer": sage_core::model::normalize_safe_action_deferral(answer)
                .unwrap_or_else(|| answer.clone()),
            "actions": []
        }),
        sage_core::model::ModelTurn::Actions(_) => serde_json::from_str(content)
            .context("Parsed action turn could not be serialized as a JSON response")?,
    };
    println!(
        "effective_response_json={}",
        serde_json::to_string(&effective)?
    );
    ensure!(
        !matches!(&turn, sage_core::model::ModelTurn::Answer(answer)
            if context.planning.available_tools.iter().any(|tool| tool.name == answer.trim())),
        "The model returned a tool name without a structured action; no task was executed"
    );
    println!("Parsed model turn: {turn:?}");
    Ok(())
}
