//! Read verified file mutations from the encrypted journal without reopening files.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeDelta, TimeZone, Utc};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    CoreError, CoreResult,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    contracts::{FileIdentity, Verdict, VerificationRecord},
    domain::{
        Action, ActionProposal, ActionState, ActionStatus, Condition, ExecutionDomain,
        ExpectedOutcome, Provenance, ProvenanceSource, Task, TaskStatus,
    },
    execution::{ExecutionReceipt, io::bounded_read},
    observation::{Evidence, Observation},
    storage::LocalStore,
};

pub(crate) const TOOL: &str = "inspect_file_activity";
pub(crate) const RESOURCE: &str = "file_activity";
pub(crate) const FEATURE: &str = "file_activity_v1";
pub(crate) const DESCRIPTION: &str = "Read the verified Sage file operations for the supplied time range. The exact scope is already supplied.";
const GROUNDED: &str = "explicit_file_activity_scope";
const PAGE_ROWS: usize = 16;
const MAX_SCAN: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Write,
    CreateFile,
    Copy,
    Move,
    Rename,
    Delete,
    CreateFolder,
    Generate,
}

impl Operation {
    fn includes(self, kind: Self) -> bool {
        self == kind
            || matches!(
                (self, kind),
                (Self::Write, Self::CreateFile)
                    | (Self::Move, Self::Rename)
                    | (Self::CreateFile, Self::Copy | Self::Generate)
            )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub from: DateTime<Utc>,
    pub before: DateTime<Utc>,
    pub operation: Option<Operation>,
    pub folder: Option<PathBuf>,
}

impl Query {
    pub(crate) fn validate(&self) -> CoreResult<()> {
        if self.before <= self.from
            || !(1..=9999).contains(&self.from.year())
            || !(1..=9999).contains(&self.before.year())
        {
            return Err(invalid(
                "Give a valid start and end for the file activity report.",
            ));
        }
        if let Some(folder) = &self.folder {
            crate::resources::validate_file_path(folder)?;
            if !safe_path(folder) {
                return Err(invalid("Give a visible local folder for file activity."));
            }
        }
        Ok(())
    }

    pub(crate) fn digest(&self) -> CoreResult<String> {
        self.validate()?;
        digest(self)
    }

    pub(crate) fn schema() -> Value {
        json!({"type":"object","additionalProperties":false,"properties":{
            "from":{"type":"string","format":"date-time","minLength":20,"maxLength":40,"description":"Start of the requested window, inclusive, with its offset."},
            "before":{"type":"string","format":"date-time","minLength":20,"maxLength":40,"description":"End of the requested window, exclusive, with its offset. Use the current time for an ongoing period."},
            "operation":{"anyOf":[{"type":"string","enum":["write","create_file","copy","move","rename","delete","create_folder","generate"]},{"type":"null"}],"description":"Use null for all verified file changes."},
            "folder":{"type":["string","null"],"minLength":1,"maxLength":4096,"description":"Use the explicitly requested absolute folder or null for the full time range."}
        },"required":["from","before","operation","folder"]})
    }
}

fn history_clause(text: &str) -> Option<String> {
    let plain = crate::share_reference::unquoted_text(text);
    let mut clause = plain.trim();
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
    let words: Vec<_> = clause
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let has = |choices: &[&str]| words.iter().any(|word| choices.contains(word));
    if !words.first().is_some_and(|word| {
        ["what", "which", "show", "list", "review", "read", "tell"].contains(word)
    }) || !has(&[
        "file",
        "files",
        "folder",
        "folders",
        "document",
        "documents",
    ]) || !has(&[
        "activity",
        "history",
        "changed",
        "change",
        "changes",
        "modified",
        "modify",
        "written",
        "write",
        "wrote",
        "overwrite",
        "overwrote",
        "created",
        "create",
        "copied",
        "copy",
        "moved",
        "move",
        "renamed",
        "rename",
        "deleted",
        "delete",
        "remove",
        "removed",
        "generated",
        "generate",
        "exported",
        "export",
    ]) || !has(&["you", "sage", "activity", "history", "your"])
        || has(&[
            "not", "dont", "don", "instead", "should", "would", "will", "could",
        ])
    {
        return None;
    }
    Some(clause.to_owned())
}

/// Relative operands are bound to the request's original wall clock.
pub(crate) fn requested(task: &Task) -> Option<Action> {
    if task.background || task.workflow_run || task.is_setup_check() {
        return None;
    }
    let clause = history_clause(&task.request)?.replace("in the last ", "last ");
    let words: Vec<_> = clause
        .split(|ch: char| !ch.is_alphanumeric() && ch != '-')
        .filter(|word| !word.is_empty())
        .collect();
    if words.iter().any(|word| {
        matches!(
            *word,
            "in" | "inside"
                | "and"
                | "also"
                | "then"
                | "how"
                | "under"
                | "within"
                | "only"
                | "except"
                | "between"
                | "from"
                | "to"
                | "named"
                | "called"
                | "before"
                | "after"
                | "since"
                | "quoted_text"
                | "tomorrow"
                | "week"
                | "month"
                | "year"
                | "without"
        )
    }) {
        return None;
    }
    let now = task.created_at;
    let local_day = now.with_timezone(&Local).date_naive();
    let operation = explicit_operation(&words)?;
    let relative = words.windows(3).find_map(|parts| {
        if parts[0] != "last" {
            return None;
        }
        let units: i64 = parts[1].parse().ok()?;
        if !(1..=720).contains(&units) {
            return None;
        }
        match parts[2] {
            "hour" | "hours" => TimeDelta::try_hours(units),
            "minute" | "minutes" => TimeDelta::try_minutes(units),
            _ => None,
        }
    });
    let from;
    let before;
    if let Some(delta) = relative {
        if words.iter().any(|word| {
            matches!(
                *word,
                "today" | "yesterday" | "morning" | "afternoon" | "evening"
            )
        }) {
            return None;
        }
        from = now.checked_sub_signed(delta)?;
        before = now;
    } else {
        if words.contains(&"last") {
            return None;
        }
        let spans: Vec<_> = words
            .iter()
            .filter_map(|word| match *word {
                "morning" => Some((0, 12)),
                "afternoon" => Some((12, 18)),
                "evening" => Some((18, 24)),
                _ => None,
            })
            .collect();
        let hours = match spans.as_slice() {
            [] => (0, 24),
            [span] => *span,
            _ => return None,
        };
        let dates: Vec<_> = words
            .iter()
            .filter_map(|word| match *word {
                "today" => Some(local_day),
                "yesterday" => local_day.pred_opt(),
                value if value.len() == 10 => value.parse::<NaiveDate>().ok(),
                _ => None,
            })
            .collect();
        let day = match dates.as_slice() {
            [] if !spans.is_empty() => local_day,
            [date] => *date,
            _ => return None,
        };
        let at = |hour| {
            let (day, hour) = if hour == 24 {
                (day.succ_opt()?, 0)
            } else {
                (day, hour)
            };
            Local
                .from_local_datetime(&day.and_hms_opt(hour, 0, 0)?)
                .earliest()
                .map(|time| time.with_timezone(&Utc))
        };
        from = at(hours.0)?;
        before = at(hours.1)?.min(now);
    }
    let activity = Query {
        from,
        before,
        operation,
        folder: None,
    };
    activity.validate().ok()?;
    Some(Action::InspectFileActivity { activity })
}

fn explicit_operation(words: &[&str]) -> Option<Option<Operation>> {
    let contains = |choices: &[&str]| words.iter().any(|word| choices.contains(word));
    let selected: Vec<_> = [
        (
            Operation::Write,
            contains(&["write", "wrote", "written", "overwrite", "overwrote"]),
        ),
        (Operation::Copy, contains(&["copy", "copied"])),
        (Operation::Move, contains(&["move", "moved"])),
        (Operation::Rename, contains(&["rename", "renamed"])),
        (
            Operation::Delete,
            contains(&["delete", "deleted", "remove", "removed"]),
        ),
        (
            Operation::CreateFolder,
            contains(&["create", "created"])
                && contains(&["folder", "folders"])
                && !contains(&["file", "files", "documents"]),
        ),
        (
            Operation::CreateFile,
            contains(&["create", "created"]) && !contains(&["folder", "folders"]),
        ),
        (
            Operation::Generate,
            contains(&["generate", "generated", "export", "exported"]),
        ),
    ]
    .into_iter()
    .filter_map(|(kind, included)| included.then_some(kind))
    .collect();
    match selected.as_slice() {
        [] => Some(None),
        [only] => Some(Some(*only)),
        _ => None,
    }
}

pub(crate) fn bind(task: &Task, proposal: &mut ActionProposal) -> CoreResult<()> {
    proposal.metadata.remove(GROUNDED);
    let query = operand(proposal)?;
    if task.background
        || task.workflow_run
        || task.is_setup_check()
        || history_clause(&task.request).is_none()
        || query.before > task.created_at
    {
        return Err(CoreError::PermissionRequired(
            "Request past Sage file activity with its time range in a foreground chat.".into(),
        ));
    }
    if task.current_actions().any(|(id, state)| {
        *id != proposal.id && !matches!(state.proposal.action, Action::AskUser { .. })
    }) {
        return Err(invalid("Request a file activity report on its own."));
    }
    if let Some(bound) = requested(task) {
        if bound != proposal.action {
            return Err(invalid(
                "The proposed activity scope differs from the request.",
            ));
        }
        proposal.metadata.insert(GROUNDED.into(), query.digest()?);
    }
    Ok(())
}

pub(crate) fn explicitly_scoped(proposal: &ActionProposal) -> bool {
    operand(proposal)
        .and_then(Query::digest)
        .is_ok_and(|digest| proposal.metadata.get(GROUNDED) == Some(&digest))
}

fn operand(proposal: &ActionProposal) -> CoreResult<&Query> {
    let Action::InspectFileActivity { activity } = &proposal.action else {
        return Err(invalid("Expected a file activity query."));
    };
    activity.validate()?;
    Ok(activity)
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    let query = operand(proposal)?;
    let operation = query
        .operation
        .map(|kind| match kind {
            Operation::Write => "writes",
            Operation::CreateFile => "file creation",
            Operation::Copy => "copies",
            Operation::Move => "moves and renames",
            Operation::Rename => "renames",
            Operation::Delete => "deletions",
            Operation::CreateFolder => "folder creation",
            Operation::Generate => "generated files",
        })
        .unwrap_or("all verified file changes");
    Ok(format!(
        "Read {operation} from {} to {}{}.",
        query
            .from
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M %:z"),
        query
            .before
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M %:z"),
        query
            .folder
            .as_ref()
            .map(|path| format!(" in {}", path.display()))
            .unwrap_or_default()
    ))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    query_sha256: String,
    time: String,
    action: Uuid,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Entry {
    pub run: Uuid,
    pub action: Uuid,
    pub when: DateTime<Utc>,
    pub label: &'static str,
    pub source: Option<PathBuf>,
    pub path: PathBuf,
    pub undone: bool,
    pub undo: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct Page {
    pub from: DateTime<Utc>,
    pub before: DateTime<Utc>,
    pub entries: Vec<Entry>,
    pub next: Option<String>,
}

// All stored DateTime<Utc> verification records use UTC. Normalize the
// fractional field to nine digits so ordering and page fences agree.
const CHANGES_SQL: &str = "
WITH candidates AS (
 SELECT t.id AS run_id,t.status AS status,a.id AS action_id,
        a.action_json,j.action_digest,j.verification_json,
        json_extract(j.verification_json,'$.observed_at') AS observed,
        COALESCE(json_extract(t.task_json,'$.control_scope_id'),t.id) AS scope,
        EXISTS(SELECT 1 FROM undo_journal u WHERE u.action_id=a.id AND u.task_id=t.id AND u.phase='verified') AS undone
 FROM action_journal j JOIN actions a ON a.id=j.action_id AND a.task_id=j.run_id
 JOIN tasks t ON t.id=j.run_id
 WHERE j.state='confirmed' AND a.status='succeeded'
 AND a.kind IN ('write_file','copy_file','move_file','delete_file','create_folder','download_file',
   'compose_image_pdf','merge_pdf_documents','export_pdf_tables','review_document_collection')
 AND NOT EXISTS(SELECT 1 FROM retired_task_data r WHERE r.task_id=t.id)
 AND NOT EXISTS(SELECT 1 FROM conversation_tasks c JOIN excluded_context_messages x USING(message_id) WHERE c.task_id=t.id)
 AND NOT EXISTS(SELECT 1 FROM json_each(t.task_json,'$.intent.retired') x WHERE x.value=a.id)
), ordered AS (
 SELECT *, substr(observed,1,19) || '.' ||
 CASE WHEN substr(observed,20,1)='.' THEN substr(replace(replace(substr(observed,21),'Z',''),'+00:00','') || '000000000',1,9)
 ELSE '000000000' END AS time
 FROM candidates
 WHERE substr(observed,1,19)>=substr(?1,1,19) AND substr(observed,1,19)<=substr(?2,1,19)
)
SELECT action_json,action_digest,verification_json,time,action_id,run_id,status,scope,undone
FROM ordered
WHERE time>=?1 AND time<?2 AND (?3 IS NULL OR time<?3 OR (time=?3 AND action_id<?4))
ORDER BY time DESC,action_id DESC LIMIT ?5";

fn key(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:%M:%S%.9f").to_string()
}

fn query_page(
    db: &Connection,
    query: &Query,
    cursor: Option<&str>,
    with_undo: bool,
    cancel: &AtomicBool,
) -> CoreResult<Page> {
    let query_sha256 = query.digest()?;
    let cursor = cursor
        .map(|text| {
            if text.len() > 256 {
                return Err(invalid("The activity page cursor is invalid."));
            }
            let cursor: Cursor = serde_json::from_str(text)
                .map_err(|_| invalid("The activity page cursor is invalid."))?;
            if cursor.query_sha256 != query_sha256
                || cursor.action.is_nil()
                || cursor.time.as_str() < key(query.from).as_str()
                || cursor.time.as_str() >= key(query.before).as_str()
            {
                return Err(invalid(
                    "The next page must use its original activity scope.",
                ));
            }
            Ok(cursor)
        })
        .transpose()?;
    let mut query_rows = db.prepare(CHANGES_SQL)?;
    let mut rows = query_rows.query(params![
        key(query.from),
        key(query.before),
        cursor.as_ref().map(|value| &value.time),
        cursor.as_ref().map(|value| value.action.to_string()),
        MAX_SCAN as i64 + 1
    ])?;
    let mut entries = Vec::with_capacity(PAGE_ROWS);
    let mut last_scanned = None;
    let mut next = None;
    let mut scanned = 0;
    while let Some(row) = rows.next()? {
        if cancel.load(Ordering::Acquire) {
            return Err(CoreError::Cancelled);
        }
        if scanned == MAX_SCAN {
            next = last_scanned;
            break;
        }
        scanned += 1;
        if let Some(entry) = entry(row, query)? {
            if entries.len() == PAGE_ROWS {
                next = last_scanned;
                break;
            }
            let undo = if with_undo {
                undo_state(db, row, &entry)?
            } else {
                String::new()
            };
            entries.push(Entry { undo, ..entry });
        }
        let text: String = row.get(4)?;
        let action = Uuid::parse_str(&text)
            .map_err(|_| invalid("The journal contains an invalid action identifier."))?;
        last_scanned = Some(Cursor {
            query_sha256: query_sha256.clone(),
            time: row.get(3)?,
            action,
        });
    }
    Ok(Page {
        from: query.from,
        before: query.before,
        entries,
        next: next
            .map(|value| serde_json::to_string(&value))
            .transpose()?,
    })
}

fn undo_state(db: &Connection, row: &Row<'_>, entry: &Entry) -> CoreResult<String> {
    let status: TaskStatus = serde_json::from_value(Value::String(row.get(6)?))?;
    if entry.undone || status.is_active() {
        return Ok(String::new());
    }
    let scope: String = row.get(7)?;
    let scope_busy: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM tasks
        WHERE COALESCE(json_extract(task_json,'$.control_scope_id'),id)=?1
          AND status IN ('pending','planning','running','waiting_for_approval','waiting_for_user','paused'))", [scope], |row| row.get(0))?;
    if scope_busy || crate::undo::available_undo(db, entry.run)? != Some(entry.action) {
        return Ok(String::new());
    }
    let phase: Option<String> = db
        .query_row(
            "SELECT phase FROM undo_journal WHERE task_id=?1 AND action_id=?2",
            params![entry.run.to_string(), entry.action.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(phase.unwrap_or_else(|| "available".into()))
}

fn matched_record(
    action: &ActionState,
    proof: &VerificationRecord,
    stored_digest: &str,
) -> CoreResult<bool> {
    let proposal = &action.proposal;
    if action.status != ActionStatus::Succeeded
        || proof.verdict != Verdict::Confirmed
        || proof.run_id != proposal.task_id
        || proof.action_id != proposal.id
        || proof.target != proposal.target_resource
        || proof.expected != proposal.expected_outcome
        || proof.action_digest != stored_digest
        || crate::policy::approval_digest(proposal)? != stored_digest
    {
        return Ok(false);
    }
    Ok(crate::verification::Verifier
        .verify_evidence(
            &proof.expected,
            &Observation {
                observed_at: proof.observed_at,
                provenance: Provenance::external(ProvenanceSource::SageCore, RESOURCE),
                summary: "Verified historical effect".into(),
                evidence: proof.evidence.clone(),
            },
        )
        .is_ok())
}

fn entry(row: &Row<'_>, query: &Query) -> CoreResult<Option<Entry>> {
    let action: ActionState = serde_json::from_str(&row.get::<_, String>(0)?)?;
    let stored_digest: String = row.get(1)?;
    let proof: VerificationRecord = serde_json::from_str(&row.get::<_, String>(2)?)?;
    let row_action: String = row.get(4)?;
    let row_run: String = row.get(5)?;
    if proof.observed_at < query.from
        || proof.observed_at >= query.before
        || key(proof.observed_at) != row.get::<_, String>(3)?
        || proof.action_id.to_string() != row_action
        || proof.run_id.to_string() != row_run
        || !matched_record(&action, &proof, &stored_digest)?
    {
        return Ok(None);
    }
    let Some((kind, label, source, path)) = destination(&action.proposal)? else {
        return Ok(None);
    };
    if query.operation.is_some_and(|filter| !filter.includes(kind))
        || !safe_path(&path)
        || source.as_ref().is_some_and(|source| !safe_path(source))
        || query.folder.as_ref().is_some_and(|root| {
            !path.starts_with(root)
                && source
                    .as_ref()
                    .is_none_or(|source| !source.starts_with(root))
        })
    {
        return Ok(None);
    }
    Ok(Some(Entry {
        run: proof.run_id,
        action: proof.action_id,
        when: proof.observed_at,
        label,
        source,
        path,
        undone: row.get(8)?,
        undo: String::new(),
    }))
}

type Destination = (Operation, &'static str, Option<PathBuf>, PathBuf);

fn destination(proposal: &ActionProposal) -> CoreResult<Option<Destination>> {
    use ExpectedOutcome as E;
    let found = match (&proposal.action, &proposal.expected_outcome) {
        (
            Action::WriteFile { path, .. },
            E::FileContains { path: checked, .. } | E::FileMatchesStream { path: checked, .. },
        ) if path == checked => {
            let before = proposal
                .metadata
                .get("file_precondition")
                .map(|value| serde_json::from_str::<Option<FileIdentity>>(value))
                .transpose()?;
            let (kind, label) = match before {
                Some(Some(_)) => (Operation::Write, "Updated"),
                Some(None) => (Operation::CreateFile, "Created"),
                None => (Operation::Write, "Wrote"),
            };
            (kind, label, None, path.clone())
        }
        (
            Action::CopyFile {
                source,
                destination,
            },
            E::FileContains { path, .. },
        ) if path == destination => (
            Operation::Copy,
            "Copied",
            Some(source.clone()),
            destination.clone(),
        ),
        (
            Action::MoveFile {
                source,
                destination,
            },
            E::FileMoved {
                source: checked_source,
                destination: checked_destination,
                ..
            },
        ) if source == checked_source && destination == checked_destination => {
            let (kind, label) = if source.parent() == destination.parent() {
                (Operation::Rename, "Renamed")
            } else {
                (Operation::Move, "Moved")
            };
            (kind, label, Some(source.clone()), destination.clone())
        }
        (
            Action::DeleteFile { path },
            E::Condition {
                condition: Condition::FileAbsent { path: checked },
            },
        ) if path == checked => (Operation::Delete, "Deleted", None, path.clone()),
        (
            Action::CreateFolder { path },
            E::Condition {
                condition: Condition::FolderExists { path: checked },
            },
        ) if path == checked => (
            Operation::CreateFolder,
            "Created folder",
            None,
            path.clone(),
        ),
        (Action::DownloadFile { destination, .. }, E::FileContains { path, .. })
            if path == destination =>
        {
            (Operation::Generate, "Downloaded", None, path.clone())
        }
        (Action::ComposeImagePdf { .. }, E::ImagePdfCreated { .. }) => (
            Operation::Generate,
            "Created PDF",
            None,
            crate::pdf_assembly::Review::from_proposal(proposal)?.destination,
        ),
        (Action::MergePdfDocuments { .. }, E::PdfMerged { .. }) => (
            Operation::Generate,
            "Merged PDFs",
            None,
            crate::pdf_assembly::Review::from_proposal(proposal)?.destination,
        ),
        (Action::ExportPdfTables { .. }, E::PdfTablesExported { .. }) => (
            Operation::Generate,
            "Exported tables",
            None,
            crate::pdf_tables::Review::from_proposal(proposal)?.destination,
        ),
        (Action::ReviewDocumentCollection { .. }, E::DocumentReviewPublished { .. }) => (
            Operation::Generate,
            "Saved review",
            None,
            crate::document_review::Review::from_proposal(proposal)?.destination,
        ),
        _ => return Ok(None),
    };
    Ok(Some(found))
}

fn safe_path(path: &Path) -> bool {
    crate::policy::protected_path_reason(path).is_none()
        && path.is_absolute()
        && path.to_str().is_some_and(|text| {
            text.len() <= 4096
                && !text.chars().any(char::is_control)
                && crate::redaction::redact_for_persistence(text) == text
        })
}

fn digest(value: &impl Serialize) -> CoreResult<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}

pub(crate) fn grant_resource() -> CapabilityResource {
    CapabilityResource::Setting {
        namespace: "sage".into(),
        key: RESOURCE.into(),
    }
}

async fn read(store: &LocalStore, query: Query) -> CoreResult<Page> {
    let store = store.clone();
    bounded_read(move |cancel| {
        store.with_connection(|db| Ok(query_page(db, &query, None, false, cancel)))?
    })
    .await
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PageReceipt {
    page_sha256: String,
    rows: u32,
    more: bool,
}

impl PageReceipt {
    fn from_page(page: &Page) -> CoreResult<Self> {
        Ok(Self {
            page_sha256: digest(page)?,
            rows: page.entries.len() as u32,
            more: page.next.is_some(),
        })
    }
}

pub(crate) async fn execute(
    store: &LocalStore,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    if grant.domain != ExecutionDomain::Native
        || grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.revoked
        || grant.remaining_uses != 0
        || grant.expires_at <= Utc::now()
        || grant.resource != grant_resource()
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.operations != [CapabilityOperation::Read, CapabilityOperation::Observe].into()
    {
        return Err(CoreError::CapabilityRejected(
            "The activity read grant changed or expired.".into(),
        ));
    }
    let page = read(store, operand(proposal)?.clone()).await?;
    Ok(ExecutionReceipt {
        executor: TOOL.into(),
        summary: "Read the verified file activity".into(),
        transient_data: serde_json::to_value(PageReceipt::from_page(&page)?)?,
        rollback: None,
    })
}

pub(crate) async fn observe(
    store: &LocalStore,
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let query = operand(proposal)?;
    let checked = PageReceipt::from_page(&read(store, query.clone()).await?)?;
    let claimed: PageReceipt = serde_json::from_value(receipt.transient_data.clone())?;
    if receipt.executor != TOOL || checked != claimed {
        return Err(CoreError::VerificationFailed(
            "File activity changed during its verification. Ask for the report again.".into(),
        ));
    }
    Ok(Observation {
        observed_at: Utc::now(),
        provenance: Provenance::external(ProvenanceSource::SageCore, RESOURCE),
        summary: "Verified the requested file activity from the journal".into(),
        evidence: vec![Evidence::FileActivity {
            query_sha256: query.digest()?,
            page_sha256: checked.page_sha256,
        }],
    })
}

pub(crate) fn completed(task: &Task) -> CoreResult<Option<String>> {
    let Some(result) = task.tool_results.iter().find(|result| {
        result.tool == TOOL
            && result.verdict == Verdict::Confirmed
            && task.actions.get(&result.action_id).is_some_and(|state| {
                state.status == ActionStatus::Succeeded && task.action_is_current(result.action_id)
            })
    }) else {
        return Ok(None);
    };
    let receipt: PageReceipt = serde_json::from_value(result.output.clone())?;
    Ok(Some(match (receipt.rows, receipt.more) {
        (0, false) => "Sage recorded no verified file changes in that time range.".into(),
        _ => "Here are Sage’s verified file changes for that time range.".into(),
    }))
}

pub(crate) fn has_report(task: &Task) -> bool {
    task.status == TaskStatus::Succeeded && completed(task).is_ok_and(|result| result.is_some())
}

/// Raw paths go only to the local presentation request. A task ID is useful
/// here only after its exact query was proven and remains available in history.
pub(crate) async fn report(
    store: LocalStore,
    task: Uuid,
    cursor: Option<String>,
) -> CoreResult<Page> {
    bounded_read(move |cancel| store.with_connection(|db| {
        let snapshot = db.transaction()?;
        let output = (|| -> CoreResult<Page> {
            let saved = snapshot.query_row("SELECT a.action_json,j.action_digest,j.verification_json
                FROM action_journal j JOIN actions a ON a.id=j.action_id AND a.task_id=j.run_id
                JOIN tasks t ON t.id=j.run_id WHERE t.id=?1 AND j.state='confirmed' AND a.kind=?2 AND t.status='succeeded'
                    AND NOT EXISTS(SELECT 1 FROM retired_task_data r WHERE r.task_id=t.id)
                    AND NOT EXISTS(SELECT 1 FROM excluded_context_messages x JOIN messages m ON m.id=x.message_id WHERE m.task_id=t.id)
                    AND NOT EXISTS(SELECT 1 FROM json_each(t.task_json,'$.intent.retired') x WHERE x.value=a.id)",
                params![task.to_string(),TOOL], |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,String>(2)?))).optional()?
                .ok_or_else(|| invalid("That file activity report is no longer available."))?;
            let action: ActionState = serde_json::from_str(&saved.0)?;
            let proof: VerificationRecord = serde_json::from_str(&saved.2)?;
            let query = operand(&action.proposal)?;
            if proof.run_id != task || proof.expected != (ExpectedOutcome::FileActivityRead { query_sha256: query.digest()? })
                || !matched_record(&action,&proof,&saved.1)? {
                return Err(CoreError::VerificationFailed("The retained report does not match its verified query.".into()));
            }
            query_page(&snapshot,query,cursor.as_deref(),true,cancel)
        })();
        Ok(output)
    })?).await
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}

#[cfg(all(test, target_os = "macos"))]
#[path = "file_activity_tests.rs"]
mod tests;
