//! One request through an explicitly selected local planner, optionally replaying
//! supplied fixture context. No task actions or provider fallback are performed.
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
    let mut context_json = None;
    let mut response_json = None;
    let mut discover_tools = false;
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--request-json" => {
                request_json = Some(
                    arguments
                        .next()
                        .context("--request-json needs an output path")?,
                );
            }
            "--context-json" => {
                context_json = Some(
                    arguments
                        .next()
                        .context("--context-json needs a fixture path")?,
                );
            }
            "--response-json" => {
                response_json = Some(
                    arguments
                        .next()
                        .context("--response-json needs an output path")?,
                );
            }
            "--discover-tools" => discover_tools = true,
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
        user_clarifications: Vec::new(),
        destination: None,
    };
    let context = if let Some(path) = context_json {
        let bytes = std::fs::read(path)?;
        ensure!(
            bytes.len() <= 256 * 1024,
            "Fixture context exceeds the input bound"
        );
        let supplied: TurnContext = serde_json::from_slice(&bytes)?;
        ensure!(
            supplied.planning.user_request == context.planning.user_request,
            "Supplied context belongs to a different request"
        );
        ensure!(
            !supplied.planning.task_id.is_nil(),
            "Fixture task ID is invalid"
        );
        supplied
    } else {
        context
    };
    let provider = OpenAIResponsesProvider::configured(
        SecretBytes::new(Vec::new()),
        model,
        "http://127.0.0.1:11434/api/chat",
    )?;
    let full_context = context;
    let mut selection = None;
    let mut rounds = 0;
    let mut request_index = 0;
    let mut argument_retries = 0;
    let mut feedback = None;
    loop {
        let mut context = full_context.clone();
        let catalog = if discover_tools {
            sage_core::tool_discovery::apply(
                &mut context.planning,
                selection.as_ref(),
                rounds,
                false,
                provider.tool_schema_limit(),
            )?
        } else {
            None
        };
        if let Some(feedback) = &feedback {
            context.planning.untrusted_context.push(UntrustedContext {
                source: "planner_argument_feedback".into(),
                content: serde_json::to_string(feedback)?,
            });
            context.planning.trusted_constraints.push(sage_core::model_arguments::CORRECTION_GUIDANCE.into());
        }
        let body = provider.data_release_payload(&context)?;
        if let Some(path) = &request_json {
            std::fs::write(path, &body)?;
            println!("Saved synthetic planner payload to {path}; no model call or action occurred");
            return Ok(());
        }
        let response_path = response_json.as_ref().map(|path| {
            let path = std::path::PathBuf::from(path);
            if request_index == 0 {
                path
            } else {
                path.with_extension(format!("turn-{request_index}.json"))
            }
        });
        if let Some(path) = &response_path {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path.with_extension("request.json"))?
                .write_all(&body)?;
        }
        println!(
            "route=local_model tool_selection_rounds={rounds} argument_retries={argument_retries} request_index={request_index}"
        );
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
        if let Some(path) = response_path {
            use std::io::Write;
            // Each metadata turn retains its own raw response without overwriting evidence.
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)?
                .write_all(&response)?;
        }
        request_index += 1;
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
        let turn = match provider.decode_response(&serde_json::to_vec(&response)?, &context) {
            Ok(turn) => turn,
            Err(sage_core::CoreError::ModelArguments(next))
                if discover_tools
                    && argument_retries < sage_core::model_arguments::MAX_ARGUMENT_RETRIES =>
            {
                next.validate()?;
                println!("Argument proposal rejected before admission: {next}");
                feedback = Some(next);
                argument_retries += 1;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        feedback = None;
        if let sage_core::model::ModelTurn::Actions(graph) = &turn {
            for node in &graph.nodes {
                sage_core::features::validate(&node.proposal.action)?;
            }
        }
        if let sage_core::model::ModelTurn::Answer(answer) = &turn {
            sage_core::model::reject_action_request_echo(&context.planning.user_request, answer)?;
        }
        println!("Parsed model turn (unexecuted): {turn:?}");
        if let sage_core::model::ModelTurn::ToolSelection(next) = turn
            && discover_tools
        {
                let next = catalog.context("No catalog was offered")?.accept(next)?;
                ensure!(
                    selection.as_ref() != Some(&next),
                    "Repeated tool schema selection"
                );
                selection = Some(next);
                rounds += 1;
                continue;
        }
        break;
    }
    Ok(())
}
