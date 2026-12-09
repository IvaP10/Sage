//! Model-provider adapter for the isolated, signed-package Qwen worker.
//! Core still treats every generated turn as an untrusted proposal.

use std::path::PathBuf;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use sage_inference_protocol::MAX_QWEN35_GENERATION_TOKENS;
use tokio::sync::mpsc;

use crate::{
    CoreError, CoreResult,
    inference_worker_process::{LoadedQwen35CandidateWorker, Qwen35VisualInput},
    local_evidence::LocalEvidence,
    model::{
        LocalImage, ModelProvider, ModelRole, ModelTurn, PlanningContext, ProviderDescriptor, ReplanContext,
        TurnContext, UntrustedContext,
    },
    qwen_prompt::{
        FixedOperation, MAX_LOCAL_CHAT_BASIS_BYTES, MAX_LOCAL_CHAT_RESPONSE_BYTES, TextPlannerPrompt,
        format_signed_local_turn_prompt, format_turn_prompt, signed_local_chat_prompts,
    },
};

const MAX_REPLAN_OBSERVATION_BYTES: usize = 16 * 1024;
const LOCAL_ROUTE_TOKENS: u16 = 32;
const FIXED_OPERATION_TOKENS: u16 = 32;
const VISUAL_EVIDENCE_OUTPUT_TOKENS: u16 = 416;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatRoute {
    needs_tools: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatAnswer {
    basis: String,
    response: String,
}

/// A one-generation-at-a-time local planner backed by Sage's restricted worker.
///
/// Dropping an in-flight generation drops the owned worker process. The
/// provider then fails closed until its caller verifies and loads a fresh
/// worker; it never leaves detached model work running after cancellation.
pub struct IsolatedQwen35WorkerProvider {
    worker: Mutex<Option<LoadedQwen35CandidateWorker>>,
    generation_active: AtomicBool,
    saved: Option<(PathBuf, String)>,
    vision: bool,
}

impl IsolatedQwen35WorkerProvider {
    /// Construct the adapter from a worker whose package and candidate-load
    /// receipts have already been validated by Core.
    pub fn new(worker: LoadedQwen35CandidateWorker) -> Self {
        let vision = worker.supports_visual_evidence();
        Self {
            worker: Mutex::new(Some(worker)),
            generation_active: AtomicBool::new(false),
            saved: None,
            vision,
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn saved(
        directory: PathBuf,
        manifest_sha256: String,
        worker: Option<LoadedQwen35CandidateWorker>,
        vision: bool,
    ) -> Self {
        Self {
            worker: Mutex::new(worker),
            generation_active: AtomicBool::new(false),
            saved: Some((directory, manifest_sha256)),
            vision,
        }
    }

    async fn generate_turn(
        &self,
        context: TurnContext,
        updates: Option<mpsc::Sender<String>>,
        image: Option<&LocalImage>,
    ) -> CoreResult<ModelTurn> {
        let local_text = image.is_none() && self.saved.is_some();
        let evidence = if local_text {
            LocalEvidence::for_context(&context)
        } else {
            None
        };
        let fixed_operation = if local_text && evidence.is_none() {
            FixedOperation::for_context(&context)?
        } else {
            None
        };
        let chat_prompts = if local_text && evidence.is_none() && fixed_operation.is_none() {
            signed_local_chat_prompts(&context)?
        } else {
            None
        };
        if self
            .generation_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(CoreError::Busy(
                "The isolated Qwen generation lane is already occupied".into(),
            ));
        }
        let _active = ActiveGenerationLease(&self.generation_active);
        let worker = self
            .worker
            .lock()
            .map_err(|_| CoreError::Busy("The isolated Qwen worker state is unavailable".into()))?
            .take();
        let worker = match worker {
            Some(loaded) => loaded,
            None => {
                #[cfg(target_os = "macos")]
                if let Some((directory, manifest_sha256)) = &self.saved {
                    crate::inference_worker_process::load_signed_qwen35_package_directory(
                        directory.clone(),
                        Some(manifest_sha256),
                    )
                    .await
                    .map_err(|error| {
                        CoreError::Model(format!(
                            "Sage could not load the saved local model. {error:#}"
                        ))
                    })?
                } else {
                    return Err(CoreError::Model(
                        "The isolated Qwen worker was retired. Reload its package.".into(),
                    ));
                }
                #[cfg(not(target_os = "macos"))]
                return Err(CoreError::Model(
                    "The isolated Qwen worker was retired. Reload its package.".into(),
                ));
            }
        };

        let (worker, chat) = if let Some((route, answer)) = chat_prompts {
            let (worker, output) = run_prompt(worker, &route, LOCAL_ROUTE_TOKENS, None).await?;
            let invalid = || CoreError::Model("The local model could not route this request.".into());
            let ModelTurn::Answer(output) = crate::model::parse_turn(&output, context.planning.task_id)? else {
                return Err(invalid());
            };
            let route: ChatRoute = serde_json::from_str(&output).map_err(|_| invalid())?;
            (worker, (!route.needs_tools).then_some(answer))
        } else {
            (worker, None)
        };
        let answer_only = chat.is_some();
        let generated_prompt;
        let prompt = if let Some(operation) = &fixed_operation {
            &operation.prompt
        } else {
            generated_prompt = match chat {
                Some(prompt) => prompt,
                None if image.is_some() || self.saved.is_some() => format_signed_local_turn_prompt(&context)?,
                None => format_turn_prompt(&context)?,
            };
            &generated_prompt
        };
        let (worker, output) = if let Some(image) = image {
            worker.generate_visual_evidence(
                &prompt.system_message, &prompt.user_message, &prompt.output_schema,
                VISUAL_EVIDENCE_OUTPUT_TOKENS,
                Qwen35VisualInput { shape: image.shape, pixels: &image.pixels },
            ).await.map_err(worker_generation_failed)?
        } else if fixed_operation.is_some() {
            run_prompt(worker, prompt, FIXED_OPERATION_TOKENS, None).await?
        } else {
            let maximum_tokens = evidence.and_then(LocalEvidence::token_limit)
                .unwrap_or(MAX_QWEN35_GENERATION_TOKENS);
            run_prompt(worker, prompt, maximum_tokens, updates).await?
        };
        *self.worker.lock().map_err(|_| {
            CoreError::Busy("The isolated Qwen worker state is unavailable".into())
        })? = Some(worker);

        let turn = crate::model::parse_turn(&output, context.planning.task_id)?;
        if let Some(operation) = fixed_operation {
            let ModelTurn::Answer(record) = turn else {
                return Err(CoreError::Model(
                    "The local model omitted its operation decision.".into(),
                ));
            };
            return operation.reply(&record, context.planning.task_id);
        }
        if let Some(evidence) = evidence {
            let ModelTurn::Answer(record) = turn else {
                return Err(CoreError::Model(
                    "The local model did not return an evidence record.".into(),
                ));
            };
            return evidence.answer(&context, record);
        }
        if answer_only {
            let invalid = || CoreError::Model("The conversational turn did not return an answer.".into());
            let ModelTurn::Answer(output) = turn else { return Err(invalid()); };
            let answer: ChatAnswer = serde_json::from_str(&output).map_err(|_| invalid())?;
            if answer.basis.trim().is_empty()
                || answer.basis.len() > MAX_LOCAL_CHAT_BASIS_BYTES
                || answer.response.trim().is_empty()
                || answer.response.len() > MAX_LOCAL_CHAT_RESPONSE_BYTES
            {
                return Err(invalid());
            }
            return Ok(ModelTurn::Answer(answer.response.trim().to_owned()));
        }
        Ok(turn)
    }
}

async fn run_prompt(
    worker: LoadedQwen35CandidateWorker,
    prompt: &TextPlannerPrompt,
    maximum_new_tokens: u16,
    updates: Option<mpsc::Sender<String>>,
) -> CoreResult<(LoadedQwen35CandidateWorker, String)> {
    worker
        .generate_planner_json_with_previews(
            &prompt.system_message,
            &prompt.user_message,
            &prompt.output_schema,
            maximum_new_tokens,
            move |preview| {
                if let Some(sender) = &updates {
                    let _ = sender.try_send(preview.to_owned());
                }
            },
        )
        .await
        .map_err(worker_generation_failed)
}

fn worker_generation_failed(error: anyhow::Error) -> CoreError {
    tracing::warn!(%error, "isolated Qwen generation failed; retiring its worker");
    CoreError::Model("Sage could not complete local model generation.".into())
}

struct ActiveGenerationLease<'a>(&'a AtomicBool);

impl Drop for ActiveGenerationLease<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[async_trait]
impl ModelProvider for IsolatedQwen35WorkerProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        let saved = self.saved.is_some();
        let mut roles = vec![ModelRole::Reasoning];
        if self.vision {
            roles.push(ModelRole::Vision);
        }
        ProviderDescriptor {
            id: if saved {
                "sage-local-qwen35"
            } else {
                "sage-qwen35-isolated-candidate"
            }
            .into(),
            display_name: if saved {
                "Sage Local · Qwen3.5"
            } else {
                "Sage isolated Qwen3.5 candidate"
            }
            .into(),
            local: true,
            roles,
        }
    }

    fn tool_schema_limit(&self) -> Option<usize> {
        self.saved.is_some().then_some(6)
    }

    async fn create_plan(
        &self,
        context: PlanningContext,
    ) -> CoreResult<crate::domain::ActionGraph> {
        match self
            .generate_turn(
                TurnContext {
                    planning: context,
                    results: Vec::new(),
                    previous_calls: Vec::new(),
                    user_clarifications: Vec::new(),
                    destination: None,
                },
                None,
                None,
            )
            .await?
        {
            ModelTurn::Actions(graph) => Ok(graph),
            ModelTurn::Answer(_)
            | ModelTurn::Skills(_)
            | ModelTurn::SkillDraft(_)
            | ModelTurn::ToolSelection(_) => Err(CoreError::Model(
                "The local Qwen planner returned an answer where a plan was required".into(),
            )),
        }
    }

    async fn replan(&self, context: ReplanContext) -> CoreResult<crate::domain::ActionGraph> {
        let planning = replan_planning_context(&context)?;
        let results = context
            .task
            .tool_results
            .iter()
            .rev()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        match self
            .generate_turn(
                TurnContext {
                    planning,
                    results,
                    previous_calls: crate::model::previous_tool_calls(&context.task)?,
                    user_clarifications: Vec::new(),
                    destination: None,
                },
                None,
                None,
            )
            .await?
        {
            ModelTurn::Actions(graph) => Ok(graph),
            ModelTurn::Answer(_)
            | ModelTurn::Skills(_)
            | ModelTurn::SkillDraft(_)
            | ModelTurn::ToolSelection(_) => Err(CoreError::Model(
                "The local Qwen planner returned an answer where a replacement plan was required"
                    .into(),
            )),
        }
    }

    async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
        self.generate_turn(context, None, None).await
    }

    async fn next_visual_turn(&self, context: TurnContext, image: &LocalImage) -> CoreResult<ModelTurn> {
        if !self.vision || context.destination.is_some() || !context.planning.available_tools.is_empty() {
            return Err(CoreError::Model("A signed local vision model is required for this diagram.".into()));
        }
        self.generate_turn(context, None, Some(image)).await
    }

    async fn next_turn_stream(
        &self,
        context: TurnContext,
        updates: mpsc::Sender<String>,
    ) -> CoreResult<ModelTurn> {
        self.generate_turn(context, Some(updates), None).await
    }

    fn data_destination(&self) -> CoreResult<Option<String>> {
        Ok(None)
    }
}

fn replan_planning_context(context: &ReplanContext) -> CoreResult<PlanningContext> {
    let mut planning = context.planning.clone().ok_or_else(|| {
        CoreError::Model("Replanning requires a fresh broker-built planning context".into())
    })?;
    if planning.task_id != context.task.id || context.failed_action_id.is_nil() {
        return Err(CoreError::Model(
            "Replanning identity does not match its task and failed action".into(),
        ));
    }
    let failure = serde_json::to_string(&context.observation)
        .map_err(|_| CoreError::Model("Failed observation could not be encoded".into()))?;
    if failure.len() > MAX_REPLAN_OBSERVATION_BYTES {
        return Err(CoreError::Model(
            "Failed observation exceeds the bounded replan context".into(),
        ));
    }
    planning.untrusted_context.push(UntrustedContext {
        source: format!("failed_action_observation:{}", context.failed_action_id),
        content: failure,
    });
    Ok(planning)
}

#[cfg(test)]
mod tests {
    use super::replan_planning_context;
    use crate::model::{PlanningContext, ReplanContext};
    use uuid::Uuid;

    #[test]
    fn replan_binds_fresh_task_identity_and_marks_failure_observation_untrusted() {
        let task_id = Uuid::from_u128(7);
        let failed_action_id = Uuid::from_u128(8);
        let mut task = crate::domain::Task::new("Inspect a file");
        task.id = task_id;
        let context = ReplanContext {
            task,
            failed_action_id,
            observation: serde_json::json!({"status":"changed"}),
            attempt: 1,
            planning: Some(PlanningContext {
                task_id,
                user_request: "Inspect a file".into(),
                current_state: serde_json::Value::Null,
                available_tools: Vec::new(),
                trusted_constraints: Vec::new(),
                untrusted_context: Vec::new(),
            }),
        };

        let planning = replan_planning_context(&context).unwrap();

        assert_eq!(planning.task_id, task_id);
        assert_eq!(planning.untrusted_context.len(), 1);
        assert_eq!(
            planning.untrusted_context[0].source,
            format!("failed_action_observation:{failed_action_id}")
        );
        assert_eq!(
            planning.untrusted_context[0].content,
            r#"{"status":"changed"}"#
        );
    }

    #[test]
    fn replan_rejects_missing_or_mismatched_current_planning_context() {
        let mut task = crate::domain::Task::new("Inspect");
        task.id = Uuid::from_u128(7);
        let mut context = ReplanContext {
            task,
            failed_action_id: Uuid::from_u128(8),
            observation: serde_json::Value::Null,
            attempt: 1,
            planning: None,
        };
        assert!(replan_planning_context(&context).is_err());

        context.planning = Some(PlanningContext {
            task_id: Uuid::from_u128(9),
            user_request: "Inspect".into(),
            current_state: serde_json::Value::Null,
            available_tools: Vec::new(),
            trusted_constraints: Vec::new(),
            untrusted_context: Vec::new(),
        });
        assert!(replan_planning_context(&context).is_err());
    }
}
