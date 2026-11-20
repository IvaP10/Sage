//! An exact, read-only watch of a reviewed Chrome transfer.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, UNIX_EPOCH},
};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    CoreError, CoreResult,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    contracts::Verdict,
    domain::{
        Action, ActionGraph, ActionProposal, ExecutionDomain, Provenance, ProvenanceSource, Task,
    },
    execution::{ExecutionReceipt, bridge::AdapterBridge, files::PinnedPath, io::bounded_read},
    features::valid_lower_hex_digest,
    local_item_open::ItemStamp,
    model::PlanningContext,
    model_arguments::{ArgumentFeedback, ArgumentIssue},
    observation::{Evidence, Observation},
    resources::ResourceResolver,
};

pub const FEATURE: &str = "browser_download_watch_v1";
pub const HISTORY_FEATURE: &str = "browser_download_history_v1";
pub const FILTER_FEATURE: &str = "browser_download_type_filter_v1";
pub const HISTORY_ACTION: &str = "read_download_history";
pub(crate) const REVIEW: &str = "browser_download_review";
pub(crate) const READINESS: &str = "download_watch_readiness";
pub(crate) const PREPARE: &str = "prepare_download_watch";
pub(crate) const RECHECK: &str = "recheck_download_watch";
pub(crate) const OBSERVE: &str = "observe_download_watch";
pub(crate) const MAX_WAIT_SECONDS: u32 = 120;
pub(crate) const MAX_EXTENSIONS: usize = 32;

const BROWSER: &str = "browser";
const EXECUTOR: &str = "reviewed_chrome_download";
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const MAX_REVIEW_BYTES: usize = 12_288;
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const LEASE_GRACE_SECONDS: i64 = 8;
const FILE_TIME_TOLERANCE_MS: i64 = 5_000;
const DOCUMENT_EXTENSIONS: &[&str] = &[
    "csv", "doc", "docm", "docx", "epub", "key", "markdown", "md", "numbers", "odp", "ods", "odt",
    "pages", "pdf", "ppt", "pptm", "pptx", "rtf", "tsv", "txt", "xls", "xlsb", "xlsm", "xlsx",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Selector {
    Active,
    LatestCompleted,
    LatestMatching { extensions: Vec<String> },
    FileName { name: String },
}

impl Selector {
    pub(crate) fn validate(&self) -> CoreResult<()> {
        if let Self::FileName { name } = self
            && (name.is_empty()
                || name.len() > 255
                || name.trim() != name
                || matches!(name.as_str(), "." | "..")
                || name.contains(['/', '\\'])
                || name.chars().any(char::is_control))
        {
            return Err(CoreError::InvalidAction(
                "Give the exact download file name".into(),
            ));
        }
        if let Self::LatestMatching { extensions } = self {
            let mut seen = std::collections::BTreeSet::new();
            if !(1..=MAX_EXTENSIONS).contains(&extensions.len())
                || extensions.iter().any(|extension| {
                    !(1..=16).contains(&extension.len())
                        || !extension
                            .bytes()
                            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                        || !seen.insert(extension)
                })
            {
                return Err(CoreError::InvalidAction(
                    "Choose distinct lowercase file extensions for the Chrome download search."
                        .into(),
                ));
            }
        }
        Ok(())
    }

    fn completed_only(&self) -> bool {
        matches!(self, Self::LatestCompleted | Self::LatestMatching { .. })
    }

    fn matches_path(&self, path: &Path) -> bool {
        let name = path.file_name().and_then(|leaf| leaf.to_str());
        match self {
            Self::FileName { name: expected } => name == Some(expected),
            Self::LatestMatching { extensions } => name.is_some_and(|name| {
                !name.starts_with('.')
                    && path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| {
                            extensions
                                .iter()
                                .any(|allowed| allowed.eq_ignore_ascii_case(extension))
                        })
            }),
            Self::Active | Self::LatestCompleted => true,
        }
    }
}

fn request_body(text: &str) -> &str {
    let text = text.trim();
    let text = text
        .strip_prefix("hey sage, ")
        .or_else(|| text.strip_prefix("hey sage "))
        .unwrap_or(text);
    text.strip_prefix("please ").unwrap_or(text)
}

fn recent_request(request: &str) -> Option<(&'static str, Selector)> {
    let text =
        crate::share_reference::unquoted_text(crate::intent::strip_request_preamble(request));
    let clause = request_body(&text).trim_end_matches(['.', '?', '!']);
    let (intent, operand) = clause.split_once(' ')?;
    let intent = match intent {
        "open" => "open",
        "check" | "find" | "locate" | "show" => "find",
        _ => return None,
    };
    let operand = [
        " with its default app",
        " in its default app",
        " using its default app",
    ]
    .into_iter()
    .find_map(|suffix| operand.strip_suffix(suffix))
    .unwrap_or(operand);
    let operand = operand.strip_suffix(" from chrome").unwrap_or(operand);
    let words: Vec<_> = operand.split_whitespace().collect();
    let words = match words.as_slice() {
        ["my" | "the", tail @ ..] => tail,
        _ => words.as_slice(),
    };
    let noun = match words {
        ["last" | "latest" | "newest", tail @ ..] | ["most", "recent", tail @ ..] => tail,
        _ => return None,
    };
    let file_type = match *noun {
        ["download"] | ["completed" | "finished", "download"] => "file",
        ["downloaded", kind]
        | [kind, "download"]
        | [kind, "i", "downloaded"]
        | [kind, "that", "i", "downloaded"] => kind,
        _ => return None,
    };
    let selector = match file_type {
        "file" => Selector::LatestCompleted,
        "document" => Selector::LatestMatching {
            extensions: DOCUMENT_EXTENSIONS
                .iter()
                .map(|value| (*value).into())
                .collect(),
        },
        kind if DOCUMENT_EXTENSIONS.contains(&kind) => Selector::LatestMatching {
            extensions: vec![kind.into()],
        },
        _ => return None,
    };
    Some((intent, selector))
}

pub(crate) fn recent_open_selector(request: &str) -> Option<Selector> {
    let ("open", selector) = recent_request(request)? else {
        return None;
    };
    Some(selector)
}

/// Bind an expressly stated target class without selecting or running a tool.
/// Quoted text, plural references and qualified names stay with the planner.
fn stated_selector(request: &str) -> Option<Selector> {
    if let Some((_, selector)) = recent_request(request) {
        return Some(selector);
    }
    let text = crate::share_reference::unquoted_text(request);
    let words = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .filter(|word| *word != "chrome")
        .collect::<Vec<_>>();
    let mut mentions = words
        .iter()
        .enumerate()
        .filter(|(_, word)| **word == "download");
    let (index, _) = mentions.next()?;
    if mentions.next().is_some()
        || text.contains("don't")
        || text.contains("don’t")
        || words.iter().any(|word| {
            matches!(
                *word,
                "quote" | "quoted" | "not" | "except" | "unless" | "or" | "downloads"
            )
        })
        || !words[..index]
            .iter()
            .any(|word| matches!(*word, "wait" | "watch" | "find" | "check" | "open" | "show"))
    {
        return None;
    }
    match words.get(index.checked_sub(1)?).copied()? {
        "active" | "current" | "this" => Some(Selector::Active),
        "completed" | "finished" if index >= 2 && matches!(words[index - 2], "last" | "latest") => {
            Some(Selector::LatestCompleted)
        }
        _ => None,
    }
}

pub(crate) fn describe_selector(task: &Task, planning: &mut PlanningContext) -> Option<Selector> {
    if task.tool_results.iter().any(|result| {
        result.tool == "ask_user"
            && result.verdict == Verdict::Confirmed
            && task.action_is_current(result.action_id)
    }) {
        return None;
    }
    let selector = stated_selector(&task.request)?;
    let tool = planning
        .available_tools
        .iter_mut()
        .find(|tool| tool.name == "watch_browser_download")?;
    tool.input_schema["properties"]["selector"]["const"] = json!(selector);
    if task.actions.is_empty()
        && planning
            .current_state
            .get(crate::tool_discovery::PREPARED_SCHEMA)
            .is_none()
    {
        planning.current_state[crate::tool_discovery::PREPARED_SCHEMA] =
            json!("watch_browser_download");
    }
    Some(selector)
}

#[derive(Debug, PartialEq, Eq)]
enum FollowupHandler {
    Default,
    Named,
}

fn requested_open_clause(request: &str) -> Option<(Selector, FollowupHandler)> {
    let text =
        crate::share_reference::unquoted_text(crate::intent::strip_request_preamble(request));
    let (before, then) = request_body(&text).split_once(" then ")?;
    let before = before.trim_end().trim_end_matches(',').trim_end();
    let before = before.strip_suffix(" and").unwrap_or(before);
    let clause = then.trim().trim_end_matches(['.', '?', '!']);
    let compound = |text: &str| {
        text.contains([',', ';', '\n'])
            || text.split_whitespace().any(|word| {
                matches!(
                    word,
                    "and" | "or" | "then" | "also" | "before" | "after" | "not" | "except" | "unless"
                )
            })
    };
    if !matches!(
        before.split_whitespace().next()?,
        "wait" | "watch" | "find" | "check" | "show" | "locate"
    ) || compound(before)
        || compound(clause)
        || clause.contains('.')
    {
        return None;
    }
    let selector = stated_selector(before)?;
    let operand = clause.strip_prefix("open ")?;
    let handler = ["it", "the file", "that file", "the downloaded file"]
        .iter()
        .find_map(|target| {
            let tail = operand.strip_prefix(*target)?;
            if tail.is_empty() {
                return Some(FollowupHandler::Default);
            }
            let name = [" with ", " in ", " using "]
                .iter()
                .find_map(|prefix| tail.strip_prefix(*prefix))?;
            let name = name
                .strip_prefix("its ")
                .or_else(|| name.strip_prefix("the "))
                .unwrap_or(name);
            Some(match name {
                "default app" | "default application" | "default handler" => FollowupHandler::Default,
                _ => FollowupHandler::Named,
            })
        })?;
    Some((selector, handler))
}

fn verified_followup(task: &Task) -> Option<(Uuid, CompletedDownload)> {
    let requested = recent_open_selector(&task.request)
        .or_else(|| requested_open_clause(&task.request).map(|(selector, _)| selector))?;
    let mut completed = task.tool_results.iter().filter(|result| {
        result.tool == "watch_browser_download"
            && result.verdict == Verdict::Confirmed
            && result.label.scope_id == task.id
            && task.action_is_current(result.action_id)
    });
    let result = completed.next()?;
    let state = task.actions.get(&result.action_id)?;
    if completed.next().is_some() || state.status != crate::domain::ActionStatus::Succeeded {
        return None;
    }
    if !matches!(&state.proposal.action, Action::WatchBrowserDownload { selector, .. }
        if selector == &requested)
    {
        return None;
    }
    let completion = CompletedDownload::from_verified(&state.proposal, &result.output).ok()?;
    Some((result.action_id, completion))
}

pub(crate) fn followup_source(task: &Task) -> Option<CompletedDownload> {
    verified_followup(task).map(|(_, completion)| completion)
}

pub(crate) fn bind_open_followup(task: &mut Task, open_action: Uuid) -> CoreResult<()> {
    let (source, _) = verified_followup(task).ok_or_else(changed_download)?;
    crate::plan_bindings::bind_verified_path(task, open_action, source)
}

pub(crate) fn next_open(
    task: &Task,
    recent_selector: Option<&Selector>,
) -> CoreResult<Option<Action>> {
    if let Some(selector) = recent_selector
        && task.actions.is_empty()
    {
        return Ok(Some(Action::WatchBrowserDownload {
            selector: selector.clone(),
            wait_seconds: MAX_WAIT_SECONDS,
        }));
    }
    if recent_selector.is_none()
        && (task.actions.len() != 1
            || !matches!(
                requested_open_clause(&task.request),
                Some((_, FollowupHandler::Default))
            ))
    {
        return Ok(None);
    }
    let source = followup_source(task);
    if recent_selector.is_some() && source.is_none() {
        return Err(changed_download());
    }
    Ok(source.map(|source| Action::OpenLocalItem {
        path: source.path,
        application: None,
    }))
}

pub(crate) fn requested_open_verified(task: &Task) -> bool {
    task.actions.len() == 2 && followup_source(task).is_some_and(|source| {
        task.tool_results.iter().any(|result| {
            result.tool == "open_local_item" && result.verdict == Verdict::Confirmed
                && task.action_is_current(result.action_id)
                && task.actions.get(&result.action_id).is_some_and(|state| {
                    matches!(&state.proposal.action, Action::OpenLocalItem { path, .. } if path == &source.path)
                })
        })
    })
}

pub(crate) fn describe_followup(
    task: &Task,
    planning: &mut PlanningContext,
) -> Option<CompletedDownload> {
    if task.actions.len() != 1 {
        return None;
    }
    let source = followup_source(task)?;
    let tool = planning
        .available_tools
        .iter_mut()
        .find(|tool| tool.name == "open_local_item")?;
    tool.input_schema["properties"]["path"]["const"] = json!(source.path);
    if recent_open_selector(&task.request).is_some()
        || matches!(
            requested_open_clause(&task.request),
            Some((_, FollowupHandler::Default))
        )
    {
        tool.input_schema["properties"]["application"]["const"] = Value::Null;
    }
    tool.description =
        "Open the verified file from the completed download. Its exact path is already bound."
            .into();
    if planning
        .current_state
        .get(crate::tool_discovery::PREPARED_SCHEMA)
        .is_none()
    {
        planning.current_state[crate::tool_discovery::PREPARED_SCHEMA] = json!("open_local_item");
    }
    Some(source)
}

pub(crate) fn validate_followup(graph: &ActionGraph, source: &CompletedDownload) -> CoreResult<()> {
    if graph.nodes.iter().any(|node| {
        matches!(&node.proposal.action,
        Action::OpenLocalItem { path, .. } if path.as_os_str() != source.path.as_os_str())
    }) {
        return Err(CoreError::ModelArguments(ArgumentFeedback {
            tool: "open_local_item".into(),
            issues: vec![ArgumentIssue {
                path: "/path".into(),
                problem: "Use the path already bound to the verified download.".into(),
            }],
        }));
    }
    Ok(())
}

pub(crate) fn validate_proposals(graph: &ActionGraph, requested: &Selector) -> CoreResult<()> {
    if graph.nodes.iter().any(|node| {
        matches!(&node.proposal.action,
        Action::WatchBrowserDownload { selector, .. } if selector != requested)
    }) {
        return Err(CoreError::ModelArguments(ArgumentFeedback {
            tool: "watch_browser_download".into(),
            issues: vec![ArgumentIssue {
                path: "/selector".into(),
                problem: "Use the download selector already bound from the request.".into(),
            }],
        }));
    }
    Ok(())
}

pub(crate) fn validate_input(selector: &Selector, wait_seconds: u32) -> CoreResult<()> {
    selector.validate()?;
    if !(1..=MAX_WAIT_SECONDS).contains(&wait_seconds) {
        return Err(CoreError::InvalidAction(
            "Choose a download wait from 1 to 120 seconds".into(),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Anchor {
    pub(crate) id: i32,
    started_at_unix_ms: i64,
    path: PathBuf,
}

impl Anchor {
    fn validate(&self) -> CoreResult<()> {
        validate_path(&self.path)?;
        if self.id < 0
            || self.started_at_unix_ms <= 0
            || self.started_at_unix_ms > Utc::now().timestamp_millis() + 1_000
        {
            return Err(invalid_review());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    browser_session: String,
    pub(crate) anchor: Anchor,
    pub(crate) canonical_path: PathBuf,
    parent_identity: String,
    wait_seconds: u32,
    prepared_file_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    content_bound: bool,
}

impl Review {
    fn validate(&self, action: &Action) -> CoreResult<()> {
        let Action::WatchBrowserDownload {
            selector,
            wait_seconds,
        } = action
        else {
            return Err(invalid_review());
        };
        validate_input(selector, *wait_seconds)?;
        self.anchor.validate()?;
        validate_path(&self.canonical_path)?;
        if self.wait_seconds != *wait_seconds
            || !Uuid::parse_str(&self.browser_session)
                .is_ok_and(|id| !id.is_nil() && id.to_string() == self.browser_session)
            || self.canonical_path.file_name() != self.anchor.path.file_name()
            || self.parent_identity.len() > 128
            || !self
                .parent_identity
                .split_once(':')
                .is_some_and(|(device, inode)| {
                    device.parse::<u64>().is_ok() && inode.parse::<u64>().is_ok_and(|id| id > 0)
                })
            || self
                .prepared_file_sha256
                .as_deref()
                .is_some_and(|sha| !valid_lower_hex_digest(sha))
            || selector.completed_only() && self.prepared_file_sha256.is_none()
            || self.content_bound != matches!(selector, Selector::LatestMatching { .. })
            || matches!(selector, Selector::Active) && self.prepared_file_sha256.is_some()
            || !selector.matches_path(&self.anchor.path)
        {
            return Err(invalid_review());
        }
        Ok(())
    }

    pub(crate) fn from_proposal(proposal: &ActionProposal) -> CoreResult<Self> {
        let review: Self = serde_json::from_str(encoded(&proposal.metadata)?)?;
        review.validate(&proposal.action)?;
        if review.canonical_path.to_str() != Some(proposal.target_resource.as_str()) {
            return Err(invalid_review());
        }
        Ok(review)
    }

    pub(crate) fn lock_key(&self) -> String {
        format!(
            "chrome-download:{}:{}",
            self.browser_session, self.anchor.id
        )
    }

    /// Keep the same local directory and physical leaf throughout the watch.
    /// A parent alias returned by Chrome must still reach the reviewed path.
    fn pin(&self) -> CoreResult<PinnedPath> {
        let parent = self
            .anchor
            .path
            .parent()
            .ok_or_else(invalid_review)?
            .canonicalize()?;
        if Some(parent.as_path()) != self.canonical_path.parent() {
            return Err(changed_download());
        }
        let pinned = PinnedPath::open(&self.canonical_path)?;
        if pinned.parent_identity()? != self.parent_identity || pinned.is_directory() {
            return Err(changed_download());
        }
        Ok(pinned)
    }

    fn matching_stamp(
        &self,
        expected_bytes: Option<u64>,
        cancelled: &AtomicBool,
    ) -> CoreResult<String> {
        let (_, stamp) = file_stamp(&self.pin()?, expected_bytes, self.content_bound, cancelled)?;
        if self
            .prepared_file_sha256
            .as_ref()
            .is_some_and(|expected| *expected != stamp)
        {
            return Err(changed_download());
        }
        Ok(stamp)
    }

    fn check_destination(
        &self,
        expected_bytes: Option<u64>,
        cancelled: &AtomicBool,
    ) -> CoreResult<()> {
        if self.prepared_file_sha256.is_some() {
            self.matching_stamp(expected_bytes, cancelled)?;
        } else {
            self.pin()?;
        }
        Ok(())
    }
}

fn validate_path(path: &Path) -> CoreResult<()> {
    crate::local_item_open::validate_input(path, None)?;
    if !path.to_str().is_some_and(|name| {
        name.split('/')
            .skip(1)
            .all(|part| !matches!(part, "" | "." | ".."))
    }) {
        return Err(invalid_review());
    }
    if let Some(reason) = crate::policy::protected_path_reason(path) {
        return Err(CoreError::PolicyDenied(reason));
    }
    Ok(())
}

fn invalid_review() -> CoreError {
    CoreError::CapabilityRejected("The Chrome download requires an exact review".into())
}

fn changed_download() -> CoreError {
    CoreError::VerificationFailed("The reviewed download or its local destination changed".into())
}

fn encoded(metadata: &BTreeMap<String, String>) -> CoreResult<&str> {
    metadata
        .get(REVIEW)
        .map(String::as_str)
        .filter(|value| value.len() <= MAX_REVIEW_BYTES)
        .ok_or_else(invalid_review)
}

pub(crate) fn review_digest(metadata: &BTreeMap<String, String>) -> CoreResult<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(encoded(metadata)?.as_bytes())
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Sample {
    InProgress {},
    Complete {
        bytes: u64,
        finished_at_unix_ms: i64,
    },
}

fn validate_completion(anchor: &Anchor, bytes: u64, finished_at_unix_ms: i64) -> CoreResult<()> {
    if bytes > MAX_SAFE_INTEGER
        || finished_at_unix_ms < anchor.started_at_unix_ms
        || finished_at_unix_ms > Utc::now().timestamp_millis() + 1_000
    {
        return Err(changed_download());
    }
    Ok(())
}

pub(crate) fn file_matches_transfer(
    pinned: &PinnedPath,
    bytes: u64,
    start_ms: i64,
    end_ms: i64,
) -> CoreResult<bool> {
    let metadata = pinned.snapshot_metadata()?;
    let created =
        birth_since_epoch(&metadata).and_then(|duration| i64::try_from(duration.as_millis()).ok());
    Ok(metadata.is_file()
        && metadata.len() == bytes
        && created.is_some_and(|created| {
            (start_ms.saturating_sub(FILE_TIME_TOLERANCE_MS)
                ..=end_ms.saturating_add(FILE_TIME_TOLERANCE_MS))
                .contains(&created)
        }))
}

fn birth_since_epoch(metadata: &cap_std::fs::Metadata) -> Option<Duration> {
    metadata
        .created()
        .ok()?
        .into_std()
        .duration_since(UNIX_EPOCH)
        .ok()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preparation {
    anchor: Anchor,
    sample: Sample,
}

async fn lookup(
    adapters: &AdapterBridge,
    session: &str,
    selector: &Selector,
) -> CoreResult<Preparation> {
    let prepared: Preparation = serde_json::from_value(
        adapters
            .request_in_session(BROWSER, session, PREPARE, json!({ "selector": selector }))
            .await?,
    )?;
    prepared.anchor.validate()?;
    if !selector.matches_path(&prepared.anchor.path)
        || selector.completed_only() && !matches!(prepared.sample, Sample::Complete { .. })
    {
        return Err(changed_download());
    }
    if let Sample::Complete {
        bytes,
        finished_at_unix_ms,
    } = prepared.sample
    {
        validate_completion(&prepared.anchor, bytes, finished_at_unix_ms)?;
    }
    Ok(prepared)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Readiness {
    allowed: bool,
}

pub(crate) async fn ready(adapters: &AdapterBridge) -> bool {
    if !adapters.supports_feature(BROWSER, FEATURE).await {
        return false;
    }
    adapters
        .request(BROWSER, READINESS, json!({}))
        .await
        .ok()
        .and_then(|value| serde_json::from_value::<Readiness>(value).ok())
        .is_some_and(|state| state.allowed)
}

fn file_stamp(
    pinned: &PinnedPath,
    expected_bytes: Option<u64>,
    content_bound: bool,
    cancelled: &AtomicBool,
) -> CoreResult<(ItemStamp, String)> {
    let stamp = ItemStamp::read_pinned(pinned)?;
    let bytes = stamp
        .regular_file_bytes()
        .filter(|bytes| expected_bytes.is_none_or(|expected| expected == *bytes))
        .ok_or_else(changed_download)?;
    if !content_bound {
        let digest = stamp.stamp_digest()?;
        return Ok((stamp, digest));
    }
    let birth = birth_since_epoch(&pinned.snapshot_metadata()?).ok_or_else(changed_download)?;
    let (content_sha256, read_bytes) =
        pinned.digest_with_size_until(bytes, || cancelled.load(Ordering::Acquire))?;
    if read_bytes != bytes || ItemStamp::read_pinned(pinned)? != stamp {
        return Err(changed_download());
    }
    let digest = stamp.stamp_digest_with_contents(birth.as_nanos(), &content_sha256)?;
    Ok((stamp, digest))
}

pub(crate) async fn prepare(
    adapters: &AdapterBridge,
    resolver: &ResourceResolver,
    proposal: &mut ActionProposal,
) -> CoreResult<()> {
    let Action::WatchBrowserDownload {
        selector,
        wait_seconds,
    } = &proposal.action
    else {
        return Err(invalid_review());
    };
    validate_input(selector, *wait_seconds)?;
    let browser_session = adapters.session_id(BROWSER).await.ok_or_else(|| {
        CoreError::ExecutorUnavailable(
            "Connect Sage Browser Companion to watch a Chrome download".into(),
        )
    })?;
    let prepared = lookup(adapters, &browser_session, selector).await?;
    let typed_latest = matches!(selector, Selector::LatestMatching { .. });
    let anchor = prepared.anchor.clone();
    let resolver = resolver.clone();
    let (canonical_path, parent_identity, prepared_file_sha256) = bounded_read(move |cancelled| {
        let canonical_path = resolver.prepare_download_path(&anchor.path)?;
        let pinned = PinnedPath::open(&canonical_path)?;
        let stamp = match prepared.sample {
            Sample::InProgress {} => None,
            Sample::Complete {
                bytes,
                finished_at_unix_ms,
            } => {
                if typed_latest
                    && !file_matches_transfer(
                        &pinned,
                        bytes,
                        anchor.started_at_unix_ms,
                        finished_at_unix_ms,
                    )?
                {
                    return Err(changed_download());
                }
                Some(file_stamp(&pinned, Some(bytes), typed_latest, cancelled)?.1)
            }
        };
        Ok((canonical_path, pinned.parent_identity()?, stamp))
    })
    .await?;
    let review = Review {
        browser_session,
        anchor: prepared.anchor,
        canonical_path,
        parent_identity,
        wait_seconds: *wait_seconds,
        prepared_file_sha256,
        content_bound: typed_latest,
    };
    review.validate(&proposal.action)?;
    proposal.target_resource = review
        .canonical_path
        .to_str()
        .ok_or_else(invalid_review)?
        .into();
    proposal
        .metadata
        .insert(REVIEW.into(), serde_json::to_string(&review)?);
    review_digest(&proposal.metadata)?;
    Ok(())
}

pub(crate) async fn refresh(
    adapters: &AdapterBridge,
    resolver: &ResourceResolver,
    proposal: &ActionProposal,
) -> CoreResult<()> {
    let review = Review::from_proposal(proposal)?;
    let expected_bytes = if let Action::WatchBrowserDownload {
        selector: selector @ Selector::LatestMatching { .. },
        ..
    } = &proposal.action
    {
        let latest = lookup(adapters, &review.browser_session, selector).await?;
        if latest.anchor != review.anchor {
            return Err(CoreError::ApprovalRejected(
                "The latest matching Chrome download changed before approval.".into(),
            ));
        }
        let Sample::Complete { bytes, .. } = latest.sample else {
            return Err(changed_download());
        };
        Some(bytes)
    } else {
        if adapters
            .request_in_session(
                BROWSER,
                &review.browser_session,
                RECHECK,
                json!({"anchor":review.anchor}),
            )
            .await?
            != json!({"current":true})
        {
            return Err(changed_download());
        }
        None
    };
    let resolver = resolver.clone();
    bounded_read(move |cancelled| {
        if resolver.prepare_download_path(&review.anchor.path)? != review.canonical_path {
            return Err(changed_download());
        }
        review.check_destination(expected_bytes, cancelled)
    })
    .await
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    let review = Review::from_proposal(proposal)?;
    if review.prepared_file_sha256.is_some() {
        return Ok(format!(
            "Check this completed Chrome download.\nDestination: {}",
            review.canonical_path.display(),
        ));
    }
    Ok(format!(
        "Watch this Chrome download for up to {} seconds.\nDestination: {}",
        review.wait_seconds,
        review.canonical_path.display(),
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lease {
    lease_id: Uuid,
    expires_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompletedDownload {
    pub(crate) path: PathBuf,
    pub(crate) stamp_sha256: String,
    pub(crate) review_digest: String,
    pub(crate) bytes: u64,
    pub(crate) finished_at_unix_ms: i64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    content_bound: bool,
}

impl CompletedDownload {
    pub(crate) fn from_verified(proposal: &ActionProposal, output: &Value) -> CoreResult<Self> {
        let review = Review::from_proposal(proposal)?;
        let completed: Self = serde_json::from_value(output.clone())?;
        completed.validate(&review, &review_digest(&proposal.metadata)?)?;
        Ok(completed)
    }

    fn validate(&self, review: &Review, digest: &str) -> CoreResult<()> {
        validate_completion(&review.anchor, self.bytes, self.finished_at_unix_ms)?;
        if self.path.as_os_str() != review.canonical_path.as_os_str()
            || self.review_digest != digest
            || self.content_bound != review.content_bound
            || !valid_lower_hex_digest(&self.stamp_sha256)
            || review
                .prepared_file_sha256
                .as_ref()
                .is_some_and(|expected| expected != &self.stamp_sha256)
        {
            return Err(changed_download());
        }
        Ok(())
    }

    pub(crate) fn fresh_stamp(&self, cancelled: &AtomicBool) -> CoreResult<ItemStamp> {
        let (stamp, digest) = file_stamp(
            &PinnedPath::open(&self.path)?,
            Some(self.bytes),
            self.content_bound,
            cancelled,
        )?;
        if digest != self.stamp_sha256 {
            return Err(changed_download());
        }
        Ok(stamp)
    }

    pub(crate) fn require_stamp(
        &self,
        stamp: &ItemStamp,
        cancelled: &AtomicBool,
    ) -> CoreResult<()> {
        let matches = if self.content_bound {
            self.fresh_stamp(cancelled)? == *stamp
        } else {
            stamp.regular_file_bytes() == Some(self.bytes)
                && stamp.stamp_digest()? == self.stamp_sha256
        };
        if !matches {
            return Err(changed_download());
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WatchReceipt {
    completion: CompletedDownload,
    lease: Lease,
}

impl WatchReceipt {
    fn decode(receipt: &ExecutionReceipt) -> CoreResult<Self> {
        if receipt.executor != EXECUTOR || receipt.rollback.is_some() {
            return Err(changed_download());
        }
        Ok(serde_json::from_value(receipt.transient_data.clone())?)
    }
}

async fn sample(
    adapters: &AdapterBridge,
    review: &Review,
    lease: &Lease,
    digest: &str,
    final_readback: bool,
) -> CoreResult<Sample> {
    if lease.lease_id.is_nil() || lease.expires_at_unix_ms <= Utc::now().timestamp_millis() {
        return Err(CoreError::Timeout(
            "The Chrome download watch expired".into(),
        ));
    }
    Ok(serde_json::from_value(adapters
        .request_in_session(BROWSER, &review.browser_session, OBSERVE, json!({
            "lease_id":lease.lease_id, "review_digest":digest, "final_readback": final_readback,
        }))
        .await?)?)
}

pub(crate) async fn execute(
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    let review = Review::from_proposal(proposal)?;
    let digest = review_digest(&proposal.metadata)?;
    if grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.domain != ExecutionDomain::Browser
        || grant.revoked
        || grant.remaining_uses != 0
        || grant.expires_at <= Utc::now()
        || grant.worker_session.as_deref() != Some(&review.browser_session)
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.operations != [CapabilityOperation::Observe].into()
        || grant.resource
            != (CapabilityResource::BrowserDownload {
                review_digest: digest.clone(),
            })
    {
        return Err(invalid_review());
    }
    {
        let review = review.clone();
        bounded_read(move |cancelled| review.check_destination(None, cancelled)).await?;
    }
    let lease: Lease = serde_json::from_value(adapters.request_in_session(
        BROWSER,
        &review.browser_session,
        "execute",
        json!({"action":{"type":"watch_browser_download"}, "review_json":encoded(&proposal.metadata)?, "capability":grant}),
    ).await?)?;
    let now = Utc::now().timestamp_millis();
    if lease.lease_id != grant.id
        || lease.expires_at_unix_ms <= now
        || lease.expires_at_unix_ms > grant.expires_at.timestamp_millis()
        || lease.expires_at_unix_ms
            > now + (i64::from(review.wait_seconds) + LEASE_GRACE_SECONDS) * 1000
    {
        return Err(invalid_review());
    }
    let (bytes, finished_at_unix_ms) =
        tokio::time::timeout(Duration::from_secs(u64::from(review.wait_seconds)), async {
            loop {
                match sample(adapters, &review, &lease, &digest, false).await? {
                    Sample::Complete {
                        bytes,
                        finished_at_unix_ms,
                    } => return Ok::<_, CoreError>((bytes, finished_at_unix_ms)),
                    Sample::InProgress {} => tokio::time::sleep(POLL_INTERVAL).await,
                }
            }
        })
        .await
        .map_err(|_| {
            CoreError::Timeout("The reviewed Chrome download is still in progress".into())
        })??;
    validate_completion(&review.anchor, bytes, finished_at_unix_ms)?;
    let stamp_sha256 = {
        let review = review.clone();
        bounded_read(move |cancelled| review.matching_stamp(Some(bytes), cancelled)).await?
    };
    let completion = CompletedDownload {
        path: review.canonical_path,
        stamp_sha256,
        review_digest: digest,
        bytes,
        finished_at_unix_ms,
        content_bound: review.content_bound,
    };
    Ok(ExecutionReceipt {
        executor: EXECUTOR.into(),
        summary: "Chrome download completed".into(),
        transient_data: serde_json::to_value(WatchReceipt { completion, lease })?,
        rollback: None,
    })
}

pub(crate) async fn observe(
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let review = Review::from_proposal(proposal)?;
    let digest = review_digest(&proposal.metadata)?;
    let receipt = WatchReceipt::decode(receipt)?;
    let completed = receipt.completion;
    completed.validate(&review, &digest)?;
    let sample = sample(adapters, &review, &receipt.lease, &digest, true).await?;
    if sample
        != (Sample::Complete {
            bytes: completed.bytes,
            finished_at_unix_ms: completed.finished_at_unix_ms,
        })
    {
        return Err(changed_download());
    }
    let bytes = completed.bytes;
    let observed_stamp =
        bounded_read(move |cancelled| review.matching_stamp(Some(bytes), cancelled)).await?;
    if observed_stamp != completed.stamp_sha256 {
        return Err(changed_download());
    }
    Ok(Observation {
        observed_at: Utc::now(),
        provenance: Provenance::external(
            ProvenanceSource::OperatingSystem,
            "chrome_download_and_local_file",
        ),
        summary: "Chrome and the local file confirmed completion".into(),
        evidence: vec![Evidence::BrowserDownloadCompleted {
            review_digest: digest,
            stamp_sha256: observed_stamp,
            bytes,
            finished_at_unix_ms: completed.finished_at_unix_ms,
        }],
    })
}

pub(crate) fn verify_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
) -> CoreResult<()> {
    if !matches!(proposal.action, Action::WatchBrowserDownload { .. }) {
        return Ok(());
    }
    let _ = WatchReceipt::decode(receipt)?;
    let completed =
        CompletedDownload::from_verified(proposal, &receipt.transient_data["completion"])?;
    if !matches!(
        observation.evidence.as_slice(),
        [Evidence::BrowserDownloadCompleted { review_digest, stamp_sha256, bytes, finished_at_unix_ms }]
            if *review_digest == completed.review_digest && *stamp_sha256 == completed.stamp_sha256
                && *bytes == completed.bytes && *finished_at_unix_ms == completed.finished_at_unix_ms
    ) {
        return Err(changed_download());
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::*;

    #[test]
    fn the_request_can_bind_one_explicit_download_class() {
        assert_eq!(
            stated_selector("Watch this Chrome download"),
            Some(Selector::Active)
        );
        assert_eq!(
            stated_selector("Find my latest completed download"),
            Some(Selector::LatestCompleted)
        );
        for request in [
            "Find a download called field notes.pdf",
            "Don't watch the active download",
            "Quote \"watch this download\"",
            "Wait for this download or the numbered transfer",
            "Watch the current download and the last completed download",
        ] {
            assert_eq!(stated_selector(request), None, "{request}");
        }
    }

    #[test]
    fn the_verified_download_followup_preserves_an_explicit_handler_choice() {
        for request in [
            "Hey Sage, wait until this download finishes, then open the file.",
            "Watch the active Chrome download and then open it using the default handler.",
        ] {
            assert_eq!(
                requested_open_clause(request),
                Some((Selector::Active, FollowupHandler::Default)),
                "{request}"
            );
        }
        assert_eq!(
            requested_open_clause("Watch this download, then open it with “Example Viewer”."),
            Some((Selector::Active, FollowupHandler::Named))
        );
        for request in [
            "Wait for this download and start a timer, then open it.",
            "Watch this download, then open it and send it.",
            "Don't watch the active download, then open the file.",
        ] {
            assert_eq!(requested_open_clause(request), None, "{request}");
        }
    }

    #[test]
    fn recent_download_selectors_follow_the_requested_file_class() {
        let document = recent_open_selector("Hey Sage, open my last downloaded document.").unwrap();
        assert!(document.matches_path(Path::new("/tmp/Review.PDF")));
        assert!(document.matches_path(Path::new("/tmp/Review.pages")));
        assert!(!document.matches_path(Path::new("/tmp/Newer.zip")));
        assert!(!document.matches_path(Path::new("/tmp/.private.pdf")));
        assert_eq!(
            recent_open_selector("Open the most recent XLSX I downloaded from Chrome."),
            Some(Selector::LatestMatching {
                extensions: vec!["xlsx".into()]
            }),
        );
        assert_eq!(
            recent_open_selector("Open the latest download"),
            Some(Selector::LatestCompleted)
        );
        assert!(crate::intent::compile("Open the last downloaded document", &[]).is_none());
        for request in [
            "Open the latest PDF I downloaded yesterday",
            "Open my last downloaded document and summarize it",
            "Tell me how to open my last downloaded document",
            "Open “my last downloaded document”",
        ] {
            assert_eq!(recent_open_selector(request), None, "{request}");
        }
        for extensions in [vec![], vec!["PDF"], vec!["pdf", "pdf"], vec![".pdf"]] {
            assert!(
                Selector::LatestMatching {
                    extensions: extensions.into_iter().map(str::to_owned).collect(),
                }
                .validate()
                .is_err()
            );
        }
    }

    #[test]
    fn a_same_name_and_size_file_in_a_different_directory_cannot_verify() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let original = root.join("original");
        let replacement = root.join("replacement");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&replacement).unwrap();
        for directory in [&original, &replacement] {
            fs::write(directory.join("document.pdf"), b"test").unwrap();
        }
        let alias = root.join("alias");
        symlink(&original, &alias).unwrap();
        let canonical_path = original.join("document.pdf");
        let parent_identity = PinnedPath::open(&canonical_path)
            .unwrap()
            .parent_identity()
            .unwrap();
        let review = Review {
            browser_session: Uuid::new_v4().to_string(),
            anchor: Anchor {
                id: 42,
                started_at_unix_ms: Utc::now().timestamp_millis(),
                path: alias.join("document.pdf"),
            },
            canonical_path,
            parent_identity,
            wait_seconds: 1,
            prepared_file_sha256: None,
            content_bound: false,
        };
        let cancelled = AtomicBool::new(false);
        assert!(review.matching_stamp(Some(4), &cancelled).is_ok());

        fs::remove_file(&alias).unwrap();
        symlink(&replacement, &alias).unwrap();
        assert!(review.matching_stamp(Some(4), &cancelled).is_err());

        fs::remove_file(&alias).unwrap();
        symlink(&original, &alias).unwrap();
        fs::rename(&original, root.join("retired")).unwrap();
        fs::rename(&replacement, &original).unwrap();
        assert!(review.matching_stamp(Some(4), &cancelled).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn content_bound_download_stamp_survives_attributes_but_fences_changed_bytes() {
        use std::os::unix::fs::PermissionsExt;
        let workspace = tempfile::tempdir().unwrap();
        let path = workspace.path().canonicalize().unwrap().join("example.pdf");
        fs::write(&path, b"test").unwrap();
        let before = fs::metadata(&path).unwrap();
        let cancelled = AtomicBool::new(false);
        let stamp =
            || file_stamp(&PinnedPath::open(&path).unwrap(), Some(4), true, &cancelled).unwrap();
        let original = stamp();

        let permissions = before.permissions();
        fs::set_permissions(
            &path,
            fs::Permissions::from_mode(permissions.mode() ^ 0o020),
        )
        .unwrap();
        fs::set_permissions(&path, permissions).unwrap();
        let updated = stamp();
        assert_ne!(updated.0, original.0);
        assert_eq!(updated.1, original.1);

        fs::write(&path, b"edit").unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(before.modified().unwrap()))
            .unwrap();
        assert_ne!(stamp().1, original.1);
    }
}
