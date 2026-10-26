//! Data-driven reusable skills. A skill expands to ordinary broker actions;
//! parameters, composition and review never carry execution authority.
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::domain::{ActionGraph, ExpectedOutcome};
use crate::model::ToolDescriptor;
use crate::storage::LocalStore;
use crate::workflows::Skill;
use crate::{CoreError, CoreResult};

pub const MAX_PARAMETERS: usize = 16;
pub const MAX_BINDINGS: usize = 128;
pub const MAX_SKILL_CALLS: usize = 16;
const MAX_PARAMETER_BYTES: usize = 4096;
const MAX_CATALOG_BYTES: usize = 16 * 1024;
const MAX_CATALOG_SKILLS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParameterKind {
    Text,
    Integer,
    Number,
    Boolean,
}

impl ParameterKind {
    fn accepts(self, value: &Value) -> bool {
        match self {
            Self::Text => value
                .as_str()
                .is_some_and(|text| text.len() <= MAX_PARAMETER_BYTES && !text.contains('\0')),
            Self::Integer => value.is_i64() || value.is_u64(),
            Self::Number => value.as_f64().is_some_and(f64::is_finite),
            Self::Boolean => value.is_boolean(),
        }
    }

    fn schema(self) -> Value {
        match self {
            Self::Text => json!({"type":"string","maxLength":MAX_PARAMETER_BYTES}),
            Self::Integer => json!({"type":"integer"}),
            Self::Number => json!({"type":"number"}),
            Self::Boolean => json!({"type":"boolean"}),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillParameter {
    pub name: String,
    pub description: String,
    pub kind: ParameterKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParameterBinding {
    pub action_id: Uuid,
    /// A JSON pointer into the typed action, never the proposal or its grants.
    pub pointer: String,
    pub parameter: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillVersion {
    pub id: Uuid,
    pub digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillTemplate {
    pub revision: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SkillVersion>,
    pub parameters: Vec<SkillParameter>,
    pub bindings: Vec<ParameterBinding>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DraftSkillRequest {
    pub source_task_id: Uuid,
    pub name: String,
    pub description: String,
    pub parameters: Vec<SkillParameter>,
    pub bindings: Vec<ParameterBinding>,
    pub parent: Option<SkillVersion>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ParameterizeRequest {
    pub digest: String,
    pub name: String,
    pub parameters: Vec<SkillParameter>,
    pub bindings: Vec<ParameterBinding>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ParameterCandidate {
    action_id: Uuid,
    pointer: String,
    label: String,
    kind: ParameterKind,
    value_json: String,
    value_preview: String,
    parameter: Option<String>,
    has_default: bool,
    default_json: String,
}

impl ParameterCandidate {
    pub(crate) fn matches(&self, binding: &ParameterBinding) -> bool {
        self.action_id == binding.action_id && self.pointer == binding.pointer
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillCall {
    pub id: Uuid,
    pub digest: String,
    pub arguments: BTreeMap<String, Value>,
}

#[derive(Debug, Clone)]
pub struct PlannedSkillCall {
    pub call: SkillCall,
    pub depends_on: BTreeSet<usize>,
}

#[derive(Debug, Clone)]
pub struct SkillPlan {
    pub goal: String,
    pub calls: Vec<PlannedSkillCall>,
    pub preview: bool,
}

pub fn is_skill_tool(name: &str) -> bool {
    matches!(name, "run_skill" | "preview_skills" | "draft_skill")
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn validate_template(skill: &Skill) -> CoreResult<()> {
    let Some(template) = &skill.template else {
        return Ok(());
    };
    if template.revision == 0
        || template.parameters.len() > MAX_PARAMETERS
        || template.bindings.len() > MAX_BINDINGS
        || template.parent.as_ref().is_some_and(|parent| {
            parent.id.is_nil() || parent.id == skill.id || !valid_digest(&parent.digest)
        })
    {
        return Err(invalid("Invalid skill revision or parameter bounds"));
    }
    let mut parameters = BTreeMap::new();
    for parameter in &template.parameters {
        if !valid_name(&parameter.name)
            || parameter.description.len() > 512
            || parameter.description.contains('\0')
            || parameters.insert(&parameter.name, parameter).is_some()
            || parameter
                .default
                .as_ref()
                .is_some_and(|value| !parameter.kind.accepts(value))
        {
            return Err(invalid("Invalid, duplicate or mistyped skill parameter"));
        }
    }
    let mut targets = BTreeSet::new();
    let mut used = BTreeSet::new();
    for binding in &template.bindings {
        let parameter = parameters
            .get(&binding.parameter)
            .ok_or_else(|| invalid("Skill binding references an unknown parameter"))?;
        // Only existing scalar leaves of an Action can vary. A binding cannot
        // change an executor kind, graph topology, verifier, metadata or grants.
        if !binding.pointer.starts_with('/')
            || binding.pointer.len() > 256
            || binding.pointer == "/type"
            || !targets.insert((binding.action_id, binding.pointer.as_str()))
        {
            return Err(invalid("Skill binding has a duplicate or forbidden target"));
        }
        let node = skill
            .graph
            .nodes
            .iter()
            .find(|node| node.proposal.id == binding.action_id)
            .ok_or_else(|| invalid("Skill binding references an unknown action"))?;
        if binding.pointer == "/content" && crate::plan_bindings::has_input(&node.proposal) {
            return Err(invalid(
                "Result-bound content cannot also have a scalar skill parameter",
            ));
        }
        let action = serde_json::to_value(&node.proposal.action)?;
        if action
            .pointer(&binding.pointer)
            .is_none_or(|value| !parameter.kind.accepts(value))
        {
            return Err(invalid(
                "Skill bindings must target existing, matching scalar values",
            ));
        }
        used.insert(&binding.parameter);
    }
    if parameters.keys().any(|name| !used.contains(name)) {
        return Err(invalid("Every skill parameter must have a binding"));
    }
    if serde_json::to_vec(template)?.len() > 64 * 1024 {
        return Err(invalid("Skill parameter definition is oversized"));
    }
    Ok(())
}

fn argument_values(
    skill: &Skill,
    supplied: &BTreeMap<String, Value>,
) -> CoreResult<BTreeMap<String, Value>> {
    validate_template(skill)?;
    let parameters = skill
        .template
        .as_ref()
        .map(|template| template.parameters.as_slice())
        .unwrap_or_default();
    if supplied.len() > MAX_PARAMETERS
        || supplied
            .keys()
            .any(|name| !parameters.iter().any(|parameter| parameter.name == *name))
        || serde_json::to_vec(supplied)?.len() > MAX_PARAMETERS * MAX_PARAMETER_BYTES
    {
        return Err(invalid("Unknown or oversized skill arguments"));
    }
    let mut values = BTreeMap::new();
    for parameter in parameters {
        let value = supplied
            .get(&parameter.name)
            .or(parameter.default.as_ref())
            .ok_or_else(|| invalid(&format!("Missing skill argument: {}", parameter.name)))?;
        if !parameter.kind.accepts(value) {
            return Err(invalid(&format!(
                "Skill argument has the wrong type: {}",
                parameter.name
            )));
        }
        values.insert(parameter.name.clone(), value.clone());
    }
    Ok(values)
}

/// Substitute only reviewed scalar bindings, then discard all old preparation
/// and assign fresh task/action identities through the ordinary instantiator.
pub fn instantiate(
    skill: &Skill,
    arguments: &BTreeMap<String, Value>,
    task_id: Uuid,
) -> CoreResult<ActionGraph> {
    if task_id.is_nil() || !skill.is_reviewed() {
        return Err(CoreError::PermissionRequired(
            "Review this exact skill before running it".into(),
        ));
    }
    let values = argument_values(skill, arguments)?;
    let mut template = skill.graph.clone();
    if let Some(parameters) = &skill.template {
        for binding in &parameters.bindings {
            let node = template
                .nodes
                .iter_mut()
                .find(|node| node.proposal.id == binding.action_id)
                .ok_or_else(|| invalid("Skill binding action disappeared"))?;
            let mut action = serde_json::to_value(&node.proposal.action)?;
            let target = action
                .pointer_mut(&binding.pointer)
                .ok_or_else(|| invalid("Skill binding target disappeared"))?;
            *target = values[&binding.parameter].clone();
            node.proposal.action = serde_json::from_value(action)?;
        }
    }
    for node in &mut template.nodes {
        crate::features::validate_enabled(&node.proposal.action)?;
        node.proposal.expected_outcome = ExpectedOutcome::ExternalSuccess {
            marker: "awaiting-broker-binding".into(),
        };
        node.proposal.target_resource = "broker-resolved".into();
    }
    let mut graph = crate::workflows::instantiate(&template, task_id)?;
    let digest = skill.digest()?;
    for node in &mut graph.nodes {
        node.proposal
            .metadata
            .insert("skill_id".into(), skill.id.to_string());
        node.proposal
            .metadata
            .insert("skill_digest".into(), digest.clone());
    }
    Ok(graph)
}

pub fn graph_bindings(graph: &ActionGraph) -> CoreResult<BTreeMap<Uuid, String>> {
    let mut bindings = BTreeMap::new();
    for node in &graph.nodes {
        match (
            node.proposal.metadata.get("skill_id"),
            node.proposal.metadata.get("skill_digest"),
        ) {
            (None, None) => {}
            (Some(id), Some(digest)) if valid_digest(digest) => {
                let id = Uuid::parse_str(id).map_err(|_| invalid("Invalid skill identity"))?;
                if id.is_nil()
                    || bindings
                        .insert(id, digest.clone())
                        .is_some_and(|old| old != *digest)
                {
                    return Err(invalid("Conflicting skill versions in one plan"));
                }
            }
            _ => return Err(invalid("Incomplete skill binding")),
        }
    }
    Ok(bindings)
}

impl LocalStore {
    pub(crate) fn parameterize_skill(
        &self,
        id: Uuid,
        request: ParameterizeRequest,
    ) -> CoreResult<Skill> {
        let source = self.skill(id)?.ok_or_else(|| invalid("Skill not found"))?;
        if source.digest()? != request.digest {
            return Err(CoreError::ApprovalRejected(
                "Skill changed while its inputs were being edited".into(),
            ));
        }
        let was_reviewed = source.reviewed_digest.is_some();
        let revision = source
            .template
            .as_ref()
            .map(|template| template.revision)
            .unwrap_or(1);
        let parent = if was_reviewed {
            Some(SkillVersion {
                id: source.id,
                digest: source.digest()?,
            })
        } else {
            source
                .template
                .as_ref()
                .and_then(|template| template.parent.clone())
        };
        let mut draft = source;
        if was_reviewed {
            draft.id = Uuid::new_v4();
            draft.created_at = chrono::Utc::now();
        }
        draft.name = crate::knowledge::safe_memory_text(&request.name)?;
        draft.enabled = false;
        draft.reviewed_digest = None;
        draft.template = Some(SkillTemplate {
            revision: if was_reviewed {
                revision
                    .checked_add(1)
                    .ok_or_else(|| invalid("Skill revision limit reached"))?
            } else {
                revision
            },
            parent,
            parameters: request.parameters,
            bindings: request.bindings,
        });
        validate_template(&draft)?;
        let body = serde_json::to_string(&draft)?;
        if body.len() > 1024 * 1024 || crate::knowledge::contains_sensitive(&body) {
            return Err(invalid(
                "Skill inputs contain sensitive data or exceed one MiB",
            ));
        }
        self.save_skill(&draft)?;
        Ok(draft)
    }

    pub(crate) fn skill_source_visible(
        &self,
        task_id: Uuid,
        conversation_id: Uuid,
    ) -> CoreResult<bool> {
        self.with_connection(|db| Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM conversation_tasks c JOIN conversations v ON v.id=c.conversation_id WHERE c.task_id=?1 AND c.conversation_id=?2 AND v.archived=0 AND NOT EXISTS(SELECT 1 FROM retired_task_data r WHERE r.task_id=c.task_id) AND NOT EXISTS(SELECT 1 FROM excluded_context_messages e WHERE e.message_id=c.message_id))",
            rusqlite::params![task_id.to_string(),conversation_id.to_string()], |row| row.get(0),
        )?))
    }

    pub(crate) fn verified_skill_sources(&self, conversation_id: Uuid) -> CoreResult<Vec<Value>> {
        self.with_connection(|db| {
            let mut statement = db.prepare(
                "SELECT t.task_json FROM tasks t JOIN conversation_tasks c ON c.task_id=t.id WHERE c.conversation_id=?1 AND t.status='succeeded' AND NOT EXISTS(SELECT 1 FROM retired_task_data r WHERE r.task_id=t.id) AND NOT EXISTS(SELECT 1 FROM excluded_context_messages e WHERE e.message_id=c.message_id) ORDER BY t.created_at DESC LIMIT 8",
            )?;
            let rows = statement.query_map([conversation_id.to_string()], |row| row.get::<_, String>(0))?;
            let mut sources = Vec::new();
            let mut bytes = 0;
            for row in rows {
                let task: crate::domain::Task = serde_json::from_str(&row?)?;
                let Ok(skill) = Self::skill_draft(&task, "Reusable workflow") else { continue; };
                let value = json!({"task_id":task.id,"request":skill.description,"actions":skill.graph.nodes.iter().map(|node| json!({"action_id":node.proposal.id,"action":node.proposal.action,"depends_on":node.depends_on})).collect::<Vec<_>>()});
                let size = serde_json::to_vec(&value)?.len();
                if bytes + size > 12 * 1024 { continue; }
                bytes += size;
                sources.push(value);
                if sources.len() == 3 { break; }
            }
            Ok(sources)
        })
    }

    pub fn validate_skill_bindings(&self, bindings: &BTreeMap<Uuid, String>) -> CoreResult<()> {
        for (id, expected) in bindings {
            let skill = self
                .skill(*id)?
                .filter(|skill| skill.is_reviewed())
                .ok_or_else(|| {
                    CoreError::PermissionRequired("A skill was disabled or deleted".into())
                })?;
            if skill.digest()? != *expected || !self.skill_sources_current(&skill)? {
                return Err(CoreError::PermissionRequired(
                    "A saved skill or its source changed. Review a fresh run before continuing."
                        .into(),
                ));
            }
        }
        Ok(())
    }

    pub fn instantiate_skill(&self, call: &SkillCall, task_id: Uuid) -> CoreResult<ActionGraph> {
        self.validate_skill_bindings(&BTreeMap::from([(call.id, call.digest.clone())]))?;
        let skill = self
            .skill(call.id)?
            .ok_or_else(|| invalid("Skill unavailable"))?;
        instantiate(&skill, &call.arguments, task_id)
    }

    pub fn expand_skill_plan(&self, plan: &SkillPlan, task_id: Uuid) -> CoreResult<ActionGraph> {
        if plan.calls.is_empty()
            || plan.calls.len() > MAX_SKILL_CALLS
            || plan.goal.trim().is_empty()
            || plan.goal.len() > 4096
        {
            return Err(invalid("A skill plan needs 1–16 calls"));
        }
        let mut graph = ActionGraph {
            goal: plan.goal.clone(),
            nodes: Vec::new(),
        };
        let mut completed = Vec::<BTreeSet<Uuid>>::new();
        for (index, planned) in plan.calls.iter().enumerate() {
            if planned
                .depends_on
                .iter()
                .any(|dependency| *dependency >= index)
            {
                return Err(invalid("Skill dependencies must reference earlier calls"));
            }
            let mut expanded = self.instantiate_skill(&planned.call, task_id)?;
            let prerequisites = planned
                .depends_on
                .iter()
                .flat_map(|index| completed[*index].iter().copied())
                .collect::<BTreeSet<_>>();
            for node in &mut expanded.nodes {
                if node.depends_on.is_empty() {
                    node.depends_on.extend(&prerequisites);
                }
            }
            completed.push(expanded.nodes.iter().map(|node| node.proposal.id).collect());
            graph.nodes.extend(expanded.nodes);
            if graph.nodes.len() > crate::model::MAX_PLAN_ACTIONS {
                return Err(invalid("Expanded skills exceed the 32-action run budget"));
            }
        }
        graph.validate(task_id).map_err(CoreError::InvalidAction)?;
        Ok(graph)
    }

    pub(crate) fn draft_parameterized_skill(
        &self,
        source: &crate::domain::Task,
        request: DraftSkillRequest,
    ) -> CoreResult<Skill> {
        if request.source_task_id != source.id {
            return Err(invalid(
                "Skill draft source does not match the verified task",
            ));
        }
        let mut skill = Self::skill_draft(source, &request.name)?;
        skill.description = crate::knowledge::safe_memory_text(&request.description)?;
        let revision = if let Some(parent) = &request.parent {
            self.validate_skill_bindings(&BTreeMap::from([(parent.id, parent.digest.clone())]))?;
            self.skill(parent.id)?
                .and_then(|skill| skill.template.map(|template| template.revision))
                .unwrap_or(1)
                .checked_add(1)
                .ok_or_else(|| invalid("Skill revision limit reached"))?
        } else {
            1
        };
        skill.template = Some(SkillTemplate {
            revision,
            parent: request.parent,
            parameters: request.parameters,
            bindings: request.bindings,
        });
        validate_template(&skill)?;
        let encoded = serde_json::to_string(&skill)?;
        if encoded.len() > 1024 * 1024 || crate::knowledge::contains_sensitive(&encoded) {
            return Err(invalid(
                "Skill draft contains sensitive data or exceeds one MiB",
            ));
        }
        self.save_skill(&skill)?;
        Ok(skill)
    }

    /// A complete, bounded reference catalog. Names and descriptions remain
    /// untrusted data; nothing here is a built-in user workflow or command.
    pub(crate) fn skill_catalog(
        &self,
        tools: &[ToolDescriptor],
        request: &str,
    ) -> CoreResult<Vec<Value>> {
        let admitted = tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<BTreeSet<_>>();
        let words = request
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|word| word.len() > 2)
            .take(32)
            .map(str::to_lowercase)
            .collect::<BTreeSet<_>>();
        // Search before the UI's 200-row display limit. A relevant older skill
        // must remain discoverable in a large library. Values are SQL-bound;
        // only the bounded number of score terms shapes the statement.
        let candidates = self.with_connection(|db| {
            let score = words.iter().enumerate().map(|(index,_)| format!("CASE WHEN instr(lower(json_extract(content_json,'$.name') || ' ' || json_extract(content_json,'$.description')),?{})>0 THEN 1 ELSE 0 END",index+1)).collect::<Vec<_>>();
            let score = if score.is_empty() {"0.0".into()} else {score.join(" + ")};
            let sql = format!("SELECT content_json FROM skills WHERE json_extract(content_json,'$.enabled')=1 ORDER BY ({score}) DESC,rowid DESC LIMIT 64");
            let mut statement = db.prepare(&sql)?;
            let rows = statement.query_map(rusqlite::params_from_iter(words.iter()), |row| row.get::<_,String>(0))?;
            let mut candidates = Vec::new();
            let mut bytes = 0usize;
            for row in rows {
                let encoded = row?;
                bytes = bytes.saturating_add(encoded.len());
                if bytes > 8 * 1024 * 1024 { break; }
                candidates.push(serde_json::from_str::<Skill>(&encoded)?);
            }
            Ok(candidates)
        })?;
        let mut candidates = candidates
            .into_iter()
            .filter(|skill| skill.is_reviewed())
            .filter(|skill| {
                skill
                    .graph
                    .nodes
                    .iter()
                    .all(|node| admitted.contains(node.proposal.action.kind()))
            })
            .collect::<Vec<_>>();
        candidates.sort_by_key(|skill| {
            let text = format!("{} {}", skill.name, skill.description).to_lowercase();
            let score = words
                .iter()
                .filter(|word| text.contains(word.as_str()))
                .count();
            (
                std::cmp::Reverse(score),
                std::cmp::Reverse(skill.created_at),
                skill.id,
            )
        });
        let mut catalog = Vec::new();
        let mut used = 0;
        for skill in candidates {
            if !self.skill_sources_current(&skill)? {
                continue;
            }
            let value = json!({
                "id":skill.id,"digest":skill.digest()?,"name":skill.name,"description":skill.description,
                "parameters":skill.template.as_ref().map(|template| &template.parameters).cloned().unwrap_or_default(),
                "revision":skill.template.as_ref().map(|template| template.revision).unwrap_or(1),
                "step_count":skill.graph.nodes.len(),
            });
            let size = serde_json::to_vec(&value)?.len();
            if catalog.len() >= MAX_CATALOG_SKILLS {
                break;
            }
            if used + size > MAX_CATALOG_BYTES {
                continue;
            }
            used += size;
            catalog.push(value);
        }
        Ok(catalog)
    }
}

pub(crate) fn tool_descriptors(
    catalog: &[Value],
    allow_drafts: bool,
) -> CoreResult<Vec<ToolDescriptor>> {
    let mut descriptors = Vec::new();
    if !catalog.is_empty() {
        let variants = catalog.iter().map(|skill| -> CoreResult<Value> {
            let parameters: Vec<SkillParameter> = serde_json::from_value(skill["parameters"].clone())?;
            let mut properties = serde_json::Map::new();
            let mut required = Vec::new();
            for parameter in parameters {
                let mut schema = parameter.kind.schema();
                schema["description"] = json!(parameter.description);
                // Strict provider schemas require every field. Explicit null
                // means use the reviewed default, and is removed when decoding.
                if parameter.default.is_some() {
                    schema = json!({"anyOf":[schema,{"type":"null"}]});
                }
                required.push(parameter.name.clone());
                properties.insert(parameter.name, schema);
            }
            Ok(json!({"type":"object","additionalProperties":false,"required":["id","digest","arguments"],"properties":{
                "id":{"type":"string","enum":[skill["id"]]},"digest":{"type":"string","enum":[skill["digest"]]},
                "arguments":{"type":"object","additionalProperties":false,"properties":properties,"required":required}
            }}))
        }).collect::<CoreResult<Vec<_>>>()?;
        let schema = if variants.len() == 1 {
            variants[0].clone()
        } else {
            json!({"anyOf":variants})
        };
        for (name, description) in [
            (
                "run_skill",
                "Run a reviewed skill with typed arguments. Use the exact ID/digest from reviewed_skills. Multiple skill calls may declare dependencies on earlier skill calls; use only skill calls in that turn. Every expanded step still needs current scope, policy and verification.",
            ),
            (
                "preview_skills",
                "Preview the exact steps of reviewed skills with typed arguments without executing them. Use only preview_skills calls in that turn. The preview does not simulate application behavior or grant approval.",
            ),
        ] {
            descriptors.push(descriptor(name, description, schema.clone()));
        }
    }
    if allow_drafts {
        let parameter = json!({"type":"object","additionalProperties":false,"required":["name","description","kind","default"],"properties":{
            "name":{"type":"string","maxLength":64},"description":{"type":"string","maxLength":512},
            "kind":{"type":"string","enum":["text","integer","number","boolean"]},
            "default":{"anyOf":[{"type":"string","maxLength":MAX_PARAMETER_BYTES},{"type":"number"},{"type":"boolean"},{"type":"null"}]}
        }});
        let binding = json!({"type":"object","additionalProperties":false,"required":["action_id","pointer","parameter"],"properties":{
            "action_id":{"type":"string"},"pointer":{"type":"string","maxLength":256},"parameter":{"type":"string","maxLength":64}
        }});
        descriptors.push(descriptor("draft_skill", "Create an unreviewed reusable skill from a fully verified task in this conversation. Use exact source task and action IDs from verified_skill_sources. Parameters bind existing scalar action fields by JSON pointer; never change an action type. For an improved version supply its reviewed parent ID/digest. Existing versions stay intact. Use draft_skill alone in the turn; the user must review and enable the draft in Skills.", json!({
            "type":"object","additionalProperties":false,"required":["source_task_id","name","description","parameters","bindings","parent"],"properties":{
                "source_task_id":{"type":"string"},"name":{"type":"string","maxLength":256},"description":{"type":"string","maxLength":1024},
                "parameters":{"type":"array","maxItems":MAX_PARAMETERS,"items":parameter},
                "bindings":{"type":"array","maxItems":MAX_BINDINGS,"items":binding},
                "parent":{"anyOf":[{"type":"null"},{"type":"object","additionalProperties":false,"required":["id","digest"],"properties":{"id":{"type":"string"},"digest":{"type":"string","maxLength":64}}}]}
            }
        })));
    }
    Ok(descriptors)
}

fn descriptor(name: &str, description: &str, schema: Value) -> ToolDescriptor {
    ToolDescriptor {
        name: name.into(),
        description: description.into(),
        version: "1".into(),
        input_schema: schema,
        output_schema: json!({"type":"object"}),
        risk: "broker_checked".into(),
        required_capabilities: Vec::new(),
        supported_platforms: vec!["macos".into()],
        requires_confirmation: name == "run_skill",
        executor: "skill_compiler".into(),
        timeout_ms: 30_000,
        verification_strategy: "expand_and_verify_each_action".into(),
    }
}

pub fn preview_graph(graph: &ActionGraph, task_id: Uuid) -> CoreResult<String> {
    let skill = Skill {
        template: None,
        schema_version: 2,
        reviewed_digest: None,
        synthesized_from: Vec::new(),
        synthesis_family_id: None,
        synthesis_digest: None,
        id: Uuid::new_v4(),
        name: graph.goal.clone(),
        description: String::new(),
        graph: graph.clone(),
        source_task_id: task_id,
        enabled: false,
        created_at: chrono::Utc::now(),
    };
    skill.preview()
}

pub(crate) fn parameter_view(skill: &Skill) -> Vec<Value> {
    skill.template.as_ref().map(|template| template.parameters.iter().map(|parameter| json!({
        "name":parameter.name,"description":parameter.description,"kind":parameter.kind,
        "has_default":parameter.default.is_some(),
        "default_text":parameter.default.as_ref().map(|value| value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string())).unwrap_or_default(),
    })).collect()).unwrap_or_default()
}

pub(crate) fn parameter_candidates(skill: &Skill) -> CoreResult<Vec<ParameterCandidate>> {
    fn leaves(value: &Value, pointer: &str, output: &mut Vec<(String, Value)>) {
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    if pointer.is_empty() && key == "type" {
                        continue;
                    }
                    let key = key.replace('~', "~0").replace('/', "~1");
                    leaves(value, &format!("{pointer}/{key}"), output);
                }
            }
            Value::Array(items) => {
                for (index, value) in items.iter().enumerate() {
                    leaves(value, &format!("{pointer}/{index}"), output);
                }
            }
            Value::String(_) | Value::Bool(_) | Value::Number(_) => {
                output.push((pointer.into(), value.clone()))
            }
            _ => {}
        }
    }
    let mut candidates = Vec::new();
    let mut bytes = 0;
    for (index, node) in skill.ordered_nodes()?.into_iter().enumerate() {
        let mut values = Vec::new();
        leaves(
            &serde_json::to_value(&node.proposal.action)?,
            "",
            &mut values,
        );
        for (pointer, value) in values {
            if pointer == "/content" && crate::plan_bindings::has_input(&node.proposal) {
                continue;
            }
            let parameter = skill.template.as_ref().and_then(|template| {
                let binding = template.bindings.iter().find(|binding| {
                    binding.action_id == node.proposal.id && binding.pointer == pointer
                })?;
                template
                    .parameters
                    .iter()
                    .find(|parameter| parameter.name == binding.parameter)
            });
            let kind = parameter
                .map(|parameter| parameter.kind)
                .unwrap_or_else(|| match &value {
                    Value::Bool(_) => ParameterKind::Boolean,
                    Value::Number(number) if number.is_i64() || number.is_u64() => {
                        ParameterKind::Integer
                    }
                    Value::Number(_) => ParameterKind::Number,
                    _ => ParameterKind::Text,
                });
            if !kind.accepts(&value) {
                continue;
            }
            let field = pointer
                .trim_start_matches('/')
                .replace("~1", "/")
                .replace("~0", "~")
                .replace(['_', '/'], " ");
            let action = node.proposal.action.kind().replace('_', " ");
            let candidate = ParameterCandidate {
                action_id: node.proposal.id,
                pointer,
                label: format!("Step {} · {action} · {field}", index + 1),
                kind,
                value_json: serde_json::to_string(&value)?,
                value_preview: crate::knowledge::clipped(
                    value.as_str().unwrap_or(&value.to_string()),
                    120,
                ),
                parameter: parameter.map(|parameter| parameter.name.clone()),
                has_default: parameter.is_some_and(|parameter| parameter.default.is_some()),
                default_json: serde_json::to_string(
                    parameter
                        .and_then(|parameter| parameter.default.as_ref())
                        .unwrap_or(&value),
                )?,
            };
            let size = serde_json::to_vec(&candidate)?.len();
            if candidates.len() >= MAX_BINDINGS || bytes + size > 16 * 1024 {
                return Ok(candidates);
            }
            bytes += size;
            candidates.push(candidate);
        }
    }
    Ok(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        Action, ActionNode, ActionProposal, ActionStatus, Provenance, Task, TaskStatus,
    };
    use crate::secrets::SecretBytes;
    use sha2::{Digest, Sha256};

    fn source() -> Task {
        let mut task = Task::new("Create a text artifact");
        let action = ActionProposal {
            id: Uuid::new_v4(),
            task_id: task.id,
            action: Action::WriteFile {
                path: "/tmp/recorded-artifact.txt".into(),
                content: "Recorded value".into(),
                overwrite: false,
            },
            expected_outcome: ExpectedOutcome::ExternalSuccess {
                marker: "old-observation".into(),
            },
            target_resource: "old-prepared-target".into(),
            provenance: Provenance::user(),
            metadata: BTreeMap::from([("approval_digest".into(), "not-reusable".into())]),
        };
        task.install_plan(ActionGraph {
            goal: "Create an artifact".into(),
            nodes: vec![ActionNode {
                proposal: action,
                depends_on: BTreeSet::new(),
            }],
        })
        .unwrap();
        for state in task.actions.values_mut() {
            state.status = ActionStatus::Succeeded;
        }
        task.status = TaskStatus::Succeeded;
        task
    }

    fn parameterized() -> Skill {
        let mut skill = LocalStore::skill_draft(&source(), "Reusable artifact").unwrap();
        skill.template = Some(SkillTemplate {
            revision: 1,
            parent: None,
            parameters: vec![SkillParameter {
                name: "text".into(),
                description: "Artifact contents".into(),
                kind: ParameterKind::Text,
                default: None,
            }],
            bindings: vec![ParameterBinding {
                action_id: skill.graph.nodes[0].proposal.id,
                pointer: "/content".into(),
                parameter: "text".into(),
            }],
        });
        skill.reviewed_digest = Some(skill.digest().unwrap());
        skill.enabled = true;
        skill
    }

    fn store(path: &std::path::Path) -> LocalStore {
        let store = LocalStore::open_encrypted(path, &SecretBytes::new(vec![27; 32])).unwrap();
        store.migrate_knowledge().unwrap();
        store.migrate_workflows().unwrap();
        store
    }

    #[test]
    fn arbitrary_parameters_preserve_literal_data_and_discard_old_authority() {
        let skill = parameterized();
        let task = Uuid::new_v4();
        let text = "Quoted \"value\"; $(touch /tmp/never) ${other} {{unused}}\n🧪";
        let graph = instantiate(
            &skill,
            &BTreeMap::from([("text".into(), json!(text))]),
            task,
        )
        .unwrap();
        let node = &graph.nodes[0];
        assert_eq!(node.proposal.task_id, task);
        assert_ne!(node.proposal.id, skill.graph.nodes[0].proposal.id);
        assert_eq!(node.proposal.target_resource, "broker-resolved");
        assert_eq!(
            node.proposal.expected_outcome,
            ExpectedOutcome::ExternalSuccess {
                marker: "awaiting-broker-binding".into()
            }
        );
        assert!(!node.proposal.metadata.contains_key("approval_digest"));
        assert_eq!(
            graph_bindings(&graph).unwrap(),
            BTreeMap::from([(skill.id, skill.digest().unwrap())])
        );
        assert!(matches!(&node.proposal.action,Action::WriteFile {content,..} if content == text));
        assert!(
            matches!(&skill.graph.nodes[0].proposal.action,Action::WriteFile {content,..} if content == "Recorded value")
        );
    }

    #[test]
    fn arguments_and_bindings_cannot_change_action_types_or_expand_objects() {
        let skill = parameterized();
        let id = Uuid::new_v4();
        for arguments in [
            BTreeMap::new(),
            BTreeMap::from([("text".into(), json!(7))]),
            BTreeMap::from([("text".into(), json!({"type":"run_command"}))]),
            BTreeMap::from([
                ("text".into(), json!("value")),
                ("extra".into(), json!(true)),
            ]),
        ] {
            assert!(instantiate(&skill, &arguments, id).is_err());
        }
        for pointer in ["/type", "/metadata/grant", "/content/nested", ""] {
            let mut changed = skill.clone();
            changed.template.as_mut().unwrap().bindings[0].pointer = pointer.into();
            assert!(validate_template(&changed).is_err(), "{pointer}");
        }
        let mut changed = skill.clone();
        let duplicate = changed.template.as_ref().unwrap().bindings[0].clone();
        changed.template.as_mut().unwrap().bindings.push(duplicate);
        assert!(validate_template(&changed).is_err());
        let template = changed.template.as_mut().unwrap();
        template.bindings.pop();
        template.parameters[0].kind = ParameterKind::Boolean;
        assert!(validate_template(&changed).is_err());
    }

    #[test]
    fn defaults_are_review_bound_and_invalid_concrete_actions_are_refused() {
        let mut skill = parameterized();
        skill.template.as_mut().unwrap().parameters[0].default = Some(json!("Default contents"));
        assert!(!skill.is_reviewed());
        skill.reviewed_digest = Some(skill.digest().unwrap());
        let graph = instantiate(&skill, &BTreeMap::new(), Uuid::new_v4()).unwrap();
        assert!(
            matches!(&graph.nodes[0].proposal.action,Action::WriteFile {content,..} if content == "Default contents")
        );
        let template = skill.template.as_mut().unwrap();
        template.parameters[0].name = "destination".into();
        template.parameters[0].default = None;
        template.bindings[0].parameter = "destination".into();
        template.bindings[0].pointer = "/path".into();
        skill.reviewed_digest = Some(skill.digest().unwrap());
        assert!(
            instantiate(
                &skill,
                &BTreeMap::from([("destination".into(), json!(""))]),
                Uuid::new_v4()
            )
            .is_err()
        );
    }

    #[test]
    fn composition_assigns_fresh_ids_honors_dag_edges_and_enforces_expansion_budget() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(&directory.path().join("state.db"));
        let skill = parameterized();
        store.save_skill(&skill).unwrap();
        let call = SkillCall {
            id: skill.id,
            digest: skill.digest().unwrap(),
            arguments: BTreeMap::from([("text".into(), json!("Run value"))]),
        };
        let mut plan = SkillPlan {
            goal: "Compose reusable steps".into(),
            preview: false,
            calls: vec![
                PlannedSkillCall {
                    call: call.clone(),
                    depends_on: BTreeSet::new(),
                },
                PlannedSkillCall {
                    call: call.clone(),
                    depends_on: BTreeSet::new(),
                },
                PlannedSkillCall {
                    call: call.clone(),
                    depends_on: BTreeSet::from([0, 1]),
                },
            ],
        };
        let task = Uuid::new_v4();
        let graph = store.expand_skill_plan(&plan, task).unwrap();
        assert_eq!(
            graph.nodes[2].depends_on,
            BTreeSet::from([graph.nodes[0].proposal.id, graph.nodes[1].proposal.id])
        );
        assert_eq!(
            graph
                .nodes
                .iter()
                .map(|node| node.proposal.id)
                .collect::<BTreeSet<_>>()
                .len(),
            3
        );
        assert!(graph.nodes[0].depends_on.is_empty() && graph.nodes[1].depends_on.is_empty());
        plan.calls[0].depends_on.insert(1);
        assert!(store.expand_skill_plan(&plan, task).is_err());
        plan.calls[0].depends_on.clear();
        let mut large = skill.clone();
        for _ in 0..10 {
            let mut node = large.graph.nodes[0].clone();
            node.proposal.id = Uuid::new_v4();
            large.graph.nodes.push(node);
        }
        large.reviewed_digest = Some(large.digest().unwrap());
        store.save_skill(&large).unwrap();
        let mut large_call = call.clone();
        large_call.digest = large.digest().unwrap();
        for step in &mut plan.calls {
            step.call = large_call.clone();
        }
        assert!(store.expand_skill_plan(&plan, task).is_err());
    }

    #[test]
    fn persisted_review_bindings_reject_changes_deletion_and_unreviewed_drafts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.db");
        let skill = parameterized();
        let bindings = BTreeMap::from([(skill.id, skill.digest().unwrap())]);
        let first = store(&path);
        first.save_skill(&skill).unwrap();
        drop(first);
        let reopened = store(&path);
        reopened.validate_skill_bindings(&bindings).unwrap();
        let mut changed = skill.clone();
        changed.description = "Changed meaning".into();
        assert!(reopened.save_skill(&changed).is_err());
        changed.enabled = false;
        changed.reviewed_digest = None;
        reopened.save_skill(&changed).unwrap();
        assert!(reopened.validate_skill_bindings(&bindings).is_err());
        reopened.delete_definition("skill", skill.id).unwrap();
        assert!(reopened.validate_skill_bindings(&bindings).is_err());
    }

    #[test]
    fn revision_drafts_preserve_the_reviewed_parent_and_preview_has_no_file_effects() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(&directory.path().join("state.db"));
        let parent = parameterized();
        store.save_skill(&parent).unwrap();
        let source = source();
        let draft = store
            .draft_parameterized_skill(
                &source,
                DraftSkillRequest {
                    source_task_id: source.id,
                    name: "Improved artifact".into(),
                    description: "A revised reusable artifact".into(),
                    parameters: Vec::new(),
                    bindings: Vec::new(),
                    parent: Some(SkillVersion {
                        id: parent.id,
                        digest: parent.digest().unwrap(),
                    }),
                },
            )
            .unwrap();
        assert_ne!(draft.id, parent.id);
        assert!(!draft.enabled && !draft.is_reviewed());
        assert_eq!(draft.template.as_ref().unwrap().revision, 2);
        assert!(store.skill(parent.id).unwrap().unwrap().is_reviewed());
        let call = SkillCall {
            id: parent.id,
            digest: parent.digest().unwrap(),
            arguments: BTreeMap::from([("text".into(), json!("Preview only"))]),
        };
        let task = Uuid::new_v4();
        let graph = store
            .expand_skill_plan(
                &SkillPlan {
                    goal: "Preview".into(),
                    calls: vec![PlannedSkillCall {
                        call,
                        depends_on: BTreeSet::new(),
                    }],
                    preview: true,
                },
                task,
            )
            .unwrap();
        assert!(
            preview_graph(&graph, task)
                .unwrap()
                .contains("Preview only")
        );
        assert!(!directory.path().join("recorded-artifact.txt").exists());
        assert_eq!(store.skills().unwrap().len(), 2);
    }

    #[test]
    fn legacy_review_digest_is_unchanged_and_catalog_contains_only_usable_reviewed_skills() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(&directory.path().join("state.db"));
        let mut skill = LocalStore::skill_draft(&source(), "Arbitrary saved workflow").unwrap();
        let expected = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&(
                    skill.schema_version,
                    &skill.name,
                    &skill.description,
                    &skill.graph,
                    skill.source_task_id
                ))
                .unwrap()
            )
        );
        assert_eq!(skill.digest().unwrap(), expected);
        store.save_skill(&skill).unwrap();
        assert!(
            store
                .skill_catalog(&crate::features::descriptors(), "saved workflow")
                .unwrap()
                .is_empty()
        );
        skill.enabled = true;
        skill.reviewed_digest = Some(skill.digest().unwrap());
        store.save_skill(&skill).unwrap();
        assert_eq!(
            store
                .skill_catalog(&crate::features::descriptors(), "saved workflow")
                .unwrap()
                .len(),
            1
        );
        assert!(
            store
                .skill_catalog(&[], "saved workflow")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn model_skill_turns_use_typed_calls_and_reject_mixed_or_malformed_plans() {
        let skill = parameterized();
        let call = json!({"kind":"run_skill","payload":{"id":skill.id,"digest":skill.digest().unwrap(),"arguments":{"text":"Value"}},"depends_on":[]});
        let turn = |actions: Vec<Value>| {
            json!({"goal":"Reuse a workflow","answer":"","actions":actions}).to_string()
        };
        assert!(matches!(
            crate::model::parse_turn(&turn(vec![call.clone()]), Uuid::new_v4()),
            Ok(crate::model::ModelTurn::Skills(_))
        ));
        let mixed = json!({"kind":"read_file","payload":{"path":"/tmp/anything","max_bytes":128},"depends_on":[]});
        assert!(
            crate::model::parse_turn(&turn(vec![call.clone(), mixed]), Uuid::new_v4()).is_err()
        );
        let mut malformed = call.clone();
        malformed["payload"]["grant"] = json!("forged");
        assert!(crate::model::parse_turn(&turn(vec![malformed]), Uuid::new_v4()).is_err());
        let catalog = vec![
            json!({"id":skill.id,"digest":skill.digest().unwrap(),"parameters":skill.template.as_ref().unwrap().parameters}),
        ];
        let tools = tool_descriptors(&catalog, true).unwrap();
        let schema = crate::model::turn_schema(&tools).to_string();
        assert!(
            schema.contains("run_skill")
                && schema.contains("preview_skills")
                && schema.contains("draft_skill")
        );
        assert!(!schema.contains("run_command"));
    }

    #[test]
    fn workflow_arguments_are_persistent_and_older_skills_are_searchable_beyond_the_sidebar_limit()
    {
        let directory = tempfile::tempdir().unwrap();
        let store = store(&directory.path().join("state.db"));
        let mut skill = parameterized();
        skill.name = "Rarely used reusable export".into();
        skill.reviewed_digest = Some(skill.digest().unwrap());
        store.save_skill(&skill).unwrap();
        for index in 0..205 {
            let mut recent = skill.clone();
            recent.id = Uuid::new_v4();
            recent.name = format!("Recent workflow {index}");
            recent.reviewed_digest = Some(recent.digest().unwrap());
            store.save_skill(&recent).unwrap();
        }
        assert!(
            !store
                .skills()
                .unwrap()
                .iter()
                .any(|item| item.id == skill.id)
        );
        let catalog = store
            .skill_catalog(
                &crate::features::descriptors(),
                "Use the rarely used reusable export",
            )
            .unwrap();
        assert_eq!(catalog[0]["id"], json!(skill.id));
        let arguments = BTreeMap::from([("text".into(), json!("Stored workflow inputs"))]);
        let mut workflow = crate::workflows::Workflow {
            id: Uuid::new_v4(),
            name: "Reusable composition".into(),
            skill_ids: vec![skill.id],
            skill_arguments: BTreeMap::from([(skill.id, arguments)]),
            enabled: true,
        };
        store.save_workflow(&workflow).unwrap();
        let task = Uuid::new_v4();
        let graph = store.workflow_graph(workflow.id, task).unwrap();
        assert!(
            matches!(&graph.nodes[0].proposal.action,Action::WriteFile {content,..} if content == "Stored workflow inputs")
        );
        workflow.skill_arguments.clear();
        assert!(store.save_workflow(&workflow).is_err());
    }

    #[test]
    fn editing_inputs_is_digest_bound_and_preserves_reviewed_versions() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(&directory.path().join("state.db"));
        let original = parameterized();
        store.save_skill(&original).unwrap();
        let request = |digest: String, name: &str| ParameterizeRequest {
            digest,
            name: name.into(),
            parameters: vec![SkillParameter {
                name: "value".into(),
                description: "User input".into(),
                kind: ParameterKind::Text,
                default: None,
            }],
            bindings: vec![ParameterBinding {
                action_id: original.graph.nodes[0].proposal.id,
                pointer: "/content".into(),
                parameter: "value".into(),
            }],
        };
        assert!(
            store
                .parameterize_skill(original.id, request("0".repeat(64), "Stale"))
                .is_err()
        );
        let draft = store
            .parameterize_skill(
                original.id,
                request(original.digest().unwrap(), "Revised inputs"),
            )
            .unwrap();
        assert_ne!(draft.id, original.id);
        assert!(!draft.is_reviewed() && !draft.enabled);
        assert_eq!(draft.template.as_ref().unwrap().revision, 2);
        assert!(store.skill(original.id).unwrap().unwrap().is_reviewed());
        let digest = draft.digest().unwrap();
        let edited = store
            .parameterize_skill(draft.id, request(digest.clone(), "Adjusted draft"))
            .unwrap();
        assert_eq!(edited.id, draft.id);
        assert_eq!(store.skills().unwrap().len(), 2);
        assert!(
            store
                .parameterize_skill(draft.id, request(digest, "Stale draft"))
                .is_err()
        );
        let candidates = parameter_candidates(&edited).unwrap();
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.pointer != "/type")
        );
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.pointer == "/content"
                    && candidate.parameter.as_deref() == Some("value"))
        );
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.pointer == "/overwrite"
                    && candidate.kind == ParameterKind::Boolean)
        );
    }

    #[test]
    fn result_bound_fields_cannot_silently_override_skill_inputs() {
        let mut task = Task::new("Copy verified text into an artifact");
        let plan = json!({"goal":"Create an artifact from verified text","answer":"","actions":[
            {"kind":"read_file","payload":{"path":"/tmp/source.txt","max_bytes":1024},"depends_on":[]},
            {"kind":"write_file","payload":{"path":"/tmp/destination.txt","content":{"parts":[{"kind":"result_text","action":0}]},"overwrite":false},"depends_on":[0]}
        ]});
        let crate::model::ModelTurn::Actions(graph) =
            crate::model::parse_turn(&plan.to_string(), task.id).unwrap()
        else {
            panic!("expected actions");
        };
        task.install_plan(graph).unwrap();
        for state in task.actions.values_mut() {
            state.status = ActionStatus::Succeeded;
        }
        task.status = TaskStatus::Succeeded;
        let mut skill = LocalStore::skill_draft(&task, "Result-bound artifact").unwrap();
        let write = skill
            .graph
            .nodes
            .iter()
            .find(|node| matches!(node.proposal.action, Action::WriteFile { .. }))
            .unwrap()
            .proposal
            .id;
        assert!(
            !parameter_candidates(&skill)
                .unwrap()
                .iter()
                .any(|candidate| candidate.action_id == write && candidate.pointer == "/content")
        );
        skill.template = Some(SkillTemplate {
            revision: 1,
            parent: None,
            parameters: vec![SkillParameter {
                name: "text".into(),
                description: "Contents".into(),
                kind: ParameterKind::Text,
                default: None,
            }],
            bindings: vec![ParameterBinding {
                action_id: write,
                pointer: "/content".into(),
                parameter: "text".into(),
            }],
        });
        assert!(validate_template(&skill).is_err());
    }

    #[test]
    fn parameter_labels_follow_the_same_dependency_order_as_the_review_preview() {
        let mut skill = LocalStore::skill_draft(&source(), "Ordered inputs").unwrap();
        let write_id = skill.graph.nodes[0].proposal.id;
        let mut read = skill.graph.nodes[0].clone();
        read.proposal.id = Uuid::new_v4();
        read.proposal.action = Action::ReadFile {
            path: "/tmp/input.txt".into(),
            max_bytes: 1024,
        };
        skill.graph.nodes[0].depends_on.insert(read.proposal.id);
        skill.graph.nodes.push(read);
        let candidates = parameter_candidates(&skill).unwrap();
        let write = candidates
            .iter()
            .find(|candidate| candidate.action_id == write_id && candidate.pointer == "/path")
            .unwrap();
        assert!(write.label.starts_with("Step 2 · write file"));
        assert!(
            skill
                .preview()
                .unwrap()
                .starts_with("1. Read /tmp/input.txt")
        );
    }
}
