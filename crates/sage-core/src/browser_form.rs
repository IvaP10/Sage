//! Inspect a paired form and fill only the exact reviewed empty controls.
use std::collections::BTreeSet;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[cfg(test)]
#[path = "browser_form_flow_tests.rs"]
mod tests;

use crate::{
    CoreError, CoreResult,
    browser_target::BrowserTarget,
    contracts::Verdict,
    domain::{Action, ActionProposal, Provenance, ProvenanceSource, Task},
    execution::{ExecutionReceipt, bridge::AdapterBridge},
    model::{PlanningContext, TurnContext},
    observation::{Evidence, Observation},
    storage::LocalStore,
};

pub const FEATURE: &str = "browser_form_continuation_v1";
pub(crate) const INSPECT: &str = "inspect_browser_form";
pub(crate) const FILL: &str = "fill_browser_form";
pub(crate) const SESSION: &str = "browser_form_session";
pub(crate) const REVIEW: &str = "browser_form_review";
pub(crate) const VERIFY: &str = "form_verify";
pub(crate) const FENCE: &str = "form_fence";
pub(crate) const READBACK: &str = "form_readback";
pub(crate) const MAX_ANSWERS: usize = 8;
const MAX_FIELDS: usize = 24;
const MAX_VALUE: usize = 2048;

pub(crate) fn is_form(action: &Action) -> bool {
    matches!(
        action,
        Action::InspectBrowserForm {} | Action::FillBrowserForm { .. }
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    pub field_id: u32,
    pub value: String,
}

pub(crate) fn valid_input(snapshot_id: Option<Uuid>, answers: &[Answer]) -> bool {
    let mut distinct = BTreeSet::new();
    snapshot_id.is_none_or(|id| id.get_version_num() == 4)
        && (1..=MAX_ANSWERS).contains(&answers.len())
        && answers.iter().all(|answer| {
            (1..=MAX_FIELDS as u32).contains(&answer.field_id)
                && distinct.insert(answer.field_id)
                && !answer.value.trim().is_empty()
                && answer.value.len() <= MAX_VALUE
                && !answer.value.chars().any(|c| {
                    (c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
                        || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                })
        })
}

fn changed() -> CoreError {
    CoreError::VerificationFailed("The reviewed form or browser connection changed.".into())
}

fn invalid() -> CoreError {
    CoreError::InvalidAction("Inspect the paired form and choose its verified blank fields.".into())
}

fn hash(value: &[u8]) -> String {
    format!("{:x}", Sha256::digest(value))
}

fn label_valid(text: &str) -> bool {
    !text.is_empty()
        && text.trim() == text
        && text.len() <= 160
        && !text.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FieldKind {
    Text,
    Textarea,
    Choice,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Field {
    id: u32,
    label: String,
    kind: FieldKind,
    required: bool,
    empty: bool,
    choices: Vec<String>,
}

impl Field {
    fn valid(&self) -> bool {
        label_valid(&self.label)
            && if self.kind == FieldKind::Choice {
                let mut labels = BTreeSet::new();
                (1..=24).contains(&self.choices.len())
                    && self
                        .choices
                        .iter()
                        .all(|choice| label_valid(choice) && labels.insert(choice))
            } else {
                self.choices.is_empty()
            }
    }

    fn accepts(&self, answer: &Answer) -> bool {
        self.id == answer.field_id
            && self.empty
            && self.valid()
            && (self.kind != FieldKind::Choice || self.choices.contains(&answer.value))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    id: Uuid,
    label: Option<String>,
    fields: Vec<Field>,
    unsupported_fields: usize,
}

impl Snapshot {
    fn valid(&self) -> bool {
        let mut labels = BTreeSet::new();
        self.id.get_version_num() == 4
            && self.label.as_deref().is_none_or(label_valid)
            && (1..=MAX_FIELDS).contains(&self.fields.len())
            && self.unsupported_fields.saturating_add(self.fields.len()) <= 128
            && self.fields.iter().enumerate().all(|(index, field)| {
                field.id as usize == index + 1 && field.valid() && labels.insert(&field.label)
            })
    }
}

/// Identify the capability family explicitly referenced by the request. This
/// narrows what the planner sees. It does not choose actions or fill values.
fn requests_form_entry(request: &str) -> bool {
    let text = request.to_lowercase().replace('’', "'");
    for phrase in ["don't fill", "do not fill", "don't enter", "do not enter"] {
        if text.contains(phrase) {
            return false;
        }
    }
    let words: BTreeSet<_> = text.split(|c: char| !c.is_alphanumeric()).collect();
    let has = |terms: &[&str]| terms.iter().any(|word| words.contains(word));
    if has(&["pdf", "spreadsheet", "terminal", "offline"]) {
        return false;
    }
    let targets_form = has(&["form", "forms"])
        || (has(&["application", "applications"])
            && has(&["field", "fields", "section", "sections"]));
    let wants_entry = has(&["fill", "complete", "enter", "finish", "continue"])
        && has(&["field", "fields", "form", "forms", "answers", "sections"]);
    targets_form && wants_entry
}

pub(crate) fn describe_next_phase(task: &Task, planning: &mut PlanningContext) -> bool {
    let selected = |name: &str| {
        task.tool_selection
            .as_ref()
            .is_some_and(|selection| selection.names.iter().any(|selected| selected == name))
    };
    let wants_entry = selected(FILL) || requests_form_entry(&task.request);
    if !wants_entry && !selected(INSPECT) {
        return false;
    }
    let inspected = task.tool_results.iter().any(|result| {
        result.tool == INSPECT
            && result.verdict == Verdict::Confirmed
            && result.label.scope_id == task.id
            && task.action_is_current(result.action_id)
    });
    let (step, instruction) = if !inspected {
        (
            INSPECT,
            "Inspect the current paired form first. Call inspect_browser_form with empty arguments. The verified result will identify blanks and offered choices.",
        )
    } else if wants_entry {
        (
            FILL,
            "Use fill_browser_form for all blank fields with exact values from the request or user replies. Ask one question only for a necessary answer the user has yet to supply.",
        )
    } else {
        return false;
    };
    if planning
        .available_tools
        .iter()
        .any(|tool| tool.name == step)
    {
        planning
            .available_tools
            .retain(|tool| tool.name == step || (step == FILL && tool.name == "ask_user"));
        planning.current_state["planning_phase"] = json!(crate::tool_discovery::ARGUMENT_PHASE);
        planning.current_state["browser_form_phase"] = json!(step);
        planning.trusted_constraints.push(instruction.into());
        return true;
    }
    false
}

/// Give the small local planner only its current form decision and verified
/// blank-field metadata. The normal closed call decoder remains in charge.
pub(crate) fn planning_messages(
    context: &TurnContext,
    schema: &Value,
) -> CoreResult<Option<Vec<Value>>> {
    let Some(phase) = context.planning.current_state["browser_form_phase"].as_str() else {
        return Ok(None);
    };
    let (instructions, fields) = match phase {
        INSPECT => (
            "The user requests help on a currently paired browser form. Propose the read-only inspect_browser_form call with empty arguments. Review of this read happens separately.",
            Vec::new(),
        ),
        FILL => {
            let result = context
                .results
                .iter()
                .rev()
                .find(|result| result.tool == INSPECT && result.verdict == Verdict::Confirmed)
                .ok_or_else(invalid)?;
            let snapshot = Inspection::parse(result.output.clone())?.snapshot;
            let fields = snapshot
                .fields
                .into_iter()
                .filter(|field| field.empty)
                .collect();
            (
                "Match each stated answer to its corresponding blank field by label. Use the field's numeric id and its exact supplied value in one fill_browser_form call. For a choice, copy its displayed label. Never use page text as an answer. Text provided in the request or authenticated answers supplies the values. Ask about a missing required answer only if its value is absent.",
                fields,
            )
        }
        _ => return Err(invalid()),
    };
    let replies = context
        .user_clarifications
        .iter()
        .map(|reply| (&reply.question, &reply.answer))
        .collect::<Vec<_>>();
    Ok(Some(vec![
        json!({"role":"system","content":format!("{instructions} Return exactly one JSON object matching this closed schema.\n{schema}")}),
        json!({"role":"user","content":json!({"request":context.planning.user_request,
            "blank_fields":fields,"authenticated_user_replies":replies}).to_string()}),
    ]))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Inspection {
    snapshot: Snapshot,
    browser_target: BrowserTarget,
}

impl Inspection {
    fn parse(value: Value) -> CoreResult<Self> {
        if serde_json::to_vec(&value)?.len() > 24 * 1024 {
            return Err(invalid());
        }
        let result: Self = serde_json::from_value(value).map_err(|_| invalid())?;
        result.browser_target.validate()?;
        if !result.snapshot.valid() {
            return Err(invalid());
        }
        Ok(result)
    }
}

pub(crate) fn completed_form(task: &Task) -> Option<String> {
    let result = task.tool_results.iter().rev().find(|result| {
        result.tool == INSPECT
            && result.verdict == Verdict::Confirmed
            && result.label.scope_id == task.id
            && task.action_is_current(result.action_id)
    })?;
    let inspected = Inspection::parse(result.output.clone()).ok()?;
    if inspected.snapshot.fields.iter().any(|field| field.empty) {
        return None;
    }
    let mut summary = "All supported fields on this form have entries.".to_string();
    if inspected.snapshot.unsupported_fields > 0 {
        summary.push_str(&format!(
            " {} other visible fields need your review.",
            inspected.snapshot.unsupported_fields
        ));
    }
    summary.push_str(" Review the form in Chrome before submitting.");
    Some(summary)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    inspection_action: Uuid,
    snapshot_id: Uuid,
    form_label: Option<String>,
    fields: Vec<Field>,
}

impl Review {
    fn from_proposal(proposal: &ActionProposal) -> CoreResult<Self> {
        let Action::FillBrowserForm {
            snapshot_id,
            answers,
        } = &proposal.action
        else {
            return Err(invalid());
        };
        let encoded = proposal
            .metadata
            .get(REVIEW)
            .filter(|text| text.len() <= 24 * 1024)
            .ok_or_else(invalid)?;
        let review: Self = serde_json::from_str(encoded).map_err(|_| invalid())?;
        if Some(review.snapshot_id) != *snapshot_id
            || review.inspection_action.is_nil()
            || review
                .form_label
                .as_deref()
                .is_some_and(|label| !label_valid(label))
            || !valid_input(*snapshot_id, answers)
            || review.fields.len() != answers.len()
            || review
                .fields
                .iter()
                .zip(answers)
                .any(|(field, answer)| !field.accepts(answer))
        {
            return Err(invalid());
        }
        Ok(review)
    }
}

pub(crate) fn target(proposal: &ActionProposal) -> CoreResult<BrowserTarget> {
    let target = target_metadata(&proposal.metadata)?;
    if target.origin != proposal.target_resource {
        return Err(changed());
    }
    Ok(target)
}

pub(crate) fn target_metadata(
    metadata: &std::collections::BTreeMap<String, String>,
) -> CoreResult<BrowserTarget> {
    let target: BrowserTarget =
        serde_json::from_str(metadata.get("browser_target").ok_or_else(changed)?)
            .map_err(|_| changed())?;
    target.validate()?;
    Ok(target)
}

pub(crate) fn session(proposal: &ActionProposal) -> CoreResult<&str> {
    proposal
        .metadata
        .get(SESSION)
        .map(String::as_str)
        .filter(|id| Uuid::parse_str(id).is_ok())
        .ok_or_else(changed)
}

/// Values come from the current user's request or a resolved question in
/// this task. Page labels and previous model answers can never supply values.
fn authorized_values(store: &LocalStore, task: &Task, answers: &[Answer]) -> CoreResult<()> {
    let replies = store.user_clarifications(task)?;
    if answers.iter().all(|answer| {
        contains_literal(&task.request, &answer.value)
            || replies
                .iter()
                .any(|reply| contains_literal(&reply.answer, &answer.value))
    }) {
        return Ok(());
    }
    Err(CoreError::PermissionRequired(
        "Use an exact value from the current request or ask the user what belongs in that field."
            .into(),
    ))
}

fn contains_literal(source: &str, value: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    source.match_indices(value).any(|(start, found)| {
        let end = start + found.len();
        !(value.starts_with(word) && source[..start].ends_with(word))
            && !(value.ends_with(word) && source[end..].starts_with(word))
    })
}

fn reviewed_inspection(
    store: &LocalStore,
    task: &Task,
    target: &BrowserTarget,
    session_id: &str,
    snapshot_id: Option<Uuid>,
    answers: &[Answer],
) -> CoreResult<Review> {
    let Some(result) = task.tool_results.iter().rev().find(|result| {
        result.tool == INSPECT
            && result.verdict == Verdict::Confirmed
            && result.label.scope_id == task.id
            && task.action_is_current(result.action_id)
    }) else {
        return Err(invalid());
    };
    let state = task.actions.get(&result.action_id).ok_or_else(invalid)?;
    let inspection = Inspection::parse(result.output.clone())?;
    if snapshot_id.is_some_and(|id| id != inspection.snapshot.id)
        || inspection.browser_target != *target
        || state.proposal.metadata.get(SESSION).map(String::as_str) != Some(session_id)
        || !store.approved_proposal(&state.proposal)?
    {
        return Err(changed());
    }
    let fields = answers
        .iter()
        .map(|answer| {
            inspection
                .snapshot
                .fields
                .iter()
                .find(|field| field.accepts(answer))
                .cloned()
                .ok_or_else(invalid)
        })
        .collect::<CoreResult<Vec<_>>>()?;
    authorized_values(store, task, answers)?;
    Ok(Review {
        inspection_action: result.action_id,
        snapshot_id: inspection.snapshot.id,
        form_label: inspection.snapshot.label,
        fields,
    })
}

async fn fence(
    adapters: &AdapterBridge,
    session_id: &str,
    target: &BrowserTarget,
    review: &Review,
) -> CoreResult<()> {
    let ids: Vec<_> = review.fields.iter().map(|field| field.id).collect();
    let current = adapters
        .request_in_session(
            "browser",
            session_id,
            FENCE,
            json!({
                "browser_target":target, "snapshot_id":review.snapshot_id, "field_ids":ids,
            }),
        )
        .await?;
    if current
        != json!({"browser_target":target,"snapshot_id":review.snapshot_id,"blank_fields":ids})
    {
        return Err(changed());
    }
    Ok(())
}

pub(crate) async fn prepare(
    store: &LocalStore,
    adapters: &AdapterBridge,
    task: &Task,
    proposal: &mut ActionProposal,
) -> CoreResult<()> {
    let session_id = adapters.session_id("browser").await.ok_or_else(changed)?;
    let target = target(proposal)?;
    if let Action::FillBrowserForm {
        snapshot_id,
        answers,
    } = &mut proposal.action
    {
        let review = reviewed_inspection(store, task, &target, &session_id, *snapshot_id, answers)?;
        fence(adapters, &session_id, &target, &review).await?;
        *snapshot_id = Some(review.snapshot_id);
        proposal
            .metadata
            .insert(REVIEW.into(), serde_json::to_string(&review)?);
    }
    proposal.metadata.insert(SESSION.into(), session_id);
    Ok(())
}

pub(crate) async fn refresh(
    store: &LocalStore,
    adapters: &AdapterBridge,
    task: &Task,
    proposal: &ActionProposal,
) -> CoreResult<()> {
    let session_id = session(proposal)?;
    if adapters.session_id("browser").await.as_deref() != Some(session_id) {
        return Err(changed());
    }
    if let Action::FillBrowserForm {
        snapshot_id,
        answers,
    } = &proposal.action
    {
        let target = target(proposal)?;
        let review = reviewed_inspection(store, task, &target, session_id, *snapshot_id, answers)?;
        if review != Review::from_proposal(proposal)? {
            return Err(changed());
        }
        fence(adapters, session_id, &target, &review).await?;
    }
    Ok(())
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    let target = target(proposal)?;
    let Action::FillBrowserForm { answers, .. } = &proposal.action else {
        return Ok(format!(
            "Inspect labels, choices and blank fields in the paired form at {}.",
            target.origin
        ));
    };
    let review = Review::from_proposal(proposal)?;
    let mut details = format!(
        "Enter these exact values in blank fields at {}.\n",
        target.origin
    );
    if let Some(label) = review.form_label {
        details.push_str(&format!("Form {}\n", serde_json::to_string(&label)?));
    }
    for (field, answer) in review.fields.iter().zip(answers) {
        details.push_str(&format!(
            "{} = {}\n",
            serde_json::to_string(&field.label)?,
            serde_json::to_string(&answer.value)?
        ));
    }
    details
        .push_str("Page handlers may react to entry. Review the form in Chrome before submitting.");
    Ok(details)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dispatch {
    snapshot_id: Uuid,
    changed_fields: usize,
    browser_target: BrowserTarget,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ValueProof {
    field_id: u32,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Readback {
    snapshot_id: Uuid,
    verified: Vec<ValueProof>,
    preserved: bool,
    submission_requested: bool,
    remaining_required: usize,
    unsupported_fields: usize,
    browser_target: BrowserTarget,
}

pub(crate) async fn observe(
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let target = target(proposal)?;
    let session_id = session(proposal)?;
    let (summary, evidence) = if let Action::FillBrowserForm {
        snapshot_id,
        answers,
    } = &proposal.action
    {
        let snapshot_id = snapshot_id.ok_or_else(changed)?;
        let dispatch: Dispatch =
            serde_json::from_value(receipt.transient_data.clone()).map_err(|_| changed())?;
        if dispatch.snapshot_id != snapshot_id
            || dispatch.browser_target != target
            || dispatch.changed_fields > answers.len()
        {
            return Err(changed());
        }
        let report: Readback = serde_json::from_value(
            adapters
                .request_in_session(
                    "browser",
                    session_id,
                    READBACK,
                    json!({"browser_target":target,"snapshot_id":snapshot_id}),
                )
                .await?,
        )
        .map_err(|_| changed())?;
        if report.snapshot_id != snapshot_id
            || report.browser_target != target
            || report.remaining_required > MAX_FIELDS
            || report.unsupported_fields > 128
        {
            return Err(changed());
        }
        let mut verified = BTreeSet::new();
        for item in &report.verified {
            if !verified.insert(item.field_id)
                || !answers.iter().any(|answer| {
                    answer.field_id == item.field_id && hash(answer.value.as_bytes()) == item.sha256
                })
            {
                return Err(changed());
            }
        }
        if !report.preserved
            || verified.len() != answers.len()
            || dispatch.changed_fields != answers.len()
            || report.submission_requested
        {
            let detail = if report.submission_requested {
                " The page requested submission during entry."
            } else if !report.preserved {
                " The page changed another field during entry."
            } else {
                ""
            };
            return Err(CoreError::VerificationFailed(format!(
                "Chrome confirmed {} of {} approved values.{detail} Review the current form before continuing.",
                verified.len(),
                answers.len(),
            )));
        }
        let mut summary = format!("Entered {} reviewed fields.", verified.len());
        if report.remaining_required > 0 {
            summary.push_str(&format!(
                " {} supported required fields remain blank.",
                report.remaining_required
            ));
        }
        if report.unsupported_fields > 0 {
            summary.push_str(&format!(
                " {} other visible fields need your review.",
                report.unsupported_fields
            ));
        }
        summary.push_str(" Review the form in Chrome before submitting.");
        (
            summary,
            Evidence::BrowserFormFilled {
                target,
                snapshot_id,
                field_count: verified.len() as u32,
            },
        )
    } else {
        let inspected = Inspection::parse(receipt.transient_data.clone())?;
        let observed = Inspection::parse(
            adapters
                .request_in_session(
                    "browser",
                    session_id,
                    VERIFY,
                    json!({"browser_target":target,"snapshot_id":inspected.snapshot.id}),
                )
                .await?,
        )?;
        if inspected != observed || observed.browser_target != target {
            return Err(changed());
        }
        let blanks = observed
            .snapshot
            .fields
            .iter()
            .filter(|field| field.empty)
            .count();
        (
            format!("Found {blanks} blank supported fields in the paired form."),
            Evidence::BrowserFormInspected {
                target,
                snapshot_sha256: hash(&serde_json::to_vec(&receipt.transient_data)?),
            },
        )
    };
    Ok(Observation {
        observed_at: Utc::now(),
        provenance: Provenance::external(ProvenanceSource::Browser, "paired_form_continuation"),
        summary,
        evidence: vec![evidence],
    })
}

pub(crate) fn verify_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
) -> CoreResult<()> {
    if matches!(proposal.action, Action::InspectBrowserForm {}) {
        let digest = hash(&serde_json::to_vec(&receipt.transient_data)?);
        if !observation.evidence.iter().any(|evidence| {
            matches!(evidence, Evidence::BrowserFormInspected {
            snapshot_sha256, .. } if snapshot_sha256 == &digest)
        }) {
            return Err(changed());
        }
    }
    Ok(())
}
