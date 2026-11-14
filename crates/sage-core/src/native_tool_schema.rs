//! Model-visible schema presentation. Original union constraints are retained;
//! this module cannot validate, repair or authorize a proposed action.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

pub(crate) fn present(schema: &Value) -> Value {
    visit(schema, 0, &mut 20_000)
}

fn visit(schema: &Value, depth: usize, remaining: &mut usize) -> Value {
    if depth >= 32 || *remaining == 0 {
        return schema.clone();
    }
    *remaining -= 1;
    let Some(mut object) = schema.as_object().cloned() else {
        return schema.clone();
    };
    // Walk schema positions only. Objects stored as const/enum data, and
    // property names which resemble schema operators, remain literal data.
    for key in ["properties", "patternProperties", "$defs", "definitions"] {
        if let Some(Value::Object(properties)) = object.get_mut(key) {
            for value in properties.values_mut() {
                *value = visit(value, depth + 1, remaining);
            }
        }
    }
    for key in ["anyOf", "oneOf", "allOf", "prefixItems"] {
        if let Some(Value::Array(branches)) = object.get_mut(key) {
            for branch in branches {
                *branch = visit(branch, depth + 1, remaining);
            }
        }
    }
    for key in [
        "items",
        "additionalProperties",
        "contains",
        "not",
        "if",
        "then",
        "else",
        "propertyNames",
    ] {
        if let Some(value) = object.get_mut(key)
            && (value.is_object() || value.is_boolean())
        {
            *value = visit(value, depth + 1, remaining);
        }
    }
    infer_type(&mut object);
    describe_constraints(&mut object);
    let normalized = Value::Object(object);
    describe_object_union(&normalized).unwrap_or(normalized)
}

/// Ollama's ToolProperty representation does not retain several JSON Schema
/// validation keywords. Carry their bounded meaning in its supported
/// description field as well. The original schema stays authoritative.
fn describe_constraints(object: &mut Map<String, Value>) {
    let mut notes = Vec::new();
    for (key, label) in [
        ("minimum", "Minimum number"),
        ("maximum", "Maximum number"),
        ("exclusiveMinimum", "Number must be greater than"),
        ("exclusiveMaximum", "Number must be less than"),
        ("multipleOf", "Number must be a multiple of"),
        ("minLength", "Minimum text length"),
        ("maxLength", "Maximum text length"),
        ("minItems", "Minimum array length"),
        ("maxItems", "Maximum array length"),
    ] {
        if let Some(value) = object.get(key).filter(|value| value.is_number()) {
            notes.push(format!("{label}: {value}."));
        }
    }
    if object.get("uniqueItems") == Some(&Value::Bool(true)) {
        notes.push("Array items must be unique.".into());
    }
    if object.get("additionalProperties") == Some(&Value::Bool(false)) {
        notes.push("Only the listed object properties are allowed.".into());
    }
    if object
        .get("type")
        .and_then(Value::as_array)
        .is_some_and(|kinds| kinds.iter().any(|kind| kind == "null"))
    {
        notes.push(
            "Null is the JSON literal null; an empty string or the string \"null\" is different."
                .into(),
        );
    }
    if let Some(pattern) = object
        .get("pattern")
        .and_then(Value::as_str)
        .filter(|pattern| pattern.len() <= 256 && !pattern.chars().any(char::is_control))
    {
        notes.push(format!("Text must match this pattern: {pattern}."));
    }
    if let Some(format) = object.get("format").and_then(Value::as_str) {
        match format {
            "uuid" => notes.push("Use a nonzero UUID supplied by current observations.".into()),
            "date-time" => {
                notes.push("Use a complete RFC3339 date-time with a timezone offset.".into())
            }
            _ => {}
        }
    }
    if notes.is_empty() {
        return;
    }
    let hints = notes.join(" ");
    let old = object
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    // Never grow an already oversized description or duplicate an existing
    // annotation when a schema passes through presentation more than once.
    if old.contains(&hints) {
        return;
    }
    let description = if old.is_empty() {
        hints
    } else {
        format!("{old} {hints}")
    };
    if description.len() <= 2048 {
        object.insert("description".into(), json!(description));
    }
}

fn finite_values(schema: &Value) -> Option<Vec<Value>> {
    if let Some(value) = schema.get("const") {
        Some(vec![value.clone()])
    } else {
        schema.get("enum")?.as_array().cloned()
    }
}

fn infer_type(object: &mut Map<String, Value>) {
    if object.contains_key("type") {
        return;
    }
    let Some(values) =
        finite_values(&Value::Object(object.clone())).filter(|values| !values.is_empty())
    else {
        return;
    };
    let types = values
        .iter()
        .map(|value| match value {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
            Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
            Value::Number(_) => "number",
        })
        .collect::<BTreeSet<_>>();
    object.insert(
        "type".into(),
        if types.len() == 1 {
            json!(types.first().unwrap())
        } else {
            json!(types)
        },
    );
}

fn required(schema: &Value) -> BTreeSet<String> {
    schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// The added properties are an over-approximation of a closed object union.
/// Intersecting that description with the entire original union is equivalent
/// to the original: no branch's required fields or extra-field rejection is lost.
fn describe_object_union(schema: &Value) -> Option<Value> {
    let object = schema.as_object()?;
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "type" | "anyOf" | "oneOf" | "description" | "title"
        )
    }) || object.get("type").is_some_and(|value| value != "object")
    {
        return None;
    }
    let operator = if object.contains_key("anyOf") && !object.contains_key("oneOf") {
        "anyOf"
    } else if object.contains_key("oneOf") && !object.contains_key("anyOf") {
        "oneOf"
    } else {
        return None;
    };
    let branches = object.get(operator)?.as_array()?;
    if !(2..=32).contains(&branches.len())
        || branches.iter().any(|branch| {
            branch["type"] != "object"
                || branch["additionalProperties"] != false
                || !branch["properties"].is_object()
                || branch.as_object().is_none_or(|fields| {
                    fields.keys().any(|key| {
                        !matches!(
                            key.as_str(),
                            "type"
                                | "properties"
                                | "required"
                                | "additionalProperties"
                                | "description"
                                | "title"
                        )
                    })
                })
        })
    {
        return None;
    }
    let mut common = required(&branches[0]);
    for branch in &branches[1..] {
        common = common.intersection(&required(branch)).cloned().collect();
    }
    let discriminator = common.iter().find(|name| {
        branches.iter().all(|branch| {
            finite_values(&branch["properties"][*name]).is_some_and(|values| {
                !values.is_empty()
                    && values
                        .iter()
                        .all(|value| !value.is_array() && !value.is_object())
            })
        })
    });
    let mut fields: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for branch in branches {
        for (name, field) in branch["properties"].as_object()? {
            let values = fields.entry(name.clone()).or_default();
            if !values.contains(field) {
                values.push(field.clone());
            }
        }
    }
    let mut properties = Map::new();
    for (name, variants) in fields {
        let mut field = if variants.len() == 1 {
            variants[0].clone()
        } else if let Some(groups) = variants
            .iter()
            .map(finite_values)
            .collect::<Option<Vec<_>>>()
        {
            let mut values = Vec::new();
            for value in groups.into_iter().flatten() {
                if !values.contains(&value) {
                    values.push(value)
                }
            }
            json!({"enum":values})
        } else {
            json!({"anyOf":variants})
        };
        if let Some(object) = field.as_object_mut() {
            infer_type(object);
        }
        if !common.contains(&name)
            && let Some(discriminator) = discriminator
        {
            let when = branches
                .iter()
                .filter(|branch| required(branch).contains(&name))
                .filter_map(|branch| finite_values(&branch["properties"][discriminator]))
                .flatten()
                .collect::<Vec<_>>();
            if !when.is_empty() {
                let suffix = format!(
                    "Required when {discriminator} is {}.",
                    serde_json::to_string(&when).ok()?
                );
                if suffix.len() <= 1024 {
                    let description = field["description"]
                        .as_str()
                        .map(|old| format!("{old} {suffix}"))
                        .unwrap_or(suffix);
                    field
                        .as_object_mut()?
                        .insert("description".into(), json!(description));
                }
            }
        }
        properties.insert(name, field);
    }
    let mut presented = json!({"type":"object","properties":properties,"required":common,
        "additionalProperties":false,"allOf":[{operator:branches}]});
    for key in ["description", "title"] {
        if let Some(value) = object.get(key) {
            presented[key] = value.clone();
        }
    }
    Some(presented)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_and_null_types_remain_visible_when_ollama_projects_away_validation_keywords() {
        let original = json!({"type":"object","additionalProperties":false,
            "properties":{
                "cursor":{"type":["string","null"],"minLength":1,"maxLength":512,"description":"Copy the observed token."},
                "limit":{"type":"integer","minimum":1,"maximum":10},
                "names":{"type":"array","maxItems":4,"uniqueItems":true,"items":{"type":"string"}}
            },"required":["cursor","limit","names"]});
        let shown = present(&original);
        // Ollama ToolProperty retains description but drops these bounds.
        let projection =
            |field: &Value| json!({"type":field["type"],"description":field["description"]});
        let cursor = projection(&shown["properties"]["cursor"]);
        let limit = projection(&shown["properties"]["limit"]);
        let names = projection(&shown["properties"]["names"]);
        assert!(
            cursor["description"]
                .as_str()
                .unwrap()
                .contains("Minimum text length: 1.")
        );
        assert!(
            cursor["description"]
                .as_str()
                .unwrap()
                .contains("JSON literal null")
        );
        assert!(
            limit["description"]
                .as_str()
                .unwrap()
                .contains("Maximum number: 10.")
        );
        assert!(
            names["description"]
                .as_str()
                .unwrap()
                .contains("Maximum array length: 4.")
        );
        assert!(
            names["description"]
                .as_str()
                .unwrap()
                .contains("items must be unique")
        );
        assert_eq!(shown["properties"]["cursor"]["minLength"], 1);
        assert_eq!(shown["properties"]["limit"]["maximum"], 10);
        assert_eq!(shown["additionalProperties"], false);
        for bad in [
            json!({"cursor":"","limit":5,"names":[]}),
            json!({"cursor":null,"limit":11,"names":[]}),
        ] {
            assert!(crate::model_arguments::check("fixture", &bad, &original).is_err());
            assert!(crate::model_arguments::check("fixture", &bad, &shown).is_err());
        }
        crate::model_arguments::check(
            "fixture",
            &json!({"cursor":null,"limit":10,"names":[]}),
            &shown,
        )
        .unwrap();
        assert_eq!(present(&shown), shown, "annotations are not duplicated");
        let identifiers = present(&json!({"type":"object","properties":{
            "id":{"type":"string","format":"uuid"},
            "digest":{"type":"string","pattern":"^[0-9a-f]{64}$"}}}));
        assert!(
            identifiers["properties"]["id"]["description"]
                .as_str()
                .unwrap()
                .contains("nonzero UUID")
        );
        assert!(
            identifiers["properties"]["digest"]["description"]
                .as_str()
                .unwrap()
                .contains("^[0-9a-f]{64}$")
        );
        assert_eq!(
            identifiers["properties"]["digest"]["pattern"],
            "^[0-9a-f]{64}$"
        );
        let large = json!({"type":"string","maxLength":10,"description":"x".repeat(2048)});
        assert_eq!(
            present(&large),
            large,
            "oversized descriptions are never expanded"
        );
    }

    #[test]
    fn closed_union_gets_a_visible_discriminator_without_losing_any_original_branch() {
        let original = json!({"anyOf":[
            {"type":"object","additionalProperties":false,"properties":{"mode":{"enum":["calendar"]},"hour":{"type":"integer","minimum":0,"maximum":23}},"required":["mode","hour"]},
            {"type":"object","additionalProperties":false,"properties":{"mode":{"enum":["condition"]},"predicate":{"enum":["exists","absent"]}},"required":["mode","predicate"]}]});
        let shown = present(&original);
        assert_eq!(
            shown["properties"]["mode"]["enum"],
            json!(["calendar", "condition"])
        );
        assert_eq!(shown["properties"]["predicate"]["type"], "string");
        assert!(
            shown["properties"]["predicate"]["description"]
                .as_str()
                .unwrap()
                .contains("condition")
        );
        assert_eq!(
            shown["allOf"][0]["anyOf"][0]["required"],
            json!(["mode", "hour"])
        );
        assert_eq!(shown["allOf"][0]["anyOf"][1]["additionalProperties"], false);
        assert_eq!(shown["properties"]["hour"]["minimum"], 0);
        assert_eq!(shown["properties"]["hour"]["maximum"], 23);
    }

    #[test]
    fn operator_names_and_constant_objects_are_data_and_open_or_constrained_unions_are_preserved() {
        let data = json!({"anyOf":[{"required":["secret"]}],"$ref":"literal","type":"a label","maximum":10,"description":"opaque data"});
        let schema = json!({"type":"object","properties":{"anyOf":{"const":data},"properties":{"enum":[false,true]}}});
        let shown = present(&schema);
        assert_eq!(shown["properties"]["anyOf"]["const"], data);
        assert_eq!(shown["properties"]["properties"]["type"], "boolean");
        for union in [
            json!({"anyOf":[{"type":"object","properties":{}},{"type":"object","properties":{}}]}),
            json!({"anyOf":[{"type":"object","additionalProperties":false,"properties":{},"maxProperties":0},{"type":"object","additionalProperties":false,"properties":{}}]}),
        ] {
            let mut shown = present(&union);
            for branch in shown["anyOf"].as_array_mut().unwrap() {
                branch.as_object_mut().unwrap().remove("description");
            }
            assert_eq!(
                shown, union,
                "constrained unions retain every validation rule"
            );
        }
    }
}
