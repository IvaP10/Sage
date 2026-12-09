//! Save an authorized working session as verified, encrypted journal evidence.

use std::{collections::BTreeSet, path::PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    CoreError, CoreResult,
    application_target::ApplicationTarget,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    contracts::Verdict,
    domain::{
        Action, ActionProposal, ActionStatus, ExecutionDomain, Provenance, ProvenanceSource, Task,
    },
    execution::{ExecutionReceipt, bridge::AdapterBridge, io::bounded_read},
    local_item_open::ItemStamp,
    observation::{Evidence, Observation},
    session_restore::{Item, LocalDestination, MAX_ITEMS, project_key},
};

pub(crate) const TOOL: &str = "save_work_session";
pub(crate) const DESCRIPTION: &str = "Save the chosen current application or paired Chrome window under the supplied project name. The scope and name are already supplied.";
pub(crate) const NATIVE_FEATURE: &str = "native_work_session_metadata_v1";
pub const BROWSER_FEATURE: &str = "browser_work_session_metadata_v1";
pub(crate) const NATIVE_READ: &str = "observe_work_session_application";
pub(crate) const BROWSER_READ: &str = "observe_work_session_window";
pub(crate) const PROJECT_KEY: &str = "work_session_project_key";
pub(crate) const RESOURCE_KEY: &str = "work_sessions";
const REVIEW: &str = "work_session_capture_review";
const CHROME: &str = "com.google.Chrome";
const MAX_SELECTION: usize = 16;
const MAX_OMITTED: u32 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Application,
    ChromeWindow,
    ApplicationAndChrome,
}

impl Scope {
    fn application(self) -> bool {
        matches!(self, Self::Application | Self::ApplicationAndChrome)
    }

    fn browser(self) -> bool {
        matches!(self, Self::ChromeWindow | Self::ApplicationAndChrome)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Application => {
                "the active signed app and its saved document or selected Finder items"
            }
            Self::ChromeWindow => "the addresses of eligible tabs in the paired Chrome window",
            Self::ApplicationAndChrome => {
                "the active signed app and its saved document or selected Finder items, plus the paired Chrome window's eligible tab addresses"
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub project: String,
    pub scope: Scope,
}

impl Request {
    pub(crate) fn validate(&self) -> CoreResult<()> {
        if self.project.trim() != self.project
            || self.project.len() > 100
            || self.project.chars().any(char::is_control)
            || project_key(&self.project).is_empty()
            || crate::redaction::redact_for_persistence(&self.project) != self.project
        {
            return Err(CoreError::InvalidAction(
                "Give the working session a project name of up to 100 bytes.".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn schema() -> Value {
        json!({ "type":"object","additionalProperties":false,"properties":{
            "project":{"type":"string","minLength":1,"maxLength":100,"description":"The name explicitly supplied for this saved working session."},
            "scope":{"type":"string","enum":["application","chrome_window","application_and_chrome"],
                     "description":"Application captures the active signed app and a saved document or Finder selection. Request Chrome only when the user mentions the paired browser or its tabs."}
        },"required":["project","scope"] })
    }
}

pub(crate) fn requested(task: &Task) -> Option<Action> {
    if task.background
        || task.workflow_run
        || task.is_setup_check()
        || task.model_connection_check.is_some()
    {
        return None;
    }
    let input = task
        .request
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .trim_end();
    let lower = input.to_ascii_lowercase();
    let mut clause = lower.as_str();
    for prefix in [
        "hey sage,",
        "sage,",
        "could you ",
        "can you ",
        "would you ",
        "please ",
    ] {
        if let Some(rest) = clause.strip_prefix(prefix) {
            clause = rest.trim_start();
        }
    }
    let (verb, scope) = clause.split_once(char::is_whitespace)?;
    if !matches!(verb, "save" | "remember" | "capture" | "bookmark") {
        return None;
    }
    let (end, marker) = [" as ", " named ", " called "]
        .into_iter()
        .filter_map(|marker| scope.find(marker).map(|index| (index, marker)))
        .min_by_key(|(index, _)| *index)?;
    let scope_text = &scope[..end];
    let words = scope_text
        .split(|ch: char| !ch.is_alphanumeric())
        .collect::<Vec<_>>();
    if scope_text.contains(['"', '“', '”', '`', '?', '!', '\n'])
        || words.iter().any(|word| {
            matches!(
                *word,
                "not"
                    | "don"
                    | "dont"
                    | "without"
                    | "except"
                    | "other"
                    | "all"
                    | "every"
                    | "history"
                    | "yesterday"
                    | "tomorrow"
                    | "earlier"
                    | "previous"
                    | "past"
                    | "closed"
                    | "windows"
            )
        })
    {
        return None;
    }
    let workspace = words.contains(&"workspace")
        || scope_text.contains("work session")
        || scope_text.contains("working session");
    let browser_named = words
        .iter()
        .any(|word| matches!(*word, "chrome" | "browser"));
    let browser = browser_named
        && (words.contains(&"tabs")
            || ["chrome window", "browser window", "paired window"]
                .iter()
                .any(|phrase| scope_text.contains(phrase)));
    if browser_named && !browser {
        return None;
    }
    let current = words
        .iter()
        .any(|word| matches!(*word, "this" | "current" | "active" | "foreground"));
    let application = workspace
        || verb != "save"
            && current
            && words
                .iter()
                .any(|word| matches!(*word, "app" | "application" | "finder"));
    let scope_kind = match (application, browser) {
        (true, true) => Scope::ApplicationAndChrome,
        (true, false) => Scope::Application,
        (false, true) => Scope::ChromeWindow,
        _ => return None,
    };
    let offset = lower.len() - scope.len() + end + marker.len();
    let project = input[offset..].trim();
    let quoted = [('"', '"'), ('“', '”'), ('‘', '’'), ('\'', '\''), ('`', '`')]
        .into_iter()
        .find_map(|(start, end)| project.strip_prefix(start)?.strip_suffix(end));
    let project = quoted.unwrap_or(project).trim();
    if project.contains(['"', '“', '”', '`', '\n']) {
        return None;
    }
    let capture = Request {
        project: project.to_owned(),
        scope: scope_kind,
    };
    capture.validate().ok()?;
    Some(Action::SaveWorkSession { capture })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub(crate) items: Vec<Item>,
    omitted: u32,
}

impl Snapshot {
    pub(crate) fn digest(&self) -> CoreResult<String> {
        if self.items.is_empty() || self.items.len() > MAX_ITEMS || self.omitted > MAX_OMITTED {
            return Err(stale());
        }
        let mut seen = BTreeSet::new();
        for item in &self.items {
            item.validate()?;
            if !seen.insert(item.key()) {
                return Err(stale());
            }
        }
        digest(self)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Foreground {
    application_target: ApplicationTarget,
    observed_process_id: u32,
    paths: Vec<PathBuf>,
    omitted: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ChromeWindow {
    window_id: i32,
    paired_tab_id: i32,
    document_id: String,
    navigation_generation: u64,
    tabs: Vec<Tab>,
    omitted: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Tab {
    id: i32,
    url: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    snapshot_sha256: String,
    source_sha256: String,
    destinations: u32,
    omitted: u32,
}

fn digest(value: &impl Serialize) -> CoreResult<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}

async fn read(adapters: &AdapterBridge, scope: Scope) -> CoreResult<(Snapshot, Review)> {
    let native = adapters
        .session_id("native")
        .await
        .ok_or_else(unavailable)?;
    let mut items = Vec::new();
    let mut omitted = 0;
    let mut process = None;
    let mut browser_source = None;
    if scope.application() {
        if !adapters.supports_feature("native", NATIVE_FEATURE).await {
            return Err(unavailable());
        }
        let focus: Foreground = serde_json::from_value(
            adapters
                .request_in_session("native", &native, NATIVE_READ, json!({}))
                .await?,
        )?;
        if focus.observed_process_id == 0
            || focus.paths.len() > MAX_SELECTION
            || focus.omitted > MAX_SELECTION as u32
        {
            return Err(stale());
        }
        omitted += focus.omitted;
        focus.application_target.validate()?;
        process = Some(focus.observed_process_id);
        items.push(Item::Application(focus.application_target.clone()));
        let (local, excluded) = bounded_read(move |cancel| {
            let mut local = Vec::new();
            let mut excluded = 0;
            for path in focus.paths {
                if cancel.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(CoreError::Cancelled);
                }
                if crate::policy::protected_path_reason(&path).is_some()
                    || crate::local_item_open::validate_input(
                        &path,
                        Some(&focus.application_target.identifier),
                    )
                    .is_err()
                    || path
                        .to_str()
                        .is_none_or(|text| crate::redaction::redact_for_persistence(text) != text)
                {
                    excluded += 1;
                    continue;
                }
                match ItemStamp::inspect(&path) {
                    Ok((stamp, directory_id)) => local.push(Item::Local(LocalDestination {
                        path,
                        application: focus.application_target.clone(),
                        stamp,
                        directory_id,
                    })),
                    Err(_) => excluded += 1,
                }
            }
            Ok((local, excluded))
        })
        .await?;
        items.extend(local);
        omitted += excluded;
    }
    if scope.browser() {
        if !adapters.supports_feature("browser", BROWSER_FEATURE).await {
            return Err(unavailable());
        }
        let browser = adapters
            .session_id("browser")
            .await
            .ok_or_else(unavailable)?;
        let observed: ChromeWindow = serde_json::from_value(
            adapters
                .request_in_session("browser", &browser, BROWSER_READ, json!({}))
                .await?,
        )?;
        if observed.window_id <= 0
            || observed.paired_tab_id <= 0
            || observed.document_id.is_empty()
            || observed.document_id.len() > 128
            || observed.document_id.chars().any(char::is_control)
            || observed.navigation_generation == 0
            || observed.tabs.len() > MAX_ITEMS
            || observed.omitted > MAX_OMITTED
            || observed
                .tabs
                .iter()
                .map(|tab| tab.id)
                .collect::<BTreeSet<_>>()
                .len()
                != observed.tabs.len()
            || observed.tabs.iter().any(|tab| tab.id <= 0)
        {
            return Err(stale());
        }
        let target = adapters
            .request_in_session(
                "native",
                &native,
                "application_identity",
                json!({"application": CHROME}),
            )
            .await?;
        let target: ApplicationTarget =
            serde_json::from_value(target["application_target"].clone())?;
        if target.identifier != CHROME {
            return Err(stale());
        }
        let running = adapters
            .request_in_session(
                "native",
                &native,
                "observe_application",
                json!({"application_target":target}),
            )
            .await?;
        let current: ApplicationTarget =
            serde_json::from_value(running["application_target"].clone())?;
        let chrome_pid = running["observed_process_id"]
            .as_u64()
            .filter(|pid| *pid > 0)
            .ok_or_else(stale)?;
        if target != current
            || adapters.session_id("browser").await.as_deref() != Some(browser.as_str())
        {
            return Err(stale());
        }
        browser_source = Some(digest(&(browser, chrome_pid, &observed))?);
        omitted += observed.omitted;
        let before = items.len();
        for tab in observed.tabs {
            let item = Item::Tab {
                target: target.clone(),
                url: tab.url,
            };
            if item.validate().is_ok() {
                items.push(item);
            } else {
                omitted += 1;
            }
        }
        if items.len() == before {
            return Err(CoreError::InvalidAction(
                "The paired window has no eligible public HTTPS tab addresses to save.".into(),
            ));
        }
    }
    if adapters.session_id("native").await.as_deref() != Some(native.as_str()) {
        return Err(stale());
    }
    let mut retained = BTreeSet::new();
    items.retain(|item| {
        let (kind, app, location) = item.key();
        retained.insert((kind.to_owned(), app.to_owned(), location.to_owned()))
    });
    if items.len() > MAX_ITEMS {
        return Err(CoreError::InvalidAction(format!(
            "The selected workspace contains more than {MAX_ITEMS} eligible destinations."
        )));
    }
    let snapshot = Snapshot { items, omitted };
    let snapshot_sha256 = snapshot.digest()?;
    let source_sha256 = digest(&(native, process, browser_source, &snapshot_sha256))?;
    let review = Review {
        snapshot_sha256,
        source_sha256,
        destinations: snapshot.items.len() as u32,
        omitted,
    };
    Ok((snapshot, review))
}

fn operand(proposal: &ActionProposal) -> CoreResult<&Request> {
    let Action::SaveWorkSession { capture } = &proposal.action else {
        return Err(stale());
    };
    capture.validate()?;
    Ok(capture)
}

fn review(proposal: &ActionProposal) -> CoreResult<Review> {
    let capture = operand(proposal)?;
    let state: Review = serde_json::from_str(proposal.metadata.get(REVIEW).ok_or_else(stale)?)?;
    if state.destinations == 0
        || state.destinations as usize > MAX_ITEMS
        || state.omitted > MAX_OMITTED
        || !crate::features::valid_lower_hex_digest(&state.snapshot_sha256)
        || !crate::features::valid_lower_hex_digest(&state.source_sha256)
        || proposal.metadata.get(PROJECT_KEY) != Some(&project_key(&capture.project))
    {
        return Err(stale());
    }
    Ok(state)
}

pub(crate) async fn bind(
    adapters: &AdapterBridge,
    task: &Task,
    proposal: &mut ActionProposal,
) -> CoreResult<()> {
    if requested(task).as_ref() != Some(&proposal.action) {
        return Err(CoreError::PermissionRequired(
            "Request a named working session with its current application or paired Chrome window."
                .into(),
        ));
    }
    let capture = operand(proposal)?;
    let (_, reviewed) = read(adapters, capture.scope).await?;
    proposal
        .metadata
        .insert(PROJECT_KEY.into(), project_key(&capture.project));
    proposal
        .metadata
        .insert(REVIEW.into(), serde_json::to_string(&reviewed)?);
    Ok(())
}

pub(crate) fn expected(proposal: &ActionProposal) -> CoreResult<String> {
    Ok(review(proposal)?.snapshot_sha256)
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    let capture = operand(proposal)?;
    let reviewed = review(proposal)?;
    Ok(format!(
        "Save ‘{}’\nCapture {}.\n{} eligible destinations. {} entries unavailable or excluded.",
        capture.project,
        capture.scope.label(),
        reviewed.destinations,
        reviewed.omitted
    ))
}

pub(crate) fn resource() -> CapabilityResource {
    CapabilityResource::Setting {
        namespace: "sage".into(),
        key: RESOURCE_KEY.into(),
    }
}

pub(crate) async fn execute(
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    if grant.domain != ExecutionDomain::Native
        || grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.revoked
        || grant.remaining_uses != 0
        || grant.expires_at <= Utc::now()
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.resource != resource()
        || grant.operations
            != BTreeSet::from([CapabilityOperation::Observe, CapabilityOperation::Write])
        || grant.worker_session != adapters.session_id("native").await
    {
        return Err(CoreError::CapabilityRejected(
            "The work-session grant is stale or targets another capture.".into(),
        ));
    }
    let expected = review(proposal)?;
    let (_, observed) = read(adapters, operand(proposal)?.scope).await?;
    if observed != expected {
        return Err(stale());
    }
    Ok(ExecutionReceipt {
        executor: TOOL.into(),
        summary: "Recorded the reviewed working session".into(),
        transient_data: json!({"snapshot_sha256":expected.snapshot_sha256,"destinations":expected.destinations,"omitted":expected.omitted}),
        rollback: None,
    })
}

pub(crate) async fn observe(
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let expected = review(proposal)?;
    if receipt.executor != TOOL
        || receipt.transient_data
            != json!({
                "snapshot_sha256":expected.snapshot_sha256,"destinations":expected.destinations,"omitted":expected.omitted
            })
    {
        return Err(stale());
    }
    let (snapshot, observed) = read(adapters, operand(proposal)?.scope).await?;
    if observed != expected {
        return Err(stale());
    }
    Ok(Observation {
        observed_at: Utc::now(),
        provenance: Provenance::external(ProvenanceSource::OperatingSystem, TOOL),
        summary: "Verified the exact working-session metadata".into(),
        evidence: vec![Evidence::WorkSessionCaptured {
            snapshot: Some(snapshot),
        }],
    })
}

pub(crate) fn completed(task: &Task) -> CoreResult<Option<String>> {
    let Some((_, state)) = task.current_actions().find(|(_, state)| {
        matches!(state.proposal.action, Action::SaveWorkSession { .. })
            && state.status == ActionStatus::Succeeded
    }) else {
        return Ok(None);
    };
    if !task
        .tool_results
        .iter()
        .any(|result| result.action_id == state.proposal.id && result.verdict == Verdict::Confirmed)
    {
        return Ok(None);
    }
    let capture = operand(&state.proposal)?;
    let review = review(&state.proposal)?;
    let saved = match review.destinations {
        1 => format!("Saved ‘{}’ with one destination.", capture.project),
        count => format!("Saved ‘{}’ with {count} destinations.", capture.project),
    };
    Ok(Some(match review.omitted {
        0 => saved,
        1 => format!("{saved} One entry was unavailable or excluded."),
        count => format!("{saved} {count} entries were unavailable or excluded."),
    }))
}

fn stale() -> CoreError {
    CoreError::VerificationFailed(
        "The reviewed working session changed before it could be saved.".into(),
    )
}

fn unavailable() -> CoreError {
    CoreError::ExecutorUnavailable("Connect a compatible Sage client and the requested source. Chrome sessions need a paired tab.".into())
}
