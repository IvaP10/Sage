use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

use crate::domain::{ActionGraph, Task};
use crate::error::{CoreError, CoreResult};

pub(crate) const MAX_TURN_BYTES: usize = 256 * 1024;
const MAX_ANSWER_BYTES: usize = 64 * 1024;
pub(crate) const MAX_READ_BATCH: usize = 8;
pub(crate) const MAX_PLAN_ACTIONS: usize = 32;
pub(crate) const INDEPENDENT_READ_TOOLS: &[&str] =
    sage_inference_protocol::QWEN35_INDEPENDENT_READ_TOOL_KINDS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRole {
    Reasoning,
    Vision,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderDescriptor {
    pub id: String,
    pub display_name: String,
    pub local: bool,
    pub roles: Vec<ModelRole>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanningContext {
    pub task_id: uuid::Uuid,
    pub user_request: String,
    pub current_state: serde_json::Value,
    pub available_tools: Vec<ToolDescriptor>,
    pub trusted_constraints: Vec<String>,
    pub untrusted_context: Vec<UntrustedContext>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplanContext {
    pub task: Task,
    pub failed_action_id: uuid::Uuid,
    pub observation: serde_json::Value,
    pub attempt: u32,
    #[serde(default)]
    pub planning: Option<PlanningContext>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UntrustedContext {
    pub source: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDescriptor {
    pub name: String,
    pub version: String,
    pub input_schema: serde_json::Value,
    pub output_schema: serde_json::Value,
    pub risk: String,
    pub required_capabilities: Vec<String>,
    pub supported_platforms: Vec<String>,
    pub requires_confirmation: bool,
    pub executor: String,
    pub timeout_ms: u64,
    pub verification_strategy: String,
}

#[derive(Debug, Clone)]
pub enum ModelTurn {
    Answer(String),
    Actions(ActionGraph),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnContext {
    pub planning: PlanningContext,
    pub results: Vec<crate::contracts::ToolResult>,
    pub destination: Option<String>,
}

#[async_trait]
pub trait ModelProvider: Send + Sync {
    fn descriptor(&self) -> ProviderDescriptor;
    async fn create_plan(&self, context: PlanningContext) -> CoreResult<ActionGraph>;
    async fn replan(&self, context: ReplanContext) -> CoreResult<ActionGraph>;

    /// Bytes that will be released to a remote provider for this turn. Remote
    /// providers override this with their exact request body so the approval
    /// digest covers the same payload sent on the wire.
    fn data_release_payload(&self, context: &TurnContext) -> CoreResult<Vec<u8>> {
        Ok(serde_json::to_vec(context)?)
    }

    /// A nonempty destination is data-release scoped by the broker.
    fn data_destination(&self) -> CoreResult<Option<String>> {
        Ok(None)
    }

    async fn next_turn(&self, context: TurnContext) -> CoreResult<ModelTurn> {
        if context.results.is_empty() {
            self.create_plan(context.planning)
                .await
                .map(ModelTurn::Actions)
        } else {
            Ok(ModelTurn::Answer(
                context
                    .results
                    .iter()
                    .map(|r| r.summary.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ))
        }
    }

    async fn next_turn_stream(
        &self,
        context: TurnContext,
        _updates: tokio::sync::mpsc::Sender<String>,
    ) -> CoreResult<ModelTurn> {
        self.next_turn(context).await
    }

    /// Run the already approved external request. Remote providers must
    /// consume these exact bytes; the default rejects remote providers that
    /// have not implemented that contract.
    async fn next_turn_stream_with_release_payload(
        &self,
        context: TurnContext,
        updates: tokio::sync::mpsc::Sender<String>,
        _approved_payload: Vec<u8>,
    ) -> CoreResult<ModelTurn> {
        if self.data_destination()?.is_some() {
            return Err(CoreError::Model(
                "Remote provider does not consume Core-approved request bytes".into(),
            ));
        }
        self.next_turn_stream(context, updates).await
    }
}

#[derive(Debug, Default)]
pub struct UnconfiguredModelProvider;

#[async_trait]
impl ModelProvider for UnconfiguredModelProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "unconfigured".into(),
            display_name: "No model connected".into(),
            local: true,
            roles: vec![ModelRole::Reasoning],
        }
    }

    async fn create_plan(&self, _context: PlanningContext) -> CoreResult<ActionGraph> {
        Err(CoreError::Model(
            "No model is connected for this request. Connect your on-device LLM in Settings."
                .into(),
        ))
    }

    async fn replan(&self, _context: ReplanContext) -> CoreResult<ActionGraph> {
        Err(CoreError::Model(
            "No model is connected to plan the next step. Connect your on-device LLM in Settings."
                .into(),
        ))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftPlan {
    goal: String,
    answer: String,
    actions: Vec<DraftAction>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftAction {
    kind: String,
    payload: serde_json::Value,
    /// Array indices are ordering proposals only. Core assigns every live ID.
    /// Omission is accepted solely for the former single-action/read format.
    #[serde(default, deserialize_with = "deserialize_dependencies")]
    depends_on: Option<Vec<usize>>,
}

fn deserialize_dependencies<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<usize>>, D::Error> {
    Vec::<usize>::deserialize(deserializer).map(Some)
}

/// Closed structured-output schema for Sage's untrusted local planner.
pub fn draft_schema() -> serde_json::Value {
    draft_schema_for_tools(None)
}

/// Describe only the tools admitted for this turn. Availability is still
/// checked independently again by the broker before any action executes.
pub fn turn_schema(tools: &[ToolDescriptor]) -> serde_json::Value {
    draft_schema_for_tools(Some(tools))
}

fn draft_schema_for_tools(tools: Option<&[ToolDescriptor]>) -> serde_json::Value {
    let variants=crate::features::manifests().into_iter().filter(|feature|feature.enabled).map(|feature|serde_json::json!({
        "type":"object","additionalProperties":false,"required":["kind","payload","depends_on"],
        "properties":{"kind":{"type":"string","enum":[feature.id]},"payload":feature.input_schema,
            "depends_on":{"type":"array","maxItems":MAX_PLAN_ACTIONS-1,"items":{"type":"integer","minimum":0,"maximum":MAX_PLAN_ACTIONS-1}}}
    })).filter(|variant| tools.is_none_or(|tools| tools.iter().any(|tool| Some(tool.name.as_str()) == variant["properties"]["kind"]["enum"][0].as_str()))).collect::<Vec<_>>();
    let actions = if variants.is_empty() {
        serde_json::json!({"type":"array","maxItems":0,"items":{"type":"string"}})
    } else {
        serde_json::json!({"type":"array","maxItems":MAX_PLAN_ACTIONS,"items":{"anyOf":variants}})
    };
    serde_json::json!({"type":"object","additionalProperties":false,"required":["goal","answer","actions"],
        "properties":{"goal":{"type":"string","minLength":1,"maxLength":4096},"answer":{"type":"string","maxLength":MAX_ANSWER_BYTES},
            "actions":actions}})
}

/// Decode one bounded planner turn and assign Sage-owned identities and provenance.
pub fn parse_turn(content: &str, task_id: Uuid) -> CoreResult<ModelTurn> {
    if task_id.is_nil() {
        return Err(CoreError::Model(
            "Structured model task identity is invalid".into(),
        ));
    }
    draft_to_turn(parse_draft(content)?, task_id)
}

/// Validate a complete planner turn against the same closed schema and
/// action-graph rules as `parse_turn`, without attaching it to a live task.
/// Constrained decoding uses this before admitting the model end token.
pub fn validate_turn_json(content: &str) -> CoreResult<()> {
    let draft = parse_draft(content)?;
    validate_draft_shape(&draft)?;
    if draft.actions.is_empty() {
        return Ok(());
    }
    let proposal_ids = (0..draft.actions.len())
        .map(|index| Uuid::from_u128(index as u128 + 2))
        .collect();
    draft_to_graph_with_ids(draft, Uuid::from_u128(1), proposal_ids).map(|_| ())
}

fn parse_draft(content: &str) -> CoreResult<DraftPlan> {
    if content.len() > MAX_TURN_BYTES {
        return Err(CoreError::Model(
            "Structured model response exceeds its input bound".into(),
        ));
    }
    serde_json::from_str(content)
        .map_err(|_| CoreError::Model("Malformed structured model response".into()))
}

fn draft_to_turn(draft: DraftPlan, task_id: Uuid) -> CoreResult<ModelTurn> {
    validate_draft_shape(&draft)?;
    if draft.actions.is_empty() {
        return Ok(ModelTurn::Answer(draft.answer));
    }
    draft_to_graph(draft, task_id).map(ModelTurn::Actions)
}

fn validate_draft_shape(draft: &DraftPlan) -> CoreResult<()> {
    if draft.goal.trim().is_empty() || draft.goal.len() > 4096 {
        return Err(CoreError::Model(
            "Model returned an invalid plan goal".into(),
        ));
    }
    if draft.actions.is_empty()
        && !draft.answer.trim().is_empty()
        && draft.answer.len() <= MAX_ANSWER_BYTES
    {
        return Ok(());
    }
    if draft.actions.is_empty()
        || draft.actions.len() > MAX_PLAN_ACTIONS
        || !draft.answer.is_empty()
    {
        return Err(CoreError::Model(
            "Expected one answer or a bounded action plan with an empty answer".into(),
        ));
    }
    let explicit = draft
        .actions
        .iter()
        .any(|action| action.depends_on.is_some());
    if explicit {
        for (index, action) in draft.actions.iter().enumerate() {
            let dependencies = action.depends_on.as_ref().ok_or_else(|| {
                CoreError::Model("Every action in a dependency plan must declare depends_on".into())
            })?;
            if dependencies.len() > index
                || dependencies.iter().any(|dependency| *dependency >= index)
                || dependencies.iter().collect::<BTreeSet<_>>().len() != dependencies.len()
            {
                return Err(CoreError::Model(
                    "Plan dependencies must be unique indices of earlier actions".into(),
                ));
            }
        }
    } else if draft.actions.len() > MAX_READ_BATCH
        || (draft.actions.len() > 1
            && draft
                .actions
                .iter()
                .any(|action| !INDEPENDENT_READ_TOOLS.contains(&action.kind.as_str())))
    {
        return Err(CoreError::Model("Legacy turns allow one action or up to eight independent reads; multi-step plans must declare dependencies".into()));
    }
    Ok(())
}

fn draft_to_graph(draft: DraftPlan, task_id: Uuid) -> CoreResult<ActionGraph> {
    let ids = (0..draft.actions.len()).map(|_| Uuid::new_v4()).collect();
    draft_to_graph_with_ids(draft, task_id, ids)
}

fn draft_to_graph_with_ids(
    draft: DraftPlan,
    task_id: Uuid,
    ids: Vec<Uuid>,
) -> CoreResult<ActionGraph> {
    if draft.goal.trim().is_empty() || draft.goal.len() > 4096 {
        return Err(CoreError::Model(
            "model returned an invalid plan goal".into(),
        ));
    }
    if draft.actions.is_empty()
        || draft.actions.len() > MAX_PLAN_ACTIONS
        || ids.len() != draft.actions.len()
        || ids.iter().any(Uuid::is_nil)
        || ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
    {
        return Err(CoreError::Model(
            "Planner action count or proposal identities are invalid".into(),
        ));
    }
    let mut nodes = Vec::with_capacity(draft.actions.len());
    for (index, mut draft_action) in draft.actions.into_iter().enumerate() {
        let depends_on = draft_action
            .depends_on
            .unwrap_or_default()
            .into_iter()
            .map(|dependency| {
                ids.get(dependency)
                    .copied()
                    .filter(|_| dependency < index)
                    .ok_or_else(|| {
                        CoreError::Model("Plan dependency is outside its earlier actions".into())
                    })
            })
            .collect::<CoreResult<BTreeSet<_>>>()?;
        let metadata = crate::plan_bindings::bind_draft(
            &draft_action.kind,
            &mut draft_action.payload,
            index,
            &ids,
            &depends_on,
        )?;
        let action = action_from_draft(draft_action.kind, draft_action.payload)?;
        crate::features::validate(&action).map_err(|_| {
            CoreError::Model("Model action does not satisfy an enabled feature schema".into())
        })?;
        // These placeholders are replaced by Core's action-specific target
        // resolver and verifier before policy, approval, or dispatch.
        let expected_outcome = crate::domain::ExpectedOutcome::ExternalSuccess {
            marker: "awaiting-broker-binding".into(),
        };
        let proposal = crate::domain::ActionProposal {
            id: ids[index],
            task_id,
            action,
            expected_outcome,
            target_resource: "broker-resolved".into(),
            provenance: crate::domain::Provenance::model(vec![task_id.to_string()]),
            metadata,
        };
        nodes.push(crate::domain::ActionNode {
            proposal,
            depends_on,
        });
    }
    let graph = ActionGraph {
        goal: draft.goal,
        nodes,
    };
    graph
        .validate(task_id)
        .map_err(|error| CoreError::Model(format!("model plan failed Sage validation: {error}")))?;
    Ok(graph)
}

fn action_from_draft(
    kind: String,
    payload: serde_json::Value,
) -> CoreResult<crate::domain::Action> {
    let mut object = payload
        .as_object()
        .cloned()
        .ok_or_else(|| CoreError::Model("model action payload must be an object".into()))?;
    if object.contains_key("type") {
        return Err(CoreError::Model(
            "Model action payload contains an unexpected type field".into(),
        ));
    }
    object.insert("type".into(), serde_json::Value::String(kind));
    serde_json::from_value(serde_json::Value::Object(object)).map_err(|_| {
        CoreError::Model("model returned an action payload that Sage does not recognize".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(actions: Vec<serde_json::Value>) -> String {
        serde_json::json!({"goal":"Run the requested sequence","answer":"","actions":actions})
            .to_string()
    }

    fn planned_read(dependencies: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"kind":"read_file","payload":{"path":"/tmp/input.txt","max_bytes":64},"depends_on":dependencies})
    }

    #[test]
    fn dependency_plans_assign_fresh_core_ids_and_preserve_branch_edges() {
        let content = plan(vec![
            serde_json::json!({"kind":"create_folder","payload":{"path":"/tmp/report"},"depends_on":[]}),
            serde_json::json!({"kind":"write_file","payload":{"path":"/tmp/report/summary.txt","content":"Prepared text","overwrite":false},"depends_on":[0]}),
            planned_read(serde_json::json!([])),
            serde_json::json!({"kind":"copy_file","payload":{"source":"/tmp/report/summary.txt","destination":"/tmp/report/copy.txt"},"depends_on":[1,2]}),
        ]);
        validate_turn_json(&content).unwrap();
        let task_id = Uuid::new_v4();
        let ModelTurn::Actions(graph) = parse_turn(&content, task_id).unwrap() else {
            panic!("plan expected");
        };
        assert!(graph.nodes[0].depends_on.is_empty());
        assert_eq!(
            graph.nodes[1].depends_on,
            BTreeSet::from([graph.nodes[0].proposal.id])
        );
        assert!(graph.nodes[2].depends_on.is_empty());
        assert_eq!(
            graph.nodes[3].depends_on,
            BTreeSet::from([graph.nodes[1].proposal.id, graph.nodes[2].proposal.id])
        );
        assert!(
            graph
                .nodes
                .iter()
                .all(|node| node.proposal.task_id == task_id
                    && node.proposal.target_resource == "broker-resolved")
        );
        let ModelTurn::Actions(repeated) = parse_turn(&content, task_id).unwrap() else {
            panic!("plan expected");
        };
        assert!(
            graph
                .nodes
                .iter()
                .zip(&repeated.nodes)
                .all(|(first, second)| first.proposal.id != second.proposal.id)
        );
    }

    #[test]
    fn dependency_plans_reject_cycles_forward_refs_duplicates_and_non_index_values() {
        for invalid in [
            serde_json::json!([1]),
            serde_json::json!([2]),
            serde_json::json!([0, 0]),
            serde_json::json!([-1]),
            serde_json::json!([0.0]),
            serde_json::json!(["0"]),
            serde_json::json!(["00000000-0000-0000-0000-000000000001"]),
            serde_json::Value::Null,
        ] {
            let content = plan(vec![
                planned_read(serde_json::json!([])),
                planned_read(invalid.clone()),
            ]);
            assert!(
                validate_turn_json(&content).is_err(),
                "unexpected dependency: {invalid}"
            );
            assert!(parse_turn(&content, Uuid::new_v4()).is_err());
        }
        assert!(validate_turn_json(&plan(vec![planned_read(serde_json::json!([0]))])).is_err());
        assert!(
            validate_turn_json(&plan(vec![
                planned_read(serde_json::json!([1])),
                planned_read(serde_json::json!([0]))
            ]))
            .is_err()
        );
        let legacy = serde_json::json!({"kind":"read_file","payload":{"path":"/tmp/input.txt","max_bytes":64}});
        assert!(
            validate_turn_json(&plan(vec![legacy, planned_read(serde_json::json!([0]))])).is_err()
        );
    }

    #[test]
    fn dependency_plans_are_bounded_by_the_run_step_limit_and_closed_action_schema() {
        let actions = (0..MAX_PLAN_ACTIONS)
            .map(|index| {
                planned_read(if index == 0 {
                    serde_json::json!([])
                } else {
                    serde_json::json!([index - 1])
                })
            })
            .collect::<Vec<_>>();
        validate_turn_json(&plan(actions.clone())).unwrap();
        let mut oversized = actions;
        oversized.push(planned_read(serde_json::json!([31])));
        assert!(validate_turn_json(&plan(oversized)).is_err());
        for mut action in [
            serde_json::json!({"kind":"run_command","payload":{"command":"true"},"depends_on":[]}),
            serde_json::json!({"kind":"read_file","payload":{"path":"/tmp/input.txt","max_bytes":0},"depends_on":[]}),
            serde_json::json!({"kind":"read_file","payload":{"path":"/tmp/input.txt","max_bytes":64,"type":"read_file"},"depends_on":[]}),
            serde_json::json!({"kind":"read_file","payload":{"path":"/tmp/input.txt","max_bytes":64},"depends_on":[],"target_resource":"approved"}),
        ] {
            assert!(validate_turn_json(&plan(vec![action.clone()])).is_err());
            action["expected_outcome"] =
                serde_json::json!({"kind":"external_success","marker":"fabricated"});
            assert!(validate_turn_json(&plan(vec![action])).is_err());
        }
        assert!(validate_turn_json(r#"{"goal":" ","answer":"Ready","actions":[]}"#).is_err());
    }

    #[test]
    fn dependency_plan_schema_fits_the_worker_bound_and_requires_closed_edges() {
        let schema = draft_schema();
        let size = serde_json::to_vec(&schema).unwrap().len();
        assert!(
            size <= sage_inference_protocol::MAX_QWEN35_SCHEMA_BYTES,
            "schema uses {size} bytes"
        );
        assert_eq!(
            schema["properties"]["actions"]["maxItems"],
            MAX_PLAN_ACTIONS
        );
        for variant in schema["properties"]["actions"]["items"]["anyOf"]
            .as_array()
            .unwrap()
        {
            assert!(
                variant["required"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!("depends_on"))
            );
            assert_eq!(variant["additionalProperties"], false);
            assert_eq!(
                variant["properties"]["depends_on"]["items"]["type"],
                "integer"
            );
        }
    }

    #[cfg(any(feature = "qwen35-evaluation", feature = "qwen35-worker-generate"))]
    #[test]
    fn dependency_plan_core_schema_and_local_prefix_decoder_accept_the_same_full_plan() {
        let actions = (0..MAX_PLAN_ACTIONS)
            .map(|index| {
                planned_read(if index == 0 {
                    serde_json::json!([])
                } else {
                    serde_json::json!([index - 1])
                })
            })
            .collect();
        let content = plan(actions);
        let mut prefix = sage_constrained_generation::schema::PlannerSchemaPrefix::new(
            &draft_schema(),
            INDEPENDENT_READ_TOOLS,
        )
        .unwrap();
        for byte in content.as_bytes() {
            prefix.push(&[*byte]).unwrap();
        }
        assert!(prefix.is_complete());
        validate_turn_json(&content).unwrap();
    }

    #[test]
    fn incremental_batches_accept_only_bounded_independent_reads() {
        let read = serde_json::json!({"kind":"read_file","payload":{"path":"/tmp/input.txt","max_bytes":64}});
        let turn = |actions: Vec<serde_json::Value>| {
            serde_json::json!({"goal":"Inspect inputs","answer":"","actions":actions}).to_string()
        };
        let task_id = Uuid::new_v4();
        assert!(validate_turn_json(&turn(vec![read.clone(); 8])).is_ok());
        assert!(validate_turn_json(&turn(vec![read.clone(); 9])).is_err());
        let ModelTurn::Actions(graph) = parse_turn(&turn(vec![read.clone(); 8]), task_id).unwrap()
        else {
            panic!("Expected reads")
        };
        assert_eq!(graph.nodes.len(), 8);
        assert!(
            graph
                .nodes
                .iter()
                .all(|node| node.proposal.task_id == task_id && node.depends_on.is_empty())
        );
        assert!(parse_turn(&turn(vec![read.clone(); 9]), task_id).is_err());
        for action in [
            serde_json::json!({"kind":"write_file","payload":{"path":"/tmp/out","content":"data","overwrite":false}}),
            serde_json::json!({"kind":"ask_user","payload":{"question":"Proceed?"}}),
            serde_json::json!({"kind":"read_file","payload":{"path":"/tmp/derived","max_bytes":64},"depends_on":[0]}),
            serde_json::json!({"kind":"read_file","payload":{"path":"/tmp/derived","max_bytes":64},"expected_outcome":{"kind":"external_success","marker":"claimed"}}),
        ] {
            assert!(parse_turn(&turn(vec![read.clone(), action]), task_id).is_err());
        }
        assert!(matches!(
            parse_turn(
                r#"{"goal":"Answer","answer":"Ready","actions":[]}"#,
                task_id
            )
            .unwrap(),
            ModelTurn::Answer(_)
        ));
        assert!(validate_turn_json(r#"{"goal":"Answer","answer":"Ready","actions":[]}"#).is_ok());
        assert!(
            validate_turn_json(
                r#"{"goal":"Answer","answer":"Ready","actions":[],"target":"/tmp"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn answer_turns_retain_the_goal_and_response_bounds() {
        let task_id = Uuid::new_v4();
        for goal in [String::new(), "   ".into(), "x".repeat(4097)] {
            let turn = serde_json::json!({"goal":goal,"answer":"Ready","actions":[]}).to_string();
            assert!(validate_turn_json(&turn).is_err());
            assert!(parse_turn(&turn, task_id).is_err());
        }
        let turn = serde_json::json!({"goal":"Answer the request","answer":"x".repeat(MAX_ANSWER_BYTES+1),"actions":[]}).to_string();
        assert!(validate_turn_json(&turn).is_err());
        assert!(parse_turn(&turn, task_id).is_err());
    }

    #[test]
    fn decoder_rejects_oversized_output_and_missing_task_identity() {
        let oversized = " ".repeat(MAX_TURN_BYTES + 1);
        assert!(parse_turn(&oversized, Uuid::new_v4()).is_err());
        assert!(
            parse_turn(
                r#"{"goal":"Answer","answer":"Ready","actions":[]}"#,
                Uuid::nil()
            )
            .is_err()
        );
    }

    #[test]
    fn graph_validation_preserves_the_sage_assigned_proposal_ids() {
        let task_id = Uuid::from_u128(1);
        let proposal_id = Uuid::from_u128(2);
        let draft = DraftPlan {
            goal: "Inspect the file".into(),
            answer: String::new(),
            actions: vec![DraftAction {
                kind: "read_file".into(),
                payload: serde_json::json!({"path":"/tmp/input.txt","max_bytes":64}),
                depends_on: None,
            }],
        };

        let graph = draft_to_graph_with_ids(draft, task_id, vec![proposal_id]).unwrap();

        assert_eq!(graph.nodes[0].proposal.id, proposal_id);
        assert_eq!(graph.nodes[0].proposal.task_id, task_id);
    }
}
