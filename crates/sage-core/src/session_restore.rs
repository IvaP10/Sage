//! Compile a local day's verified work into ordinary, freshly authorized opens.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeDelta, TimeZone, Utc};
use rusqlite::{Connection, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    CoreError, CoreResult, SageCore,
    application_target::ApplicationTarget,
    contracts::{Verdict, VerificationRecord},
    directory_relocation::DirectoryId,
    domain::{
        Action, ActionGraph, ActionNode, ActionProposal, ActionState, ActionStatus,
        ExpectedOutcome, Task,
    },
    execution::{files::PinnedPath, io::bounded_read},
    local_item_open::{ItemStamp, Review},
    observation::Evidence,
    storage::LocalStore,
};

pub(crate) const TOOL: &str = "restore_work_session";
pub(crate) const DESCRIPTION: &str = "Reopen the verified applications, local items and browser tabs for the requested date, saved workspace or usual setup. The requested scope is already supplied.";
const MEMBER: &str = "work_session_source_v1";
const MAX_RECORDS: usize = 256;
pub(crate) const MAX_ITEMS: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRequest {
    pub day: Option<NaiveDate>,
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub usual_setup: bool,
}

impl SessionRequest {
    pub(crate) fn validate(&self) -> CoreResult<()> {
        if self
            .day
            .is_some_and(|day| !(1..=9999).contains(&day.year()))
            || self.day.is_none() && self.project.is_none()
            || self.usual_setup && self.day.is_some()
            || self.project.as_ref().is_some_and(|name| {
                name.trim() != name
                    || name.is_empty()
                    || name.len() > 100
                    || name.chars().any(char::is_control)
                    || crate::redaction::redact_for_persistence(name) != *name
            })
        {
            return Err(invalid(
                "Give a local date or the name of a saved working session.",
            ));
        }
        self.window().map(|_| ())
    }

    fn window(&self) -> CoreResult<Option<(DateTime<Utc>, DateTime<Utc>)>> {
        let Some(day) = self.day else { return Ok(None) };
        let midnight = |day: NaiveDate| -> Option<DateTime<Utc>> {
            Local
                .from_local_datetime(&day.and_hms_opt(0, 0, 0)?)
                .earliest()
                .map(|date| date.with_timezone(&Utc))
        };
        let resolved = day
            .succ_opt()
            .and_then(midnight)
            .and_then(|before| midnight(day).map(|from| (from, before)));
        resolved
            .map(Some)
            .ok_or_else(|| invalid("The selected local date is unavailable in this time zone."))
    }

    pub(crate) fn schema() -> Value {
        json!({"type":"object","additionalProperties":false,
            "properties":{
                "day":{"type":["string","null"],"minLength":10,"maxLength":10,"description":"Requested Mac-local calendar date, YYYY-MM-DD. Use null to restore the latest explicitly saved session for the exact project."},
                "project":{"type":["string","null"],"minLength":1,"maxLength":100,
                           "description":"The stated project or conversation name. Use null for the requested date across visible conversations."},
                "usual_setup":{"type":"boolean","description":"Use true for a user's explicitly requested usual setup by project name. Use false for a named save or dated session."}
            },"required":["day","project","usual_setup"]})
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    task_id: Uuid,
    action_id: Uuid,
    action_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entry: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    source: Source,
    day: NaiveDate,
    skipped: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    supporting_days: Vec<Source>,
}

#[derive(Debug)]
struct History {
    source: Source,
    conversation: Uuid,
    title: String,
    project: Option<String>,
    when: DateTime<Utc>,
    item: Item,
    supporting_days: Vec<Source>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "destination",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum Item {
    Application(ApplicationTarget),
    Local(LocalDestination),
    Tab {
        target: ApplicationTarget,
        url: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LocalDestination {
    pub(crate) path: PathBuf,
    pub(crate) application: ApplicationTarget,
    pub(crate) stamp: ItemStamp,
    pub(crate) directory_id: Option<DirectoryId>,
}

impl From<Review> for LocalDestination {
    fn from(review: Review) -> Self {
        Self {
            path: review.path,
            application: review.application,
            stamp: review.stamp,
            directory_id: review.directory_id,
        }
    }
}

impl Item {
    pub(crate) fn destination(&self) -> &ApplicationTarget {
        match self {
            Self::Application(target) | Self::Tab { target, .. } => target,
            Self::Local(review) => &review.application,
        }
    }

    fn action(&self) -> Action {
        let application = self.destination().identifier.clone();
        match self {
            Self::Application(_) => Action::OpenApplication { application },
            Self::Local(review) => Action::OpenLocalItem {
                path: review.path.clone(),
                application: Some(application),
            },
            Self::Tab { url, .. } => Action::OpenBrowserTab {
                application,
                url: url.clone(),
                new_window: false,
            },
        }
    }

    pub(crate) fn key(&self) -> (&str, &str, &str) {
        let id = self.destination().identifier.as_str();
        match self {
            Self::Application(_) => ("application", id, ""),
            Self::Local(review) => ("local", id, review.path.to_str().unwrap_or_default()),
            Self::Tab { url, .. } => ("tab", id, url),
        }
    }

    pub(crate) fn validate(&self) -> CoreResult<()> {
        self.destination().validate()?;
        crate::features::validate(&self.action())?;
        match self {
            Self::Local(local)
                if local
                    .path
                    .to_str()
                    .is_none_or(|path| crate::redaction::redact_for_persistence(path) != path)
                    || crate::policy::protected_path_reason(&local.path).is_some() =>
            {
                Err(stale())
            }
            Self::Tab { url, .. } if !crate::browser_launch::recordable_address(url) => {
                Err(stale())
            }
            _ => Ok(()),
        }
    }

    fn same_destination(&self, current: &ApplicationTarget) -> bool {
        let previous = self.destination();
        previous.platform == current.platform
            && previous.identifier == current.identifier
            && previous.signer == current.signer
            && previous.bundle_path == current.bundle_path
    }

    fn available_file(&self) -> CoreResult<()> {
        if let Self::Local(review) = self {
            let pinned = PinnedPath::open(&review.path)?;
            let stamp = ItemStamp::read_pinned(&pinned)?;
            if stamp.identity_key() != review.stamp.identity_key()
                || stamp.regular_file_bytes().is_some()
                    != review.stamp.regular_file_bytes().is_some()
            {
                return Err(stale());
            }
            if let Some(id) = &review.directory_id
                && DirectoryId::from_metadata(&pinned.snapshot_metadata()?).as_ref() != Some(id)
            {
                return Err(stale());
            }
        }
        Ok(())
    }
}

// The retired data and context filters also apply to the single-record
// lookup at dispatch. A confirmation by itself is never a replay permit.
const HISTORY_SQL: &str = "
SELECT a.action_json,j.action_digest,j.verification_json,c.id,c.title
FROM action_journal j
JOIN actions a ON a.id=j.action_id AND a.task_id=j.run_id
JOIN tasks t ON t.id=j.run_id
JOIN conversation_tasks link ON link.task_id=t.id
JOIN conversations c ON c.id=link.conversation_id
WHERE j.state='confirmed' AND a.status='succeeded' AND c.archived=0
  AND a.kind IN ('open_application','open_local_item','open_browser_tab','save_work_session')
  AND t.status IN ('succeeded','answered','partial','cancelled','failed')
  AND NOT EXISTS (SELECT 1 FROM retired_task_data r WHERE r.task_id=t.id)
  AND NOT EXISTS (SELECT 1 FROM excluded_context_messages e WHERE e.message_id=link.message_id)
  AND NOT EXISTS (SELECT 1 FROM json_each(t.task_json,'$.intent.retired') x WHERE x.value=j.action_id)
  AND NOT EXISTS (SELECT 1 FROM json_each(t.task_json,'$.undone_actions') x WHERE x.value=j.action_id)
";

fn read_history(row: &Row<'_>) -> CoreResult<Vec<History>> {
    let action: ActionState = serde_json::from_str(&row.get::<_, String>(0)?)?;
    let stored_digest: String = row.get(1)?;
    let proof: VerificationRecord = serde_json::from_str(&row.get::<_, String>(2)?)?;
    let proposal = action.proposal;
    if action.status != ActionStatus::Succeeded
        || proof.verdict != Verdict::Confirmed
        || proof.run_id != proposal.task_id
        || proof.action_id != proposal.id
        || proof.expected != proposal.expected_outcome
        || proof.target != proposal.target_resource
        || proof.action_digest != stored_digest
        || crate::policy::approval_digest(&proposal)? != stored_digest
    {
        return Ok(Vec::new());
    }
    let conversation = Uuid::parse_str(&row.get::<_, String>(3)?).map_err(|_| stale())?;
    let title: String = row.get(4)?;
    let record = |item, entry, project| History {
        source: Source {
            task_id: proposal.task_id,
            action_id: proposal.id,
            action_sha256: stored_digest.clone(),
            entry,
        },
        conversation,
        title: title.clone(),
        project,
        when: proof.observed_at,
        item,
        supporting_days: Vec::new(),
    };
    if let (
        Action::SaveWorkSession { capture },
        ExpectedOutcome::WorkSessionCaptured { snapshot_sha256 },
        [
            Evidence::WorkSessionCaptured {
                snapshot: Some(snapshot),
            },
        ],
    ) = (&proposal.action, &proof.expected, proof.evidence.as_slice())
    {
        capture.validate()?;
        if snapshot.digest()? != *snapshot_sha256 {
            return Ok(Vec::new());
        }
        return Ok(snapshot
            .items
            .iter()
            .cloned()
            .enumerate()
            .map(|(index, item)| record(item, Some(index as u16), Some(capture.project.clone())))
            .collect());
    }
    let item = match (&proposal.action, &proof.expected, proof.evidence.as_slice()) {
        (
            Action::OpenApplication { application },
            ExpectedOutcome::SignedApplication { target },
            [
                Evidence::SignedApplication {
                    target: observed,
                    process_id,
                },
            ],
        ) if target == observed && application == &target.identifier && *process_id > 0 => {
            Item::Application(target.clone())
        }
        (
            Action::OpenLocalItem { path, .. },
            ExpectedOutcome::OpenedLocalItem {
                review_digest,
                path_sha256,
            },
            [
                Evidence::OpenedLocalItem {
                    review_digest: observed_review,
                    path_sha256: observed_path,
                    process_id,
                },
            ],
        ) if review_digest == observed_review
            && path_sha256 == observed_path
            && *process_id > 0 =>
        {
            let review = Review::from_proposal(&proposal)?;
            if &review.path != path
                || crate::local_item_open::review_digest(&proposal.metadata)? != *review_digest
                || format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()))
                    != *path_sha256
                || path
                    .to_str()
                    .is_none_or(|path| crate::redaction::redact_for_persistence(path) != path)
                || crate::policy::protected_path_reason(path).is_some()
            {
                return Ok(Vec::new());
            }
            Item::Local(review.into())
        }
        (
            Action::OpenBrowserTab {
                application,
                url,
                new_window,
            },
            ExpectedOutcome::OpenedBrowserTab {
                target,
                url: expected_url,
                new_window: expected_window,
            },
            [
                Evidence::OpenedBrowserTab {
                    target: observed,
                    requested_url,
                    observed_url,
                    process_id,
                    new_tab,
                    new_window: opened_window,
                    ..
                },
            ],
        ) if target == observed
            && application == &target.identifier
            && *process_id > 0
            && *new_tab
            && new_window == expected_window
            && new_window == opened_window
            && requested_url == url
            && expected_url == url
            && crate::browser_launch::matches_destination(url, observed_url) =>
        {
            Item::Tab {
                target: target.clone(),
                url: observed_url.clone(),
            }
        }
        _ => return Ok(Vec::new()),
    };
    if item.validate().is_err() {
        return Ok(Vec::new());
    }
    Ok(vec![record(item, None, None)])
}

fn normalize(name: &str) -> String {
    name.to_lowercase()
        .split(|character: char| !character.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn project_match(records: &[History], name: &str) -> CoreResult<Uuid> {
    let query = normalize(name);
    let folder_query = query.strip_suffix(" project").unwrap_or(&query);
    let mut scores = BTreeMap::<Uuid, u8>::new();
    for row in records {
        let title = normalize(&row.title);
        let directory = match &row.item {
            Item::Local(review) if review.stamp.regular_file_bytes().is_none() => review
                .path
                .file_name()
                .and_then(|value| value.to_str())
                .map(normalize),
            _ => None,
        };
        let score = if query == title {
            3
        } else if directory
            .as_deref()
            .is_some_and(|directory| directory == query || directory == folder_query)
        {
            2
        } else if format!(" {title} ").contains(&format!(" {query} ")) {
            1
        } else {
            0
        };
        if score != 0 {
            let previous = scores.entry(row.conversation).or_default();
            *previous = (*previous).max(score);
        }
    }
    let best = scores
        .values()
        .max()
        .copied()
        .ok_or_else(|| invalid("No verified working items match that project and date."))?;
    let mut exact = scores
        .into_iter()
        .filter(|(_, score)| *score == best)
        .map(|(id, _)| id);
    let id = exact.next().expect("scored conversation");
    if exact.next().is_some() {
        return Err(invalid(
            "More than one conversation matches the project. Give the exact conversation title.",
        ));
    }
    Ok(id)
}

impl LocalStore {
    fn work_history(
        &self,
        request: &SessionRequest,
        caller: Uuid,
        cancel: &AtomicBool,
    ) -> CoreResult<Vec<History>> {
        self.with_connection(|db| Ok(query_history(db, request, caller, cancel)))?
    }
}

fn query_history(
    db: &Connection,
    request: &SessionRequest,
    caller: Uuid,
    cancel: &AtomicBool,
) -> CoreResult<Vec<History>> {
    let window = request.window()?;
    let timestamp = |date: DateTime<Utc>| date.format("%Y-%m-%dT%H:%M:%S").to_string();
    let text = format!(
        "{HISTORY_SQL}
                AND j.run_id<>?1
                AND ((?2 IS NOT NULL
                  AND substr(json_extract(j.verification_json,'$.observed_at'),1,19)>=?2
                  AND substr(json_extract(j.verification_json,'$.observed_at'),1,19)<?3)
                 OR (?2 IS NULL AND a.kind='save_work_session'
                  AND (json_extract(a.action_json,'$.proposal.metadata.work_session_project_key')=?4
                   OR json_extract(a.action_json,'$.proposal.metadata.work_session_project_key')=?6)))
                LIMIT ?5"
    );
    let mut statement = db.prepare(&text)?;
    let (from, before) = window
        .map(|(from, before)| (Some(timestamp(from)), Some(timestamp(before))))
        .unwrap_or_default();
    let mut rows = statement.query(params![
        caller.to_string(),
        from,
        before,
        request.project.as_deref().map(project_key),
        MAX_RECORDS as i64 + 1,
        request
            .project
            .as_deref()
            .filter(|_| request.usual_setup)
            .map(|name| format!("{} setup", project_key(name))),
    ])?;
    let mut found = Vec::new();
    let mut count = 0;
    while let Some(row) = rows.next()? {
        if cancel.load(Ordering::Acquire) {
            return Err(CoreError::Cancelled);
        }
        count += 1;
        if count > MAX_RECORDS {
            return Err(invalid(
                "The requested session has more verified activity than a restore can review in one run.",
            ));
        }
        found.extend(read_history(row)?.into_iter().filter(|record| {
            window.is_none_or(|(from, before)| record.when >= from && record.when < before)
        }));
    }
    if let Some(project) = &request.project {
        let requested = normalize(project);
        let key = project_key(project);
        let alternate = request.usual_setup.then(|| format!("{key} setup"));
        let saved = found
            .iter()
            .filter_map(|row| {
                let name = row.project.as_deref()?;
                let candidate = project_key(name);
                (candidate == key || alternate.as_ref() == Some(&candidate))
                    .then(|| (normalize(name) == requested, row.when, row.source.action_id))
            })
            .max();
        if let Some((_, _, action_id)) = saved {
            found.retain(|row| row.source.action_id == action_id);
        } else if request.usual_setup {
            found = usual_work_history(db, project, caller, cancel)?;
        } else if request.day.is_none() {
            return Err(invalid("No saved working session matches that project."));
        } else {
            found.retain(|row| row.project.is_none());
            let project_id = project_match(&found, project)?;
            found.retain(|row| row.conversation == project_id);
        }
    }
    found.sort_unstable_by_key(|row| {
        std::cmp::Reverse((row.when, row.source.action_id, row.source.entry))
    });
    let mut seen = BTreeSet::new();
    found.retain(|row| {
        let (kind, app, value) = row.item.key();
        seen.insert((kind.to_owned(), app.to_owned(), value.to_owned()))
    });
    found.reverse();
    Ok(found)
}

fn usual_work_history(
    db: &Connection,
    project: &str,
    caller: Uuid,
    cancel: &AtomicBool,
) -> CoreResult<Vec<History>> {
    if !crate::learning::enabled(db)? {
        return Err(invalid(
            "There is no matching saved workspace. Turn on routine learning to recall repeated work setups.",
        ));
    }
    let now = Utc::now();
    let project = project_key(project);
    let text = format!(
        "{HISTORY_SQL}
        AND j.run_id<>?1 AND a.kind<>'save_work_session'
        AND (c.title=?2 COLLATE NOCASE OR c.title=?3 COLLATE NOCASE)
        AND substr(json_extract(j.verification_json,'$.observed_at'),1,19)>=?4
        AND substr(json_extract(j.verification_json,'$.observed_at'),1,19)<=?5
        AND json_type(a.action_json,'$.proposal.metadata.work_session_source_v1') IS NULL
        LIMIT ?6"
    );
    let timestamp = |time: DateTime<Utc>| time.format("%Y-%m-%dT%H:%M:%S").to_string();
    let mut statement = db.prepare(&text)?;
    let mut rows = statement.query(params![
        caller.to_string(),
        project,
        format!("{project} project"),
        timestamp(now - TimeDelta::days(45)),
        timestamp(now),
        MAX_RECORDS as i64 + 1
    ])?;
    let mut history = Vec::new();
    let mut examined = 0;
    while let Some(row) = rows.next()? {
        if cancel.load(Ordering::Acquire) {
            return Err(CoreError::Cancelled);
        }
        examined += 1;
        if examined > MAX_RECORDS {
            return Err(invalid(
                "Recent verified work is too large to establish one setup. Save a named workspace.",
            ));
        }
        history.extend(
            read_history(row)?
                .into_iter()
                .filter(|record| record.when <= now),
        );
    }
    pick_repeated_setup(history)
}

fn setup_identity(item: &Item) -> String {
    let (kind, application, value) = item.key();
    let local_id = match item {
        Item::Local(review) => review.stamp.identity_key(),
        _ => String::new(),
    };
    let target = item.destination();
    // All operands come from the validated historical record. JSON delimits
    // the components so a space or punctuation in a destination is literal.
    json!([
        kind,
        application,
        value,
        target.bundle_path,
        target.signer,
        local_id
    ])
    .to_string()
}

fn pick_repeated_setup(history: Vec<History>) -> CoreResult<Vec<History>> {
    let conversations = history
        .iter()
        .map(|row| row.conversation)
        .collect::<BTreeSet<_>>();
    if conversations.len() > 1 {
        return Err(invalid(
            "More than one chat matches that setup. Save the intended workspace under a unique name.",
        ));
    }
    let mut by_day: BTreeMap<NaiveDate, BTreeMap<String, History>> = BTreeMap::new();
    for row in history {
        let day = row.when.with_timezone(&Local).date_naive();
        let records = by_day.entry(day).or_default();
        let key = setup_identity(&row.item);
        if records.get(&key).is_none_or(|current| {
            (current.when, current.source.action_id) < (row.when, row.source.action_id)
        }) {
            records.insert(key, row);
        }
    }
    let mut patterns = BTreeMap::<Vec<String>, Vec<Vec<History>>>::new();
    for (_, records) in by_day {
        if records.len() <= MAX_ITEMS {
            let pattern = records.keys().cloned().collect();
            patterns
                .entry(pattern)
                .or_default()
                .push(records.into_values().collect());
        }
    }
    let needed = crate::learning::MIN_RUNS as usize;
    let mut ranked = patterns
        .into_values()
        .filter(|days| days.len() >= needed)
        .collect::<Vec<_>>();
    ranked.sort_unstable_by_key(|days| std::cmp::Reverse(days.len()));
    if ranked.is_empty() {
        return Err(invalid(
            "A usual setup needs the same verified destinations on three separate days, or a named workspace save.",
        ));
    }
    if ranked
        .get(1)
        .is_some_and(|other| other.len() == ranked[0].len())
    {
        return Err(invalid(
            "Two repeated setups share this name. Save the intended workspace under a unique name.",
        ));
    }
    let mut winning = ranked.swap_remove(0);
    let mut latest = winning.pop().expect("repeated workspace has matching days");
    for (index, row) in latest.iter_mut().enumerate() {
        row.supporting_days = winning
            .iter()
            .rev()
            .take(needed - 1)
            .map(|day| day[index].source.clone())
            .collect();
    }
    latest.sort_unstable_by_key(|record| (record.when, record.source.action_id));
    Ok(latest)
}

pub(crate) fn project_key(name: &str) -> String {
    let normalized = normalize(name);
    normalized
        .strip_suffix(" project")
        .unwrap_or(&normalized)
        .to_owned()
}

fn member(proposal: &ActionProposal) -> CoreResult<Option<Member>> {
    let Some(wire) = proposal.metadata.get(MEMBER) else {
        return Ok(None);
    };
    let value: Member = serde_json::from_str(wire)?;
    if matches!(
        proposal.action,
        Action::OpenApplication { .. }
            | Action::OpenLocalItem { .. }
            | Action::OpenBrowserTab { .. }
    ) && value.source.task_id != proposal.task_id
        && !value.source.task_id.is_nil()
        && !value.source.action_id.is_nil()
        && value.skipped <= MAX_RECORDS as u32
        && crate::features::valid_lower_hex_digest(&value.source.action_sha256)
        && (value.supporting_days.is_empty()
            || value.supporting_days.len() + 1 == crate::learning::MIN_RUNS as usize)
    {
        Ok(Some(value))
    } else {
        Err(stale())
    }
}

pub(crate) fn historical_tab(proposal: &ActionProposal) -> bool {
    matches!(proposal.action, Action::OpenBrowserTab { .. })
        && proposal.metadata.contains_key(MEMBER)
}

pub(crate) fn includes_member(task: &Task, action_id: Uuid) -> bool {
    task.actions
        .get(&action_id)
        .is_some_and(|state| state.proposal.metadata.contains_key(MEMBER))
}

/// Verify that the prepared ordinary action still uses the approved historical
/// resource. This SQL check also runs within the broker dispatch transaction.
pub(crate) fn verify_source(db: &Connection, proposal: &ActionProposal) -> CoreResult<()> {
    let Some(member) = member(proposal)? else {
        return Ok(());
    };
    let historical = history_source(db, &member.source)?;
    if historical.when.with_timezone(&Local).date_naive() != member.day
        || historical.item.action() != proposal.action
    {
        return Err(stale());
    }
    if !member.supporting_days.is_empty() {
        if !crate::learning::enabled(db)? {
            return Err(stale());
        }
        let mut days = BTreeSet::from([member.day]);
        let identity = setup_identity(&historical.item);
        for source in &member.supporting_days {
            let previous = history_source(db, source)?;
            if previous.conversation != historical.conversation
                || previous.when >= historical.when
                || previous.project.is_some()
                || setup_identity(&previous.item) != identity
                || !days.insert(previous.when.with_timezone(&Local).date_naive())
            {
                return Err(stale());
            }
        }
    }
    let target = if matches!(proposal.action, Action::OpenLocalItem { .. }) {
        let current = Review::from_proposal(proposal)?;
        if let Item::Local(previous) = &historical.item
            && (current.stamp.identity_key() != previous.stamp.identity_key()
                || previous.directory_id.is_some() && current.directory_id != previous.directory_id)
        {
            return Err(stale());
        }
        current.application
    } else {
        ApplicationTarget::from_proposal(proposal)?
    };
    if !historical.item.same_destination(&target) {
        return Err(stale());
    }
    Ok(())
}

fn history_source(db: &Connection, source: &Source) -> CoreResult<History> {
    let text = format!("{HISTORY_SQL} AND j.run_id=?1 AND j.action_id=?2");
    let mut query = db.prepare(&text)?;
    let mut rows = query.query(params![
        source.task_id.to_string(),
        source.action_id.to_string()
    ])?;
    let row = rows.next()?.ok_or_else(stale)?;
    read_history(row)?
        .into_iter()
        .find(|entry| entry.source == *source)
        .ok_or_else(stale)
}

pub(crate) async fn verify_prepared(
    store: &LocalStore,
    proposal: &ActionProposal,
) -> CoreResult<()> {
    if !proposal.metadata.contains_key(MEMBER) {
        return Ok(());
    }
    let store = store.clone();
    let proposal = proposal.clone();
    bounded_read(move |_| store.with_connection(|db| Ok(verify_source(db, &proposal)))?).await
}

/// Ground relative dates in the time the original request arrived. Explicit
/// date and project fields remain usable through the generic tool schema.
pub(crate) fn requested(task: &Task) -> Option<Action> {
    if !foreground_request(task) {
        return None;
    }
    let normalized = crate::share_reference::unquoted_text(&task.request);
    let words = normalized
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    if words.iter().any(|word| {
        matches!(
            *word,
            "not" | "don" | "dont" | "except" | "unless" | "instead" | "without" | "only"
        )
    }) {
        return None;
    }
    if let Some(project) = setup_name(&task.request) {
        let session = SessionRequest {
            day: None,
            project: Some(project),
            usual_setup: true,
        };
        session.validate().ok()?;
        return Some(Action::RestoreWorkSession { session });
    }
    let clauses = normalized
        .split(['.', '?', '!', '\n'])
        .filter_map(restore_clause)
        .collect::<Vec<_>>();
    let [clause] = clauses.as_slice() else {
        return None;
    };
    let today = task.created_at.with_timezone(&Local).date_naive();
    let mut dates = clause
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .filter_map(|part| match part {
            "yesterday" => today.pred_opt(),
            "today" => Some(today),
            value if value.len() == 10 => value.parse::<NaiveDate>().ok(),
            _ => None,
        });
    let day = dates.next();
    if dates.any(|other| Some(other) != day) || day.is_some_and(|day| day > today) {
        return None;
    }
    if day.is_none()
        && words.iter().any(|word| {
            matches!(
                *word,
                "tomorrow" | "next" | "last" | "ago" | "yesterday" | "today"
            )
        })
    {
        return None;
    }
    let project = requested_project(&task.request, &normalized, clause)?;
    let session = SessionRequest {
        day,
        project,
        usual_setup: false,
    };
    session.validate().ok()?;
    Some(Action::RestoreWorkSession { session })
}

pub(crate) fn setup_name(request: &str) -> Option<String> {
    let request = crate::share_reference::unquoted_text(request);
    let text = crate::intent::strip_request_preamble(&request)
        .trim_end_matches(['?', '!', '.'])
        .trim_end();
    let (verb, target) = text.split_once(char::is_whitespace)?;
    if !matches!(verb, "open" | "reopen" | "restore") {
        return None;
    }
    let target = target
        .trim_start()
        .strip_prefix("my ")?
        .strip_suffix(" setup")?;
    let name = target.strip_prefix("usual ").unwrap_or(target);
    project_name(name)
}

pub(crate) fn starting_setup_name(request: &str) -> Option<String> {
    let request = crate::share_reference::unquoted_text(request);
    let text = crate::intent::strip_request_preamble(&request)
        .trim_end_matches(['?', '!', '.'])
        .trim_end();
    let subject = [
        "i'm starting my ",
        "i’m starting my ",
        "i am starting my ",
        "i'm beginning my ",
        "i am beginning my ",
    ]
    .into_iter()
    .find_map(|prefix| text.strip_prefix(prefix))?;
    project_name(subject.strip_suffix(" session")?)
}

pub(crate) async fn suggest_setup(
    store: LocalStore,
    name: String,
) -> CoreResult<Option<crate::learning::ContextualRoutineSuggestion>> {
    bounded_read(move |cancel| {
        store.with_connection(|db| {
            Ok((|| {
                if !crate::learning::enabled(db)? {
                    return Ok(None);
                }
                let session = SessionRequest {
                    day: None,
                    project: Some(name.clone()),
                    usual_setup: true,
                };
                let records = match query_history(db, &session, Uuid::nil(), cancel) {
                    Ok(records) if !records.is_empty() && records.len() <= MAX_ITEMS => records,
                    Ok(_) | Err(CoreError::InvalidAction(_)) => return Ok(None),
                    Err(error) => return Err(error),
                };
                let count = records.len();
                let source = if records[0].supporting_days.is_empty() {
                    "saved"
                } else {
                    "usual"
                };
                let detail = format!(
                    "Found {} recorded {} for your {source} {name} setup.",
                    count,
                    if count == 1 {
                        "destination"
                    } else {
                        "destinations"
                    }
                );
                Ok(Some(crate::learning::ContextualRoutineSuggestion {
                    requests: vec![format!("Open my {name} setup.")],
                    detail,
                }))
            })())
        })?
    })
    .await
}

fn foreground_request(task: &Task) -> bool {
    !task.background
        && !task.workflow_run
        && !task.is_setup_check()
        && task.model_connection_check.is_none()
}

fn restore_clause(raw: &str) -> Option<&str> {
    let mut clause = raw.trim();
    for prefix in [
        "hey sage,",
        "sage,",
        "can you ",
        "could you ",
        "would you ",
        "please ",
    ] {
        if let Some(rest) = clause.strip_prefix(prefix) {
            clause = rest.trim_start();
        }
    }
    let (verb, subject) = clause.split_once(char::is_whitespace)?;
    let words = subject
        .split(|ch: char| !ch.is_alphanumeric())
        .collect::<Vec<_>>();
    let recognized = match verb {
        "open" => {
            words.contains(&"everything")
                && ["was using", "were using", "i used", "we used", "had open"]
                    .iter()
                    .any(|phrase| subject.contains(phrase))
                || subject.contains("work session")
                || subject.contains("working session")
        }
        "restore" | "resume" | "reopen" => words
            .iter()
            .any(|word| matches!(*word, "workspace" | "session" | "project" | "everything")),
        _ => false,
    };
    recognized.then_some(clause)
}

fn requested_project(request: &str, normalized: &str, clause: &str) -> Option<Option<String>> {
    if let Some((_, tail)) = clause.split_once(" for ") {
        let (name, after) = tail.rsplit_once([' ', '\t']).unwrap_or((tail, ""));
        let name =
            if matches!(after, "yesterday" | "today") || after.parse::<NaiveDate>().is_ok() {
                let name = name.trim_end();
                name.strip_suffix(" on")
                    .or_else(|| name.strip_suffix(" from"))
                    .unwrap_or(name)
            } else {
                tail
            }
            .trim();
        if name == "quoted_text" {
            let original = request.replace(['“', '”', '`'], "\"");
            let lowercase = original.to_ascii_lowercase();
            let mut titles = lowercase.match_indices(" for ").filter_map(|(index, _)| {
                crate::intent::quoted_literal(original[index + 5..].trim()).map(|(title, _)| title)
            });
            let title = titles.next()?;
            return titles.next().is_none().then(|| Some(title.to_owned()));
        }
        return project_name(name.strip_prefix("project ").unwrap_or(name)).map(Some);
    }
    let mut mentions = normalized
        .match_indices(" project")
        .filter_map(|(end, prefix)| {
            let rest = &normalized[end + prefix.len()..];
            if rest.starts_with(char::is_alphanumeric) {
                return None;
            }
            let before = &normalized[..end];
            let start = ["my ", "the "]
                .into_iter()
                .filter_map(|word| {
                    before
                        .rmatch_indices(word)
                        .find(|(index, _)| {
                            *index == 0 || before[..*index].ends_with(char::is_whitespace)
                        })
                        .map(|(index, _)| index + word.len())
                })
                .max()?;
            project_name(&normalized[start..end]).map(|name| format!("{name} project"))
        });
    if let Some(name) = mentions.next() {
        return mentions.all(|next| next == name).then_some(Some(name));
    }
    // Leave project language with uncertain boundaries to the planner.
    (!normalized
        .split(|ch: char| !ch.is_alphanumeric())
        .any(|word| word == "project"))
    .then_some(None)
}

fn project_name(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty()
        || name.len() > 70
        || matches!(
            name,
            "project" | "the project" | "my project" | "this project" | "that project"
        )
        || !name
            .chars()
            .all(|ch| ch.is_alphanumeric() || ch.is_whitespace() || matches!(ch, '-' | '_' | '.'))
        || name
            .split_whitespace()
            .any(|word| matches!(word, "and" | "or" | "for" | "quoted_text"))
    {
        return None;
    }
    Some(name.to_owned())
}

/// A restore is an authority-free compiler input. The resulting local opens
/// and browser operations go through the same approval and verification path
/// as an independently proposed operation.
pub(crate) async fn expand(
    graph: &mut ActionGraph,
    task: &Task,
    store: &LocalStore,
    core: &SageCore,
) -> CoreResult<()> {
    if !graph
        .nodes
        .iter()
        .any(|node| matches!(node.proposal.action, Action::RestoreWorkSession { .. }))
    {
        return Ok(());
    }
    let [template] = graph.nodes.as_slice() else {
        return Err(invalid("Restore one working session in a separate plan."));
    };
    let Action::RestoreWorkSession { session } = &template.proposal.action else {
        unreachable!()
    };
    core.enforce_interaction_mode(&template.proposal.action)?;
    if !foreground_request(task) {
        return Err(invalid(
            "Restore a recorded working session from a foreground request.",
        ));
    }
    if !template.depends_on.is_empty()
        || task
            .current_actions()
            .any(|(_, state)| !matches!(state.proposal.action, Action::AskUser { .. }))
    {
        return Err(invalid("Restore a working session in a separate request."));
    }
    session.validate()?;
    if (session.usual_setup || setup_name(&task.request).is_some())
        && requested(task).as_ref() != Some(&template.proposal.action)
    {
        return Err(invalid(
            "The proposed setup does not match the requested name.",
        ));
    }
    if session
        .day
        .is_some_and(|day| day > task.created_at.with_timezone(&Local).date_naive())
    {
        return Err(invalid("Choose a local date with recorded activity."));
    }
    let history = {
        let store = store.clone();
        let session = session.clone();
        let task_id = task.id;
        bounded_read(move |cancel| store.work_history(&session, task_id, cancel)).await?
    };
    if history.is_empty() {
        return Err(invalid(
            "Sage has no verified applications, local items or tabs to restore for that date.",
        ));
    }
    if history.len() > MAX_ITEMS {
        return Err(invalid(
            "The selection has more than 24 recorded destinations.",
        ));
    }
    let day = session
        .day
        .unwrap_or_else(|| history[0].when.with_timezone(&Local).date_naive());
    let availability = core.current_availability().await;
    if !availability.accessibility {
        return Err(CoreError::ExecutorUnavailable(
            "Connect the native Sage client to restore this working session.".into(),
        ));
    }
    let mut signed = BTreeMap::<String, Option<ApplicationTarget>>::new();
    let mut selected = Vec::new();
    let mut skipped = 0;
    for row in history {
        if matches!(row.item, Item::Local(_)) && !availability.local_item_opening
            || matches!(row.item, Item::Tab { .. }) && !availability.browser_tab_opening
        {
            skipped += 1;
            continue;
        }
        let identifier = &row.item.destination().identifier;
        let current = if let Some(known) = signed.get(identifier) {
            known.clone()
        } else {
            let current = core
                .prepared_application(identifier)
                .await
                .ok()
                .filter(|target| target.identifier == *identifier);
            signed.insert(identifier.clone(), current.clone());
            current
        };
        if !current.is_some_and(|identity| row.item.same_destination(&identity)) {
            skipped += 1;
            continue;
        }
        let row = bounded_read(move |_| {
            if row.item.available_file().is_ok() {
                Ok(Some(row))
            } else {
                Ok(None)
            }
        })
        .await?;
        if let Some(row) = row {
            selected.push(row);
        } else {
            skipped += 1;
        }
    }
    if selected.is_empty() {
        return Err(CoreError::ExecutorUnavailable(
            "The working session was found, but its recorded destinations are currently unavailable.".into(),
        ));
    }
    let mut nodes = Vec::with_capacity(selected.len());
    let mut previous = None;
    for row in selected {
        let mut proposal = template.proposal.clone();
        proposal.id = previous.map_or(template.proposal.id, |_| Uuid::new_v4());
        proposal.action = row.item.action();
        proposal.metadata.insert(
            MEMBER.into(),
            serde_json::to_string(&Member {
                source: row.source,
                day,
                skipped,
                supporting_days: row.supporting_days,
            })?,
        );
        let id = proposal.id;
        nodes.push(ActionNode {
            proposal,
            depends_on: previous.into_iter().collect(),
        });
        previous = Some(id);
    }
    graph.nodes = nodes;
    graph.validate(task.id).map_err(CoreError::InvalidAction)
}

pub(crate) fn completion(task: &Task) -> CoreResult<Option<crate::finalization::Finish>> {
    use crate::finalization::Finish;
    let mut counts = [0_usize; 3];
    let mut unavailable = 0;
    let mut day = None;
    let mut repeated = false;
    for (_, state) in task.current_actions() {
        let Some(bound) = member(&state.proposal)? else {
            continue;
        };
        if state.status != ActionStatus::Succeeded {
            return Ok(None);
        }
        counts[match state.proposal.action {
            Action::OpenApplication { .. } => 0,
            Action::OpenLocalItem { .. } => 1,
            Action::OpenBrowserTab { .. } => 2,
            _ => unreachable!(),
        }] += 1;
        unavailable = bound.skipped;
        day = Some(bound.day);
        repeated |= !bound.supporting_days.is_empty();
    }
    let Some(day) = day else { return Ok(None) };
    let items = counts
        .into_iter()
        .zip([
            ("application", "applications"),
            ("local item", "local items"),
            ("browser tab", "browser tabs"),
        ])
        .filter(|(count, _)| *count != 0)
        .map(|(count, (one, many))| format!("{count} {}", if count == 1 { one } else { many }))
        .collect::<Vec<_>>()
        .join(", ");
    let summary = if repeated {
        format!("Reopened {items} from your usual setup.")
    } else {
        format!("Reopened {items} from {day}.")
    };
    Ok(Some(match unavailable {
        0 => Finish::Answer(summary),
        1 => Finish::Incomplete(format!(
            "{summary} One recorded destination was unavailable."
        )),
        _ => Finish::Incomplete(format!(
            "{summary} {unavailable} recorded destinations were unavailable."
        )),
    }))
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}

fn stale() -> CoreError {
    CoreError::VerificationFailed(
        "The recorded workspace source or its prepared destination changed.".into(),
    )
}

#[cfg(all(test, target_os = "macos"))]
#[path = "session_restore_tests.rs"]
mod tests;
