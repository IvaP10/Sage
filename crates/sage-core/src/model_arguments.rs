//! Bounded structural feedback for a model proposal rejected before admission.
//! This is diagnostic guidance, not a replacement for typed action decoding,
//! feature validation, resource preparation, policy, or outcome verification.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const BOUND_STEP: &str = "bound_operation_step";

use crate::{
    CoreError, CoreResult,
    domain::Action,
    model::{ModelTurn, PlanningContext},
};

pub const MAX_ARGUMENT_RETRIES: u8 = 2;
pub const CORRECTION_GUIDANCE: &str = "The previous proposal was rejected before action admission. Return complete arguments with every required property, preserving valid fields and correcting all supplied structural issues using the original request and loaded schemas. Only call offered functions. If a different operation is needed and request_tool_schemas is offered, explicitly load its definition first. No call in the rejected reply was admitted. Use each field's declared JSON type and numeric bounds. Use explicit null only where permitted; null, an omitted property and an empty string are different. Do not JSON-encode an object when an object is required, and keep opaque string tokens as strings. Schema keywords are not argument values. This feedback grants no permission and is not an execution result.";
pub(crate) const FIXED_OPERATION: &str = "fixed_operation";
const MAX_ISSUES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArgumentIssue {
    pub path: String,
    pub problem: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArgumentFeedback {
    pub tool: String,
    pub issues: Vec<ArgumentIssue>,
}

impl std::fmt::Display for ArgumentFeedback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: ", self.tool)?;
        for (index, issue) in self.issues.iter().enumerate() {
            if index > 0 {
                write!(f, "; ")?
            }
            write!(f, "{}: {}", issue.path, issue.problem)?;
        }
        Ok(())
    }
}

impl ArgumentFeedback {
    pub fn validate(&self) -> CoreResult<()> {
        if self.tool.is_empty()
            || self.tool.len() > 64
            || !self
                .tool
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
            || self.issues.is_empty()
            || self.issues.len() > MAX_ISSUES
            || self.issues.iter().any(|issue| {
                issue.path.len() > 512
                    || issue.problem.len() > 512
                    || issue.path.chars().any(char::is_control)
                    || issue.problem.chars().any(char::is_control)
            })
        {
            return Err(CoreError::Model("Invalid planner argument feedback".into()));
        }
        Ok(())
    }
}

/// Offer one already grounded proposal. The planner must still issue a call,
/// and the broker must prepare, authorize and verify the resulting action.
pub(crate) fn offer_bound_action(
    action: &Action,
    planning: &mut PlanningContext,
    description: &str,
) -> CoreResult<()> {
    planning.available_tools.retain(|tool| tool.name == action.kind());
    let tool = planning.available_tools.first_mut().ok_or_else(|| {
        CoreError::ExecutorUnavailable("The requested operation is unavailable in the current mode or client.".into())
    })?;
    let mut values = serde_json::to_value(action)?;
    if tool.input_schema.get("properties").is_none()
        && let Some(alternatives) = tool.input_schema.get("anyOf").and_then(Value::as_array) {
        values.as_object_mut().ok_or_else(|| CoreError::InvalidAction("Expected a typed operation.".into()))?.remove("type");
        let mut matching = alternatives.iter().filter(|schema| check(&tool.name, &values, schema).is_ok());
        let selected = matching.next().filter(|_| matching.next().is_none()).ok_or_else(|| {
            CoreError::InvalidAction("The bound operation does not select a unique argument form.".into())
        })?;
        tool.input_schema = selected.clone();
    }
    let properties = tool.input_schema["properties"].as_object_mut().ok_or_else(|| {
        CoreError::InvalidAction("The bound operation is missing its argument definition".into())
    })?;
    for (name, property) in properties {
        let value = values.get(name).ok_or_else(|| {
            CoreError::InvalidAction("The bound argument definition does not match its operation".into())
        })?;
        // An exact typed value can omit a nested field with a serde default.
        // The unbound input schema describes what a planner must spell out.
        *property = json!({"const":value});
    }
    tool.description = description.into();
    planning.current_state["planning_phase"] = json!(crate::tool_discovery::ARGUMENT_PHASE);
    planning.current_state[FIXED_OPERATION] = json!(tool.name);
    planning.trusted_constraints.push(
        "Propose the one offered operation now. Its arguments are already bound. Wait for verification before reporting an outcome.".into(),
    );
    Ok(())
}

pub(crate) fn require_bound_action(action: &Action, turn: &ModelTurn) -> CoreResult<()> {
    if let ModelTurn::Actions(graph) = turn
        && let [node] = graph.nodes.as_slice()
        && node.proposal.action == *action
    {
        return Ok(());
    }
    Err(CoreError::ModelArguments(ArgumentFeedback {
        tool: action.kind().into(),
        issues: vec![ArgumentIssue {
            path: "/".into(),
            problem: "Propose the single offered operation with its exact bound arguments.".into(),
        }],
    }))
}

/// Check supported structural keywords and report every bounded issue. Values
/// are never quoted in feedback, including unknown keys. Unhandled schema
/// keywords still require the ordinary typed decoder and feature contracts.
pub(crate) fn check(tool: &str, value: &Value, schema: &Value) -> CoreResult<()> {
    let issues = inspect(value, schema, "", 0, &mut 20_000);
    if issues.is_empty() {
        return Ok(());
    }
    let feedback = ArgumentFeedback {
        tool: tool.into(),
        issues,
    };
    feedback.validate()?;
    Err(CoreError::ModelArguments(feedback))
}

fn issue(path: &str, problem: &str) -> ArgumentIssue {
    ArgumentIssue {
        path: if path.is_empty() {
            "/".into()
        } else {
            path.chars().take(512).collect()
        },
        problem: problem.into(),
    }
}
fn child(path: &str, key: &str) -> String {
    format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"))
}
fn matches_type(value: &Value, kind: &str) -> bool {
    match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        "integer" => value
            .as_f64()
            .is_some_and(|number| number.is_finite() && number.fract() == 0.0),
        _ => true,
    }
}

// Diagnostic expectations come only from the offered schema. Never copy a
// rejected value, an unknown key, or arbitrary schema text into feedback.
fn declared_types(schema: &Value) -> String {
    let kinds = match schema.get("type") {
        Some(Value::String(kind)) => vec![kind.as_str()],
        Some(Value::Array(kinds)) => kinds.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let kinds = kinds
        .into_iter()
        .filter(|kind| {
            matches!(
                *kind,
                "object" | "array" | "string" | "boolean" | "null" | "number" | "integer"
            )
        })
        .collect::<std::collections::BTreeSet<_>>();
    kinds.into_iter().collect::<Vec<_>>().join(" or ")
}

fn inspect(
    value: &Value,
    schema: &Value,
    path: &str,
    depth: usize,
    remaining: &mut usize,
) -> Vec<ArgumentIssue> {
    if depth >= 32 || *remaining == 0 {
        return vec![issue(
            path,
            "Argument structure exceeds the diagnostic bound.",
        )];
    }
    *remaining -= 1;
    if schema == &Value::Bool(false) {
        return vec![issue(path, "This value is not allowed by the schema.")];
    }
    let Some(fields) = schema.as_object() else {
        return vec![];
    };
    let mut errors = Vec::new();
    if let Some(expected) = fields.get("const")
        && value != expected
    {
        errors.push(issue(path, "Value does not match the fixed schema value."));
    }
    if let Some(values) = fields.get("enum").and_then(Value::as_array)
        && !values.contains(value)
    {
        errors.push(issue(path, "Value is outside the declared enum."));
    }
    if let Some(kind) = fields.get("type") {
        let matches = if let Some(kind) = kind.as_str() {
            matches_type(value, kind)
        } else {
            kind.as_array().is_none_or(|kinds| {
                kinds
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|kind| matches_type(value, kind))
            })
        };
        if !matches {
            errors.push(issue(path,"Value must have the declared JSON type. Do not use a JSON-encoded string when an object is required; keep opaque string tokens as strings."));
            return errors;
        }
    }
    for keyword in ["anyOf", "oneOf"] {
        if let Some(branches) = fields.get(keyword).and_then(Value::as_array) {
            let candidates = branches
                .iter()
                .map(|branch| inspect(value, branch, path, depth + 1, remaining))
                .collect::<Vec<_>>();
            let valid = candidates
                .iter()
                .filter(|candidate| candidate.is_empty())
                .count();
            if valid == 0 {
                // A discriminator mismatch costs more than a missing field,
                // so feedback follows the branch selected by the proposal.
                if let Some(best) = candidates.into_iter().min_by_key(|candidate| {
                    candidate
                        .iter()
                        .map(|e| {
                            if e.problem.contains("enum") || e.problem.contains("fixed schema") {
                                10
                            } else {
                                1
                            }
                        })
                        .sum::<usize>()
                }) {
                    errors.extend(best)
                }
            } else if keyword == "oneOf" && valid != 1 {
                errors.push(issue(
                    path,
                    "Value matches more than one mutually exclusive schema variant.",
                ));
            }
        }
    }
    if let Some(branches) = fields.get("allOf").and_then(Value::as_array) {
        for branch in branches {
            errors.extend(inspect(value, branch, path, depth + 1, remaining));
            if errors.len() >= MAX_ISSUES {
                break;
            }
        }
    }
    if let Some(object) = value.as_object() {
        if let Some(required) = fields.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    let types = declared_types(&schema["properties"][key]);
                    let problem = if types.is_empty() {
                        "Required property is missing. Include it in the complete arguments.".into()
                    } else {
                        format!(
                            "Required property is missing. Include it with JSON type {types}; an omitted property is not null."
                        )
                    };
                    errors.push(issue(&child(path, key), &problem));
                }
            }
        }
        if let Some(properties) = fields.get("properties").and_then(Value::as_object) {
            if fields.get("additionalProperties") == Some(&Value::Bool(false))
                && object.keys().any(|key| !properties.contains_key(key))
            {
                let names = properties.keys().cloned().collect::<Vec<_>>().join(", ");
                let problem = if properties.is_empty() {
                    "Supply an empty object.".into()
                } else if names.len() <= 320
                    && names.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b',' | b' ')
                    })
                {
                    format!("This object allows only the properties {names}.")
                } else {
                    "Supply only the declared properties of this object.".into()
                };
                errors.push(issue(path, &problem));
            }
            for (key, field) in properties {
                if let Some(value) = object.get(key) {
                    errors.extend(inspect(
                        value,
                        field,
                        &child(path, key),
                        depth + 1,
                        remaining,
                    ));
                    if errors.len() >= MAX_ISSUES {
                        break;
                    }
                }
            }
        }
    }
    if let Some(array) = value.as_array() {
        if fields
            .get("minItems")
            .and_then(Value::as_u64)
            .is_some_and(|bound| (array.len() as u64) < bound)
        {
            errors.push(issue(path, "Array has fewer items than required."));
        }
        if fields
            .get("maxItems")
            .and_then(Value::as_u64)
            .is_some_and(|bound| (array.len() as u64) > bound)
        {
            errors.push(issue(path, "Array exceeds its item limit."));
            errors.truncate(MAX_ISSUES);
            return errors;
        }
        if fields.get("uniqueItems") == Some(&Value::Bool(true)) && {
            let mut seen = std::collections::BTreeSet::new();
            array.iter().any(|item| !seen.insert(item.to_string()))
        } {
            errors.push(issue(path, "Array items must be unique."));
        }
        if let Some(items) = fields
            .get("items")
            .filter(|items| items.is_object() || items.is_boolean())
        {
            for (index, item) in array.iter().enumerate() {
                errors.extend(inspect(
                    item,
                    items,
                    &format!("{path}/{index}"),
                    depth + 1,
                    remaining,
                ));
                if errors.len() >= MAX_ISSUES {
                    break;
                }
            }
        }
    }
    if let Some(text) = value.as_str() {
        let length = text.chars().count() as u64;
        if let Some(bound) = fields.get("minLength").and_then(Value::as_u64)
            && length < bound
        {
            let null = fields
                .get("type")
                .and_then(Value::as_array)
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == "null"));
            let alternative = if null {
                " Explicit null is also allowed; an empty string is not null."
            } else {
                ""
            };
            errors.push(issue(
                path,
                &format!("Text must contain at least {bound} characters.{alternative}"),
            ));
        }
        if fields
            .get("maxLength")
            .and_then(Value::as_u64)
            .is_some_and(|bound| length > bound)
        {
            errors.push(issue(path, "Text exceeds its length limit."));
        }
        if let Some(pattern) = fields
            .get("pattern")
            .and_then(Value::as_str)
            .filter(|pattern| pattern.len() <= 512)
            && let Ok(regex) = regex::RegexBuilder::new(pattern)
                .size_limit(64 * 1024)
                .dfa_size_limit(64 * 1024)
                .build()
            && !regex.is_match(text)
        {
            errors.push(issue(path, "Text must match the field's declared pattern. Copy required identifiers and digests from current observations; load a read/inspection definition if they are missing."));
        }
        match fields.get("format").and_then(Value::as_str) {
            Some("uuid") if !uuid::Uuid::parse_str(text).is_ok_and(|id| !id.is_nil()) => errors.push(issue(
                path,
                "Use a nonzero UUID from current observations; load a read/inspection definition if the ID is missing.",
            )),
            Some("date-time") if chrono::DateTime::parse_from_rfc3339(text).is_err() => errors
                .push(issue(
                    path,
                    "Use a complete RFC3339 date-time with a timezone offset.",
                )),
            _ => {}
        }
    }
    if let Some(number) = value.as_f64() {
        if let Some(bound) = fields.get("minimum").and_then(Value::as_f64)
            && number < bound
        {
            errors.push(issue(
                path,
                &format!("Number must be at least {bound}, the schema minimum."),
            ));
        }
        if let Some(bound) = fields.get("maximum").and_then(Value::as_f64)
            && number > bound
        {
            errors.push(issue(
                path,
                &format!("Number must be at most {bound}, the schema maximum."),
            ));
        }
    }
    errors.truncate(MAX_ISSUES);
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn identifier_and_pattern_feedback_is_bounded_and_never_echoes_rejected_data() {
        let schema = json!({"type":"object","properties":{
            "id":{"type":"string","format":"uuid"},
            "digest":{"type":"string","pattern":"^[0-9a-f]{64}$"}},"required":["id","digest"]});
        let Err(CoreError::ModelArguments(feedback)) = check(
            "fixture",
            &json!({
                "id":uuid::Uuid::nil(),"digest":"private-invalid-marker"
            }),
            &schema,
        ) else {
            panic!("invalid identifiers")
        };
        assert!(
            feedback
                .issues
                .iter()
                .any(|issue| issue.path == "/id" && issue.problem.contains("nonzero UUID"))
        );
        assert!(
            feedback
                .issues
                .iter()
                .any(|issue| issue.path == "/digest" && issue.problem.contains("declared pattern"))
        );
        assert!(
            !serde_json::to_string(&feedback)
                .unwrap()
                .contains("private-invalid-marker")
        );
        check(
            "fixture",
            &json!({"id":uuid::Uuid::new_v4(),"digest":"a".repeat(64)}),
            &schema,
        )
        .unwrap();
        assert!(
            check(
                "fixture",
                &json!({"id":uuid::Uuid::new_v4(),"digest":"A".repeat(64)}),
                &schema
            )
            .is_err()
        );
        // Unsupported pattern dialects still need the ordinary typed feature
        // validator; diagnostic regex handling never claims to authorize them.
        check(
            "fixture",
            &json!("literal"),
            &json!({"type":"string","pattern":"(?=a)"}),
        )
        .unwrap();
        check(
            "fixture",
            &json!("literal"),
            &json!({"type":"string","pattern":"x".repeat(513)}),
        )
        .unwrap();
        check(
            "fixture",
            &json!({"pattern":"opaque-value"}),
            &json!({"type":"object","properties":{"pattern":{"type":"string"}}}),
        )
        .unwrap();
    }

    #[test]
    fn correction_feedback_states_nullable_types_and_schema_bounds_without_rejected_values() {
        let schema = json!({"type":"object","additionalProperties":false,
            "properties":{"cursor":{"type":["string","null"],"minLength":1},
                "limit":{"type":"integer","minimum":1,"maximum":10}},
            "required":["cursor","limit"]});
        let Err(CoreError::ModelArguments(feedback)) = check(
            "fixture",
            &json!({
                "cursor":"", "limit":731, "secret-unknown-key":"do-not-echo"
            }),
            &schema,
        ) else {
            panic!("invalid arguments")
        };
        let encoded = serde_json::to_string(&feedback).unwrap();
        assert!(feedback.issues.iter().any(|issue| issue.path == "/cursor"
            && issue.problem.contains("Explicit null")
            && issue.problem.contains("at least 1")));
        assert!(
            feedback
                .issues
                .iter()
                .any(|issue| issue.path == "/limit" && issue.problem.contains("at most 10"))
        );
        assert!(
            !encoded.contains("731")
                && !encoded.contains("secret-unknown-key")
                && !encoded.contains("do-not-echo")
        );
        let Err(CoreError::ModelArguments(missing)) =
            check("fixture", &json!({"limit":5}), &schema)
        else {
            panic!("missing cursor")
        };
        assert!(missing.issues.iter().any(|issue| issue.path == "/cursor"
            && issue.problem.contains("null or string")
            && issue.problem.contains("omitted property is not null")));
        check("fixture", &json!({"cursor":null,"limit":10}), &schema).unwrap();
        check(
            "fixture",
            &json!({"cursor":"{\"opaque\":\"token\"}","limit":1}),
            &schema,
        )
        .unwrap();
    }

    #[test]
    fn nested_feedback_reports_missing_and_extra_fields_without_echoing_data() {
        let schema = crate::schedule_control::input_schema();
        let bad = json!({"schedule":{"name":"Private fixture","instructions":"Opaque content","expires_at":"2030-01-01T00:00:00Z","maximum_runs":1,"resources":[{"root":"/tmp/input","effects":["read"],"password-key-with-private-content":"private marker"}],"trigger":{"kind":"file_condition","path":"/tmp/input/future"}}});
        let Err(CoreError::ModelArguments(feedback)) = check("create_schedule", &bad, &schema)
        else {
            panic!("invalid arguments")
        };
        assert!(
            feedback
                .issues
                .iter()
                .any(|issue| issue.path == "/schedule/trigger/condition")
        );
        assert!(
            feedback
                .issues
                .iter()
                .any(|issue| issue.path == "/schedule/resources/0"
                    && issue.problem.contains("effects, root"))
        );
        let encoded = serde_json::to_string(&feedback).unwrap();
        assert!(
            !encoded.contains("private marker")
                && !encoded.contains("password-key")
                && !encoded.contains("Opaque content")
        );
        let mut fixed = bad;
        fixed["schedule"]["resources"][0]
            .as_object_mut()
            .unwrap()
            .remove("password-key-with-private-content");
        fixed["schedule"]["trigger"]["condition"] = json!("file_exists");
        check("create_schedule", &fixed, &schema).unwrap();
        let encoded_string = json!({"schedule":fixed["schedule"].to_string()});
        assert!(matches!(
            check("create_schedule", &encoded_string, &schema),
            Err(CoreError::ModelArguments(_))
        ));
    }

    #[test]
    fn schema_keywords_inside_literal_values_are_never_executed_or_interpreted() {
        let schema = json!({"type":"object","additionalProperties":false,"properties":{"const":{"type":"string"},"allOf":{"type":"string"}},"required":["const","allOf"]});
        check(
            "fixture",
            &json!({"const":"$ref","allOf":"required"}),
            &schema,
        )
        .unwrap();
        assert!(matches!(
            check(
                "fixture",
                &json!({"const":false,"allOf":"literal"}),
                &schema
            ),
            Err(CoreError::ModelArguments(_))
        ));
    }
}
