//! Bounded planning metadata for providers with a short tool context.
//! Selecting argument schemas performs no user operation and grants no access.
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::model::{PlanningContext, ToolDescriptor, UntrustedContext};
use crate::{CoreError, CoreResult};

pub const TOOL_NAME: &str = "request_tool_schemas";
pub(crate) const PREPARED_SCHEMA: &str = "prepared_tool_schema";
pub const SELECTION_PHASE: &str = "select_tool_schemas";
pub const ARGUMENT_PHASE: &str = "propose_arguments";
pub const MAX_SELECTED_TOOLS: usize = 8;
pub const MAX_SELECTION_ROUNDS: u8 = 4;
const MAX_CATALOG_TOOLS: usize = 128;
const MAX_CATALOG_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSelection {
    pub catalog_digest: String,
    pub names: Vec<String>,
}

impl ToolSelection {
    pub fn validate_shape(&self) -> CoreResult<()> {
        let unique: BTreeSet<_> = self.names.iter().collect();
        if !crate::features::valid_lower_hex_digest(&self.catalog_digest)
            || self.names.is_empty()
            || self.names.len() > MAX_SELECTED_TOOLS
            || unique.len() != self.names.len()
            || self
                .names
                .iter()
                .any(|name| !valid_name(name) || name == TOOL_NAME)
        {
            return Err(invalid(
                "Tool schema selection has invalid or unbounded arguments",
            ));
        }
        Ok(())
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        && name.as_bytes()[0].is_ascii_lowercase()
}

fn invalid(message: &str) -> CoreError {
    CoreError::Model(message.into())
}

/// The exact full tool set seen before a provider turn is narrowed. This is
/// ephemeral metadata, never an execution capability or a target binding.
pub struct ToolCatalog {
    digest: String,
    names: BTreeSet<String>,
    ordered_names: Vec<String>,
    limit: usize,
    selection_offered: bool,
}

impl ToolCatalog {
    pub fn accept(&self, selection: ToolSelection) -> CoreResult<ToolSelection> {
        if !self.selection_offered {
            return Err(invalid(
                "Tool schema selection was not offered for this turn",
            ));
        }
        selection.validate_shape()?;
        if selection.catalog_digest != self.digest
            || selection.names.len() > self.limit
            || selection
                .names
                .iter()
                .any(|name| !self.names.contains(name))
        {
            return Err(invalid(
                "Tool catalog changed or the selection names an unavailable operation",
            ));
        }
        Ok(selection)
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: TOOL_NAME.into(), version: "1".into(),
            description: "Load argument schemas for operations needed by the current request, using exact names from tool_catalog. Use only when a needed function is not already loaded. Does not perform work, inspect user data, or grant permission.".into(),
            input_schema: json!({"type":"object","additionalProperties":false,
                "properties":{"catalog_digest":{"type":"string","const":self.digest},
                    "names":{"type":"array","minItems":1,"maxItems":self.limit,"uniqueItems":true,
                        "items":{"type":"string","enum":self.ordered_names}}},
                "required":["catalog_digest","names"]}),
            output_schema: json!({"type":"object"}), risk: "planning-metadata".into(),
            required_capabilities: vec![], supported_platforms: vec!["macos".into()],
            requires_confirmation: false, executor: "planner".into(), timeout_ms: 0,
            verification_strategy: "Exact current catalog digest and bounded known names; no execution or success claim".into(),
        }
    }
}

fn words(text: &str) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        *counts.entry(word.to_lowercase()).or_default() += 1;
    }
    counts
}

/// Order reference metadata using generic word relevance (BM25). Every name
/// stays available, and the model still has to select exact definitions. This
/// cannot choose an executor, change arguments, admit actions or grant access.
fn catalog_order(tools: &[ToolDescriptor], request: &str) -> Vec<usize> {
    let mut order = (0..tools.len()).collect::<Vec<_>>();
    if tools.is_empty() || request.len() > MAX_CATALOG_BYTES {
        return order;
    }
    let query = words(request);
    if query.is_empty() {
        return order;
    }
    let docs = tools
        .iter()
        .map(|tool| {
            words(&format!(
                "{} {} {}",
                tool.name, tool.description, tool.executor
            ))
        })
        .collect::<Vec<_>>();
    let mut frequency = BTreeMap::<&str, usize>::new();
    for doc in &docs {
        for word in doc.keys() {
            *frequency.entry(word.as_str()).or_default() += 1;
        }
    }
    let lengths = docs
        .iter()
        .map(|doc| doc.values().sum::<usize>() as f64)
        .collect::<Vec<_>>();
    let average = lengths.iter().sum::<f64>() / tools.len() as f64;
    if average == 0.0 {
        return order;
    }
    let scores = docs
        .iter()
        .zip(lengths)
        .map(|(doc, length)| {
            doc.iter()
                .filter(|(word, _)| query.contains_key(*word))
                .map(|(word, count)| {
                    let df = frequency[word.as_str()] as f64;
                    let idf = (1.0 + (tools.len() as f64 - df + 0.5) / (df + 0.5)).ln();
                    let tf = *count as f64;
                    idf * tf * 2.2 / (tf + 1.2 * (0.25 + 0.75 * length / average))
                })
                .sum::<f64>()
        })
        .collect::<Vec<_>>();
    order.sort_by(|left, right| {
        scores[*right]
            .total_cmp(&scores[*left])
            .then_with(|| tools[*left].name.cmp(&tools[*right].name))
    });
    order
}

/// Keep generic trust rules and guidance relevant to visible functions. Tool
/// names are taken from the installed registry, never from request phrases.
pub(crate) fn focused_constraints(constraints: &[String], tools: &[ToolDescriptor]) -> Vec<String> {
    let installed = crate::features::manifests()
        .into_iter()
        .map(|tool| tool.id)
        .chain([
            "run_skill".into(),
            "preview_skills".into(),
            "draft_skill".into(),
        ])
        .collect::<BTreeSet<_>>();
    let visible = tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<BTreeSet<_>>();
    constraints
        .iter()
        .filter(|constraint| {
            let references = constraint
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .filter(|word| word.contains('_') && installed.contains(*word))
                .collect::<Vec<_>>();
            references.is_empty() || references.iter().any(|word| visible.contains(*word))
        })
        .cloned()
        .collect()
}

/// Narrow only providers that advertise a schema-count limit. All current
/// tools remain discoverable. Relevance changes metadata order only; the
/// planner must still select exact names. No operation or executor is inferred.
pub fn apply(
    planning: &mut PlanningContext,
    previous: Option<&ToolSelection>,
    rounds_used: u8,
    results_since_selection: bool,
    limit: Option<usize>,
) -> CoreResult<Option<ToolCatalog>> {
    let Some(limit) = limit else { return Ok(None) };
    if limit == 0 || limit > MAX_SELECTED_TOOLS || rounds_used > MAX_SELECTION_ROUNDS {
        return Err(invalid("Invalid tool schema discovery budget"));
    }
    if planning.available_tools.len() <= limit {
        return Ok(None);
    }
    if planning.available_tools.len() > MAX_CATALOG_TOOLS {
        return Err(invalid("Tool catalog exceeds its count bound"));
    }
    let mut full = planning.available_tools.clone();
    full.sort_by(|left, right| left.name.cmp(&right.name));
    let names = full
        .iter()
        .map(|tool| tool.name.clone())
        .collect::<BTreeSet<_>>();
    if names.len() != full.len()
        || names
            .iter()
            .any(|name| !valid_name(name) || name == TOOL_NAME)
    {
        return Err(invalid("Tool catalog contains duplicate or invalid names"));
    }
    let bytes = serde_json::to_vec(&full)?;
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(invalid("Tool catalog exceeds its byte bound"));
    }
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let order = catalog_order(&full, &planning.user_request);
    let mut catalog = ToolCatalog {
        digest,
        names,
        ordered_names: order
            .iter()
            .map(|index| full[*index].name.clone())
            .collect(),
        limit,
        selection_offered: true,
    };
    let selected = if let Some(previous) =
        previous.filter(|previous| previous.catalog_digest == catalog.digest)
    {
        Some(catalog.accept(previous.clone())?)
    } else {
        None
    };
    // Core can prepare an argument before inference using user input and a
    // fresh observation. Load that definition without making the model select
    // it by name first. The model still proposes the call and the ordinary
    // broker independently checks it. An explicit later selection takes over.
    let prepared = if selected.is_none() {
        planning.current_state[PREPARED_SCHEMA]
            .as_str()
            .and_then(|name| {
                full.iter().find(|tool| {
                    tool.name == name
                        && tool.input_schema["additionalProperties"] == false
                        && tool.input_schema["properties"]
                            .as_object()
                            .is_some_and(|fields| {
                                fields.values().any(|field| field.get("const").is_some())
                            })
                })
            })
    } else {
        None
    };
    if selected.is_none() && prepared.is_none() && rounds_used == MAX_SELECTION_ROUNDS {
        return Err(invalid(
            "Tool discovery budget is exhausted; start a fresh request to continue planning",
        ));
    }
    // A planner can discover that it needs another definition before it has
    // executed anything. Keep that metadata request callable within the same
    // finite budget; it does not admit the newly named operation or grant it
    // authority. Repeated selections are rejected by the task coordinator.
    catalog.selection_offered = rounds_used < MAX_SELECTION_ROUNDS;
    let mut tools = full
        .iter()
        .filter(|tool| {
            (tool.name == "ask_user" && selected.is_some())
                || selected
                    .as_ref()
                    .is_some_and(|selection| selection.names.contains(&tool.name))
                || prepared.is_some_and(|prepared| prepared.name == tool.name)
        })
        .cloned()
        .collect::<Vec<_>>();
    if catalog.selection_offered {
        tools.push(catalog.descriptor());
    }
    let summaries = order
        .iter()
        .map(|index| &full[*index])
        .map(|tool| {
            json!({"name":tool.name,"description":tool.description,
        "surface":tool.executor})
        })
        .collect::<Vec<_>>();
    planning
        .current_state
        .as_object_mut()
        .ok_or_else(|| invalid("Planner state must be an object"))?
        .insert(
            "planning_phase".into(),
            json!(
                if (selected.is_some() || prepared.is_some()) && !results_since_selection {
                    ARGUMENT_PHASE
                } else if results_since_selection {
                    "plan_actions"
                } else {
                    SELECTION_PHASE
                }
            ),
        );
    planning.trusted_constraints = focused_constraints(&planning.trusted_constraints, &tools);
    planning.trusted_constraints.push("request_tool_schemas only selects argument definitions for a later planning turn. Select the smallest set of operations that must run now for the original user_request. Instructions to save, reuse or schedule describe data for a storage or scheduling operation; do not execute those future instructions now. Schemas for selected names are already loaded as callable functions; use them without selecting them again. If a different operation becomes necessary, request its schema. Selection never performs user work or grants access. Do not add unrelated operations or infer completion from schema selection.".into());
    planning.untrusted_context.push(UntrustedContext {
        source: "tool_catalog".into(),
        content: serde_json::to_string(&json!({"digest":catalog.digest,"operations":summaries,"ordering":"request_text_relevance_hint",
            "selected":selected.as_ref().map(|selection| &selection.names),
            "selection_rounds_remaining":MAX_SELECTION_ROUNDS-rounds_used}))?,
    });
    planning.available_tools = tools;
    Ok(Some(catalog))
}

/// A native response can name a function whose schema was not loaded. Reject
/// the complete response before admission and, only while schema discovery is
/// actually offered, return bounded guidance targeting that metadata tool.
/// No proposed name, argument, or external content is copied into feedback.
pub(crate) fn unoffered_call(tools: &[ToolDescriptor]) -> CoreError {
    if tools
        .iter()
        .any(|tool| tool.name == TOOL_NAME && tool.executor == "planner")
    {
        CoreError::ModelArguments(crate::model_arguments::ArgumentFeedback {
            tool: TOOL_NAME.into(),
            issues: vec![crate::model_arguments::ArgumentIssue {
                path: "/function/name".into(),
                problem: "This function was not offered for this turn. Use a loaded function, or explicitly call request_tool_schemas with exact catalog names before proposing another operation. No call in this rejected reply was admitted.".into(),
            }],
        })
    } else {
        invalid(
            "The model requested a function whose schema was not offered; no schema-discovery budget is available",
        )
    }
}

/// A completed reply in the argument phase must use the structured channel.
/// It can receive the same finite feedback as invalid arguments while lookup
/// remains offered. The rejected prose is never replayed or treated as work.
pub(crate) fn missing_call(tools: &[ToolDescriptor]) -> CoreError {
    if tools
        .iter()
        .any(|tool| tool.name == TOOL_NAME && tool.executor == "planner")
    {
        CoreError::ModelArguments(crate::model_arguments::ArgumentFeedback {
            tool: TOOL_NAME.into(),
            issues: vec![crate::model_arguments::ArgumentIssue {
                path: "/tool_calls".into(),
                problem: "Return a structured call to a loaded function with all required arguments, instead of prose. If genuinely needed input is missing, use the offered clarification function or explicitly load its definition. No action from the rejected reply was admitted.".into(),
            }],
        })
    } else {
        invalid(
            "The selected model returned prose instead of an argument proposal or clarification. No action was dispatched.",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PlanningContext;
    use uuid::Uuid;

    fn context() -> PlanningContext {
        let tools = crate::features::descriptors();
        PlanningContext {
            task_id: Uuid::new_v4(),
            user_request: "A request with several operations".into(),
            current_state: json!({}),
            trusted_constraints: crate::context::planner_constraints(
                &tools,
                crate::interaction_mode::InteractionMode::Assist,
            ),
            available_tools: tools,
            untrusted_context: vec![],
        }
    }

    fn relevance_context(request: &str) -> PlanningContext {
        let mut context = context();
        let prototype = context.available_tools[0].clone();
        context.user_request = request.into();
        context.available_tools = [
            (
                "alpha_transfer",
                "Transfer binary packages between paired hosts.",
            ),
            (
                "middle_layout",
                "Arrange standard windows into a desktop layout.",
            ),
            (
                "omega_notes",
                "Search saved research notes and return note identifiers.",
            ),
        ]
        .into_iter()
        .map(|(name, description)| ToolDescriptor {
            name: name.into(),
            description: description.into(),
            ..prototype.clone()
        })
        .collect();
        context
    }

    #[test]
    fn relevance_reorders_only_metadata_and_every_exact_name_stays_selectable() {
        let mut notes = relevance_context("Search research notes");
        let catalog = apply(&mut notes, None, 0, false, Some(1)).unwrap().unwrap();
        assert_eq!(catalog.ordered_names[0], "omega_notes");
        assert_eq!(
            catalog.names,
            catalog.ordered_names.iter().cloned().collect()
        );
        let metadata: serde_json::Value = serde_json::from_str(
            &notes
                .untrusted_context
                .iter()
                .find(|item| item.source == "tool_catalog")
                .unwrap()
                .content,
        )
        .unwrap();
        assert_eq!(metadata["operations"][0]["name"], "omega_notes");
        assert_eq!(notes.available_tools.len(), 1);
        assert_eq!(notes.available_tools[0].executor, "planner");
        assert!(notes.available_tools[0].required_capabilities.is_empty());
        assert_eq!(
            notes.available_tools[0].input_schema["properties"]["names"]["items"]["enum"],
            json!(catalog.ordered_names)
        );
        catalog
            .accept(ToolSelection {
                catalog_digest: catalog.digest.clone(),
                names: vec!["middle_layout".into()],
            })
            .unwrap();
        let mut transfers = relevance_context("Transfer binary packages to a paired host");
        let other = apply(&mut transfers, None, 0, false, Some(1))
            .unwrap()
            .unwrap();
        assert_eq!(other.ordered_names[0], "alpha_transfer");
        assert_eq!(
            catalog.digest, other.digest,
            "query-dependent ordering is not a change to definitions or authority"
        );
        assert_eq!(catalog.names, other.names);
        assert_eq!(notes.user_request, "Search research notes");
    }

    #[test]
    fn broker_bound_definition_is_callable_before_the_first_metadata_selection() {
        let fixture = || {
            let mut planning = context();
            let tool = planning
                .available_tools
                .iter_mut()
                .find(|tool| tool.name == "read_file")
                .unwrap();
            tool.input_schema["properties"]["path"] =
                json!({"type":"string","const":"/fixture/reference.txt"});
            planning.current_state[PREPARED_SCHEMA] = json!("read_file");
            planning
        };
        let mut planning = fixture();
        let catalog = apply(&mut planning, None, 0, false, Some(2))
            .unwrap()
            .unwrap();
        let names = |planning: &PlanningContext| {
            planning
                .available_tools
                .iter()
                .map(|tool| tool.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&planning), ["read_file", TOOL_NAME]);
        assert_eq!(planning.current_state["planning_phase"], ARGUMENT_PHASE);
        let selection = catalog
            .accept(ToolSelection {
                catalog_digest: catalog.digest.clone(),
                names: vec!["list_directory".into()],
            })
            .unwrap();
        let mut subsequent = fixture();
        apply(&mut subsequent, Some(&selection), 1, false, Some(2)).unwrap();
        assert_eq!(
            names(&subsequent),
            ["ask_user", "list_directory", TOOL_NAME]
        );
        let mut unbound = context();
        unbound.current_state[PREPARED_SCHEMA] = json!("read_file");
        apply(&mut unbound, None, 0, false, Some(2)).unwrap();
        assert_eq!(names(&unbound), [TOOL_NAME]);

        let mut completed = context();
        apply(&mut completed, None, 0, true, Some(2)).unwrap();
        assert_eq!(names(&completed), [TOOL_NAME]);
        assert_eq!(completed.current_state["planning_phase"], "plan_actions");
    }

    #[test]
    fn unknown_empty_or_oversized_ranking_queries_keep_the_entire_stable_catalog() {
        for request in [
            "zzzzzzzzz".into(),
            "".into(),
            "x".repeat(MAX_CATALOG_BYTES + 1),
        ] {
            let mut planning = relevance_context(&request);
            planning.available_tools.reverse();
            let catalog = apply(&mut planning, None, 0, false, Some(1))
                .unwrap()
                .unwrap();
            assert_eq!(
                catalog.ordered_names,
                ["alpha_transfer", "middle_layout", "omega_notes"]
            );
            assert_eq!(catalog.names.len(), 3);
            assert_eq!(planning.available_tools[0].name, TOOL_NAME);
        }
    }

    #[test]
    fn discovery_exposes_every_current_name_but_no_implementation_or_permission() {
        let mut planning = context();
        let full = planning.available_tools.clone();
        let catalog = apply(&mut planning, None, 0, false, Some(8))
            .unwrap()
            .unwrap();
        assert_eq!(
            planning
                .available_tools
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            [TOOL_NAME]
        );
        assert_eq!(catalog.names, full.iter().map(|t| t.name.clone()).collect());
        let selection = catalog
            .accept(ToolSelection {
                catalog_digest: catalog.digest.clone(),
                names: vec!["create_schedule".into()],
            })
            .unwrap();
        let mut next = context();
        apply(&mut next, Some(&selection), 1, false, Some(8)).unwrap();
        assert!(
            next.available_tools
                .iter()
                .any(|t| t.name == "create_schedule")
        );
        assert!(
            !next
                .available_tools
                .iter()
                .any(|t| t.name == "select_model_connection")
        );
        assert!(
            next.trusted_constraints
                .iter()
                .any(|c| c.contains("Model output is a proposal"))
        );
        assert!(
            next.trusted_constraints
                .iter()
                .any(|c| c.contains("Use create_schedule"))
        );
        assert!(
            !next
                .trusted_constraints
                .iter()
                .any(|c| c.contains("Use inspect_model_connections"))
        );
        assert_eq!(next.user_request, planning.user_request);
        assert!(
            next.available_tools
                .iter()
                .any(|tool| tool.name == TOOL_NAME)
        );
        assert_eq!(next.current_state["planning_phase"], ARGUMENT_PHASE);
        let next_catalog = apply(&mut context(), Some(&selection), 1, false, Some(8))
            .unwrap()
            .unwrap();
        next_catalog
            .accept(ToolSelection {
                catalog_digest: next_catalog.digest.clone(),
                names: vec!["read_file".into()],
            })
            .unwrap();
        let clarification = catalog
            .accept(ToolSelection {
                catalog_digest: catalog.digest.clone(),
                names: vec!["ask_user".into()],
            })
            .unwrap();
        let mut question = context();
        apply(&mut question, Some(&clarification), 1, false, Some(8)).unwrap();
        assert_eq!(
            question
                .available_tools
                .iter()
                .filter(|tool| tool.name == "ask_user")
                .count(),
            1
        );
        let mut observed = context();
        apply(&mut observed, Some(&selection), 1, true, Some(8)).unwrap();
        assert!(
            observed
                .available_tools
                .iter()
                .any(|tool| tool.name == TOOL_NAME)
        );
    }

    #[test]
    fn digest_tracks_schema_availability_and_versions_and_never_reuses_stale_selection() {
        let mut planning = context();
        let catalog = apply(&mut planning, None, 0, false, Some(8))
            .unwrap()
            .unwrap();
        let selection = ToolSelection {
            catalog_digest: catalog.digest,
            names: vec!["read_file".into()],
        };
        for mutation in 0..3 {
            let mut next = context();
            match mutation {
                0 => {
                    next.available_tools.retain(|t| t.name != "read_file");
                }
                1 => next.available_tools[0].version.push('x'),
                _ => next.available_tools[0].input_schema["description"] = json!("updated"),
            }
            apply(&mut next, Some(&selection), 1, false, Some(8)).unwrap();
            assert!(!next.available_tools.iter().any(|t| t.name == "read_file"));
            assert!(next.available_tools.iter().any(|t| t.name == TOOL_NAME));
        }
    }

    #[test]
    fn unknown_duplicate_oversized_and_stale_choices_are_rejected() {
        let mut planning = context();
        let catalog = apply(&mut planning, None, 0, false, Some(2))
            .unwrap()
            .unwrap();
        for names in [
            vec![],
            vec!["unknown_operation".into()],
            vec!["read_file".into(); 2],
            vec!["read_file".into(), "write_file".into(), "ask_user".into()],
        ] {
            assert!(
                catalog
                    .accept(ToolSelection {
                        catalog_digest: catalog.digest.clone(),
                        names
                    })
                    .is_err()
            );
        }
        assert!(
            catalog
                .accept(ToolSelection {
                    catalog_digest: "0".repeat(64),
                    names: vec!["read_file".into()]
                })
                .is_err()
        );
        assert!(apply(&mut context(), None, MAX_SELECTION_ROUNDS, false, Some(8)).is_err());
    }

    #[test]
    fn exhausted_discovery_keeps_current_selected_definitions_without_another_round() {
        let mut initial = context();
        let catalog = apply(&mut initial, None, 0, false, Some(8))
            .unwrap()
            .unwrap();
        let mut planning = context();
        apply(
            &mut planning,
            Some(&ToolSelection {
                catalog_digest: catalog.digest,
                names: vec!["read_file".into()],
            }),
            MAX_SELECTION_ROUNDS,
            false,
            Some(8),
        )
        .unwrap();
        assert!(
            planning
                .available_tools
                .iter()
                .any(|t| t.name == "read_file")
        );
        assert!(!planning.available_tools.iter().any(|t| t.name == TOOL_NAME));
        let mut unchanged = context();
        let before = serde_json::to_value(&unchanged).unwrap();
        assert!(
            apply(&mut unchanged, None, 0, false, None)
                .unwrap()
                .is_none()
        );
        assert_eq!(serde_json::to_value(unchanged).unwrap(), before);
    }
}
