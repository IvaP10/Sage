//! Incremental prefix automaton compiled from Sage's closed planner schema.
//!
//! This intersects canonical JSON serialization with the planner contract. The
//! RFC 8259 parser handles general JSON syntax; final planner validation stays
//! an independent backstop.

use std::{collections::BTreeMap, sync::Arc};

use serde_json::Value;

use crate::{DecodeError, DecodeResult};

const MAX_SCHEMA_DEPTH: usize = 16;
const MAX_EXPANDED_SCHEMA_NODES: usize = 8_192;
const MAX_REFERENCE_EXPANSION_DEPTH: usize = 64;
const MAX_ACTIVE_CONFIGURATIONS: usize = 128;
const MAX_PREFIX_BYTES: usize = crate::MAX_STRUCTURED_JSON_BYTES;
const MAX_PLANNER_ACTIONS: usize = 32;
const MAX_ARRAY_ITEMS: usize = 64;
// The complete tool registry may be larger than a nested argument union.
// Keep headroom below the active-configuration ceiling for plan structure.
const MAX_TOOL_VARIANTS: usize = 96;
const MAX_SCHEMA_ALTERNATIVES: usize = 64;
const MAX_LEGACY_READ_BATCH: usize = 8;

#[derive(Clone)]
enum Grammar {
    Bytes(Arc<[u8]>),
    String { minimum: usize, maximum: usize },
    Integer { minimum: u64, maximum: u64 },
    Number,
    Sequence(Vec<Arc<Grammar>>),
    Choice(Vec<Arc<Grammar>>),
}

enum Terminal {
    Bytes { bytes: Arc<[u8]>, offset: usize },
    String(SchemaString),
    Integer(SchemaInteger),
    Number(SchemaNumber),
}

impl Clone for Terminal {
    fn clone(&self) -> Self {
        match self {
            Self::Bytes { bytes, offset } => Self::Bytes {
                bytes: Arc::clone(bytes),
                offset: *offset,
            },
            Self::String(state) => Self::String(state.clone()),
            Self::Integer(state) => Self::Integer(*state),
            Self::Number(state) => Self::Number(state.clone()),
        }
    }

    fn clone_from(&mut self, source: &Self) {
        match (self, source) {
            (
                Self::Bytes {
                    bytes: target_bytes,
                    offset: target_offset,
                },
                Self::Bytes {
                    bytes: source_bytes,
                    offset: source_offset,
                },
            ) => {
                *target_bytes = Arc::clone(source_bytes);
                *target_offset = *source_offset;
            }
            (Self::String(target), Self::String(source)) => target.clone_from(source),
            (Self::Integer(target), Self::Integer(source)) => *target = *source,
            (Self::Number(target), Self::Number(source)) => target.clone_from(source),
            (target, source) => *target = source.clone(),
        }
    }
}

struct Configuration {
    remaining: Vec<Arc<Grammar>>,
    terminal: Option<Terminal>,
}

impl Clone for Configuration {
    fn clone(&self) -> Self {
        Self {
            remaining: self.remaining.clone(),
            terminal: self.terminal.clone(),
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.remaining.clone_from(&source.remaining);
        self.terminal.clone_from(&source.terminal);
    }
}

#[derive(Clone)]
struct SchemaString {
    started: bool,
    mode: StringMode,
    length: usize,
    minimum: usize,
    maximum: usize,
}

#[derive(Clone, Copy)]
enum StringMode {
    Normal,
    Escape,
    Unicode { remaining: u8, value: u16 },
    NeedLowSlash,
    NeedLowU,
    UnicodeLow { remaining: u8, value: u16 },
}

#[derive(Clone, Copy)]
struct SchemaInteger {
    started: bool,
    digits: usize,
    value: u64,
    minimum: u64,
    maximum: u64,
}

enum IntegerStep {
    Continue(SchemaInteger),
    End,
    Invalid,
}

struct SchemaNumber {
    raw: String,
    state: NumberState,
}

impl Clone for SchemaNumber {
    fn clone(&self) -> Self {
        Self {
            raw: self.raw.clone(),
            state: self.state,
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.raw.clone_from(&source.raw);
        self.state = source.state;
    }
}

#[derive(Clone, Copy)]
enum NumberState {
    Start,
    NeedInteger,
    Zero,
    Integer,
    NeedFraction,
    Fraction,
    NeedExponent,
    ExponentSign,
    Exponent,
}

enum NumberStep {
    Continue(SchemaNumber),
    End,
    Invalid,
}

/// Bounded recognizer for outputs satisfying Sage's planner schema. It accepts
/// compact JSON with alphabetically ordered object keys, a canonical subset
/// stated in the system prompt.
pub struct PlannerSchemaPrefix {
    configurations: Vec<Configuration>,
    bytes_seen: usize,
}

impl Clone for PlannerSchemaPrefix {
    fn clone(&self) -> Self {
        Self {
            configurations: self.configurations.clone(),
            bytes_seen: self.bytes_seen,
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.configurations.clone_from(&source.configurations);
        self.bytes_seen = source.bytes_seen;
    }
}

impl PlannerSchemaPrefix {
    pub fn new(schema: &Value, independent_read_kinds: &[&str]) -> DecodeResult<Self> {
        let resolved = resolve_local_references(schema)?;
        let grammar = planner_grammar(&resolved, independent_read_kinds)?;
        Self::from_grammar(grammar)
    }

    pub fn for_evidence(schema: &Value) -> DecodeResult<Self> {
        let resolved = resolve_local_references(schema)?;
        if resolved["type"] != "object"
            || resolved["additionalProperties"] != false
            || ["const", "enum", "anyOf"].iter().any(|key| resolved.get(key).is_some())
        {
            return Err(schema_error("Evidence output must be a closed JSON object"));
        }
        Self::from_grammar(compile_schema(&resolved, 0)?)
    }

    fn from_grammar(grammar: Arc<Grammar>) -> DecodeResult<Self> {
        let configurations = normalize_many(vec![Configuration {
            remaining: vec![grammar],
            terminal: None,
        }])?;
        Ok(Self {
            configurations,
            bytes_seen: 0,
        })
    }

    pub fn push(&mut self, bytes: &[u8]) -> DecodeResult<()> {
        let next_length = self
            .bytes_seen
            .checked_add(bytes.len())
            .filter(|length| *length <= MAX_PREFIX_BYTES)
            .ok_or_else(|| schema_error("planner schema prefix exceeds its byte bound"))?;
        let mut configurations = self.configurations.clone();
        for &byte in bytes {
            let mut next = Vec::new();
            for configuration in configurations {
                next.extend(consume(configuration, byte)?);
                if next.len() > MAX_ACTIVE_CONFIGURATIONS {
                    return Err(schema_error(
                        "planner schema prefix exceeds its active-state bound",
                    ));
                }
            }
            configurations = normalize_many(next)?;
            if configurations.is_empty() {
                return Err(schema_error(
                    "planner output cannot satisfy Sage's closed schema",
                ));
            }
        }
        self.configurations = configurations;
        self.bytes_seen = next_length;
        Ok(())
    }

    pub fn is_viable(&self) -> bool {
        !self.configurations.is_empty()
    }

    /// Reject impossible token starts using the active schema terminals
    /// before copying candidate parser and automaton state. This is a
    /// conservative prefilter: `true` means the full prefix check is needed.
    pub(crate) fn could_accept_first_byte(&self, byte: u8) -> bool {
        if self.bytes_seen >= MAX_PREFIX_BYTES {
            return false;
        }
        self.configurations
            .iter()
            .any(|configuration| match configuration.terminal.as_ref() {
                Some(Terminal::Bytes { bytes, offset }) => {
                    bytes.get(*offset).copied() == Some(byte)
                }
                Some(Terminal::String(state)) => {
                    let mut candidate = state.clone();
                    candidate.push(byte).is_some()
                }
                Some(Terminal::Integer(state)) => {
                    let mut candidate = *state;
                    !matches!(candidate.push(byte), IntegerStep::Invalid)
                }
                // Number termination is schema-context dependent. Keep this
                // branch permissive so the exact automaton remains the sole
                // authority for the delimiter and continuation transition.
                Some(Terminal::Number(_)) => true,
                None => false,
            })
    }

    pub fn is_complete(&self) -> bool {
        self.configurations.iter().any(|configuration| {
            configuration.remaining.is_empty()
                && match configuration.terminal.as_ref() {
                    None => true,
                    Some(Terminal::Number(number)) => number.is_complete(),
                    Some(_) => false,
                }
        })
    }
}

/// Resolve only local definitions, with no external lookup and a bounded
/// expansion. A reference cannot carry sibling constraints or form a cycle.
fn resolve_local_references(schema: &Value) -> DecodeResult<Value> {
    #[derive(Clone, Copy)]
    enum Position {
        Schema,
        Properties,
        Alternatives,
        Data,
    }
    fn resolve(
        node: &Value,
        root: &Value,
        active: &mut Vec<String>,
        depth: usize,
        remaining: &mut usize,
        position: Position,
    ) -> DecodeResult<Value> {
        if depth > MAX_REFERENCE_EXPANSION_DEPTH || *remaining == 0 {
            return Err(schema_error(
                "planner schema reference expansion exceeds its bound",
            ));
        }
        *remaining -= 1;
        if matches!(position, Position::Schema)
            && let Some(reference) = node.get("$ref")
        {
            let reference = reference
                .as_str()
                .filter(|reference| reference.starts_with("#/$defs/") && reference.len() <= 256)
                .ok_or_else(|| {
                    schema_error("planner schema references must name a local definition")
                })?;
            let property_binding = node
                .as_object()
                .is_some_and(|object| object.len() == 2 && object.contains_key("properties"));
            if node
                .as_object()
                .is_none_or(|object| object.len() != 1 && !property_binding)
                || active.len() >= MAX_SCHEMA_DEPTH
                || active.iter().any(|value| value == reference)
            {
                return Err(schema_error(
                    "planner schema reference has unsupported siblings or a cycle",
                ));
            }
            let target = root
                .pointer(&reference[1..])
                .ok_or_else(|| schema_error("planner schema definition is missing"))?;
            active.push(reference.into());
            let resolved = resolve(target, root, active, depth + 1, remaining, Position::Schema);
            active.pop();
            let resolved = resolved?;
            if !property_binding {
                return Ok(resolved);
            }
            let binding = resolve(
                &serde_json::json!({"properties":node["properties"]}),
                root,
                active,
                depth + 1,
                remaining,
                Position::Schema,
            )?;
            return expand_action_envelope(serde_json::json!({"allOf":[resolved,binding]}));
        }
        match node {
            Value::Object(object) => {
                let mut resolved = serde_json::Map::new();
                for (key, value) in object {
                    if key != "$defs" || !matches!(position, Position::Schema) {
                        let child_position = match position {
                            Position::Properties => Position::Schema,
                            Position::Schema => match key.as_str() {
                                "properties" => Position::Properties,
                                "anyOf" | "allOf" => Position::Alternatives,
                                "items" => Position::Schema,
                                _ => Position::Data,
                            },
                            _ => Position::Data,
                        };
                        resolved.insert(
                            key.clone(),
                            resolve(value, root, active, depth + 1, remaining, child_position)?,
                        );
                    }
                }
                let resolved = Value::Object(resolved);
                if matches!(position, Position::Schema) {
                    expand_action_envelope(resolved)
                } else {
                    Ok(resolved)
                }
            }
            Value::Array(array) => array
                .iter()
                .map(|value| {
                    resolve(
                        value,
                        root,
                        active,
                        depth + 1,
                        remaining,
                        if matches!(position, Position::Alternatives) {
                            Position::Schema
                        } else {
                            Position::Data
                        },
                    )
                })
                .collect::<DecodeResult<Vec<_>>>()
                .map(Value::Array),
            _ => Ok(node.clone()),
        }
    }
    let mut remaining = MAX_EXPANDED_SCHEMA_NODES;
    resolve(
        schema,
        schema,
        &mut Vec::new(),
        0,
        &mut remaining,
        Position::Schema,
    )
}

/// The compact wire schema intersects one shared closed action object with
/// its two tool-specific property schemas. Accept only that exact, disjoint
/// intersection; unsupported or conflicting allOf constraints fail closed.
fn expand_action_envelope(node: Value) -> DecodeResult<Value> {
    let Some(parts) = node.get("allOf") else {
        return Ok(node);
    };
    let parts = parts
        .as_array()
        .filter(|parts| parts.len() == 2)
        .ok_or_else(|| schema_error("planner action intersection has an invalid shape"))?;
    if node.as_object().is_none_or(|object| object.len() != 1) {
        return Err(schema_error(
            "planner action intersection cannot have sibling constraints",
        ));
    }
    let common = &parts[0];
    let binding = &parts[1];
    let common_properties = common.get("properties").and_then(Value::as_object);
    let bound_properties = binding.get("properties").and_then(Value::as_object);
    let required = common.get("required").and_then(Value::as_array);
    if common.as_object().is_none_or(|object| object.len() != 4)
        || common.get("type").and_then(Value::as_str) != Some("object")
        || common.get("additionalProperties") != Some(&Value::Bool(false))
        || common_properties.is_none_or(|properties| {
            properties.len() != 3
                || !properties.contains_key("depends_on")
                || ["kind", "payload"].iter().any(|key| {
                    properties
                        .get(*key)
                        .and_then(Value::as_object)
                        .is_none_or(|object| !object.is_empty())
                })
        })
        || required.is_none_or(|required| {
            required.len() != 3
                || ["kind", "payload", "depends_on"]
                    .iter()
                    .any(|key| !required.iter().any(|value| value.as_str() == Some(key)))
        })
        || binding.as_object().is_none_or(|object| object.len() != 1)
        || bound_properties.is_none_or(|properties| {
            properties.len() != 2
                || !properties.contains_key("kind")
                || !properties.contains_key("payload")
        })
    {
        return Err(schema_error(
            "planner action intersection must preserve the exact closed envelope",
        ));
    }
    let mut expanded = common.clone();
    for (key, value) in bound_properties.expect("checked binding") {
        expanded["properties"][key] = value.clone();
    }
    Ok(expanded)
}

fn planner_grammar(schema: &Value, independent_read_kinds: &[&str]) -> DecodeResult<Arc<Grammar>> {
    if schema.get("type").and_then(Value::as_str) != Some("object")
        || schema.get("additionalProperties") != Some(&Value::Bool(false))
        || schema
            .get("required")
            .and_then(Value::as_array)
            .is_none_or(|required| {
                required.len() != 3
                    || ["actions", "answer", "goal"]
                        .iter()
                        .any(|name| !required.iter().any(|entry| entry.as_str() == Some(name)))
            })
    {
        return Err(schema_error("planner root schema changed unexpectedly"));
    }
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| schema_error("planner schema has no root properties"))?;
    if properties.len() != 3 {
        return Err(schema_error("planner root schema changed unexpectedly"));
    }
    let goal = nonempty_string(
        properties
            .get("goal")
            .ok_or_else(|| schema_error("planner schema is missing the goal property"))?,
    )?;
    let answer_schema = properties
        .get("answer")
        .ok_or_else(|| schema_error("planner schema is missing the answer property"))?;
    let answer = compile_schema(answer_schema, 0)?;
    if !matches!(answer.as_ref(), Grammar::String { .. }) {
        return Err(schema_error("planner answer must remain a string"));
    }
    let nonempty_answer = nonempty_string(answer_schema)?;
    let actions_schema = properties
        .get("actions")
        .ok_or_else(|| schema_error("planner schema is missing the actions property"))?;
    let maximum_actions = actions_schema
        .get("maxItems")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value <= MAX_PLANNER_ACTIONS)
        .ok_or_else(|| schema_error("planner action batch bound is invalid"))?;
    let answer_turn = sequence(vec![
        bytes(b"{\"actions\":[],\"answer\":"),
        nonempty_answer,
        bytes(b",\"goal\":"),
        goal.clone(),
        bytes(b"}"),
    ]);
    if maximum_actions == 0 {
        if actions_schema
            != &serde_json::json!({"type":"array","maxItems":0,"items":{"type":"string"}})
        {
            return Err(schema_error(
                "answer-only planner action schema changed unexpectedly",
            ));
        }
        return Ok(answer_turn);
    }
    let variants = actions_schema
        .get("items")
        .and_then(|items| items.get("anyOf"))
        .and_then(Value::as_array)
        .filter(|variants| !variants.is_empty() && variants.len() <= MAX_TOOL_VARIANTS)
        .ok_or_else(|| schema_error("planner actions must retain their closed variants"))?;

    let dependency_plans = variants[0]
        .get("properties")
        .and_then(|properties| properties.get("depends_on"))
        .is_some();
    for variant in variants {
        let properties = variant
            .get("properties")
            .and_then(Value::as_object)
            .ok_or_else(|| schema_error("planner action properties are missing"))?;
        let expected = if dependency_plans { 3 } else { 2 };
        if properties.len() != expected
            || !properties.contains_key("kind")
            || !properties.contains_key("payload")
            || properties.contains_key("depends_on") != dependency_plans
        {
            return Err(schema_error(
                "planner action shapes cannot mix legacy and dependency formats",
            ));
        }
    }
    if !dependency_plans && maximum_actions > MAX_LEGACY_READ_BATCH {
        return Err(schema_error(
            "legacy planner read batch exceeds eight actions",
        ));
    }

    let mut all_actions = Vec::with_capacity(variants.len());
    let mut independent_reads = Vec::new();
    for variant in variants {
        let kind = variant
            .get("properties")
            .and_then(|properties| properties.get("kind"))
            .and_then(|kind| kind.get("enum"))
            .and_then(Value::as_array)
            .filter(|values| values.len() == 1)
            .and_then(|values| values[0].as_str())
            .ok_or_else(|| schema_error("planner action kind must have one closed value"))?;
        let action = compile_schema(variant, 0)?;
        all_actions.push(action.clone());
        if independent_read_kinds.contains(&kind) {
            independent_reads.push(action);
        }
    }
    if all_actions.is_empty() || (!dependency_plans && independent_reads.is_empty()) {
        return Err(schema_error("planner action variants are incomplete"));
    }

    // A turn is either a nonempty answer with no actions, or a nonempty plan
    // with an empty answer. Legacy batches retain their shared read-only set.
    let action_array = if dependency_plans {
        dependency_plan_array(variants, maximum_actions)?
    } else {
        let all_actions = choice(all_actions);
        let independent_reads = choice(independent_reads);
        let action_counts = (1..=maximum_actions)
            .map(|count| {
                array_with_count(
                    if count == 1 {
                        all_actions.clone()
                    } else {
                        independent_reads.clone()
                    },
                    count,
                )
            })
            .collect();
        choice(action_counts)
    };
    let action_turn = sequence(vec![
        bytes(b"{\"actions\":"),
        action_array,
        bytes(b",\"answer\":\"\",\"goal\":"),
        goal,
        bytes(b"}"),
    ]);
    Ok(choice(vec![answer_turn, action_turn]))
}

/// Share a dependency prefix between tools that have the same edge bounds.
/// The canonical object emits dependencies before the tool name, so expanding
/// that array separately for every tool would keep two states per tool live
/// whenever another dependency and the closing bracket are both possible.
fn dependency_plan_array(variants: &[Value], maximum: usize) -> DecodeResult<Arc<Grammar>> {
    let mut by_bounds = BTreeMap::<_, Vec<_>>::new();
    for variant in variants {
        if variant["type"] != "object"
            || ["const", "enum", "anyOf"]
                .iter()
                .any(|key| variant.get(key).is_some())
        {
            return Err(schema_error(
                "planner dependency actions must be closed objects",
            ));
        }
        let properties = &variant["properties"];
        let bounds = dependency_bounds(&properties["depends_on"])?;
        let suffix = sequence(vec![
            bytes(b",\"kind\":"),
            compile_schema(&properties["kind"], 1)?,
            bytes(b",\"payload\":"),
            compile_schema(&properties["payload"], 1)?,
            bytes(b"}"),
        ]);
        by_bounds.entry(bounds).or_default().push(suffix);
    }
    let groups = by_bounds
        .into_iter()
        .map(|(bounds, suffixes)| (bounds, choice(suffixes)))
        .collect::<Vec<_>>();
    let mut tail = bytes(b"]");
    for index in (0..maximum).rev() {
        let actions = groups.iter().map(|&((declared_count, declared_index), ref suffix)| {
            let dependencies = serde_json::json!({
                "type":"array","maxItems":index.min(declared_count),
                "items":{"type":"integer","minimum":0,"maximum":index.saturating_sub(1).min(declared_index)}
            });
            Ok(sequence(vec![
                bytes(b"{\"depends_on\":"),
                compile_array(&dependencies, 1)?,
                suffix.clone(),
            ]))
        }).collect::<DecodeResult<Vec<_>>>()?;

        let mut children = Vec::with_capacity(3);
        if index > 0 {
            children.push(bytes(b","));
        }
        children.push(choice(actions));
        children.push(tail);
        let continuation = sequence(children);
        tail = if index == 0 {
            continuation
        } else {
            choice(vec![bytes(b"]"), continuation])
        };
    }
    Ok(sequence(vec![bytes(b"["), tail]))
}

fn dependency_bounds(schema: &Value) -> DecodeResult<(usize, usize)> {
    let invalid = || schema_error("planner dependency schema is outside its closed bounds");
    let dependencies = schema.as_object().ok_or_else(invalid)?;
    let items = dependencies
        .get("items")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let count = dependencies
        .get("maxItems")
        .and_then(Value::as_u64)
        .ok_or_else(invalid)?;
    let index = items
        .get("maximum")
        .and_then(Value::as_u64)
        .ok_or_else(invalid)?;
    let edge_limit = (MAX_PLANNER_ACTIONS - 1) as u64;
    if dependencies
        .keys()
        .any(|key| !["type", "items", "minItems", "maxItems"].contains(&key.as_str()))
        || dependencies
            .get("minItems")
            .is_some_and(|value| value.as_u64() != Some(0))
        || dependencies.get("type").and_then(Value::as_str) != Some("array")
        || items.len() != 3
        || items.get("type").and_then(Value::as_str) != Some("integer")
        || items.get("minimum").and_then(Value::as_u64) != Some(0)
        || count > edge_limit
        || index > edge_limit
    {
        return Err(invalid());
    }
    Ok((count as usize, index as usize))
}

fn nonempty_string(schema: &Value) -> DecodeResult<Arc<Grammar>> {
    match compile_schema(schema, 0)?.as_ref() {
        Grammar::String { maximum, .. } => Ok(Arc::new(Grammar::String {
            minimum: 1,
            maximum: *maximum,
        })),
        _ => Err(schema_error("planner text field must remain a string")),
    }
}

fn compile_schema(schema: &Value, depth: usize) -> DecodeResult<Arc<Grammar>> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(schema_error("planner schema exceeds its nesting bound"));
    }
    if let Some(variants) = schema.get("anyOf").and_then(Value::as_array) {
        if variants.is_empty() || variants.len() > MAX_SCHEMA_ALTERNATIVES {
            return Err(schema_error("planner schema has an invalid anyOf bound"));
        }
        return variants
            .iter()
            .map(|variant| compile_schema(variant, depth + 1))
            .collect::<DecodeResult<Vec<_>>>()
            .map(choice);
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        if values.is_empty() || values.len() > 256 {
            return Err(schema_error("planner schema has an invalid enum bound"));
        }
        let literals = values
            .iter()
            .map(|value| {
                serde_json::to_vec(value)
                    .map(bytes)
                    .map_err(|_| schema_error("planner enum could not be encoded"))
            })
            .collect::<DecodeResult<Vec<_>>>()?;
        return Ok(choice(literals));
    }
    if let Some(value) = schema.get("const") {
        return serde_json::to_vec(value)
            .map(bytes)
            .map_err(|_| schema_error("planner constant could not be encoded"));
    }
    let kind = schema
        .get("type")
        .ok_or_else(|| schema_error("planner schema node has no type"))?;
    if let Some(kinds) = kind.as_array() {
        if kinds.is_empty() || kinds.len() > 4 {
            return Err(schema_error("planner union has an invalid type bound"));
        }
        return kinds
            .iter()
            .map(|kind| {
                let mut variant = schema.clone();
                let object = variant
                    .as_object_mut()
                    .ok_or_else(|| schema_error("planner schema node is not an object"))?;
                object.insert("type".into(), kind.clone());
                compile_schema(&variant, depth + 1)
            })
            .collect::<DecodeResult<Vec<_>>>()
            .map(choice);
    }
    match kind.as_str() {
        Some("string") => {
            let minimum = bounded_usize(schema.get("minLength"), 0)?;
            let maximum =
                bounded_usize(schema.get("maxLength"), MAX_PREFIX_BYTES)?.min(MAX_PREFIX_BYTES);
            if minimum > maximum {
                return Err(schema_error("planner string bounds are inconsistent"));
            }
            Ok(Arc::new(Grammar::String { minimum, maximum }))
        }
        Some("integer") => {
            let minimum = schema
                .get("minimum")
                .and_then(Value::as_u64)
                .ok_or_else(|| schema_error("planner integer needs a nonnegative minimum"))?;
            let maximum = schema
                .get("maximum")
                .and_then(Value::as_u64)
                .ok_or_else(|| schema_error("planner integer needs a bounded maximum"))?;
            if minimum > maximum {
                return Err(schema_error("planner integer bounds are inconsistent"));
            }
            Ok(Arc::new(Grammar::Integer { minimum, maximum }))
        }
        Some("number") => Ok(Arc::new(Grammar::Number)),
        Some("boolean") => Ok(choice(vec![bytes(b"true"), bytes(b"false")])),
        Some("null") => Ok(bytes(b"null")),
        Some("object") => compile_object(schema, depth),
        Some("array") => compile_array(schema, depth),
        _ => Err(schema_error("planner schema uses an unsupported type")),
    }
}

fn compile_object(schema: &Value, depth: usize) -> DecodeResult<Arc<Grammar>> {
    if schema.get("additionalProperties") != Some(&Value::Bool(false)) {
        return Err(schema_error(
            "planner objects must reject additional properties",
        ));
    }
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .filter(|properties| properties.len() <= 32)
        .ok_or_else(|| schema_error("planner object properties are invalid"))?;
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .ok_or_else(|| schema_error("planner object required list is missing"))?;
    if required.len() != properties.len()
        || properties
            .keys()
            .any(|name| !required.iter().any(|entry| entry.as_str() == Some(name)))
    {
        return Err(schema_error(
            "planner decoder requires every closed object property",
        ));
    }
    let mut names = properties.keys().collect::<Vec<_>>();
    names.sort_unstable();
    let mut result = Vec::with_capacity(names.len() * 3 + 2);
    result.push(bytes(b"{"));
    for (index, name) in names.into_iter().enumerate() {
        if index > 0 {
            result.push(bytes(b","));
        }
        result.push(
            serde_json::to_vec(name)
                .map(bytes)
                .map_err(|_| schema_error("planner property name could not be encoded"))?,
        );
        result.push(bytes(b":"));
        result.push(compile_schema(
            properties
                .get(name)
                .ok_or_else(|| schema_error("planner property disappeared during compilation"))?,
            depth + 1,
        )?);
    }
    result.push(bytes(b"}"));
    Ok(sequence(result))
}

fn compile_array(schema: &Value, depth: usize) -> DecodeResult<Arc<Grammar>> {
    let minimum = bounded_usize(schema.get("minItems"), 0)?;
    let maximum = bounded_usize(schema.get("maxItems"), 0)?;
    if minimum > maximum || maximum > MAX_ARRAY_ITEMS {
        return Err(schema_error("planner array bounds are invalid"));
    }
    let item = compile_schema(
        schema
            .get("items")
            .ok_or_else(|| schema_error("planner array item schema is missing"))?,
        depth + 1,
    )?;
    let mut tail = bytes(b"]");
    for count in (0..maximum).rev() {
        let mut children = Vec::with_capacity(3);
        if count > 0 {
            children.push(bytes(b","));
        }
        children.push(item.clone());
        children.push(tail);
        let continuation = sequence(children);
        tail = if count >= minimum {
            choice(vec![bytes(b"]"), continuation])
        } else {
            continuation
        };
    }
    Ok(sequence(vec![bytes(b"["), tail]))
}

fn array_with_count(item: Arc<Grammar>, count: usize) -> Arc<Grammar> {
    let mut children = Vec::with_capacity(count * 2 + 2);
    children.push(bytes(b"["));
    for index in 0..count {
        if index > 0 {
            children.push(bytes(b","));
        }
        children.push(item.clone());
    }
    children.push(bytes(b"]"));
    sequence(children)
}

fn bounded_usize(value: Option<&Value>, default: usize) -> DecodeResult<usize> {
    match value.and_then(Value::as_u64) {
        Some(value) => usize::try_from(value)
            .map_err(|_| schema_error("planner schema bound overflows this platform")),
        None => Ok(default),
    }
}

fn bytes(value: impl AsRef<[u8]>) -> Arc<Grammar> {
    Arc::new(Grammar::Bytes(Arc::from(value.as_ref())))
}

fn sequence(children: Vec<Arc<Grammar>>) -> Arc<Grammar> {
    Arc::new(Grammar::Sequence(children))
}

fn choice(children: Vec<Arc<Grammar>>) -> Arc<Grammar> {
    if children.len() == 1 {
        children
            .into_iter()
            .next()
            .expect("one grammar alternative")
    } else {
        Arc::new(Grammar::Choice(children))
    }
}

fn normalize_many(initial: Vec<Configuration>) -> DecodeResult<Vec<Configuration>> {
    let mut pending = initial;
    let mut ready = Vec::new();
    while let Some(mut configuration) = pending.pop() {
        if configuration.terminal.is_some() {
            ready.push(configuration);
        } else {
            match configuration.remaining.pop() {
                None => ready.push(configuration),
                Some(grammar) => match grammar.as_ref() {
                    Grammar::Bytes(bytes) if bytes.is_empty() => pending.push(configuration),
                    Grammar::Bytes(bytes) => {
                        configuration.terminal = Some(Terminal::Bytes {
                            bytes: Arc::clone(bytes),
                            offset: 0,
                        });
                        ready.push(configuration);
                    }
                    Grammar::String { minimum, maximum } => {
                        configuration.terminal = Some(Terminal::String(SchemaString {
                            started: false,
                            mode: StringMode::Normal,
                            length: 0,
                            minimum: *minimum,
                            maximum: *maximum,
                        }));
                        ready.push(configuration);
                    }
                    Grammar::Integer { minimum, maximum } => {
                        configuration.terminal = Some(Terminal::Integer(SchemaInteger {
                            started: false,
                            digits: 0,
                            value: 0,
                            minimum: *minimum,
                            maximum: *maximum,
                        }));
                        ready.push(configuration);
                    }
                    Grammar::Number => {
                        configuration.terminal = Some(Terminal::Number(SchemaNumber {
                            raw: String::new(),
                            state: NumberState::Start,
                        }));
                        ready.push(configuration);
                    }
                    Grammar::Sequence(children) => {
                        configuration
                            .remaining
                            .extend(children.iter().rev().cloned());
                        pending.push(configuration);
                    }
                    Grammar::Choice(children) => {
                        for child in children {
                            let mut branch = configuration.clone();
                            branch.remaining.push(Arc::clone(child));
                            pending.push(branch);
                        }
                    }
                },
            }
        }
        if pending.len() + ready.len() > MAX_ACTIVE_CONFIGURATIONS {
            return Err(schema_error(
                "planner schema expands beyond its active-state bound",
            ));
        }
    }
    Ok(ready)
}

fn consume(mut configuration: Configuration, byte: u8) -> DecodeResult<Vec<Configuration>> {
    let Some(terminal) = configuration.terminal.take() else {
        return Ok(Vec::new());
    };
    match terminal {
        Terminal::Bytes { bytes, offset } => {
            if bytes.get(offset).copied() != Some(byte) {
                return Ok(Vec::new());
            }
            if offset + 1 < bytes.len() {
                configuration.terminal = Some(Terminal::Bytes {
                    bytes,
                    offset: offset + 1,
                });
                Ok(vec![configuration])
            } else {
                normalize_many(vec![configuration])
            }
        }
        Terminal::String(mut string) => match string.push(byte) {
            None => Ok(Vec::new()),
            Some(false) => {
                configuration.terminal = Some(Terminal::String(string));
                Ok(vec![configuration])
            }
            Some(true) => normalize_many(vec![configuration]),
        },
        Terminal::Integer(mut integer) => match integer.push(byte) {
            IntegerStep::Invalid => Ok(Vec::new()),
            IntegerStep::Continue(integer) => {
                configuration.terminal = Some(Terminal::Integer(integer));
                Ok(vec![configuration])
            }
            IntegerStep::End => {
                let normalized = normalize_many(vec![configuration])?;
                let mut branches = Vec::new();
                for next in normalized {
                    branches.extend(consume(next, byte)?);
                }
                Ok(branches)
            }
        },
        Terminal::Number(mut number) => match number.push(byte) {
            NumberStep::Invalid => Ok(Vec::new()),
            NumberStep::Continue(number) => {
                configuration.terminal = Some(Terminal::Number(number));
                Ok(vec![configuration])
            }
            NumberStep::End => {
                let normalized = normalize_many(vec![configuration])?;
                let mut branches = Vec::new();
                for next in normalized {
                    branches.extend(consume(next, byte)?);
                }
                Ok(branches)
            }
        },
    }
}

impl SchemaString {
    /// A true result closes the string; None rejects the byte.
    fn push(&mut self, byte: u8) -> Option<bool> {
        if !self.started {
            if byte != b'"' {
                return None;
            }
            self.started = true;
            return Some(false);
        }
        match self.mode {
            StringMode::Normal => match byte {
                b'"' => (self.length >= self.minimum).then_some(true),
                b'\\' => {
                    self.mode = StringMode::Escape;
                    Some(false)
                }
                0x00..=0x1f => None,
                // JSON Schema string lengths count Unicode scalar values,
                // not UTF-8 bytes. The JSON syntax recognizer independently
                // validates continuation bytes and rejects invalid UTF-8.
                _ => self
                    .add_length(usize::from(byte & 0xc0 != 0x80))
                    .then_some(false),
            },
            StringMode::Escape => match byte {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                    self.mode = StringMode::Normal;
                    self.add_length(1).then_some(false)
                }
                b'u' => {
                    self.mode = StringMode::Unicode {
                        remaining: 4,
                        value: 0,
                    };
                    Some(false)
                }
                _ => None,
            },
            StringMode::Unicode { remaining, value } => {
                let value = (value << 4) | u16::from(hex_value(byte)?);
                if remaining > 1 {
                    self.mode = StringMode::Unicode {
                        remaining: remaining - 1,
                        value,
                    };
                    Some(false)
                } else if (0xd800..=0xdbff).contains(&value) {
                    self.mode = StringMode::NeedLowSlash;
                    Some(false)
                } else if (0xdc00..=0xdfff).contains(&value) {
                    None
                } else {
                    self.mode = StringMode::Normal;
                    char::from_u32(u32::from(value))?;
                    self.add_length(1).then_some(false)
                }
            }
            StringMode::NeedLowSlash => {
                if byte != b'\\' {
                    return None;
                }
                self.mode = StringMode::NeedLowU;
                Some(false)
            }
            StringMode::NeedLowU => {
                if byte != b'u' {
                    return None;
                }
                self.mode = StringMode::UnicodeLow {
                    remaining: 4,
                    value: 0,
                };
                Some(false)
            }
            StringMode::UnicodeLow { remaining, value } => {
                let value = (value << 4) | u16::from(hex_value(byte)?);
                if remaining > 1 {
                    self.mode = StringMode::UnicodeLow {
                        remaining: remaining - 1,
                        value,
                    };
                    Some(false)
                } else if (0xdc00..=0xdfff).contains(&value) {
                    self.mode = StringMode::Normal;
                    self.add_length(1).then_some(false)
                } else {
                    None
                }
            }
        }
    }

    fn add_length(&mut self, amount: usize) -> bool {
        if let Some(length) = self.length.checked_add(amount)
            && length <= self.maximum
        {
            self.length = length;
            true
        } else {
            false
        }
    }
}

impl SchemaInteger {
    fn push(&mut self, byte: u8) -> IntegerStep {
        if byte.is_ascii_digit() {
            if self.started && self.value == 0 {
                return IntegerStep::Invalid;
            }
            let Some(value) = self
                .value
                .checked_mul(10)
                .and_then(|value| value.checked_add(u64::from(byte - b'0')))
            else {
                return IntegerStep::Invalid;
            };
            let digits = self.digits + 1;
            if !integer_prefix_can_match(value, digits, self.minimum, self.maximum) {
                return IntegerStep::Invalid;
            }
            self.started = true;
            self.digits = digits;
            self.value = value;
            IntegerStep::Continue(*self)
        } else if self.started && (self.minimum..=self.maximum).contains(&self.value) {
            IntegerStep::End
        } else {
            IntegerStep::Invalid
        }
    }
}

impl SchemaNumber {
    fn push(&mut self, byte: u8) -> NumberStep {
        let next = match (self.state, byte) {
            (NumberState::Start, b'-') => NumberState::NeedInteger,
            (NumberState::Start | NumberState::NeedInteger, b'0') => NumberState::Zero,
            (NumberState::Start | NumberState::NeedInteger, b'1'..=b'9') => NumberState::Integer,
            (NumberState::Zero | NumberState::Integer, b'.') => NumberState::NeedFraction,
            (NumberState::Zero | NumberState::Integer, b'e' | b'E') => NumberState::NeedExponent,
            (NumberState::Integer, b'0'..=b'9') => NumberState::Integer,
            (NumberState::NeedFraction, b'0'..=b'9') => NumberState::Fraction,
            (NumberState::Fraction, b'0'..=b'9') => NumberState::Fraction,
            (NumberState::Fraction, b'e' | b'E') => NumberState::NeedExponent,
            (NumberState::NeedExponent, b'+' | b'-') => NumberState::ExponentSign,
            (NumberState::NeedExponent, b'0'..=b'9') => NumberState::Exponent,
            (NumberState::ExponentSign, b'0'..=b'9') => NumberState::Exponent,
            (NumberState::Exponent, b'0'..=b'9') => NumberState::Exponent,
            (
                NumberState::Zero
                | NumberState::Integer
                | NumberState::Fraction
                | NumberState::Exponent,
                _,
            ) if self.is_complete() => return NumberStep::End,
            _ => return NumberStep::Invalid,
        };
        if self.raw.len() >= 64 {
            return NumberStep::Invalid;
        }
        self.raw.push(char::from(byte));
        self.state = next;
        NumberStep::Continue(self.clone())
    }

    fn is_complete(&self) -> bool {
        matches!(
            self.state,
            NumberState::Zero
                | NumberState::Integer
                | NumberState::Fraction
                | NumberState::Exponent
        ) && self.raw.parse::<f64>().is_ok_and(f64::is_finite)
    }
}

fn integer_prefix_can_match(prefix: u64, digits: usize, minimum: u64, maximum: u64) -> bool {
    if digits == 0 {
        return true;
    }
    if prefix == 0 {
        return digits == 1 && minimum == 0;
    }
    let maximum_digits = maximum.to_string().len();
    if digits > maximum_digits {
        return false;
    }
    (0..=maximum_digits - digits).any(|suffix_digits| {
        let Some(scale) = 10_u64.checked_pow(suffix_digits as u32) else {
            return false;
        };
        let Some(low) = prefix.checked_mul(scale) else {
            return false;
        };
        let Some(high) = low.checked_add(scale - 1) else {
            return false;
        };
        low <= maximum && high >= minimum
    })
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn schema_error(message: &str) -> DecodeError {
    DecodeError::Model(message.into())
}

#[cfg(test)]
pub(crate) const TEST_INDEPENDENT_READ_KINDS: &[&str] = &["read_file", "fetch_public"];

#[cfg(test)]
pub(crate) fn test_schema() -> Value {
    serde_json::json!({
        "type": "object", "additionalProperties": false,
        "required": ["goal", "answer", "actions"],
        "properties": {
            "goal": {"type": "string", "minLength": 1, "maxLength": 4096},
            "answer": {"type": "string", "maxLength": 65536},
            "actions": {"type": "array", "maxItems": 8, "items": {"anyOf": [
                {"type": "object", "additionalProperties": false, "required": ["kind", "payload"],
                 "properties": {"kind": {"type": "string", "enum": ["read_file"]},
                                "payload": {"type": "object", "additionalProperties": false,
                                  "required": ["max_bytes", "path"], "properties": {
                                    "max_bytes": {"type": "integer", "minimum": 1, "maximum": 65536},
                                    "path": {"type": "string", "minLength": 1, "maxLength": 4096}}}}},
                {"type": "object", "additionalProperties": false, "required": ["kind", "payload"],
                 "properties": {"kind": {"type": "string", "enum": ["fetch_public"]},
                                "payload": {"type": "object", "additionalProperties": false,
                                  "required": ["max_bytes", "url"], "properties": {
                                    "max_bytes": {"type": "integer", "minimum": 1, "maximum": 65536},
                                    "url": {"type": "string", "minLength": 1, "maxLength": 4096}}}}}
            ]}}
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{MAX_TOOL_VARIANTS, PlannerSchemaPrefix};
    use serde_json::Value;

    fn new_prefix() -> crate::DecodeResult<PlannerSchemaPrefix> {
        PlannerSchemaPrefix::new(&super::test_schema(), super::TEST_INDEPENDENT_READ_KINDS)
    }

    fn dependency_schema() -> Value {
        let mut schema = super::test_schema();
        schema["properties"]["actions"]["maxItems"] = Value::from(32);
        let variants = schema["properties"]["actions"]["items"]["anyOf"]
            .as_array_mut()
            .unwrap();
        variants.push(serde_json::json!({"type":"object","additionalProperties":false,"required":["kind","payload"],
            "properties":{"kind":{"type":"string","enum":["write_file"]},"payload":{"type":"object","additionalProperties":false,
            "required":["content","overwrite","path"],"properties":{"content":{"type":"string","maxLength":128},"overwrite":{"type":"boolean"},"path":{"type":"string","maxLength":4096}}}}}));
        for variant in variants {
            variant["required"]
                .as_array_mut()
                .unwrap()
                .push(Value::from("depends_on"));
            variant["properties"]["depends_on"] = serde_json::json!({"type":"array","maxItems":31,"items":{"type":"integer","minimum":0,"maximum":31}});
        }
        schema
    }

    fn dependency_prefix(schema: &Value) -> PlannerSchemaPrefix {
        PlannerSchemaPrefix::new(schema, super::TEST_INDEPENDENT_READ_KINDS).unwrap()
    }

    #[test]
    fn evidence_record_requires_exact_declared_fields() {
        let schema = serde_json::json!({
            "type":"object","additionalProperties":false,"required":["supported"],
            "properties":{"supported":{"type":"boolean"}}
        });
        let mut record = PlannerSchemaPrefix::for_evidence(&schema).unwrap();
        assert!(record.push(br#"{"actions":[]}"#).is_err());
        assert!(record.push(br#"{"supported":false,"extra":true}"#).is_err());
        record.push(br#"{"supported":false}"#).unwrap();
        assert!(record.is_complete());
    }

    #[test]
    fn answer_only_grammar_allows_no_action_tokens() {
        let mut schema = dependency_schema();
        schema["properties"]["actions"] =
            serde_json::json!({"type":"array","maxItems":0,"items":{"type":"string"}});
        let mut grammar = PlannerSchemaPrefix::new(&schema, &[]).unwrap();
        assert!(grammar.push(br#"{"actions":["read_file"],"#).is_err());
        assert!(
            grammar
                .push(br#"{"actions":[],"answer":"","goal":"Explain"}"#)
                .is_err()
        );
        grammar
            .push(br#"{"actions":[],"answer":"The response","goal":"Explain"}"#)
            .unwrap();
        assert!(grammar.is_complete());
        schema["properties"]["actions"]["minItems"] = serde_json::json!(1);
        assert!(PlannerSchemaPrefix::new(&schema, &[]).is_err());
    }

    #[test]
    fn tool_variant_count_is_bounded_independently_of_plan_length() {
        let mut schema = dependency_schema();
        let base = schema["properties"]["actions"]["items"]["anyOf"][0].clone();
        let variants = (0..MAX_TOOL_VARIANTS)
            .map(|index| {
                let mut variant = base.clone();
                variant["properties"]["kind"]["enum"] =
                    serde_json::json!([format!("tool{index:02}")]);
                variant
            })
            .collect::<Vec<_>>();
        schema["properties"]["actions"]["items"]["anyOf"] = serde_json::json!(variants);
        let mut prefix = PlannerSchemaPrefix::new(&schema, &[]).unwrap();
        let last_kind = format!("tool{:02}", MAX_TOOL_VARIANTS - 1);
        let content = serde_json::json!({"goal":"One request","answer":"","actions":[
            {"kind":"tool00","payload":{"path":"/tmp/a","max_bytes":1},"depends_on":[]},
            {"kind":last_kind,"payload":{"path":"/tmp/a","max_bytes":1},"depends_on":[0]}
        ]})
        .to_string();
        for byte in content.as_bytes() {
            prefix.push(&[*byte]).unwrap();
        }
        assert!(prefix.is_complete());
        schema["properties"]["actions"]["items"]["anyOf"]
            .as_array_mut()
            .unwrap()
            .push(base);
        assert!(PlannerSchemaPrefix::new(&schema, &[]).is_err());
    }

    #[test]
    fn shared_dependency_prefix_preserves_a_tools_stricter_edge_limit() {
        let mut schema = dependency_schema();
        let write = schema["properties"]["actions"]["items"]["anyOf"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|variant| variant["properties"]["kind"]["enum"][0] == "write_file")
            .unwrap();
        write["properties"]["depends_on"]["maxItems"] = Value::from(0);
        for (dependencies, accepted) in [("[]", true), ("[0]", false)] {
            let mut prefix = dependency_prefix(&schema);
            let content = format!(
                r#"{{"actions":[{{"depends_on":[],"kind":"read_file","payload":{{"max_bytes":1,"path":"/tmp/a"}}}},{{"depends_on":{dependencies},"kind":"write_file","payload":{{"content":"a","overwrite":false,"path":"/tmp/b"}}}}],"answer":"","goal":"Copy"}}"#
            );
            assert_eq!(prefix.push(content.as_bytes()).is_ok(), accepted);
            assert_eq!(prefix.is_complete(), accepted);
        }
    }

    #[test]
    fn shared_dependency_definitions_preserve_closed_edge_constraints() {
        let inline = dependency_schema();
        let mut compact = inline.clone();
        compact["$defs"] = serde_json::json!({"dependencies":inline["properties"]["actions"]["items"]["anyOf"][0]["properties"]["depends_on"]});
        for variant in compact["properties"]["actions"]["items"]["anyOf"]
            .as_array_mut()
            .unwrap()
        {
            variant["properties"]["depends_on"] =
                serde_json::json!({"$ref":"#/$defs/dependencies"});
        }
        for output in [
            br#"{"actions":[{"depends_on":[],"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/a"}},{"depends_on":[0],"kind":"write_file","payload":{"content":"copy","overwrite":false,"path":"/tmp/b"}}],"answer":"","goal":"Copy"}"#.as_slice(),
            br#"{"actions":[{"depends_on":[0"#.as_slice(),
            br#"{"actions":[{"depends_on":[],"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/a"}},{"depends_on":[1"#.as_slice(),
        ] {
            let mut original = dependency_prefix(&inline);
            let mut factored = dependency_prefix(&compact);
            assert_eq!(original.push(output).is_ok(), factored.push(output).is_ok());
            assert_eq!(original.is_complete(), factored.is_complete());
        }
        for reference in ["https://example.com/schema", "#/$defs/missing"] {
            let mut invalid = compact.clone();
            invalid["properties"]["actions"]["items"]["anyOf"][0]["properties"]["depends_on"] =
                serde_json::json!({"$ref":reference});
            assert!(
                PlannerSchemaPrefix::new(&invalid, super::TEST_INDEPENDENT_READ_KINDS).is_err()
            );
        }
        let mut cycle = compact.clone();
        cycle["$defs"]["dependencies"] = serde_json::json!({"$ref":"#/$defs/dependencies"});
        assert!(PlannerSchemaPrefix::new(&cycle, super::TEST_INDEPENDENT_READ_KINDS).is_err());
        let mut siblings = compact;
        siblings["properties"]["actions"]["items"]["anyOf"][0]["properties"]["depends_on"]["maxItems"] =
            Value::from(0);
        assert!(PlannerSchemaPrefix::new(&siblings, super::TEST_INDEPENDENT_READ_KINDS).is_err());
    }

    #[test]
    fn empty_payloads_and_fixed_argument_constants_keep_exact_shapes() {
        let mut schema = dependency_schema();
        let variants = schema["properties"]["actions"]["items"]["anyOf"]
            .as_array_mut()
            .unwrap();
        variants.push(serde_json::json!({"type":"object","additionalProperties":false,"required":["depends_on","kind","payload"],
            "properties":{"depends_on":{"type":"array","maxItems":31,"items":{"type":"integer","minimum":0,"maximum":31}},
            "kind":{"type":"string","enum":["inspect"]},"payload":{"type":"object","additionalProperties":false,"properties":{},"required":[]}}}));
        variants.push(serde_json::json!({"type":"object","additionalProperties":false,"required":["depends_on","kind","payload"],
            "properties":{"depends_on":{"type":"array","maxItems":31,"items":{"type":"integer","minimum":0,"maximum":31}},
            "kind":{"type":"string","enum":["open"]},"payload":{"type":"object","additionalProperties":false,"properties":{"application":{"type":"string","const":"com.google.Chrome"}},"required":["application"]}}}));
        for (kind, payload, valid) in [
            ("inspect", serde_json::json!({}), true),
            ("inspect", serde_json::json!({"target":"invented"}), false),
            (
                "open",
                serde_json::json!({"application":"com.google.Chrome"}),
                true,
            ),
            (
                "open",
                serde_json::json!({"application":"com.example.Other"}),
                false,
            ),
        ] {
            let output = serde_json::to_vec(&serde_json::json!({"actions":[{"depends_on":[],"kind":kind,"payload":payload}],"answer":"","goal":"Use exact arguments"})).unwrap();
            let mut prefix = dependency_prefix(&schema);
            assert_eq!(prefix.push(&output).is_ok() && prefix.is_complete(), valid);
        }
    }

    #[test]
    fn shared_action_envelopes_preserve_closed_shapes_and_dependency_limits() {
        let inline = dependency_schema();
        let mut compact = inline.clone();
        let variants = compact["properties"]["actions"]["items"]["anyOf"]
            .as_array_mut()
            .unwrap();
        let mut envelope = variants[0].clone();
        envelope["properties"]["kind"] = serde_json::json!({});
        envelope["properties"]["payload"] = serde_json::json!({});
        for variant in variants {
            *variant = serde_json::json!({"allOf":[{"$ref":"#/$defs/action"},{"properties":{
                "kind":variant["properties"]["kind"],"payload":variant["properties"]["payload"]
            }}]});
        }
        compact["$defs"]["action"] = envelope;
        let mut referenced = compact.clone();
        for variant in referenced["properties"]["actions"]["items"]["anyOf"]
            .as_array_mut()
            .unwrap()
        {
            *variant = serde_json::json!({"$ref":variant["allOf"][0]["$ref"],"properties":variant["allOf"][1]["properties"]});
        }
        for action in [
            serde_json::json!({"depends_on":[],"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/input"}}),
            serde_json::json!({"depends_on":[0],"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/input"}}),
            serde_json::json!({"depends_on":[],"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/input","grant":"invented"}}),
            serde_json::json!({"depends_on":[],"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/input"},"status":"succeeded"}),
        ] {
            let bytes = serde_json::to_vec(
                &serde_json::json!({"actions":[action],"answer":"","goal":"Read"}),
            )
            .unwrap();
            let verdict = |schema| {
                let mut prefix = dependency_prefix(schema);
                prefix.push(&bytes).is_ok() && prefix.is_complete()
            };
            assert_eq!(verdict(&compact), verdict(&inline));
            assert_eq!(verdict(&referenced), verdict(&inline));
        }
        let mut conflicting = referenced.clone();
        conflicting["properties"]["actions"]["items"]["anyOf"][0]["properties"]["depends_on"] =
            serde_json::json!({"type":"array","maxItems":0});
        assert!(
            PlannerSchemaPrefix::new(&conflicting, super::TEST_INDEPENDENT_READ_KINDS).is_err()
        );
        let mut unsupported = referenced;
        unsupported["properties"]["actions"]["items"]["anyOf"][0]["additionalProperties"] =
            Value::Bool(true);
        assert!(
            PlannerSchemaPrefix::new(&unsupported, super::TEST_INDEPENDENT_READ_KINDS).is_err()
        );
        for change in 0..4 {
            let mut invalid = compact.clone();
            match change {
                0 => invalid["$defs"]["action"]["additionalProperties"] = Value::Bool(true),
                1 => {
                    invalid["$defs"]["action"]["properties"]["payload"] =
                        serde_json::json!({"type":"string"})
                }
                2 => {
                    invalid["properties"]["actions"]["items"]["anyOf"][0]["allOf"][1]["properties"]
                        ["depends_on"] = serde_json::json!({})
                }
                _ => {
                    invalid["properties"]["actions"]["items"]["anyOf"][0]["additionalProperties"] =
                        Value::Bool(true)
                }
            }
            assert!(
                PlannerSchemaPrefix::new(&invalid, super::TEST_INDEPENDENT_READ_KINDS).is_err()
            );
        }
    }

    #[test]
    fn property_names_and_constant_data_are_not_schema_operators() {
        let mut schema = dependency_schema();
        schema["properties"]["actions"]["items"]["anyOf"][0]["properties"]["payload"] = serde_json::json!({
            "type":"object","additionalProperties":false,"required":["allOf","$ref"],
            "properties":{"allOf":{"type":"string","maxLength":64},"$ref":{"type":"string","const":"#/$defs/not-an-instruction"}}
        });
        let kind =
            schema["properties"]["actions"]["items"]["anyOf"][0]["properties"]["kind"]["enum"][0]
                .clone();
        let bytes = serde_json::to_vec(&serde_json::json!({"actions":[{"depends_on":[],"kind":kind,
            "payload":{"allOf":"literal argument","$ref":"#/$defs/not-an-instruction"}}],"answer":"","goal":"Use literal data"})).unwrap();
        let mut prefix = dependency_prefix(&schema);
        prefix.push(&bytes).unwrap();
        assert!(prefix.is_complete());
    }

    #[test]
    fn dependency_plans_generate_mixed_actions_and_full_length_without_state_explosion() {
        let actions = (0..32).map(|index| {
            let dependencies = if index == 0 { serde_json::json!([]) } else { serde_json::json!([index-1]) };
            if index % 2 == 0 {
                serde_json::json!({"depends_on":dependencies,"kind":"write_file","payload":{"content":"fixture","overwrite":false,"path":"/tmp/output"}})
            } else {
                serde_json::json!({"depends_on":dependencies,"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/output"}})
            }
        }).collect::<Vec<_>>();
        let output = serde_json::to_vec(
            &serde_json::json!({"actions":actions,"answer":"","goal":"Complete the sequence"}),
        )
        .unwrap();
        let mut prefix = dependency_prefix(&dependency_schema());
        for byte in output {
            prefix.push(&[byte]).unwrap();
        }
        assert!(prefix.is_complete());
        let mut only_writes = dependency_schema();
        only_writes["properties"]["actions"]["items"]["anyOf"]
            .as_array_mut()
            .unwrap()
            .retain(|variant| variant["properties"]["kind"]["enum"][0] == "write_file");
        let mut prefix = dependency_prefix(&only_writes);
        prefix.push(br#"{"actions":[{"depends_on":[],"kind":"write_file","payload":{"content":"fixture","overwrite":false,"path":"/tmp/output"}}],"answer":"","goal":"Write"}"#).unwrap();
        assert!(prefix.is_complete());
    }

    #[test]
    fn dependency_prefix_prunes_self_forward_and_non_integer_edges() {
        let schema = dependency_schema();
        for invalid in [
            br#"{"actions":[{"depends_on":[0"#.as_slice(),
            br#"{"actions":[{"depends_on":null"#.as_slice(),
            br#"{"actions":[{"depends_on":[],"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/a"}},{"depends_on":[1"#.as_slice(),
            br#"{"actions":[{"depends_on":[],"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/a"}},{"depends_on":[-"#.as_slice(),
            br#"{"actions":[{"depends_on":[],"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/a"}},{"depends_on":["0""#.as_slice(),
        ] {
            assert!(dependency_prefix(&schema).push(invalid).is_err(), "unexpected prefix: {}", String::from_utf8_lossy(invalid));
        }
    }

    #[test]
    fn dependency_schema_limits_are_tightened_without_broadening_the_caller_schema() {
        let mut schema = dependency_schema();
        for variant in schema["properties"]["actions"]["items"]["anyOf"]
            .as_array_mut()
            .unwrap()
        {
            variant["properties"]["depends_on"]["maxItems"] = Value::from(0);
        }
        let mut prefix = dependency_prefix(&schema);
        assert!(prefix.push(br#"{"actions":[{"depends_on":[],"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/a"}},{"depends_on":[0"#).is_err());
        for replacement in [
            serde_json::json!({"type":"array","maxItems":32,"items":{"type":"integer","minimum":0,"maximum":31}}),
            serde_json::json!({"type":"array","minItems":1,"maxItems":31,"items":{"type":"integer","minimum":0,"maximum":31}}),
            serde_json::json!({"type":"array","maxItems":31,"items":{"type":"integer","minimum":0,"maximum":31,"enum":[31]}}),
            serde_json::json!({"type":"array","maxItems":31,"items":{"type":"string","maxLength":32}}),
        ] {
            let mut malformed = dependency_schema();
            malformed["properties"]["actions"]["items"]["anyOf"][0]["properties"]["depends_on"] =
                replacement;
            assert!(
                PlannerSchemaPrefix::new(&malformed, super::TEST_INDEPENDENT_READ_KINDS).is_err()
            );
        }
        let mut mixed = dependency_schema();
        mixed["properties"]["actions"]["items"]["anyOf"][0]["properties"]
            .as_object_mut()
            .unwrap()
            .remove("depends_on");
        assert!(PlannerSchemaPrefix::new(&mixed, super::TEST_INDEPENDENT_READ_KINDS).is_err());
    }

    #[test]
    fn factored_arrays_preserve_all_minimum_and_maximum_lengths() {
        for minimum in 0..=4 {
            for maximum in minimum..=4 {
                let schema = serde_json::json!({"type":"array","minItems":minimum,"maxItems":maximum,"items":{"type":"integer","minimum":0,"maximum":9}});
                let grammar = super::compile_array(&schema, 0).unwrap();
                for count in 0..=5 {
                    let mut prefix = PlannerSchemaPrefix {
                        configurations: super::normalize_many(vec![super::Configuration {
                            remaining: vec![grammar.clone()],
                            terminal: None,
                        }])
                        .unwrap(),
                        bytes_seen: 0,
                    };
                    let output = serde_json::to_vec(&vec![1; count]).unwrap();
                    let accepted = prefix.push(&output).is_ok() && prefix.is_complete();
                    assert_eq!(
                        accepted,
                        (minimum..=maximum).contains(&count),
                        "min={minimum} max={maximum} count={count}"
                    );
                }
            }
        }
    }

    #[test]
    fn payload_arrays_can_exceed_the_action_limit_within_their_own_bound() {
        let mut schema = dependency_schema();
        let payload =
            &mut schema["properties"]["actions"]["items"]["anyOf"][0]["properties"]["payload"];
        *payload = serde_json::json!({
            "type":"object","additionalProperties":false,"required":["paths"],
            "properties":{"paths":{"type":"array","minItems":1,"maxItems":64,
                "items":{"type":"string","minLength":1,"maxLength":64}}}
        });
        let kind =
            schema["properties"]["actions"]["items"]["anyOf"][0]["properties"]["kind"]["enum"][0]
                .clone();
        for (count, expected) in [(64, true), (65, false)] {
            let plan = serde_json::to_vec(&serde_json::json!({
                "actions":[{"depends_on":[],"kind":kind,"payload":{"paths":vec!["/tmp/image"; count]}}],
                "answer":"","goal":"Use ordered paths"
            }))
            .unwrap();
            let mut prefix = dependency_prefix(&schema);
            let accepted = prefix.push(&plan).is_ok() && prefix.is_complete();
            assert_eq!(accepted, expected, "payload array length {count}");
        }
        let mut oversized_action_batch = schema.clone();
        oversized_action_batch["properties"]["actions"]["maxItems"] = Value::from(33);
        assert!(
            PlannerSchemaPrefix::new(&oversized_action_batch, super::TEST_INDEPENDENT_READ_KINDS)
                .is_err()
        );
        schema["properties"]["actions"]["items"]["anyOf"][0]["properties"]["payload"]["properties"]
            ["paths"]["maxItems"] = Value::from(65);
        assert!(PlannerSchemaPrefix::new(&schema, super::TEST_INDEPENDENT_READ_KINDS).is_err());
    }

    fn viable(input: &[u8]) -> bool {
        let Ok(mut state) = new_prefix() else {
            return false;
        };
        state.push(input).is_ok() && state.is_viable()
    }

    fn complete(input: &[u8]) -> bool {
        let Ok(mut state) = new_prefix() else {
            return false;
        };
        state.push(input).is_ok() && state.is_complete()
    }

    #[test]
    fn canonical_answer_and_single_action_match_the_shared_schema() {
        let answer = br#"{"actions":[],"answer":"Ready","goal":"Explain"}"#;
        let action = br#"{"actions":[{"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/input.txt"}}],"answer":"","goal":"Read"}"#;
        for output in [answer.as_slice(), action.as_slice()] {
            let mut state = new_prefix().unwrap();
            for byte in output {
                state.push(&[*byte]).unwrap();
                assert!(state.is_viable());
            }
            assert!(state.is_complete());
            assert!(serde_json::from_slice::<Value>(output).is_ok());
        }
    }

    #[test]
    fn bounded_independent_read_batches_are_generated_from_shared_tool_set() {
        let output = br#"{"actions":[{"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/a"}},{"kind":"fetch_public","payload":{"max_bytes":128,"url":"https://example.com"}}],"answer":"","goal":"Read and fetch"}"#;
        assert!(complete(output));
        assert!(serde_json::from_slice::<Value>(output).is_ok());
    }

    #[test]
    fn impossible_keys_kinds_and_numeric_prefixes_are_pruned_early() {
        assert!(!viable(br#"{"goal""#));
        assert!(!viable(br#"{"actions":[{"kind":"shell""#));
        assert!(!viable(
            br#"{"actions":[{"kind":"read_file","payload":{"max_bytes":0"#
        ));
        assert!(!viable(
            br#"{"actions":[{"kind":"read_file","payload":{"max_bytes":64,"target""#
        ));
    }

    #[test]
    fn multiple_mutations_cannot_form_a_planner_batch() {
        let prefix = br#"{"actions":[{"kind":"write_file","payload":{"content":"x","overwrite":false,"path":"/tmp/out"}},"#;
        assert!(!viable(prefix));
    }

    #[test]
    fn answer_and_action_completion_modes_cannot_be_mixed() {
        assert!(!complete(
            br#"{"actions":[],"answer":"","goal":"No answer"}"#
        ));
        assert!(!complete(
            br#"{"actions":[{"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/a"}}],"answer":"also answer","goal":"Read"}"#
        ));
    }

    #[test]
    fn schema_string_bounds_count_unicode_scalars() {
        let mut literal = super::SchemaString {
            started: false,
            mode: super::StringMode::Normal,
            length: 0,
            minimum: 1,
            maximum: 1,
        };
        for byte in b"\"".iter().chain("😀".as_bytes()) {
            assert_eq!(literal.push(*byte), Some(false));
        }
        assert_eq!(literal.length, 1);
        assert_eq!(literal.push(b'"'), Some(true));

        let mut escaped = super::SchemaString {
            started: false,
            mode: super::StringMode::Normal,
            length: 0,
            minimum: 1,
            maximum: 1,
        };
        for byte in br#""\uD83D\uDE00""# {
            let result = escaped.push(*byte);
            assert!(result.is_some());
        }
        assert_eq!(escaped.length, 1);
    }

    #[test]
    fn first_byte_prefilter_never_rejects_an_extendable_schema_transition() {
        let prefixes: [&[u8]; 6] = [
            b"",
            br#"{"actions":[{"kind":"read_file","payload":{"max_bytes":"#,
            br#"{"actions":[{"kind":"read_file","payload":{"max_bytes":64,"path":"#,
            br#"{"actions":[{"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/"#,
            br#"{"actions":[],"answer":"Ready","goal":"#,
            br#"{"actions":[{"kind":"read_file","payload":{"max_bytes":64,"path":"/tmp/a"}}],"answer":"","goal":"#,
        ];

        for prefix in prefixes {
            let mut state = new_prefix().unwrap();
            state.push(prefix).unwrap();
            for byte in u8::MIN..=u8::MAX {
                let mut candidate = state.clone();
                let extendable = candidate.push(&[byte]).is_ok();
                assert!(
                    !extendable || state.could_accept_first_byte(byte),
                    "prefilter rejected byte {byte:#04x} after {:?}",
                    String::from_utf8_lossy(prefix)
                );
            }
        }
    }
}
