//! Apply and independently observe a named editor's line-wrapping command.

use std::collections::BTreeSet;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    CoreError, CoreResult,
    application_target::ApplicationTarget,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    contracts::{PreparedAction, Verdict, VerificationRecord},
    domain::{
        Action, ActionProposal, ExecutionDomain, ExpectedOutcome, Provenance, ProvenanceSource,
        Task,
    },
    execution::{ExecutionReceipt, bridge::AdapterBridge},
    observation::{Evidence, Observation},
    storage::LocalStore,
};

pub(crate) const TOOL: &str = "set_editor_line_wrap";
pub(crate) const FEATURE: &str = "editor_line_wrap_v1";
pub(crate) const PREPARE: &str = "prepare_editor_line_wrap";
pub(crate) const RECHECK: &str = "recheck_editor_line_wrap";
pub(crate) const OBSERVE: &str = "observe_editor_line_wrap";
pub(crate) const DESCRIPTION: &str = "Set line wrapping in the named active editor. The current menu and editor are observed before approval.";
const REVIEW: &str = "editor_line_wrap_review";
const EXECUTOR: &str = "macos-editor-line-wrap";

#[cfg(all(test, target_os = "macos"))]
#[path = "editor_line_wrap_tests.rs"]
mod tests;

fn prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())?
        .eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

fn suffix<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    let end = text.len().checked_sub(suffix.len())?;
    text.get(end..)?
        .eq_ignore_ascii_case(suffix)
        .then(|| &text[..end])
}

pub(crate) fn requested(text: &str) -> Option<(&str, bool)> {
    if text.len() > 384 || text.chars().any(char::is_control) {
        return None;
    }
    let text = text.trim().trim_end_matches(['?', '.', '!']).trim_end();
    let text = prefix(text, "hey sage,").map_or(text, str::trim_start);
    let text = prefix(text, "please ").unwrap_or(text);
    let (name, enabled) = if let Some(body) = prefix(text, "make ") {
        let body = suffix(body, " instead of scrolling horizontally").unwrap_or(body);
        let verb = suffix(body, " long lines").or_else(|| suffix(body, " lines"))?;
        suffix(verb, " stop wrapping")
            .map(|app| (app, false))
            .or_else(|| suffix(verb, " wrap").map(|app| (app, true)))?
    } else {
        let lower = text.to_ascii_lowercase();
        let boundary = lower.find(" in ")?;
        let command = &lower[..boundary];
        let enabled = match command {
            "wrap lines" | "wrap long lines" => true,
            "stop wrapping lines" | "stop wrapping long lines" => false,
            _ => {
                let (setting, state) = [
                    ("turn on ", true),
                    ("enable ", true),
                    ("switch on ", true),
                    ("turn off ", false),
                    ("disable ", false),
                    ("switch off ", false),
                ]
                .into_iter()
                .find_map(|(verb, state)| {
                    command.strip_prefix(verb).map(|setting| (setting, state))
                })?;
                if !matches!(
                    setting,
                    "word wrap"
                        | "soft wrap"
                        | "line wrap"
                        | "line wrapping"
                        | "word wrapping"
                        | "soft wrapping"
                ) {
                    return None;
                }
                state
            }
        };
        (&text[boundary + 4..], enabled)
    };
    let name = name.trim().trim_matches(['"', '“', '”']);
    valid_application(name).then_some((name, enabled))
}

pub(crate) fn valid_application(name: &str) -> bool {
    valid_label(name, 256)
        && !name.contains(['/', '\\', ',', ';', '?', '!', '"', '“', '”'])
        && !name.to_ascii_lowercase().contains(" and ")
        && !name.to_ascii_lowercase().contains(" then ")
}

pub(crate) fn for_task(task: &Task) -> Option<Action> {
    if task.background
        || task.workflow_run
        || task.recovery_attempt
        || task.continuation_of.is_some()
        || task.is_setup_check()
        || task.model_connection_check.is_some()
        || !task.actions.is_empty()
    {
        return None;
    }
    let (application, enabled) = requested(&task.request)?;
    Some(Action::SetEditorLineWrap {
        application: application.into(),
        enabled,
    })
}

fn valid_label(value: &str, limit: usize) -> bool {
    !value.is_empty()
        && value == value.trim()
        && value.len() <= limit
        && !value.chars().any(|ch| {
            ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn invalid() -> CoreError {
    CoreError::CapabilityRejected(
        "The line-wrapping command needs a fresh review in the exact editor.".into(),
    )
}

fn changed() -> CoreError {
    CoreError::VerificationFailed("The reviewed editor, menu or wrapping state changed.".into())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    line_sha256: String,
    viewport_width: i32,
    viewport_height: i32,
    first_x: i32,
    first_y: i32,
    last_x: i32,
    last_y: i32,
    glyph_height: i32,
}

impl Layout {
    fn wraps(&self) -> Option<bool> {
        if !crate::features::valid_lower_hex_digest(&self.line_sha256)
            || !(100..=200_000).contains(&self.viewport_width)
            || !(100..=200_000).contains(&self.viewport_height)
            || !(20..=5_120).contains(&self.glyph_height)
            || !(0..=self.viewport_width).contains(&self.first_x)
            || !(0..=self.viewport_height).contains(&self.first_y)
            || !(0..=self.viewport_height).contains(&self.last_y)
            || !(-2_000_000..=2_000_000).contains(&self.last_x)
        {
            return None;
        }
        let rows = self.last_y - self.first_y;
        if rows * 2 >= self.glyph_height && (0..=self.viewport_width).contains(&self.last_x) {
            Some(true)
        } else if rows.abs() <= (self.glyph_height / 5).max(8)
            && (self.last_x - self.first_x).abs() >= self.glyph_height.max(80)
        {
            Some(false)
        } else {
            None
        }
    }

    fn reflow(&self, after: &Self, enabled: bool) -> bool {
        self.wraps() == Some(!enabled)
            && after.wraps() == Some(enabled)
            && self.line_sha256 == after.line_sha256
            && (self.viewport_width - after.viewport_width).abs() <= 10
            && (self.viewport_height - after.viewport_height).abs() <= 10
            && (self.glyph_height - after.glyph_height).abs() * 5 <= self.glyph_height
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Anchor {
    binding_id: Uuid,
    pub(crate) process_id: u32,
    window_title: String,
    menu_path: Vec<String>,
    before: bool,
    enabled: bool,
    before_layout: Option<Layout>,
    expires_at_unix_ms: i64,
}

impl Anchor {
    fn validate(&self) -> CoreResult<()> {
        if self.binding_id.get_version_num() != 4
            || !(1..=i32::MAX as u32).contains(&self.process_id)
            || !valid_label(&self.window_title, 256)
            || self.menu_path.len() != 2
            || !self.menu_path.iter().all(|title| valid_label(title, 128))
            || self
                .before_layout
                .as_ref()
                .is_some_and(|layout| layout.wraps() != Some(self.before))
        {
            return Err(invalid());
        }
        Ok(())
    }

    fn fresh(&self) -> CoreResult<()> {
        let remaining = self
            .expires_at_unix_ms
            .saturating_sub(Utc::now().timestamp_millis());
        (1..=125_000)
            .contains(&remaining)
            .then_some(())
            .ok_or_else(changed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub target: ApplicationTarget,
    pub(crate) anchor: Anchor,
    native_session: String,
}

impl Review {
    pub(crate) fn from_proposal(proposal: &ActionProposal) -> CoreResult<Self> {
        let review: Self =
            serde_json::from_str(proposal.metadata.get(REVIEW).ok_or_else(invalid)?)?;
        review.target.validate()?;
        review.anchor.validate()?;
        if !matches!(&proposal.action, Action::SetEditorLineWrap { application, enabled }
            if application == &review.target.identifier && enabled == &review.anchor.enabled)
            || !Uuid::parse_str(&review.native_session).is_ok_and(|id| !id.is_nil())
        {
            return Err(invalid());
        }
        Ok(review)
    }

    pub(crate) fn already_satisfied(&self) -> bool {
        self.anchor.enabled == self.anchor.before
    }

    pub(crate) fn has_layout(&self) -> bool {
        self.anchor.before_layout.is_some()
    }

    pub(crate) fn summary(&self, changed: bool, layout: bool) -> String {
        let state = if self.anchor.enabled { "on" } else { "off" };
        let action = if changed {
            format!("Turned line wrapping {state}")
        } else {
            format!("Line wrapping is already {state}")
        };
        let behavior = if !layout {
            " A visible line layout was unavailable to verify."
        } else if self.anchor.enabled {
            " A long line spans multiple visible rows."
        } else {
            " The observed line stays on one row."
        };
        format!("{action} in {}.{behavior}", self.anchor.window_title)
    }
}

fn same_process(value: &Value, review: &Review) -> CoreResult<bool> {
    let observed: ApplicationTarget = serde_json::from_value(value["application_target"].clone())?;
    Ok(observed == review.target
        && value["observed_process_id"].as_u64() == Some(u64::from(review.anchor.process_id)))
}

pub(crate) async fn prepare(
    adapters: &AdapterBridge,
    proposal: &mut ActionProposal,
    target: ApplicationTarget,
    enabled: bool,
) -> CoreResult<Review> {
    let native_session = adapters.session_id("native").await.ok_or_else(changed)?;
    let reply = adapters
        .request_in_session(
            "native",
            &native_session,
            PREPARE,
            json!({"application_target":target,"enabled":enabled}),
        )
        .await?;
    let anchor: Anchor = serde_json::from_value(reply["anchor"].clone())?;
    anchor.fresh()?;
    let review = Review {
        target,
        anchor,
        native_session,
    };
    if review.anchor.enabled != enabled || !same_process(&reply, &review)? {
        return Err(changed());
    }
    proposal.action = Action::SetEditorLineWrap {
        application: review.target.identifier.clone(),
        enabled,
    };
    proposal.target_resource = review.target.identifier.clone();
    proposal
        .metadata
        .insert(REVIEW.into(), serde_json::to_string(&review)?);
    Review::from_proposal(proposal)
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    let review = Review::from_proposal(proposal)?;
    let direction = if review.anchor.enabled { "on" } else { "off" };
    Ok(format!(
        "Turn line wrapping {direction} in {} ({}) using {}.",
        review.anchor.window_title,
        review.target.identifier,
        review.anchor.menu_path.join(" › ")
    ))
}

pub(crate) async fn refresh(adapters: &AdapterBridge, proposal: &ActionProposal) -> CoreResult<()> {
    let review = Review::from_proposal(proposal)?;
    review.anchor.fresh()?;
    let reply = adapters
        .request_in_session(
            "native",
            &review.native_session,
            RECHECK,
            json!({"application_target":review.target,"anchor":review.anchor}),
        )
        .await?;
    if reply["bound"] != true || !same_process(&reply, &review)? {
        return Err(changed());
    }
    Ok(())
}

pub(crate) async fn execute(
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    let review = Review::from_proposal(proposal)?;
    review.anchor.fresh()?;
    if review.already_satisfied()
        || grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.domain != ExecutionDomain::Native
        || grant.revoked
        || grant.remaining_uses != 0
        || grant.expires_at <= Utc::now()
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.worker_session.as_deref() != Some(&review.native_session)
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.operations != [CapabilityOperation::Observe, CapabilityOperation::Control].into()
        || grant.resource
            != (CapabilityResource::Application {
                identifier: review.target.identifier.clone(),
            })
    {
        return Err(invalid());
    }
    let reply = adapters.request_in_session("native", &review.native_session, "execute", json!({
        "application_target":review.target,"capability":grant,"action":proposal.action,"anchor":review.anchor,
    })).await?;
    if reply["binding_id"] != review.anchor.binding_id.to_string()
        || !same_process(&reply, &review)?
    {
        return Err(changed());
    }
    Ok(ExecutionReceipt {
        executor: EXECUTOR.into(),
        summary: proposal.action.redacted_summary(),
        transient_data: json!({"binding_id":review.anchor.binding_id}),
        rollback: None,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Readback {
    binding_id: Uuid,
    menu_path: Vec<String>,
    enabled: bool,
    layout: Option<Layout>,
}

pub(crate) fn matches(anchor: &Anchor, readback: &Readback) -> bool {
    anchor.validate().is_ok()
        && anchor.enabled != anchor.before
        && readback.enabled == anchor.enabled
        && readback.binding_id == anchor.binding_id
        && readback.menu_path == anchor.menu_path
        && readback.layout.as_ref().is_none_or(|after| {
            anchor
                .before_layout
                .as_ref()
                .is_some_and(|before| before.reflow(after, anchor.enabled))
        })
}

pub(crate) async fn observe(
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let review = Review::from_proposal(proposal)?;
    if receipt.executor != EXECUTOR
        || receipt.transient_data["binding_id"] != review.anchor.binding_id.to_string()
    {
        return Err(changed());
    }
    let reply = adapters
        .request_in_session(
            "native",
            &review.native_session,
            OBSERVE,
            json!({"application_target":review.target,"anchor":review.anchor}),
        )
        .await?;
    let readback: Readback = serde_json::from_value(reply["readback"].clone())?;
    if !same_process(&reply, &review)? || !matches(&review.anchor, &readback) {
        return Err(changed());
    }
    let summary = review.summary(true, readback.layout.is_some());
    Ok(Observation {
        observed_at: Utc::now(),
        provenance: Provenance::external(ProvenanceSource::OperatingSystem, FEATURE),
        summary,
        evidence: vec![Evidence::EditorLineWrap {
            target: review.target,
            process_id: review.anchor.process_id,
            readback,
        }],
    })
}

pub(crate) fn layout_verified(expected: &ExpectedOutcome, observation: &Observation) -> bool {
    let ExpectedOutcome::EditorLineWrap { target, anchor } = expected else {
        return false;
    };
    observation.evidence.iter().any(|value| {
        matches!(value,
        Evidence::EditorLineWrap { target: observed, process_id, readback }
        if observed == target && *process_id == anchor.process_id && readback.layout.is_some()
            && matches(anchor, readback))
    })
}

/// Project durable causal evidence from the exact confirmed action. A checked
/// menu alone supplies no behavioral relationship and retired runs add none.
pub(crate) fn learned_controls(
    store: &LocalStore,
) -> CoreResult<Vec<crate::application_capabilities::Learned>> {
    let rows = store.with_connection(|db| {
        let mut statement = db.prepare("SELECT a.prepared_json,a.verification_json,a.action_digest,t.task_json
            FROM actions s JOIN action_journal a ON a.action_id=s.id AND a.run_id=s.task_id JOIN tasks t ON t.id=a.run_id
            WHERE s.kind=?1 AND s.status='succeeded' AND a.state='confirmed' AND a.verification_json IS NOT NULL
              AND COALESCE((SELECT value_json FROM settings WHERE key='memory.enabled'),'true')='true'
              AND NOT EXISTS(SELECT 1 FROM retired_task_data r WHERE r.task_id=a.run_id)
              AND NOT EXISTS(SELECT 1 FROM excluded_context_messages e JOIN conversation_tasks ct USING(message_id) WHERE ct.task_id=a.run_id)
            ORDER BY s.updated_at DESC,s.id LIMIT 64")?;
        let rows = statement.query_map([TOOL], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?)))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    })?;
    let mut seen = BTreeSet::new();
    let mut results = Vec::new();
    for (prepared, proof, digest, task) in rows {
        let prepared: PreparedAction = serde_json::from_str(&prepared)?;
        let proof: VerificationRecord = serde_json::from_str(&proof)?;
        let task: Task = serde_json::from_str(&task)?;
        let proposal = &prepared.intent.proposal;
        let review = Review::from_proposal(proposal)?;
        let current = task
            .actions
            .get(&proposal.id)
            .filter(|state| state.status == crate::domain::ActionStatus::Succeeded);
        if task.id != proposal.task_id
            || !task.action_is_current(proposal.id)
            || current.is_none_or(|current| current.proposal != *proposal)
            || prepared.validate().is_err()
            || proof.verdict != Verdict::Confirmed
            || proof.run_id != proposal.task_id
            || proof.action_id != proposal.id
            || proof.target != proposal.target_resource
            || proof.action_digest != digest
            || prepared.action_digest != digest
            || proof.expected != proposal.expected_outcome
            || !matches!(&proof.expected, ExpectedOutcome::EditorLineWrap { target, anchor }
                if target == &review.target && anchor.as_ref() == &review.anchor)
        {
            continue;
        }
        let observation = Observation {
            observed_at: proof.observed_at,
            provenance: Provenance::external(ProvenanceSource::OperatingSystem, FEATURE),
            summary: String::new(),
            evidence: proof.evidence,
        };
        if crate::verification::Verifier
            .verify_evidence(&proof.expected, &observation)
            .is_ok()
            && layout_verified(&proof.expected, &observation)
            && seen.insert((
                review.target.identifier.clone(),
                review.target.code_digest.clone(),
            ))
        {
            let effect = if review.anchor.enabled {
                "turning on word wrap moved a long line from one editor row to multiple rows"
            } else {
                "turning off word wrap returned a long line to one editor row"
            };
            results.push(crate::application_capabilities::Learned {
                bundle_identifier: review.target.identifier,
                code_digest: review.target.code_digest,
                title: review.anchor.menu_path[1].clone(),
                detail: Some(format!("In {}, {effect}.", review.anchor.menu_path[0])),
            });
        }
    }
    Ok(results)
}
