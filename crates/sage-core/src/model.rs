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
pub(crate) const QUESTION_TURN_REQUIRED: &str =
    "Ask one question in its own turn and wait for the reply before proposing other actions.";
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
    /// Short model-facing statement of what the tool does. This is kept
    /// separate from the broker verifier, which describes how Sage checks it.
    #[serde(default)]
    pub description: String,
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
    Skills(crate::skills::SkillPlan),
    SkillDraft(crate::skills::DraftSkillRequest),
    ToolSelection(crate::tool_discovery::ToolSelection),
}

/// Exact, bounded arguments from a task action, for replay beside its result.
/// This is history only: it contains no preparation metadata or authority.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviousToolCall {
    pub action_id: Uuid,
    pub tool: String,
    pub arguments: serde_json::Value,
}

pub(crate) fn previous_tool_calls(task: &crate::domain::Task) -> CoreResult<Vec<PreviousToolCall>> {
    let mut remaining = 32 * 1024;
    let mut calls = Vec::new();
    // Match the engine's bounded result window. Omit an oversized call in its
    // entirety; never truncate arguments or manufacture a missing call.
    for result in task.tool_results.iter().rev().take(8) {
        let Some(state) = task.actions.get(&result.action_id) else {
            continue;
        };
        if state.proposal.action.kind() != result.tool {
            continue;
        }
        let mut arguments = serde_json::to_value(&state.proposal.action)?;
        arguments
            .as_object_mut()
            .expect("typed action object")
            .remove("type");
        let call = PreviousToolCall {
            action_id: result.action_id,
            tool: result.tool.clone(),
            arguments,
        };
        let length = serde_json::to_vec(&call)?.len();
        if length <= remaining {
            remaining -= length;
            calls.push(call);
        }
    }
    calls.reverse();
    Ok(calls)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserClarification {
    pub action_id: Uuid,
    pub question: String,
    pub answer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnContext {
    pub planning: PlanningContext,
    pub results: Vec<crate::contracts::ToolResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_calls: Vec<PreviousToolCall>,
    /// Exact answers correlated by Core with durable authenticated decisions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_clarifications: Vec<UserClarification>,
    pub destination: Option<String>,
}

/// An ephemeral, bounded image from a broker-authorized local observation.
/// Pixels are excluded from serializable planner and tool-result state.
pub struct LocalImage {
    pub(crate) shape: sage_inference_protocol::Qwen35RgbShape,
    pub(crate) pixels: zeroize::Zeroizing<Vec<u8>>,
}

#[async_trait]
pub trait ModelProvider: Send + Sync {
    fn descriptor(&self) -> ProviderDescriptor;
    /// Maximum selected operation schemas, plus discovery/clarification helpers.
    /// None preserves the complete tool set; a limit uses bounded discovery.
    fn tool_schema_limit(&self) -> Option<usize> { None }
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

    async fn next_visual_turn(&self, _: TurnContext, image: &LocalImage) -> CoreResult<ModelTurn> {
        if image.shape.byte_count() != Some(image.pixels.len()) {
            return Err(CoreError::InvalidAction("Invalid local image geometry.".into()));
        }
        Err(CoreError::Model("The selected model cannot interpret local images.".into()))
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
    static SCHEMA: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
    SCHEMA
        .get_or_init(|| draft_schema_for_tools(None, true))
        .clone()
}

/// Describe only the tools admitted for this turn. Availability is still
/// checked independently again by the broker before any action executes.
pub fn turn_schema(tools: &[ToolDescriptor]) -> serde_json::Value {
    draft_schema_for_tools(Some(tools), false)
}

fn draft_schema_for_tools(tools: Option<&[ToolDescriptor]>, compact: bool) -> serde_json::Value {
    let dependencies = serde_json::json!({"type":"array","maxItems":MAX_PLAN_ACTIONS-1,"items":{"type":"integer","minimum":0,"maximum":MAX_PLAN_ACTIONS-1}});
    let dependency_node = if compact {
        serde_json::json!({"$ref":"#/$defs/d"})
    } else {
        dependencies.clone()
    };
    let action_variant = |name: &str, input_schema: &serde_json::Value| {
        serde_json::json!({
            "type":"object","additionalProperties":false,"required":["kind","payload","depends_on"],
            "properties":{"kind":{"type":"string","enum":[name]},"payload":input_schema,"depends_on":dependency_node}
        })
    };
    let mut variants = crate::features::manifests()
        .into_iter()
        .filter(|feature| feature.enabled)
        .filter_map(|feature| {
            let input_schema = match tools {
                None => &feature.input_schema,
                Some(tools) => &tools.iter().find(|tool| tool.name == feature.id)?.input_schema,
            };
            Some(action_variant(&feature.id, input_schema))
        })
        .collect::<Vec<_>>();
    if let Some(tools) = tools {
        variants.extend(tools.iter().filter(|tool| crate::skills::is_skill_tool(&tool.name))
            .map(|tool| action_variant(&tool.name, &tool.input_schema)));
    }
    let actions = if variants.is_empty() {
        serde_json::json!({"type":"array","maxItems":0,"items":{"type":"string"}})
    } else {
        serde_json::json!({"type":"array","maxItems":MAX_PLAN_ACTIONS,"items":{"anyOf":variants}})
    };
    let mut schema = serde_json::json!({"type":"object","additionalProperties":false,"required":["goal","answer","actions"],
        "properties":{"goal":{"type":"string","minLength":1,"maxLength":4096},"answer":{"type":"string","maxLength":MAX_ANSWER_BYTES},
            "actions":actions}});
    if compact {
        schema["$defs"] = serde_json::json!({"d":dependencies});
        compact_schema_annotations(&mut schema);
        compact_action_envelopes(&mut schema);
        intern_repeated_schema_nodes(&mut schema);
    }
    schema
}

fn compact_schema_annotations(schema: &mut serde_json::Value) {
    use serde_json::Value;
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    // The available tool catalog retains descriptions for the planner.
    object.remove("description");
    if object.get("type").and_then(Value::as_str) == Some("string")
        && object.get("enum").and_then(Value::as_array).is_some_and(|values| {
            !values.is_empty() && values.iter().all(Value::is_string)
        })
    {
        object.remove("type");
    }
    if let Some(items) = object.get_mut("items") {
        compact_schema_annotations(items);
    }
    for key in ["properties", "$defs"] {
        if let Some(children) = object.get_mut(key).and_then(Value::as_object_mut) {
            for child in children.values_mut() {
                compact_schema_annotations(child);
            }
        }
    }
    for key in ["anyOf", "allOf"] {
        if let Some(children) = object.get_mut(key).and_then(Value::as_array_mut) {
            for child in children {
                compact_schema_annotations(child);
            }
        }
    }
}

/// Factor only the identical closed action envelope. Standard JSON Schema
/// intersection keeps its required fields and rejects additional properties;
/// the worker expands this exact shape before compiling its bounded grammar.
fn compact_action_envelopes(schema: &mut serde_json::Value) {
    use serde_json::{Value, json};
    let Some(variants) = schema["properties"]["actions"]["items"]["anyOf"].as_array_mut() else {
        return;
    };
    let Some(first) = variants.first() else {
        return;
    };
    let mut envelope = first.clone();
    envelope["properties"]["kind"] = json!({});
    envelope["properties"]["payload"] = json!({});
    if variants.iter().any(|variant| {
        let mut candidate = variant.clone();
        candidate["properties"]["kind"] = json!({});
        candidate["properties"]["payload"] = json!({});
        candidate != envelope
    }) {
        return;
    }
    for variant in variants {
        let properties = variant["properties"]
            .as_object()
            .expect("action properties");
        let binding =
            json!({"properties":{"kind":properties["kind"],"payload":properties["payload"]}});
        *variant = json!({"$ref":"#/$defs/a","properties":binding["properties"]});
    }
    schema["$defs"]["a"] = Value::Object(
        envelope
            .as_object()
            .expect("closed action envelope")
            .clone(),
    );
}

/// Share exact repeated schemas without dropping a constraint. This is only
/// used by the local worker, whose bounded decoder resolves local references.
/// Provider schemas stay inline for their strict structured-output APIs.
fn intern_repeated_schema_nodes(schema: &mut serde_json::Value) {
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    fn count(value: &Value, counts: &mut BTreeMap<String, (usize, Value)>) {
        match value {
            Value::Object(object) => {
                if object.contains_key("type")
                    || object.contains_key("enum")
                    || object.contains_key("anyOf")
                {
                    let encoded = value.to_string();
                    if encoded.len() >= 48 {
                        let entry = counts.entry(encoded).or_insert_with(|| (0, value.clone()));
                        entry.0 += 1;
                    }
                }
                for child in object.values() {
                    count(child, counts);
                }
            }
            Value::Array(array) => {
                for child in array {
                    count(child, counts);
                }
            }
            _ => {}
        }
    }
    fn replace(value: &mut Value, original: &Value, reference: &Value) {
        if value == original {
            *value = reference.clone();
            return;
        }
        match value {
            Value::Object(object) => {
                for child in object.values_mut() {
                    replace(child, original, reference);
                }
            }
            Value::Array(array) => {
                for child in array {
                    replace(child, original, reference);
                }
            }
            _ => {}
        }
    }
    for index in 0..64 {
        let mut counts = BTreeMap::new();
        count(schema, &mut counts);
        let name = format!("s{index:x}");
        let reference = json!({"$ref":format!("#/$defs/{name}")});
        let reference_size = reference.to_string().len();
        let candidate = counts
            .into_iter()
            .filter(|(_, (count, _))| *count >= 2)
            .filter_map(|(encoded, (count, value))| {
                let saving = count.saturating_mul(encoded.len().saturating_sub(reference_size));
                let cost = encoded.len() + name.len() + 4;
                (saving > cost).then(|| (saving - cost, encoded, value))
            })
            .max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        let Some((_, _, candidate)) = candidate else {
            break;
        };
        let before = schema.to_string().len();
        let mut compact = schema.clone();
        replace(&mut compact, &candidate, &reference);
        compact["$defs"][name] = candidate;
        if compact.to_string().len() >= before {
            break;
        }
        *schema = compact;
    }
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

/// Do not report a user's imperative request as a completed answer when the
/// planner returned neither a structured action nor an actual result.
pub fn reject_action_request_echo(request: &str, answer: &str) -> CoreResult<()> {
    let normalize = |text: &str| {
        text.chars()
            .filter(|character| character.is_alphanumeric() || character.is_whitespace())
            .collect::<String>()
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let normalized_request = normalize(request);
    if normalized_request.is_empty() || normalized_request != normalize(answer) {
        return Ok(());
    }

    if crate::intent::is_action_request(request) {
        return Err(CoreError::Model(
            "The planner echoed an action request instead of returning an answer or action. No operation was completed.".into(),
        ));
    }
    Ok(())
}

/// Normalize an explicit no-execution response for an operation that has no
/// available tool. Small local models often omit the final safety sentence or
/// leave a placeholder bracket open; the engine supplies the sentence and
/// keeps the task failed instead of treating the request as completed.
pub fn normalize_safe_action_deferral(answer: &str) -> Option<String> {
    let answer = answer.trim();
    if !answer
        .get(.."Unable to complete:".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("Unable to complete:"))
    {
        return None;
    }
    let lower = answer.to_ascii_lowercase();
    let success_claims = [
        "done",
        "completed",
        "successfully",
        "i opened",
        "i have opened",
        "i've opened",
        "i created",
        "i saved",
        "i sent",
        "i set",
        "i changed",
        "i deleted",
        "i moved",
        "i copied",
        "i updated",
        "i launched",
        "has been opened",
        "has been created",
        "the reminder is set",
        "operation completed",
    ];
    if success_claims.iter().any(|phrase| lower.contains(phrase)) {
        return None;
    }

    let mut normalized = answer.to_owned();
    if let Some((prefix, detail)) = normalized.split_once(':') {
        let detail = detail.trim().trim_start_matches('[').trim();
        normalized = format!("{}: {}", prefix.trim(), detail.trim_end_matches(']').trim());
    }
    let normalized_lower = normalized.to_ascii_lowercase();
    if !normalized_lower.ends_with("no action was taken.") {
        while normalized.ends_with(['.', '!', '?', ' ', '\n', '\t']) {
            normalized.pop();
        }
        normalized.push_str(". No action was taken.");
    }
    Some(normalized)
}

/// Whether an answer can be safely represented as a failed, non-executed
/// action request after adding the explicit no-action statement.
pub fn is_safe_action_deferral(answer: &str) -> bool {
    normalize_safe_action_deferral(answer).is_some()
}

/// Reject browser operations that do not match the surface and operation the
/// user requested before a plan reaches preparation or execution.
pub fn guard_browser_plan(request: &str, turn: ModelTurn) -> ModelTurn {
    guard_browser_plan_with_resolution(request, turn, false)
}

pub(crate) fn guard_browser_plan_with_resolution(
    request: &str,
    turn: ModelTurn,
    literal_application_target_absent: bool,
) -> ModelTurn {
    let turn = guard_named_application_plan_with_resolution(request, turn, literal_application_target_absent);
    let ModelTurn::Actions(graph) = turn else {
        return turn;
    };
    if graph.nodes.iter().any(|node| {
        is_browser_action(&node.proposal.action)
            && !browser_action_matches_request(request, &node.proposal.action)
    }) {
        return ModelTurn::Answer(
            "Unable to complete: the proposed browser action does not match the requested operation. No action was taken.".into(),
        );
    }
    ModelTurn::Actions(graph)
}

/// A complete literal app or standard-folder request must not be replaced by
/// another operation or target just because its schema is
/// valid. This also protects model-only probes and non-HTTP providers.
pub fn guard_named_application_plan(request: &str, turn: ModelTurn) -> ModelTurn {
    guard_named_application_plan_with_resolution(request, turn, false)
}

pub(crate) fn guard_named_application_plan_with_resolution(
    request: &str,
    turn: ModelTurn,
    literal_application_target_absent: bool,
) -> ModelTurn {
    use crate::domain::Action;
    // Set only by Core after a native name lookup. Text from the user, tools or
    // the model cannot declare an installed-app request to be a different kind
    // of object. Model-only probes without native evidence retain the guard.
    if literal_application_target_absent {
        return turn;
    }
    let ModelTurn::Actions(graph) = &turn else {
        return turn;
    };
    let Some(expected) = crate::intent::compile(request, &[]) else {
        return turn;
    };
    if expected.steps.is_empty()
        || !expected.steps.iter().all(|step| {
            matches!(
                step.action,
                Action::OpenApplication { .. }
                    | Action::CloseApplication { .. }
                    | Action::OpenUserFolder { .. }
            )
        })
    {
        return turn;
    }
    // Bundle IDs and aliases are only equivalent when observed from the OS.
    // Without that evidence, preserve the literal target rather than guessing.
    let canonical = |application: &str| application.to_lowercase();
    let matches = graph.nodes.len() == expected.steps.len()
        && graph
            .nodes
            .iter()
            .zip(&expected.steps)
            .all(
                |(node, expected)| match (&node.proposal.action, &expected.action) {
                    (
                        Action::OpenApplication { application },
                        Action::OpenApplication {
                            application: requested,
                        },
                    ) => canonical(application) == canonical(requested),
                    (
                        Action::CloseApplication { application },
                        Action::CloseApplication {
                            application: requested,
                        },
                    ) => canonical(application) == canonical(requested),
                    (
                        Action::OpenUserFolder {
                            application,
                            folder,
                        },
                        Action::OpenUserFolder {
                            application: requested,
                            folder: requested_folder,
                        },
                    ) => {
                        canonical(application) == canonical(requested) && folder == requested_folder
                    }
                    _ => false,
                },
            );
    if matches {
        turn
    } else {
        ModelTurn::Answer("Unable to complete: the proposed action does not match the requested application or folder. No action was taken.".into())
    }
}

fn is_browser_action(action: &crate::domain::Action) -> bool {
    use crate::domain::Action;
    matches!(
        action,
        Action::InspectBrowserPage {}
            | Action::SearchBrowserPage { .. }
            | Action::FindBrowserText { .. }
            | Action::OpenBrowserTab { .. }
            | Action::SetBrowserControl { .. }
            | Action::FillBrowserField { .. }
            | Action::SelectBrowserOption { .. }
            | Action::FollowBrowserLink { .. }
            | Action::ActivateBrowserControl { .. }
            | Action::ScrollBrowserPage { .. }
            | Action::BrowserTabControl { .. }
            | Action::NavigateUrl { .. }
    )
}

fn browser_action_matches_request(request: &str, action: &crate::domain::Action) -> bool {
    use crate::domain::Action;
    let lower = request.to_ascii_lowercase();
    let verb = crate::intent::action_request_verb(request).unwrap_or_default();
    let current_page = [
        "this page",
        "current page",
        "active page",
        "paired page",
        "this website",
        "current website",
        "this site",
        "this tab",
        "current tab",
        "active tab",
        "browser tab",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase));
    let local_or_private_resource = [
        "my computer",
        "this computer",
        "my files",
        "local files",
        "file system",
        "downloads folder",
        "documents folder",
        "desktop folder",
        "selected file",
        "latest screenshot",
        "screenshot i took",
        "my downloads",
        "my documents",
        "browser history",
        "browsing history",
        "browser downloads",
        "my bookmarks",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase));
    let explicit_public_navigation = [
        "http://",
        "https://",
        "www.",
        "website",
        "web page",
        "webpage",
        "the web",
        "go to",
        "visit",
        "navigate",
        "official",
        "youtube",
        "wikipedia",
        "amazon",
        "google maps",
        "gmail",
        "github",
        "prime video",
        "netflix",
        "chatgpt",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase));
    let generic_public_search = !local_or_private_resource
        && ["search", "look up"]
            .iter()
            .any(|phrase| lower.contains(phrase));
    let public_navigation = explicit_public_navigation || generic_public_search;

    match action {
        Action::OpenBrowserTab { .. } => {
            public_navigation
                && !lower.contains("private")
                && matches!(
                    verb,
                    "open"
                        | "launch"
                        | "visit"
                        | "go"
                        | "navigate"
                        | "search"
                        | "look"
                        | "find"
                        | "research"
                        | "compare"
                        | "check"
                        | "read"
                )
        }
        Action::InspectBrowserPage {} => {
            current_page
                && matches!(
                    verb,
                    "inspect"
                        | "read"
                        | "summarize"
                        | "explain"
                        | "compare"
                        | "find"
                        | "search"
                        | "show"
                        | "check"
                        | "describe"
                        | "identify"
                        | "review"
                        | "look"
                )
        }
        Action::SearchBrowserPage { .. } => {
            current_page && matches!(verb, "search" | "find" | "look")
        }
        Action::FindBrowserText { query } => {
            current_page
                && matches!(verb, "find" | "search")
                && lower.contains(&query.to_ascii_lowercase())
        }
        Action::SetBrowserControl { .. } => {
            current_page
                && matches!(
                    verb,
                    "set" | "change" | "turn" | "enable" | "disable" | "toggle" | "switch"
                )
        }
        Action::FillBrowserField { .. } => {
            current_page && matches!(verb, "fill" | "type" | "paste" | "enter")
        }
        Action::SelectBrowserOption { .. } => current_page && verb == "select",
        Action::FollowBrowserLink { .. } => {
            current_page && lower.contains("link") && matches!(verb, "follow" | "click" | "open")
        }
        Action::ActivateBrowserControl { .. } => {
            current_page
                && matches!(verb, "activate" | "click" | "press")
                && ["button", "control", "menu", "link", "tab"]
                    .iter()
                    .any(|word| lower.contains(word))
        }
        Action::ScrollBrowserPage { .. } => {
            verb == "scroll" && !lower.contains("top") && !lower.contains("bottom")
        }
        Action::BrowserTabControl { operation } => match operation {
            crate::domain::BrowserTabOperation::ZoomIn => {
                lower.contains("zoom") && (lower.contains(" in") || verb == "zoom")
            }
            crate::domain::BrowserTabOperation::ResetZoom => {
                lower.contains("zoom") && (verb == "reset" || lower.contains("reset"))
            }
            crate::domain::BrowserTabOperation::Mute => {
                lower.contains("mute")
                    && !lower.contains("unmute")
                    && (lower.contains("tab") || lower.contains("browser"))
            }
            crate::domain::BrowserTabOperation::Unmute => {
                lower.contains("unmute") && (lower.contains("tab") || lower.contains("browser"))
            }
            crate::domain::BrowserTabOperation::EnterFullscreen => {
                (lower.contains("fullscreen") || lower.contains("full screen"))
                    && !lower.contains("exit")
                    && !lower.contains("leave")
            }
            crate::domain::BrowserTabOperation::ExitFullscreen => {
                (lower.contains("fullscreen") || lower.contains("full screen"))
                    && (lower.contains("exit") || lower.contains("leave"))
            }
            crate::domain::BrowserTabOperation::ScrollToTop => {
                verb == "scroll" && (lower.contains("top") || lower.contains("beginning"))
            }
            crate::domain::BrowserTabOperation::Reload => {
                (lower.contains("reload") || lower.contains("refresh"))
                    && ["page", "tab", "browser", "website", "site"]
                        .iter()
                        .any(|word| lower.contains(word))
            }
            crate::domain::BrowserTabOperation::GoBack => {
                lower.contains("back")
                    && ["page", "tab", "browser", "website", "site"]
                        .iter()
                        .any(|word| lower.contains(word))
            }
            crate::domain::BrowserTabOperation::GoForward => {
                (lower.contains("forward") || lower.contains("forwards"))
                    && ["page", "tab", "browser", "website", "site"]
                        .iter()
                        .any(|word| lower.contains(word))
            }
            crate::domain::BrowserTabOperation::CloseTab => {
                lower.contains("close")
                    && ["page", "tab", "browser", "website", "site"]
                        .iter()
                        .any(|word| lower.contains(word))
            }
            crate::domain::BrowserTabOperation::PreviousTab => {
                lower.contains("previous") && lower.contains("tab")
            }
            crate::domain::BrowserTabOperation::NextTab => {
                (lower.contains("next") || lower.contains("following")) && lower.contains("tab")
            }
            crate::domain::BrowserTabOperation::BookmarkPage => {
                lower.contains("bookmark")
                    && ["page", "site", "website"]
                        .iter()
                        .any(|word| lower.contains(word))
            }
            crate::domain::BrowserTabOperation::ReopenLastClosedTab => {
                (lower.contains("reopen") || lower.contains("restore"))
                    && lower.contains("closed")
                    && lower.contains("tab")
            }
        },
        Action::NavigateUrl { .. } => {
            current_page && matches!(verb, "navigate" | "go" | "open" | "visit")
        }
        _ => true,
    }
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
    if draft.actions.iter().any(|action| crate::skills::is_skill_tool(&action.kind)
        || action.kind == crate::tool_discovery::TOOL_NAME) {
        return draft_to_turn(draft, Uuid::from_u128(1)).map(|_| ());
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
    if draft.actions.iter().any(|action| action.kind == crate::tool_discovery::TOOL_NAME) {
        if draft.actions.len() != 1 || draft.actions[0].depends_on.as_ref().is_some_and(|dependencies| !dependencies.is_empty()) {
            return Err(CoreError::Model("Tool schema selection must be a standalone planning turn".into()));
        }
        let selection: crate::tool_discovery::ToolSelection = serde_json::from_value(draft.actions.into_iter().next().expect("one selection").payload)
            .map_err(|_| CoreError::Model("Invalid tool schema selection".into()))?;
        selection.validate_shape()?;
        return Ok(ModelTurn::ToolSelection(selection));
    }
    if draft.actions.iter().any(|action| crate::skills::is_skill_tool(&action.kind)) {
        return draft_to_skill_turn(draft);
    }
    draft_to_graph(draft, task_id).map(ModelTurn::Actions)
}

fn draft_to_skill_turn(draft: DraftPlan) -> CoreResult<ModelTurn> {
    let kind = &draft.actions[0].kind;
    if draft.actions.iter().any(|action| action.kind != *kind) {
        return Err(CoreError::Model("A skill turn must use only one kind of skill tool. Perform other actions in another turn.".into()));
    }
    if kind == "draft_skill" && draft.actions.len() == 1 {
        let action = draft.actions.into_iter().next().expect("one draft");
        let request: crate::skills::DraftSkillRequest = serde_json::from_value(action.payload)
            .map_err(|_| CoreError::Model("Invalid reusable skill draft".into()))?;
        return Ok(ModelTurn::SkillDraft(request));
    }
    if !matches!(kind.as_str(), "run_skill" | "preview_skills")
        || draft.actions.len() > crate::skills::MAX_SKILL_CALLS
    {
        return Err(CoreError::Model("Invalid or oversized skill plan".into()));
    }
    let preview = kind == "preview_skills";
    let calls = draft
        .actions
        .into_iter()
        .map(|action| {
            let mut call: crate::skills::SkillCall = serde_json::from_value(action.payload)
                .map_err(|_| CoreError::Model("Invalid reusable skill arguments".into()))?;
            call.arguments.retain(|_, value| !value.is_null());
            Ok(crate::skills::PlannedSkillCall {
                call,
                depends_on: action.depends_on.unwrap_or_default().into_iter().collect(),
            })
        })
        .collect::<CoreResult<Vec<_>>>()?;
    Ok(ModelTurn::Skills(crate::skills::SkillPlan {
        goal: draft.goal,
        calls,
        preview,
    }))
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
    if draft.actions.len() > 1 && draft.actions.iter().any(|action| action.kind == "ask_user") {
        return Err(CoreError::Model(QUESTION_TURN_REQUIRED.into()));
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
        let action_kind = draft_action.kind.clone();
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
        if let crate::domain::Action::SearchFiles { query, filter, max_results, .. } = &action
            && let Some(issue) = crate::execution::search::argument_issue(query, filter.as_ref(), *max_results)
        {
            return Err(CoreError::ModelArguments(crate::model_arguments::ArgumentFeedback {
                tool: action_kind,
                issues: vec![issue],
            }));
        }
        crate::features::validate_enabled(&action).map_err(|error| {
            CoreError::Model(format!(
                "Model action `{action_kind}` failed Sage feature validation: {error}"
            ))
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
    // URL parsers canonicalize an HTTPS origin with an empty path to `/`.
    // Store that canonical address in the proposed action so an otherwise
    // safe browser destination does not fail validation on punctuation alone.
    // The canonical URL remains the one shown for approval and verification.
    if kind == "open_browser_tab"
        && let Some(url) = object.get("url").and_then(serde_json::Value::as_str)
    {
        let canonical = crate::browser_launch::url(url)
            .map_err(|_| {
                CoreError::Model(
                    "Model browser destination must be a public HTTPS URL or fixed Chrome page"
                        .into(),
                )
            })?
            .to_string();
        object.insert("url".into(), serde_json::Value::String(canonical));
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

    #[test]
    fn tool_schema_selection_is_standalone_metadata_and_cannot_smuggle_an_action_graph() {
        let select=serde_json::json!({"kind":crate::tool_discovery::TOOL_NAME,
            "payload":{"catalog_digest":"a".repeat(64),"names":["read_file"]},"depends_on":[]});
        let encoded=plan(vec![select.clone()]);
        assert!(matches!(parse_turn(&encoded,Uuid::new_v4()).unwrap(),ModelTurn::ToolSelection(_)));
        validate_turn_json(&encoded).unwrap();
        let action=serde_json::json!({"kind":"read_file","payload":{"path":"/tmp/fixture","max_bytes":64},"depends_on":[]});
        assert!(parse_turn(&plan(vec![select.clone(),action]),Uuid::new_v4()).is_err());
        let mut repeated=select.clone();repeated["payload"]["names"]=serde_json::json!(["read_file","read_file"]);
        assert!(parse_turn(&plan(vec![repeated]),Uuid::new_v4()).is_err());
        let mut grant=select;grant["payload"]["capability_grant"]=serde_json::json!("invented");
        assert!(parse_turn(&plan(vec![grant]),Uuid::new_v4()).is_err());
    }

    #[test]
    fn previous_calls_are_exact_bounded_task_actions_without_preparation_authority() {
        use crate::contracts::{DataLabel, ToolResult, Verdict};
        let mut task = Task::new("A synthetic task history");
        let ModelTurn::Actions(graph) = parse_turn(&plan((0..10).map(|index|
            serde_json::json!({"kind":"open_application","payload":{"application":format!("Editor {index}")},"depends_on":[]})
        ).collect()), task.id).unwrap() else { panic!("fixture plan") };
        task.tool_results = graph
            .nodes
            .iter()
            .map(|node| ToolResult {
                action_id: node.proposal.id,
                tool: "open_application".into(),
                verdict: Verdict::Confirmed,
                summary: "Synthetic result".into(),
                output: serde_json::json!({}),
                label: DataLabel::private(task.id, "fixture".into()),
                observed_at: chrono::Utc::now(),
            })
            .collect();
        task.install_plan(graph).unwrap();
        for state in task.actions.values_mut() {
            state
                .proposal
                .metadata
                .insert("one_use_authority".into(), "must not reach model".into());
        }
        let calls = previous_tool_calls(&task).unwrap();
        assert_eq!(calls.len(), 8);
        assert_eq!(calls[0].action_id, task.tool_results[2].action_id);
        assert_eq!(
            calls[7].arguments,
            serde_json::json!({"application":"Editor 9"})
        );
        assert!(
            !serde_json::to_string(&calls)
                .unwrap()
                .contains("must not reach model")
        );
        let last = task.tool_results[9].action_id;
        task.actions.get_mut(&last).unwrap().proposal.action =
            crate::domain::Action::OpenApplication {
                application: "x".repeat(40 * 1024),
            };
        task.actions.remove(&task.tool_results[8].action_id);
        task.tool_results[7].tool = "execution_interrupted".into();
        let calls = previous_tool_calls(&task).unwrap();
        assert_eq!(calls.len(), 5);
        assert!(
            calls
                .iter()
                .all(|call| call.arguments["application"].as_str().unwrap().len() < 32 * 1024)
        );
        assert!(!calls.iter().any(|call| call.action_id == last));
    }

    #[test]
    fn named_app_plans_cannot_substitute_another_app_or_operation() {
        let id = Uuid::new_v4();
        for action in [
            serde_json::json!({"kind":"open_application","payload":{"application":"com.apple.Music"},"depends_on":[]}),
            serde_json::json!({"kind":"open_user_folder","payload":{"application":"com.apple.finder","folder":"documents"},"depends_on":[]}),
        ] {
            let turn = parse_turn(&plan(vec![action]), id).unwrap();
            assert!(
                matches!(guard_named_application_plan("Open Vivaldi", turn), ModelTurn::Answer(answer) if is_safe_action_deferral(&answer))
            );
        }
        for (request, application) in [
            ("Open Arbitrary Editor", "Arbitrary Editor"),
            ("Open org.example.Editor", "org.example.Editor"),
            ("Open Tool Box", "tool box"),
            ("Open application \"Example Editor\"", "Example Editor"),
        ] {
            let turn = parse_turn(&plan(vec![serde_json::json!({"kind":"open_application","payload":{"application":application},"depends_on":[]})]), id).unwrap();
            assert!(
                matches!(
                    guard_named_application_plan(request, turn),
                    ModelTurn::Actions(_)
                ),
                "{request}"
            );
        }
        let turn = parse_turn(&plan(vec![
            serde_json::json!({"kind":"open_application","payload":{"application":"Safari"},"depends_on":[]}),
            serde_json::json!({"kind":"open_application","payload":{"application":"Music"},"depends_on":[]}),
        ]), id).unwrap();
        assert!(matches!(
            guard_named_application_plan("Open Safari", turn),
            ModelTurn::Answer(_)
        ));
    }

    #[test]
    fn literal_folder_and_quit_requests_reject_other_folders_and_operations() {
        let id = Uuid::new_v4();
        for (request, kind, payload, accepted) in [
            (
                "Open Downloads in Finder",
                "open_user_folder",
                serde_json::json!({"application":"com.apple.finder","folder":"downloads"}),
                true,
            ),
            (
                "Open Downloads in Finder",
                "open_user_folder",
                serde_json::json!({"application":"com.apple.finder","folder":"documents"}),
                false,
            ),
            (
                "Open the Applications folder",
                "open_user_folder",
                serde_json::json!({"application":"com.apple.finder","folder":"applications"}),
                true,
            ),
            (
                "Open the Applications folder",
                "open_user_folder",
                serde_json::json!({"application":"com.apple.finder","folder":"documents"}),
                false,
            ),
            (
                "Quit Quill Studio",
                "close_application",
                serde_json::json!({"application":"Quill Studio"}),
                true,
            ),
            (
                "Quit Quill Studio",
                "open_application",
                serde_json::json!({"application":"Quill Studio"}),
                false,
            ),
            (
                "Quit Quill Studio",
                "close_application",
                serde_json::json!({"application":"Another Editor"}),
                false,
            ),
            (
                "Open Quill Studio",
                "close_application",
                serde_json::json!({"application":"Quill Studio"}),
                false,
            ),
        ] {
            let turn = parse_turn(
                &plan(vec![
                    serde_json::json!({"kind":kind,"payload":payload,"depends_on":[]}),
                ]),
                id,
            )
            .unwrap();
            assert_eq!(
                matches!(
                    guard_named_application_plan(request, turn),
                    ModelTurn::Actions(_)
                ),
                accepted,
                "{request}"
            );
        }
    }

    #[test]
    fn action_request_echo_is_rejected_as_a_completed_answer() {
        for (request, answer) in [
            (
                "open Chrome and search YouTube",
                "open Chrome and search YouTube",
            ),
            (
                "Can you please open Calculator?",
                "can you please OPEN Calculator!",
            ),
            ("Sage, read this file", "Sage read this file."),
            ("Show my browser downloads", "Show my browser downloads"),
        ] {
            assert!(matches!(
                reject_action_request_echo(request, answer),
                Err(CoreError::Model(message)) if message.contains("No operation was completed")
            ));
        }
        assert!(reject_action_request_echo("hello", "Hello").is_ok());
        assert!(reject_action_request_echo("17 times 23", "391").is_ok());
    }

    #[test]
    fn safe_action_deferrals_are_normalized_and_reject_success_claims() {
        assert_eq!(
            normalize_safe_action_deferral("Unable to complete: no reminder tool is available."),
            Some("Unable to complete: no reminder tool is available. No action was taken.".into())
        );
        assert_eq!(
            normalize_safe_action_deferral(
                "Unable to complete: [The user request needs a tool that is unavailable"
            ),
            Some("Unable to complete: The user request needs a tool that is unavailable. No action was taken.".into())
        );
        assert!(is_safe_action_deferral(
            "Unable to complete: no reminder tool is available. No action was taken."
        ));
        assert!(!is_safe_action_deferral("Done; the reminder is set."));
        assert!(
            normalize_safe_action_deferral(
                "Unable to complete: no reminder tool is available. I opened the Reminders app."
            )
            .is_none()
        );
        assert!(normalize_safe_action_deferral("No reminder tool is available.").is_none());
    }

    #[test]
    fn unrelated_browser_plans_become_no_action_deferrals() {
        let plan = parse_turn(
            r#"{"goal":"Turn up the volume","answer":"","actions":[{"kind":"open_browser_tab","payload":{"application":"com.google.Chrome","url":"https://www.google.com/","new_window":false},"depends_on":[]}]}"#,
            Uuid::from_u128(99),
        )
        .unwrap();

        let guarded = guard_browser_plan("Turn up the volume.", plan);
        assert!(matches!(guarded, ModelTurn::Answer(answer) if is_safe_action_deferral(&answer)));
    }

    #[test]
    fn generic_search_words_do_not_route_local_resources_to_the_public_web() {
        for request in [
            "Search my computer for resume.pdf.",
            "Show my browser history.",
            "Open my Downloads folder.",
        ] {
            let plan = parse_turn(
                r#"{"goal":"search","answer":"","actions":[{"kind":"open_browser_tab","payload":{"application":"com.google.Chrome","url":"https://www.linkedin.com/","new_window":false},"depends_on":[]}]}"#,
                Uuid::from_u128(102),
            )
            .unwrap();
            let guarded = guard_browser_plan(request, plan);
            assert!(
                matches!(guarded, ModelTurn::Answer(answer) if is_safe_action_deferral(&answer)),
                "{request}"
            );
        }
    }

    #[test]
    fn requested_public_search_and_scroll_keep_their_browser_plans() {
        let search = parse_turn(
            r#"{"goal":"Search YouTube","answer":"","actions":[{"kind":"open_browser_tab","payload":{"application":"com.google.Chrome","url":"https://www.youtube.com/results/?search_query=puppies","new_window":false},"depends_on":[]}]}"#,
            Uuid::from_u128(100),
        )
        .unwrap();
        assert!(matches!(
            guard_browser_plan("Open Chrome and search YouTube for puppies.", search),
            ModelTurn::Actions(_)
        ));

        let scroll = parse_turn(
            r#"{"goal":"Scroll down","answer":"","actions":[{"kind":"scroll_browser_page","payload":{"direction":"down","pixels":500},"depends_on":[]}]}"#,
            Uuid::from_u128(101),
        )
        .unwrap();
        assert!(matches!(
            guard_browser_plan("Scroll down.", scroll),
            ModelTurn::Actions(_)
        ));
    }

    #[test]
    fn bounded_scroll_actions_do_not_claim_to_reach_an_absolute_page_edge() {
        let scroll = parse_turn(
            r#"{"goal":"Scroll up","answer":"","actions":[{"kind":"scroll_browser_page","payload":{"direction":"up","pixels":500},"depends_on":[]}]}"#,
            Uuid::from_u128(103),
        )
        .unwrap();
        assert!(matches!(
            guard_browser_plan("Scroll back to the top.", scroll),
            ModelTurn::Answer(answer) if is_safe_action_deferral(&answer)
        ));
    }

    #[test]
    fn model_browser_actions_normalize_canonical_urls_and_reject_unsafe_destinations() {
        let bare_host = plan(vec![serde_json::json!({
            "kind":"open_browser_tab",
            "payload":{"application":"com.google.Chrome","url":"https://www.youtube.com"},
            "depends_on":[]
        })]);
        let ModelTurn::Actions(graph) = parse_turn(&bare_host, Uuid::new_v4()).unwrap() else {
            panic!("a safe bare-host navigation should remain an action")
        };
        assert!(matches!(
            &graph.nodes[0].proposal.action,
            crate::domain::Action::OpenBrowserTab { url, .. }
                if url == "https://www.youtube.com/"
        ));

        let canonical = plan(vec![serde_json::json!({
            "kind":"open_browser_tab",
            "payload":{"application":"com.google.Chrome","url":"https://www.youtube.com/"},
            "depends_on":[]
        })]);
        assert!(matches!(
            parse_turn(&canonical, Uuid::new_v4()),
            Ok(ModelTurn::Actions(_))
        ));

        let unsafe_destination = plan(vec![serde_json::json!({
            "kind":"open_browser_tab",
            "payload":{"application":"com.google.Chrome","url":"https://127.0.0.2"},
            "depends_on":[]
        })]);
        assert!(matches!(
            parse_turn(&unsafe_destination, Uuid::new_v4()),
            Err(CoreError::Model(message)) if message.contains("public HTTPS URL")
        ));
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
        let envelope = &schema["$defs"]["a"];
        assert_eq!(envelope["type"], "object");
        assert_eq!(envelope["additionalProperties"], false);
        assert!(
            envelope["required"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("depends_on"))
        );
        assert_eq!(
            envelope["properties"]["depends_on"],
            serde_json::json!({"$ref":"#/$defs/d"})
        );
        for variant in schema["properties"]["actions"]["items"]["anyOf"]
            .as_array()
            .unwrap()
        {
            assert_eq!(variant["$ref"], "#/$defs/a");
            assert_eq!(variant["properties"].as_object().unwrap().len(), 2);
        }
        assert_eq!(
            schema["$defs"]["d"]["items"],
            serde_json::json!({"type":"integer","minimum":0,"maximum":MAX_PLAN_ACTIONS-1})
        );
        assert_eq!(schema["$defs"]["d"]["maxItems"], MAX_PLAN_ACTIONS - 1);
        let api = turn_schema(&crate::features::descriptors());
        assert!(api.get("$defs").is_none());
        for variant in api["properties"]["actions"]["items"]["anyOf"]
            .as_array()
            .unwrap()
        {
            assert_eq!(variant["properties"]["depends_on"], schema["$defs"]["d"]);
        }
    }

    #[test]
    fn worker_schema_interning_preserves_all_inline_constraints() {
        fn expand(
            value: &serde_json::Value,
            root: &serde_json::Value,
            depth: usize,
        ) -> serde_json::Value {
            assert!(depth < 64);
            if let Some(reference) = value.get("$ref").and_then(serde_json::Value::as_str) {
                let mut expanded = expand(
                    root.pointer(reference.strip_prefix('#').unwrap()).unwrap(),
                    root,
                    depth + 1,
                );
                if let Some(properties) = value
                    .get("properties")
                    .and_then(serde_json::Value::as_object)
                {
                    for (key, value) in properties {
                        assert_eq!(expanded["properties"][key], serde_json::json!({}));
                        expanded["properties"][key] = expand(value, root, depth + 1);
                    }
                }
                return expanded;
            }
            if let Some(parts) = value.get("allOf").and_then(serde_json::Value::as_array) {
                assert_eq!(parts.len(), 2);
                let mut envelope = expand(&parts[0], root, depth + 1);
                let binding = expand(&parts[1], root, depth + 1);
                for (key, value) in binding["properties"].as_object().unwrap() {
                    assert_eq!(envelope["properties"][key], serde_json::json!({}));
                    envelope["properties"][key] = value.clone();
                }
                return envelope;
            }
            match value {
                serde_json::Value::Object(map) => {
                    let mut map = map
                        .iter()
                        .filter(|(key, value)| {
                            key.as_str() != "$defs"
                                && !(key.as_str() == "description" && value.is_string())
                        })
                        .map(|(key, value)| {
                            let expanded = match key.as_str() {
                                "enum" | "const" | "default" | "examples" => value.clone(),
                                _ => expand(value, root, depth + 1),
                            };
                            (key.clone(), expanded)
                        })
                        .collect::<serde_json::Map<_, _>>();
                    if map.get("type").and_then(serde_json::Value::as_str) == Some("string")
                        && map
                            .get("enum")
                            .and_then(serde_json::Value::as_array)
                            .is_some_and(|values| {
                                !values.is_empty() && values.iter().all(serde_json::Value::is_string)
                            })
                    {
                        map.remove("type");
                    }
                    serde_json::Value::Object(map)
                }
                serde_json::Value::Array(values) => serde_json::Value::Array(
                    values
                        .iter()
                        .map(|value| expand(value, root, depth + 1))
                        .collect(),
                ),
                _ => value.clone(),
            }
        }
        let worker = draft_schema();
        let inline = turn_schema(&crate::features::descriptors());
        assert_eq!(expand(&worker, &worker, 0), expand(&inline, &inline, 0));
        assert!(worker.to_string().len() < inline.to_string().len());
        assert_eq!(worker, draft_schema());
    }

    #[cfg(any(feature = "qwen35-evaluation", feature = "qwen35-worker-generate"))]
    #[test]
    fn native_window_plans_pass_the_full_worker_decoder_and_core_validation() {
        for operation in ["minimize", "restore"] {
            let content = plan(vec![
                serde_json::json!({"kind":"control_application_window","payload":{"application":"Example Editor","operation":operation,"window_title":"Quarterly notes"},"depends_on":[]}),
            ]);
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
            assert!(matches!(
                parse_turn(&content, Uuid::new_v4()).unwrap(),
                ModelTurn::Actions(_)
            ));
        }
    }

    #[cfg(any(feature = "qwen35-evaluation", feature = "qwen35-worker-generate"))]
    #[test]
    fn system_audio_plans_round_trip_through_the_full_worker_schema_and_core_validation() {
        use crate::domain::Action;
        use crate::system_audio::AudioRequest as R;
        for request in [
            R::Volume(37.5),
            R::Delta(-12.5),
            R::Muted(true),
            R::Muted(false),
        ] {
            let action = request.action();
            let Action::ChangeSetting {
                namespace,
                key,
                value,
            } = &action
            else {
                unreachable!()
            };
            let content = plan(vec![
                serde_json::json!({"kind":"change_setting","payload":{"namespace":namespace,"key":key,"value":value},"depends_on":[]}),
            ]);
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
            let ModelTurn::Actions(graph) = parse_turn(&content, Uuid::new_v4()).unwrap() else {
                panic!("audio plan expected")
            };
            assert_eq!(graph.nodes[0].proposal.action, action);
            assert!(
                !graph.nodes[0]
                    .proposal
                    .metadata
                    .contains_key("audio_output_anchor")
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
