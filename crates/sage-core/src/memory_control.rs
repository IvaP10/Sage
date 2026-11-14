//! Reviewed memory management. Stored facts remain untrusted reference data.
//! Task/message identities and conversation scope come from Core, never a model.
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::capability::{CapabilityGrant, CapabilityOperation, CapabilityResource};
use crate::domain::{
    Action, ActionProposal, ExecutionDomain, Provenance, ProvenanceSource, Task, TrustClass,
};
use crate::execution::ExecutionReceipt;
use crate::knowledge::{MemoryKind, MemoryRecord, safe_memory_text};
use crate::observation::{Evidence, Observation, Observer};
use crate::storage::LocalStore;
use crate::{CoreError, CoreResult};

const BINDING: &str = "memory_task_binding";
const BEFORE: &str = "memory_before";
pub(crate) const RESOURCE_KEY: &str = "memories";
const MAX_RESULTS: u32 = 10;
const MAX_PAGE_BYTES: usize = 24 * 1024;

// Includes writes made through native settings and automatic episodic memory.
// An old search page cannot silently skip a changed or removed record.
pub(crate) const CLOCK_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS memory_control_clock (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    revision INTEGER NOT NULL CHECK(typeof(revision)='integer' AND revision>=0)
);
INSERT OR IGNORE INTO memory_control_clock VALUES(1,0);
CREATE TRIGGER IF NOT EXISTS memory_control_insert AFTER INSERT ON memory BEGIN
    UPDATE memory_control_clock SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS memory_control_update AFTER UPDATE ON memory BEGIN
    UPDATE memory_control_clock SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS memory_control_delete AFTER DELETE ON memory BEGIN
    UPDATE memory_control_clock SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS memory_control_record_insert AFTER INSERT ON memory_records BEGIN
    UPDATE memory_control_clock SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS memory_control_record_update AFTER UPDATE ON memory_records BEGIN
    UPDATE memory_control_clock SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS memory_control_record_delete AFTER DELETE ON memory_records BEGIN
    UPDATE memory_control_clock SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS memory_control_enabled_insert AFTER INSERT ON settings
    WHEN new.key='memory.enabled' BEGIN
    UPDATE memory_control_clock SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS memory_control_enabled_update AFTER UPDATE ON settings
    WHEN new.key='memory.enabled' OR old.key='memory.enabled' BEGIN
    UPDATE memory_control_clock SET revision=revision+1 WHERE singleton=1; END;
CREATE TRIGGER IF NOT EXISTS memory_control_enabled_delete AFTER DELETE ON settings
    WHEN old.key='memory.enabled' BEGIN
    UPDATE memory_control_clock SET revision=revision+1 WHERE singleton=1; END;
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Conversation,
    Global,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskBinding {
    conversation_id: Uuid,
    message_id: Uuid,
    created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    query_digest: String,
    revision: u64,
    after_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryMatch {
    pub id: Uuid,
    pub kind: MemoryKind,
    pub subject: String,
    pub content: String,
    pub enabled: bool,
    pub scope: MemoryScope,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchPage {
    pub matches: Vec<MemoryMatch>,
    pub memory_enabled: bool,
    pub revision: u64,
    pub complete: bool,
    pub next_cursor: Option<String>,
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}
fn hash(value: &impl Serialize) -> CoreResult<String> {
    crate::conversation_control::hash(value)
}

/// Exact version of a recalled stored record. This is reference data; a
/// proposed mutation still needs current storage comparison and exact review.
pub(crate) fn record_digest(memory: &MemoryRecord) -> CoreResult<String> {
    hash(memory)
}
pub(crate) fn is_control(action: &Action) -> bool {
    matches!(
        action,
        Action::SearchMemories { .. }
            | Action::RememberMemory { .. }
            | Action::UpdateMemory { .. }
            | Action::ForgetMemory { .. }
    )
}
pub(crate) fn is_read(action: &Action) -> bool {
    matches!(action, Action::SearchMemories { .. })
}

/// Content-free wording for an independently confirmed mutation. Callers must
/// establish verification before using it; this does not inspect a model claim.
pub(crate) fn change_confirmation(action: &Action) -> Option<&'static str> {
    match action {
        Action::UpdateMemory { .. } => Some("Updated the saved memory."),
        Action::ForgetMemory { .. } => Some("Removed the saved memory."),
        _ => None,
    }
}

pub(crate) fn validate(action: &Action) -> CoreResult<()> {
    let valid = match action {
        Action::SearchMemories {
            query,
            max_results,
            cursor,
            ..
        } => {
            query.len() <= 256
                && !query.chars().any(char::is_control)
                && (1..=MAX_RESULTS).contains(max_results)
                && cursor.as_ref().is_none_or(|cursor| {
                    cursor.len() <= 512
                        && serde_json::from_str::<Cursor>(cursor).is_ok_and(|cursor| {
                            !cursor.after_id.is_nil()
                                && crate::features::valid_lower_hex_digest(&cursor.query_digest)
                        })
                })
        }
        Action::RememberMemory {
            kind,
            subject,
            content,
            ..
        } => {
            *kind != MemoryKind::Episodic
                && subject.len() <= 160
                && safe_memory_text(subject).is_ok_and(|text| text == *subject)
                && safe_memory_text(content).is_ok_and(|text| text == *content)
        }
        Action::ForgetMemory {
            id,
            expected_digest,
        } => !id.is_nil() && crate::features::valid_lower_hex_digest(expected_digest),
        Action::UpdateMemory {
            id,
            expected_digest,
            subject,
            content,
        } => {
            !id.is_nil()
                && crate::features::valid_lower_hex_digest(expected_digest)
                && subject.len() <= 160
                && safe_memory_text(subject).is_ok_and(|text| text == *subject)
                && safe_memory_text(content).is_ok_and(|text| text == *content)
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(invalid(
            "Memory operation has invalid, sensitive or unbounded arguments",
        ))
    }
}

fn binding(proposal: &ActionProposal) -> CoreResult<TaskBinding> {
    serde_json::from_str(
        proposal
            .metadata
            .get(BINDING)
            .filter(|text| text.len() <= 512)
            .ok_or_else(|| invalid("Memory task binding is missing"))?,
    )
    .map_err(Into::into)
}

fn check_binding(db: &rusqlite::Connection, proposal: &ActionProposal) -> CoreResult<TaskBinding> {
    let bound = binding(proposal)?;
    let valid: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM conversation_tasks c JOIN messages m ON m.id=c.message_id JOIN tasks t ON t.id=c.task_id
        WHERE c.task_id=?1 AND c.conversation_id=?2 AND c.message_id=?3 AND m.role='user' AND m.task_id=c.task_id AND m.conversation_id=c.conversation_id AND t.created_at=?4)",
        params![proposal.task_id.to_string(), bound.conversation_id.to_string(), bound.message_id.to_string(), bound.created_at.to_rfc3339()], |row| row.get(0))?;
    if !valid || proposal.id.is_nil() {
        return Err(invalid(
            "Memory scope does not match the actual user message",
        ));
    }
    Ok(bound)
}

const COLUMNS: &str = "m.id,m.kind,m.content,m.metadata_json,m.created_at,m.updated_at,r.subject,r.confidence,r.provenance_json,r.enabled";
fn decode(row: &rusqlite::Row<'_>) -> CoreResult<MemoryRecord> {
    Ok(MemoryRecord {
        id: row
            .get::<_, String>(0)?
            .parse()
            .map_err(|_| invalid("Invalid stored memory identity"))?,
        kind: serde_json::from_value(Value::String(row.get(1)?))?,
        content: row.get(2)?,
        metadata: serde_json::from_str(&row.get::<_, String>(3)?)?,
        created_at: row
            .get::<_, String>(4)?
            .parse()
            .map_err(|_| invalid("Invalid stored memory timestamp"))?,
        updated_at: row
            .get::<_, String>(5)?
            .parse()
            .map_err(|_| invalid("Invalid stored memory timestamp"))?,
        subject: row.get(6)?,
        confidence: row.get(7)?,
        provenance: serde_json::from_str(&row.get::<_, String>(8)?)?,
        enabled: row.get(9)?,
    })
}

fn record(
    db: &rusqlite::Connection,
    id: Uuid,
    conversation: Uuid,
) -> CoreResult<Option<MemoryRecord>> {
    let sql = format!("SELECT {COLUMNS} FROM memory m JOIN memory_records r ON r.id=m.id WHERE m.id=?1
        AND (json_extract(m.metadata_json,'$.scope_id')=?2 OR (m.kind!='episodic' AND json_extract(m.metadata_json,'$.scope_id') IS NULL))");
    let mut statement = db.prepare(&sql)?;
    let mut rows = statement.query(params![id.to_string(), conversation.to_string()])?;
    rows.next()?.map(decode).transpose()
}

fn visible(memory: &MemoryRecord) -> CoreResult<MemoryMatch> {
    Ok(MemoryMatch {
        id: memory.id,
        kind: memory.kind,
        subject: memory.subject.clone(),
        content: memory.content.clone(),
        enabled: memory.enabled,
        scope: if memory.metadata.contains_key("scope_id") {
            MemoryScope::Conversation
        } else {
            MemoryScope::Global
        },
        digest: record_digest(memory)?,
    })
}

fn memory_enabled(db: &rusqlite::Connection) -> CoreResult<bool> {
    let text: Option<String> = db
        .query_row(
            "SELECT value_json FROM settings WHERE key='memory.enabled'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    text.map(|text| serde_json::from_str(&text).map_err(Into::into))
        .unwrap_or(Ok(true))
}

fn search(
    db: &rusqlite::Connection,
    proposal: &ActionProposal,
) -> CoreResult<(SearchPage, Vec<MemoryRecord>)> {
    validate(&proposal.action)?;
    let bound = check_binding(db, proposal)?;
    let Action::SearchMemories {
        query,
        enabled_only,
        max_results,
        cursor,
    } = &proposal.action
    else {
        return Err(invalid("Expected a memory search"));
    };
    let revision: u64 = db.query_row(
        "SELECT revision FROM memory_control_clock WHERE singleton=1",
        [],
        |row| row.get(0),
    )?;
    let query_digest = hash(&(query, enabled_only, bound.conversation_id))?;
    let after_id = cursor.as_ref().map(|text| -> CoreResult<Uuid> {
        let cursor: Cursor = serde_json::from_str(text)?;
        if cursor.query_digest != query_digest || cursor.revision != revision || cursor.after_id.is_nil() {
            return Err(invalid("Memory search changed or cursor belongs to another scope; restart without a cursor"));
        }
        Ok(cursor.after_id)
    }).transpose()?;
    let filtered = !query.trim().is_empty();
    let fts = crate::knowledge::fts_query(query);
    let sql = format!("SELECT {COLUMNS} FROM memory m JOIN memory_records r ON r.id=m.id {}
        WHERE {} AND (?2=0 OR r.enabled=1)
        AND (json_extract(m.metadata_json,'$.scope_id')=?3 OR (m.kind!='episodic' AND json_extract(m.metadata_json,'$.scope_id') IS NULL))
        AND (?4 IS NULL OR m.id>?4) ORDER BY m.id LIMIT ?5",
        if filtered { "JOIN memory_fts f ON f.memory_id=m.id" } else { "" },
        if filtered { "memory_fts MATCH ?1" } else { "?1 IS NOT NULL" });
    let mut records = Vec::new();
    // A punctuation-only query is empty, not a wildcard over all private data.
    if !filtered || !fts.is_empty() {
        let mut statement = db.prepare(&sql)?;
        let mut rows = statement.query(params![
            fts,
            enabled_only,
            bound.conversation_id.to_string(),
            after_id.map(|id| id.to_string()),
            *max_results + 1
        ])?;
        while let Some(row) = rows.next()? {
            records.push(decode(row)?);
        }
    }
    let mut page = SearchPage {
        matches: Vec::new(),
        memory_enabled: memory_enabled(db)?,
        revision,
        complete: true,
        next_cursor: None,
    };
    let mut retained = Vec::new();
    for memory in records {
        let item = visible(&memory)?;
        page.matches.push(item);
        if page.matches.len() > *max_results as usize
            || serde_json::to_vec(&page)?.len() + 512 > MAX_PAGE_BYTES
        {
            page.matches.pop();
            page.complete = false;
            break;
        }
        retained.push(memory);
    }
    if !page.complete {
        let last = page
            .matches
            .last()
            .ok_or_else(|| invalid("Memory record exceeds the bounded search result surface"))?;
        page.next_cursor = Some(serde_json::to_string(&Cursor {
            query_digest,
            revision,
            after_id: last.id,
        })?);
    }
    Ok((page, retained))
}

pub(crate) async fn prepare(
    store: LocalStore,
    task: Task,
    mut proposal: ActionProposal,
) -> CoreResult<ActionProposal> {
    validate(&proposal.action)?;
    if task.id != proposal.task_id {
        return Err(invalid("Memory action belongs to another task"));
    }
    let bound = TaskBinding {
        conversation_id: task
            .conversation_id
            .ok_or_else(|| invalid("Memory action needs a conversation"))?,
        message_id: task
            .message_id
            .ok_or_else(|| invalid("Memory action needs an original user message"))?,
        created_at: task.created_at,
    };
    proposal
        .metadata
        .insert(BINDING.into(), serde_json::to_string(&bound)?);
    proposal.metadata.remove(BEFORE);
    crate::execution::io::bounded_read(move |_| {
        store.with_connection(|db| {
            check_binding(db, &proposal)?;
            if let Action::ForgetMemory {
                id,
                expected_digest,
            }
            | Action::UpdateMemory {
                id,
                expected_digest,
                ..
            } = &proposal.action
            {
                let before = record(db, *id, bound.conversation_id)?
                    .ok_or_else(|| invalid("Memory not found in this chat or global scope"))?;
                if hash(&before)? != *expected_digest {
                    return Err(CoreError::ApprovalRejected(
                        "Memory changed; search again and review its current contents".into(),
                    )
                    .into());
                }
                if matches!(proposal.action, Action::UpdateMemory { .. })
                    && before.kind == MemoryKind::Episodic
                {
                    return Err(
                        invalid("Task evidence cannot be rewritten as a personal fact").into(),
                    );
                }
                proposal
                    .metadata
                    .insert(BEFORE.into(), serde_json::to_string(&before)?);
            }
            if matches!(
                proposal.action,
                Action::RememberMemory { .. } | Action::UpdateMemory { .. }
            ) && !memory_enabled(db)?
            {
                return Err(invalid("Memory is disabled in Settings").into());
            }
            Ok(())
        })?;
        Ok(proposal)
    })
    .await
}

fn before(proposal: &ActionProposal) -> CoreResult<MemoryRecord> {
    let (id, expected_digest) = match &proposal.action {
        Action::ForgetMemory {
            id,
            expected_digest,
        }
        | Action::UpdateMemory {
            id,
            expected_digest,
            ..
        } => (id, expected_digest),
        _ => return Err(invalid("Expected a memory change")),
    };
    let before: MemoryRecord = serde_json::from_str(
        proposal
            .metadata
            .get(BEFORE)
            .filter(|text| text.len() <= 32 * 1024)
            .ok_or_else(|| invalid("Memory review is missing"))?,
    )?;
    if before.id != *id || hash(&before)? != *expected_digest {
        return Err(invalid("Memory review does not match the selected record"));
    }
    Ok(before)
}

fn expected_record(proposal: &ActionProposal) -> CoreResult<MemoryRecord> {
    if let Action::UpdateMemory {
        subject, content, ..
    } = &proposal.action
    {
        validate(&proposal.action)?;
        let mut memory = before(proposal)?;
        if memory.kind == MemoryKind::Episodic {
            return Err(invalid(
                "Task evidence cannot be rewritten as a personal fact",
            ));
        }
        if memory.subject == *subject && memory.content == *content {
            return Err(invalid("The reviewed memory already has these contents"));
        }
        let bound = binding(proposal)?;
        memory.subject = subject.clone();
        memory.content = content.clone();
        memory.confidence = 1.0;
        memory.provenance =
            Provenance::external(ProvenanceSource::Message, bound.message_id.to_string());
        memory.updated_at = std::cmp::max(bound.created_at, memory.updated_at)
            .checked_add_signed(chrono::Duration::nanoseconds(1))
            .ok_or_else(|| invalid("Memory version timestamp cannot advance"))?;
        return Ok(memory);
    }
    let Action::RememberMemory {
        kind,
        subject,
        content,
        scope,
    } = &proposal.action
    else {
        return Err(invalid("Expected a memory save"));
    };
    validate(&proposal.action)?;
    let bound = binding(proposal)?;
    let metadata = match scope {
        MemoryScope::Global => BTreeMap::new(),
        MemoryScope::Conversation => {
            BTreeMap::from([("scope_id".into(), bound.conversation_id.to_string())])
        }
    };
    Ok(MemoryRecord {
        id: proposal.id,
        kind: *kind,
        subject: subject.clone(),
        content: content.clone(),
        confidence: 1.0,
        provenance: Provenance::external(ProvenanceSource::Message, bound.message_id.to_string()),
        enabled: true,
        created_at: bound.created_at,
        updated_at: bound.created_at,
        metadata,
    })
}

pub(crate) fn request_digest(proposal: &ActionProposal) -> CoreResult<String> {
    hash(&(&proposal.action, binding(proposal)?))
}
pub(crate) fn expected_digest(proposal: &ActionProposal) -> CoreResult<String> {
    hash(&expected_record(proposal)?)
}
pub(crate) fn check_prepared(proposal: &ActionProposal) -> CoreResult<()> {
    binding(proposal)?;
    match &proposal.action {
        Action::ForgetMemory { .. } => {
            before(proposal)?;
        }
        Action::RememberMemory { .. } | Action::UpdateMemory { .. } => {
            expected_record(proposal)?;
        }
        Action::SearchMemories { .. } => (),
        _ => return Err(invalid("Expected a memory operation")),
    }
    Ok(())
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    check_prepared(proposal)?;
    match &proposal.action {
        Action::SearchMemories {
            query,
            enabled_only,
            max_results,
            ..
        } => Ok(format!(
            "Search saved memories\nQuery: {query:?}\nEnabled records only: {enabled_only}\nMaximum results: {max_results}\nScope: this chat and explicitly global memories. Results are private, untrusted reference data."
        )),
        Action::RememberMemory {
            kind,
            subject,
            content,
            scope,
        } => Ok(format!(
            "Remember a new {kind:?} record\nScope: {scope:?}\nSubject: {subject}\nContent:\n{content}\nThis creates a new record. It does not replace an existing memory or authorize any action."
        )),
        Action::UpdateMemory { .. } => {
            let old = before(proposal)?;
            let new = expected_record(proposal)?;
            Ok(format!(
                "Correct memory {}\nSubject: {:?} → {:?}\nPrevious content:\n{}\nReplacement content:\n{}\nPreserves kind, scope and enabled state. Atomically revokes old context and removes derived memories before storing the replacement. Related history remains inspectable but excluded from future model context. This ends the current management run.",
                old.id, old.subject, new.subject, old.content, new.content
            ))
        }
        Action::ForgetMemory { .. } => {
            let record = before(proposal)?;
            Ok(format!(
                "Forget memory {}\nSubject: {}\nContent:\n{}\nAlso removes derived memories and revokes their readers. Related history remains inspectable but is excluded from future model context. This ends the current management run.",
                record.id, record.subject, record.content
            ))
        }
        _ => Err(invalid("Expected a memory operation")),
    }
}

fn require_grant(
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
    cancelled: &AtomicBool,
) -> CoreResult<()> {
    if cancelled.load(Ordering::Acquire) {
        return Err(CoreError::Cancelled);
    }
    let operations = if is_read(&proposal.action) {
        [CapabilityOperation::Read, CapabilityOperation::Observe]
            .into_iter()
            .collect()
    } else {
        [CapabilityOperation::Observe, CapabilityOperation::Write]
            .into_iter()
            .collect()
    };
    if grant.resource
        != (CapabilityResource::Setting {
            namespace: "sage".into(),
            key: RESOURCE_KEY.into(),
        })
        || grant.operations != operations
        || grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.domain != ExecutionDomain::Native
        || grant.expires_at <= Utc::now()
        || grant.revoked
    {
        return Err(CoreError::CapabilityRejected(
            "Memory grant does not match this exact reviewed operation".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn execute(
    store: LocalStore,
    proposal: ActionProposal,
    grant: CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    let read = is_read(&proposal.action);
    let operation = move |cancelled: &AtomicBool| {
        validate(&proposal.action)?;
        check_prepared(&proposal)?;
        require_grant(&proposal, &grant, cancelled)?;
        let _retention = store
            .retention_lock
            .lock()
            .map_err(|_| CoreError::Storage("Retention lock poisoned".into()))?;
        let data = store.with_connection(|db| {
            let tx = db.transaction()?;
            let bound = check_binding(&tx, &proposal)?;
            if crate::knowledge::outcome_retired(&tx, proposal.task_id)? { return Err(CoreError::Cancelled.into()); }
            let data = match &proposal.action {
                Action::SearchMemories { .. } => {
                    let (page, records) = search(&tx, &proposal)?;
                    require_grant(&proposal, &grant, cancelled)?;
                    for record in records { tx.execute("INSERT OR IGNORE INTO context_memory_sources VALUES(?1,?2)", params![proposal.task_id.to_string(), record.id.to_string()])?; }
                    serde_json::to_value(page)?
                }
                Action::RememberMemory { .. } => {
                    if !memory_enabled(&tx)? { return Err(invalid("Memory is disabled in Settings").into()); }
                    let exists: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM memory WHERE id=?1)", [proposal.id.to_string()], |row| row.get(0))?;
                    if exists { return Err(invalid("This memory save was already applied; inspect the existing record").into()); }
                    let memory = expected_record(&proposal)?;
                    require_grant(&proposal, &grant, cancelled)?;
                    crate::knowledge::write_memory(&tx, &memory)?;
                    tx.execute("INSERT OR IGNORE INTO memory_lineage SELECT memory_id,?2 FROM context_memory_sources WHERE task_id=?1 AND memory_id!=?2", params![proposal.task_id.to_string(), memory.id.to_string()])?;
                    tx.execute("INSERT OR IGNORE INTO context_memory_sources VALUES(?1,?2)", params![proposal.task_id.to_string(), memory.id.to_string()])?;
                    serde_json::to_value(visible(&memory)?)?
                }
                Action::UpdateMemory { id, expected_digest, .. } => {
                    if !memory_enabled(&tx)? { return Err(invalid("Memory is disabled in Settings").into()); }
                    let replacement = expected_record(&proposal)?;
                    let actual = record(&tx, *id, bound.conversation_id)?.ok_or_else(|| invalid("Memory no longer exists in this scope"))?;
                    if hash(&actual)? != *expected_digest { return Err(CoreError::ApprovalRejected("Memory changed after review; nothing was corrected".into()).into()); }
                    let parents = {
                        let mut statement = tx.prepare("SELECT parent_id FROM memory_lineage WHERE child_id=?1 AND parent_id!=child_id ORDER BY parent_id LIMIT 1025")?;
                        let parents = statement.query_map([id.to_string()], |row| row.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
                        if parents.len() > 1024 { return Err(invalid("Memory has too many source dependencies for a bounded correction").into()); }
                        parents
                    };
                    require_grant(&proposal, &grant, cancelled)?;
                    tx.execute("INSERT OR IGNORE INTO context_memory_sources VALUES(?1,?2)", params![proposal.task_id.to_string(), id.to_string()])?;
                    // Remove the old lineage and retire its readers before
                    // reusing this identity for the exact reviewed correction.
                    // No reader or derived memory retains the former value.
                    crate::knowledge::delete_memory_in_transaction(&tx, *id)?;
                    crate::knowledge::write_memory(&tx, &replacement)?;
                    // Correction must not detach the fact from its surviving
                    // sources. A later source deletion still retires it.
                    for parent in parents {
                        tx.execute("INSERT OR IGNORE INTO memory_lineage SELECT id,?2 FROM memory WHERE id=?1 AND id!=?2", params![parent, id.to_string()])?;
                    }
                    serde_json::to_value(visible(&replacement)?)?
                }
                Action::ForgetMemory { id, expected_digest } => {
                    before(&proposal)?;
                    let actual = record(&tx, *id, bound.conversation_id)?.ok_or_else(|| invalid("Memory no longer exists in this scope"))?;
                    if hash(&actual)? != *expected_digest { return Err(CoreError::ApprovalRejected("Memory changed after review; nothing was forgotten".into()).into()); }
                    require_grant(&proposal, &grant, cancelled)?;
                    tx.execute("INSERT OR IGNORE INTO context_memory_sources VALUES(?1,?2)", params![proposal.task_id.to_string(), id.to_string()])?;
                    crate::knowledge::delete_memory_in_transaction(&tx, *id)?;
                    json!({"forgotten_id":id})
                }
                _ => return Err(invalid("Expected a memory operation").into()),
            };
            // No receipt is admitted if Stop or grant expiry won before commit.
            require_grant(&proposal, &grant, cancelled)?;
            tx.commit()?;
            Ok(data)
        })?;
        Ok(ExecutionReceipt {
            executor: "sage-memory-store".into(),
            summary: match &proposal.action {
                Action::SearchMemories { .. } => format!(
                    "Read {} saved memories in this page{}",
                    data["matches"].as_array().map_or(0, Vec::len),
                    if data["complete"] == true {
                        ""
                    } else {
                        "; more results are available"
                    }
                ),
                Action::RememberMemory { .. } => {
                    "Saved the exact reviewed memory as untrusted reference data.".into()
                }
                Action::UpdateMemory { .. } => {
                    "Corrected the exact reviewed memory and revoked its former derived context."
                        .into()
                }
                _ => "Forgot the reviewed memory and revoked related context.".into(),
            },
            transient_data: data,
            rollback: None,
        })
    };
    if read {
        crate::execution::io::bounded_read(operation).await
    } else {
        crate::execution::io::bounded_write(operation).await
    }
}

pub(crate) struct MemoryObserver {
    pub store: LocalStore,
    pub inner: Arc<dyn Observer>,
}
#[async_trait]
impl Observer for MemoryObserver {
    async fn observe(
        &self,
        proposal: &ActionProposal,
        receipt: &ExecutionReceipt,
    ) -> CoreResult<Observation> {
        if !is_control(&proposal.action) {
            return self.inner.observe(proposal, receipt).await;
        }
        let store = self.store.clone();
        let proposal = proposal.clone();
        let returned = receipt.transient_data.clone();
        if receipt.executor != "sage-memory-store"
            && !(receipt.executor == "recovery" && is_read(&proposal.action))
        {
            return Err(CoreError::VerificationFailed(
                "Unexpected memory executor".into(),
            ));
        }
        let source_id = proposal.id.to_string();
        let evidence = crate::execution::io::bounded_read(move |_| {
            store.with_connection(|db| {
                let tx = db.transaction()?;
                let bound = check_binding(&tx, &proposal)?;
                let (fresh, evidence) = match &proposal.action {
                    Action::SearchMemories { .. } => {
                        let (page, _) = search(&tx, &proposal)?;
                        (
                            serde_json::to_value(&page)?,
                            Evidence::MemorySearch {
                                request_digest: request_digest(&proposal)?,
                                result_digest: hash(&page)?,
                            },
                        )
                    }
                    Action::RememberMemory { .. } | Action::UpdateMemory { .. } => {
                        let expected_id = expected_record(&proposal)?.id;
                        let actual = record(&tx, expected_id, bound.conversation_id)?
                            .ok_or_else(|| invalid("Saved memory is missing"))?;
                        if hash(&actual)? != expected_digest(&proposal)? {
                            return Err(CoreError::VerificationFailed(
                                "Saved memory differs from the reviewed contents".into(),
                            )
                            .into());
                        }
                        (
                            serde_json::to_value(visible(&actual)?)?,
                            Evidence::MemoryState {
                                id: actual.id,
                                digest: Some(hash(&actual)?),
                            },
                        )
                    }
                    Action::ForgetMemory { id, .. } => {
                        let exists: bool = tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM memory WHERE id=?1)",
                            [id.to_string()],
                            |row| row.get(0),
                        )?;
                        if exists || !crate::knowledge::outcome_retired(&tx, proposal.task_id)? {
                            return Err(CoreError::VerificationFailed(
                                "Memory removal or context revocation was not confirmed".into(),
                            )
                            .into());
                        }
                        (
                            json!({"forgotten_id":id}),
                            Evidence::MemoryState {
                                id: *id,
                                digest: None,
                            },
                        )
                    }
                    _ => return Err(invalid("Expected a memory operation").into()),
                };
                if returned != fresh {
                    return Err(CoreError::VerificationFailed(
                        "Memory result differs from independent storage readback; inspect again"
                            .into(),
                    )
                    .into());
                }
                tx.commit()?;
                Ok(evidence)
            })
        })
        .await?;
        Ok(Observation {
            observed_at: Utc::now(),
            provenance: Provenance {
                source: ProvenanceSource::SageCore,
                trust: TrustClass::Observation,
                source_id: Some(source_id),
                parent_ids: vec![],
            },
            summary: "Verified the reviewed memory operation against current encrypted storage"
                .into(),
            evidence: vec![evidence],
        })
    }
}

pub(crate) fn verify_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
) -> CoreResult<()> {
    if !is_control(&proposal.action) {
        return Ok(());
    }
    verify_returned_output(proposal, receipt, observation, "sage-memory-store")
}

pub(crate) fn verify_read_recovery_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
) -> CoreResult<()> {
    if !is_read(&proposal.action) {
        return Err(CoreError::VerificationFailed(
            "Only a saved memory search can use read recovery".into(),
        ));
    }
    verify_returned_output(proposal, receipt, observation, "recovery")
}

fn verify_returned_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
    expected_executor: &str,
) -> CoreResult<()> {
    let valid = receipt.executor == expected_executor && match &proposal.action {
        Action::SearchMemories { .. } => {
            let page: SearchPage = serde_json::from_value(receipt.transient_data.clone())?;
            let digest = hash(&page)?;
            observation.evidence.iter().any(|e| matches!(e, Evidence::MemorySearch { request_digest: request, result_digest } if request_digest(proposal).is_ok_and(|expected| *request==expected) && *result_digest==digest))
        }
        Action::RememberMemory { .. } | Action::UpdateMemory { .. } => {
            let expected = expected_record(proposal)?;
            receipt.transient_data == serde_json::to_value(visible(&expected)?)? && observation.evidence.iter().any(|e| matches!(e, Evidence::MemoryState { id, digest: Some(digest) } if *id==expected.id && expected_digest(proposal).is_ok_and(|expected| *digest==expected)))
        }
        Action::ForgetMemory { id, .. } => receipt.transient_data == json!({"forgotten_id":id}) && observation.evidence.iter().any(|e| matches!(e, Evidence::MemoryState { id: observed, digest: None } if observed==id)),
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(CoreError::VerificationFailed(
            "Memory output is not bound to its independently verified result".into(),
        ))
    }
}

pub(crate) fn search_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{
    "query":{"type":"string","maxLength":256},"enabled_only":{"type":"boolean"},"max_results":{"type":"integer","minimum":1,"maximum":MAX_RESULTS},"cursor":{"type":["string","null"],"minLength":1,"maxLength":512,"description":"Use null for the first page. For another page, copy the returned next_cursor exactly. Never use an empty string."}
},"required":["query","enabled_only","max_results","cursor"]})
}
pub(crate) fn remember_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{
    "kind":{"type":"string","enum":["preference","semantic"]},"subject":{"type":"string","minLength":1,"maxLength":160},"content":{"type":"string","minLength":1,"maxLength":4096},"scope":{"type":"string","enum":["conversation","global"]}
},"required":["kind","subject","content","scope"]})
}
pub(crate) fn forget_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{
    "id":{"type":"string","format":"uuid","description":"Copy the exact record ID from relevant_memories or search_memories."},"expected_digest":{"type":"string","pattern":"^[0-9a-f]{64}$","description":"Copy the same record's digest from relevant_memories or fresh search_memories output. If absent, inspect with search_memories. Never invent or compute a digest."}
},"required":["id","expected_digest"]})
}

pub(crate) fn update_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{
        "id":{"type":"string","format":"uuid","description":"Copy the exact record ID from relevant_memories or search_memories."},"expected_digest":{"type":"string","pattern":"^[0-9a-f]{64}$","description":"Copy the same record's digest from relevant_memories or fresh search_memories output. If absent, inspect with search_memories. Never invent or compute a digest."},
        "subject":{"type":"string","minLength":1,"maxLength":160},"content":{"type":"string","minLength":1,"maxLength":4096}
    },"required":["id","expected_digest","subject","content"]})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        capability::CapabilityBroker, domain::ExpectedOutcome, knowledge::Message,
        observation::DeterministicObserver, secrets::SecretBytes,
    };

    fn store(path: &std::path::Path) -> LocalStore {
        let store = LocalStore::open_encrypted(path, &SecretBytes::new(vec![31; 32])).unwrap();
        store.migrate_knowledge().unwrap();
        store.migrate_workflows().unwrap();
        store
    }

    fn new_task(store: &LocalStore, conversation: Option<Uuid>) -> Task {
        new_task_with_request(
            store,
            conversation,
            "Manage the exact requested saved information",
        )
    }

    fn new_task_with_request(
        store: &LocalStore,
        conversation: Option<Uuid>,
        request: &str,
    ) -> Task {
        let conversation = store
            .ensure_conversation(conversation, "Memory management fixture")
            .unwrap();
        let mut task = Task::new(request);
        task.conversation_id = Some(conversation.id);
        task.message_id = Some(Uuid::new_v4());
        store.save_task(&mut task).unwrap();
        store
            .append_message(&Message {
                id: task.message_id.unwrap(),
                conversation_id: conversation.id,
                task_id: Some(task.id),
                role: "user".into(),
                content: task.request.clone(),
                provenance: Provenance::user(),
                created_at: task.created_at,
            })
            .unwrap();
        store.link_task(&task).unwrap();
        task
    }

    fn raw(task: &Task, action: Action) -> ActionProposal {
        ActionProposal {
            id: Uuid::new_v4(),
            task_id: task.id,
            action,
            expected_outcome: ExpectedOutcome::UserAnswered,
            target_resource: "sage:memories".into(),
            provenance: Provenance::model(vec![]),
            metadata: BTreeMap::new(),
        }
    }
    async fn prepared(store: &LocalStore, task: &Task, action: Action) -> ActionProposal {
        let mut proposal = prepare(store.clone(), task.clone(), raw(task, action))
            .await
            .unwrap();
        crate::verification::bind_required_outcome(&mut proposal).unwrap();
        proposal
    }
    async fn grant(proposal: &ActionProposal) -> CapabilityGrant {
        CapabilityBroker::default()
            .issue_unprepared_for_test(proposal, ExecutionDomain::Native)
            .await
            .unwrap()
    }
    async fn run(store: &LocalStore, proposal: &ActionProposal) -> (ExecutionReceipt, Observation) {
        let receipt = execute(store.clone(), proposal.clone(), grant(proposal).await)
            .await
            .unwrap();
        let observer = MemoryObserver {
            store: store.clone(),
            inner: Arc::new(DeterministicObserver),
        };
        let observed = observer.observe(proposal, &receipt).await.unwrap();
        crate::verification::Verifier
            .verify(&proposal.expected_outcome, &observed)
            .unwrap();
        verify_output(proposal, &receipt, &observed).unwrap();
        (receipt, observed)
    }
    fn search_action(query: &str, cursor: Option<String>) -> Action {
        Action::SearchMemories {
            query: query.into(),
            enabled_only: true,
            max_results: 10,
            cursor,
        }
    }
    fn remember(scope: MemoryScope) -> Action {
        Action::RememberMemory {
            kind: MemoryKind::Preference,
            subject: "work notebook".into(),
            content: "Use violet section dividers".into(),
            scope,
        }
    }

    #[tokio::test]
    async fn recalled_versions_match_inspection_but_never_grant_mutation_authority() {
        let data = tempfile::tempdir().unwrap();
        let store = store(&data.path().join("state.db"));
        let saving = new_task(&store, None);
        let saved = prepared(&store, &saving, remember(MemoryScope::Global)).await;
        run(&store, &saved).await;
        let mut global = store.memories(None, false, 500).unwrap().pop().unwrap();
        global
            .metadata
            .insert("digest".into(), "untrusted_metadata_value".into());
        let global = store.save_memory(global).unwrap();
        let foreign = new_task(&store, None);
        let private = prepared(&store, &foreign, remember(MemoryScope::Conversation)).await;
        run(&store, &private).await;
        let private_id = store
            .memories(None, false, 500)
            .unwrap()
            .into_iter()
            .find(|record| record.id != global.id)
            .unwrap()
            .id;
        let reading =
            new_task_with_request(&store, None, "Forget the saved work notebook preference");
        let context =
            crate::context::build_context(&store, &reading, crate::features::descriptors(), vec![])
                .unwrap();
        let reference_data = &context
            .untrusted_context
            .iter()
            .find(|item| item.source == "relevant_memories")
            .unwrap()
            .content;
        assert!(reference_data.len() <= crate::context::MEMORY_REFERENCE_BYTES);
        let references: Vec<Value> = serde_json::from_str(reference_data).unwrap();
        assert_eq!(references.len(), 1);
        let reference = &references[0];
        assert_eq!(reference["id"], global.id.to_string());
        assert_eq!(reference["digest"], record_digest(&global).unwrap());
        assert_eq!(reference["metadata"]["digest"], "untrusted_metadata_value");
        assert_ne!(reference["digest"], reference["metadata"]["digest"]);
        assert!(
            !serde_json::to_string(&context.untrusted_context)
                .unwrap()
                .contains(&private_id.to_string())
        );
        let search = prepared(&store, &reading, search_action("notebook", None)).await;
        let (receipt, _) = run(&store, &search).await;
        assert_eq!(
            receipt.transient_data["matches"][0]["digest"],
            reference["digest"]
        );
        let action = Action::ForgetMemory {
            id: global.id,
            expected_digest: reference["digest"].as_str().unwrap().into(),
        };
        let forgetting = prepared(&store, &reading, action.clone()).await;
        assert!(crate::policy::requires_explicit_user_approval(
            &action,
            true,
            crate::policy::RiskLevel::Sensitive
        ));
        assert!(preview(&forgetting).unwrap().contains(&global.content));
        assert!(
            execute(store.clone(), forgetting, grant(&search).await)
                .await
                .is_err(),
            "reference data and a search grant cannot authorize removal"
        );
        assert!(
            store
                .memories(None, false, 500)
                .unwrap()
                .iter()
                .any(|record| record.id == global.id)
        );
        store.set_memory_record_enabled(global.id, false).unwrap();
        assert!(
            prepare(store.clone(), reading.clone(), raw(&reading, action))
                .await
                .is_err(),
            "a changed recalled version still requires fresh inspection and review"
        );
        let hidden = crate::context::build_context(&store, &reading, vec![], vec![]).unwrap();
        assert!(
            !serde_json::to_string(&hidden.untrusted_context)
                .unwrap()
                .contains(&global.id.to_string())
        );
        store.save_setting("memory.enabled", &false).unwrap();
        let disabled = crate::context::build_context(&store, &reading, vec![], vec![]).unwrap();
        assert!(
            !disabled
                .untrusted_context
                .iter()
                .any(|item| item.source == "relevant_memories")
        );
    }

    #[test]
    fn memory_context_budget_keeps_complete_records_and_exact_stored_versions() {
        let data = tempfile::tempdir().unwrap();
        let store = store(&data.path().join("state.db"));
        for _ in 0..crate::knowledge::MEMORY_LIMIT {
            let now = Utc::now();
            store
                .save_memory(MemoryRecord {
                    id: Uuid::new_v4(),
                    kind: MemoryKind::Semantic,
                    subject: "notebook".into(),
                    content: format!("notebook {}", "é".repeat(1800)),
                    confidence: 1.0,
                    provenance: Provenance::user(),
                    enabled: true,
                    created_at: now,
                    updated_at: now,
                    metadata: BTreeMap::new(),
                })
                .unwrap();
        }
        let task = new_task_with_request(&store, None, "Find my notebook information");
        let context = crate::context::build_context(&store, &task, vec![], vec![]).unwrap();
        assert!(
            context
                .untrusted_context
                .iter()
                .map(|item| item.content.len())
                .sum::<usize>()
                <= crate::context::CONTEXT_BYTES
        );
        let references: Vec<Value> = serde_json::from_str(
            &context
                .untrusted_context
                .iter()
                .find(|item| item.source == "relevant_memories")
                .unwrap()
                .content,
        )
        .unwrap();
        assert!(!references.is_empty() && references.len() < crate::knowledge::MEMORY_LIMIT);
        assert!(
            context
                .untrusted_context
                .iter()
                .find(|item| item.source == "relevant_memories")
                .unwrap()
                .content
                .len()
                <= crate::context::MEMORY_REFERENCE_BYTES
        );
        let stored = store.memories(None, false, 500).unwrap();
        for reference in references {
            let record = stored
                .iter()
                .find(|record| reference["id"] == record.id.to_string())
                .unwrap();
            assert_eq!(reference["content"], record.content);
            assert_eq!(reference["digest"], record_digest(record).unwrap());
        }
    }

    #[tokio::test]
    async fn memory_recall_lineage_keeps_only_retained_records_and_prior_turn_sources() {
        use std::collections::BTreeSet;

        let data = tempfile::tempdir().unwrap();
        let store = store(&data.path().join("state.db"));
        let prior = store
            .save_memory(fixture_memory(
                1,
                MemoryKind::Semantic,
                None,
                "notebook information from an earlier turn".into(),
            ))
            .unwrap();
        let task = new_task_with_request(&store, None, "Remember my notebook information globally");
        let first = crate::context::build_context(&store, &task, vec![], vec![]).unwrap();
        assert!(first.untrusted_context.iter().any(|item| {
            item.source == "relevant_memories" && item.content.contains(&prior.id.to_string())
        }));
        // A record consumed on an earlier turn stays a dependency even when
        // it no longer appears in a later turn's recall surface.
        store.set_memory_record_enabled(prior.id, false).unwrap();
        for id in 2..=crate::knowledge::MEMORY_LIMIT + 1 {
            store
                .save_memory(fixture_memory(
                    id as u128,
                    MemoryKind::Semantic,
                    None,
                    format!("notebook {}", "é".repeat(1800)),
                ))
                .unwrap();
        }
        let next = crate::context::build_context(&store, &task, vec![], vec![]).unwrap();
        let references: Vec<Value> = serde_json::from_str(
            &next
                .untrusted_context
                .iter()
                .find(|item| item.source == "relevant_memories")
                .unwrap()
                .content,
        )
        .unwrap();
        assert!(!references.is_empty() && references.len() < crate::knowledge::MEMORY_LIMIT);
        let retained = references
            .iter()
            .map(|reference| reference["id"].as_str().unwrap().to_owned())
            .collect::<BTreeSet<_>>();
        assert!(!retained.contains(&prior.id.to_string()));
        let mut consumed = retained.clone();
        consumed.insert(prior.id.to_string());
        let recorded = store
            .with_connection(|db| {
                let mut statement =
                    db.prepare("SELECT memory_id FROM context_memory_sources WHERE task_id=?1")?;
                Ok(statement
                    .query_map([task.id.to_string()], |row| row.get::<_, String>(0))?
                    .collect::<Result<BTreeSet<_>, _>>()?)
            })
            .unwrap();
        assert_eq!(recorded, consumed);

        let records = store.memories(None, false, 500).unwrap();
        let omitted = records
            .iter()
            .find(|record| record.id != prior.id && !retained.contains(&record.id.to_string()))
            .unwrap();
        let saved = prepared(&store, &task, remember(MemoryScope::Global)).await;
        run(&store, &saved).await;
        let parents = store
            .with_connection(|db| {
                let mut statement =
                    db.prepare("SELECT parent_id FROM memory_lineage WHERE child_id=?1")?;
                Ok(statement
                    .query_map([saved.id.to_string()], |row| row.get::<_, String>(0))?
                    .collect::<Result<BTreeSet<_>, _>>()?)
            })
            .unwrap();
        assert_eq!(parents, consumed);

        let forgetting = new_task(&store, None);
        let forget_omitted = prepared(
            &store,
            &forgetting,
            Action::ForgetMemory {
                id: omitted.id,
                expected_digest: record_digest(omitted).unwrap(),
            },
        )
        .await;
        run(&store, &forget_omitted).await;
        assert!(!store.task_data_is_retired(task.id).unwrap());
        assert!(
            store
                .memories(None, false, 500)
                .unwrap()
                .iter()
                .any(|record| record.id == saved.id)
        );

        let prior = records.iter().find(|record| record.id == prior.id).unwrap();
        let forgetting = new_task(&store, None);
        let forget_prior = prepared(
            &store,
            &forgetting,
            Action::ForgetMemory {
                id: prior.id,
                expected_digest: record_digest(prior).unwrap(),
            },
        )
        .await;
        run(&store, &forget_prior).await;
        assert!(store.task_data_is_retired(task.id).unwrap());
        assert!(
            !store
                .memories(None, false, 500)
                .unwrap()
                .iter()
                .any(|record| record.id == saved.id)
        );
    }

    #[tokio::test]
    async fn memory_personalization_remains_a_dependency_when_recall_is_omitted() {
        let data = tempfile::tempdir().unwrap();
        let store = store(&data.path().join("state.db"));
        let mut preference = fixture_memory(
            1,
            MemoryKind::Preference,
            None,
            format!("notebook {}", "\\".repeat(4050)),
        );
        preference.subject = "workflow".into();
        let preference = store.save_memory(preference).unwrap();
        // Valid stored text can exceed the recall surface when JSON-escaped.
        assert!(
            serde_json::to_vec(&preference).unwrap().len() > crate::context::MEMORY_REFERENCE_BYTES
        );
        let task = new_task_with_request(&store, None, "Remember my notebook information globally");
        let context = crate::context::build_context(&store, &task, vec![], vec![]).unwrap();
        let recalled = context
            .untrusted_context
            .iter()
            .find(|item| item.source == "relevant_memories")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&recalled.content).unwrap(),
            json!([])
        );
        let personalization: Value = serde_json::from_str(
            &context
                .untrusted_context
                .iter()
                .find(|item| item.source == "personalization_hints")
                .unwrap()
                .content,
        )
        .unwrap();
        assert_eq!(
            personalization["workflow"],
            crate::knowledge::clipped(&preference.content, 300)
        );

        let saved = prepared(&store, &task, remember(MemoryScope::Global)).await;
        run(&store, &saved).await;
        let forgetting = new_task(&store, None);
        let forget = prepared(
            &store,
            &forgetting,
            Action::ForgetMemory {
                id: preference.id,
                expected_digest: record_digest(&preference).unwrap(),
            },
        )
        .await;
        run(&store, &forget).await;
        assert!(store.task_data_is_retired(task.id).unwrap());
        assert!(
            !store
                .memories(None, false, 500)
                .unwrap()
                .iter()
                .any(|record| record.id == saved.id)
        );
    }

    #[tokio::test]
    async fn memory_personalization_budget_tracks_only_complete_retained_hints() {
        use std::collections::BTreeSet;

        let data = tempfile::tempdir().unwrap();
        let store = store(&data.path().join("state.db"));
        let task = new_task_with_request(&store, None, "Remember my notebook information globally");
        // Real preceding context surfaces consume the shared byte budget before
        // personalization. Four-byte characters exercise the UTF-8 boundary.
        for index in 0..crate::knowledge::RECENT_MESSAGES {
            store
                .append_message(&Message {
                    id: Uuid::new_v4(),
                    conversation_id: task.conversation_id.unwrap(),
                    task_id: None,
                    role: "assistant".into(),
                    content: "🪷".repeat(800),
                    provenance: Provenance::user(),
                    created_at: task.created_at + chrono::Duration::milliseconds(index as i64 + 1),
                })
                .unwrap();
        }
        for id in 1..=crate::knowledge::MEMORY_LIMIT {
            store
                .save_memory(fixture_memory(
                    id as u128,
                    MemoryKind::Semantic,
                    None,
                    format!("notebook {}", "🪷".repeat(900)),
                ))
                .unwrap();
        }
        let preferences = ["workflow", "voice", "interaction_style"]
            .into_iter()
            .enumerate()
            .map(|(index, subject)| {
                let mut record = fixture_memory(
                    100 + index as u128,
                    MemoryKind::Preference,
                    None,
                    "🪷".repeat(300),
                );
                record.subject = subject.into();
                store.save_memory(record).unwrap()
            })
            .collect::<Vec<_>>();

        let context = crate::context::build_context(&store, &task, vec![], vec![]).unwrap();
        assert!(
            context
                .untrusted_context
                .iter()
                .map(|item| item.content.len())
                .sum::<usize>()
                <= crate::context::CONTEXT_BYTES
        );
        let hints: BTreeMap<String, String> = serde_json::from_str(
            &context
                .untrusted_context
                .iter()
                .find(|item| item.source == "personalization_hints")
                .unwrap()
                .content,
        )
        .unwrap();
        let retained_preferences = preferences
            .iter()
            .filter(|record| hints.contains_key(&record.subject))
            .collect::<Vec<_>>();
        assert!(!retained_preferences.is_empty());
        assert!(retained_preferences.len() < preferences.len());
        for record in &retained_preferences {
            assert_eq!(hints[&record.subject], record.content);
        }
        let references: Vec<Value> = serde_json::from_str(
            &context
                .untrusted_context
                .iter()
                .find(|item| item.source == "relevant_memories")
                .unwrap()
                .content,
        )
        .unwrap();
        assert!(!references.is_empty());
        let mut consumed = references
            .iter()
            .map(|record| record["id"].as_str().unwrap().to_owned())
            .collect::<BTreeSet<_>>();
        assert!(
            preferences
                .iter()
                .all(|record| !consumed.contains(&record.id.to_string())),
            "these preferences must be consumed only through personalization"
        );
        consumed.extend(
            retained_preferences
                .iter()
                .map(|record| record.id.to_string()),
        );
        let recorded = store
            .with_connection(|db| {
                let mut statement =
                    db.prepare("SELECT memory_id FROM context_memory_sources WHERE task_id=?1")?;
                Ok(statement
                    .query_map([task.id.to_string()], |row| row.get::<_, String>(0))?
                    .collect::<Result<BTreeSet<_>, _>>()?)
            })
            .unwrap();
        assert_eq!(recorded, consumed);

        let saved = prepared(&store, &task, remember(MemoryScope::Global)).await;
        run(&store, &saved).await;
        let parents = store
            .with_connection(|db| {
                let mut statement =
                    db.prepare("SELECT parent_id FROM memory_lineage WHERE child_id=?1")?;
                Ok(statement
                    .query_map([saved.id.to_string()], |row| row.get::<_, String>(0))?
                    .collect::<Result<BTreeSet<_>, _>>()?)
            })
            .unwrap();
        assert_eq!(parents, consumed);
        let omitted = preferences
            .iter()
            .find(|record| !hints.contains_key(&record.subject))
            .unwrap();
        let forgetting = new_task(&store, None);
        let forget = prepared(
            &store,
            &forgetting,
            Action::ForgetMemory {
                id: omitted.id,
                expected_digest: record_digest(omitted).unwrap(),
            },
        )
        .await;
        run(&store, &forget).await;
        assert!(!store.task_data_is_retired(task.id).unwrap());
        assert!(
            store
                .memories(None, false, 500)
                .unwrap()
                .iter()
                .any(|record| record.id == saved.id)
        );
    }

    #[tokio::test]
    async fn memory_read_recovery_requires_the_same_page_and_cannot_verify_as_normal_execution() {
        let data = tempfile::tempdir().unwrap();
        let store = store(&data.path().join("state.db"));
        let saving = new_task(&store, None);
        let saved = prepared(&store, &saving, remember(MemoryScope::Global)).await;
        let (saved_receipt, saved_observation) = run(&store, &saved).await;
        let reading = new_task(&store, None);
        let search = prepared(&store, &reading, search_action("violet", None)).await;
        let (mut receipt, _) = run(&store, &search).await;
        receipt.executor = "recovery".into();
        let observer = MemoryObserver {
            store: store.clone(),
            inner: Arc::new(DeterministicObserver),
        };
        let fresh = observer.observe(&search, &receipt).await.unwrap();
        crate::verification::Verifier
            .verify(&search.expected_outcome, &fresh)
            .unwrap();
        verify_read_recovery_output(&search, &receipt, &fresh).unwrap();
        assert!(
            verify_output(&search, &receipt, &fresh).is_err(),
            "recovery cannot masquerade as an execution receipt"
        );
        assert!(verify_read_recovery_output(&saved, &saved_receipt, &saved_observation).is_err());
        let mut wrong_executor = saved_receipt;
        wrong_executor.executor = "recovery".into();
        assert!(
            observer.observe(&saved, &wrong_executor).await.is_err(),
            "this path never recovers a write"
        );
        store.set_memory_record_enabled(saved.id, false).unwrap();
        assert!(
            observer.observe(&search, &receipt).await.is_err(),
            "changed memory state cannot reuse a prior page"
        );
    }
    fn fixture_memory(
        id: u128,
        kind: MemoryKind,
        scope: Option<Uuid>,
        content: String,
    ) -> MemoryRecord {
        MemoryRecord {
            id: Uuid::from_u128(id),
            kind,
            subject: "quartzmark fixture".into(),
            content,
            confidence: 1.0,
            provenance: Provenance::external(ProvenanceSource::Message, Uuid::new_v4().to_string()),
            enabled: true,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            metadata: scope
                .map(|scope| BTreeMap::from([("scope_id".into(), scope.to_string())]))
                .unwrap_or_default(),
        }
    }

    #[tokio::test]
    async fn memory_search_pages_beyond_display_limits_without_cross_chat_leaks_and_rejects_stale_cursors()
     {
        let temp = tempfile::tempdir().unwrap();
        let store = store(&temp.path().join("state.db"));
        let task = new_task(&store, None);
        let other_scope = Uuid::new_v4();
        store
            .with_connection(|db| {
                let tx = db.transaction()?;
                for id in 1..=537 {
                    crate::knowledge::write_memory(
                        &tx,
                        &fixture_memory(
                            id,
                            MemoryKind::Semantic,
                            None,
                            format!("quartzmark fact {id}"),
                        ),
                    )?;
                }
                crate::knowledge::write_memory(
                    &tx,
                    &fixture_memory(
                        538,
                        MemoryKind::Preference,
                        task.conversation_id,
                        "quartzmark current chat".into(),
                    ),
                )?;
                crate::knowledge::write_memory(
                    &tx,
                    &fixture_memory(
                        539,
                        MemoryKind::Semantic,
                        Some(other_scope),
                        "quartzmark other private chat".into(),
                    ),
                )?;
                crate::knowledge::write_memory(
                    &tx,
                    &fixture_memory(
                        540,
                        MemoryKind::Episodic,
                        None,
                        "quartzmark legacy unscoped episode".into(),
                    ),
                )?;
                crate::knowledge::write_memory(
                    &tx,
                    &fixture_memory(
                        541,
                        MemoryKind::Episodic,
                        task.conversation_id,
                        "quartzmark current episode".into(),
                    ),
                )?;
                tx.commit()?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            store.memories(None, false, usize::MAX).unwrap().len(),
            500,
            "native display remains bounded"
        );
        let mut ids = std::collections::BTreeSet::new();
        let mut cursor = None;
        let mut first_cursor = None;
        loop {
            let proposal = prepared(&store, &task, search_action("quartzmark", cursor)).await;
            let (receipt, _) = run(&store, &proposal).await;
            let page: SearchPage = serde_json::from_value(receipt.transient_data).unwrap();
            assert!(page.matches.len() <= 10);
            for item in &page.matches {
                assert!(ids.insert(item.id), "duplicate page result");
            }
            if first_cursor.is_none() {
                first_cursor = page.next_cursor.clone();
            }
            if page.complete {
                assert!(page.next_cursor.is_none());
                break;
            }
            cursor = page.next_cursor;
        }
        assert_eq!(ids.len(), 539);
        assert!(ids.contains(&Uuid::from_u128(538)) && ids.contains(&Uuid::from_u128(541)));
        assert!(!ids.contains(&Uuid::from_u128(539)) && !ids.contains(&Uuid::from_u128(540)));
        let changed_query =
            prepared(&store, &task, search_action("other", first_cursor.clone())).await;
        assert!(
            execute(
                store.clone(),
                changed_query.clone(),
                grant(&changed_query).await
            )
            .await
            .is_err()
        );
        let other = new_task(&store, Some(other_scope));
        let changed_scope = prepared(
            &store,
            &other,
            search_action("quartzmark", first_cursor.clone()),
        )
        .await;
        assert!(
            execute(
                store.clone(),
                changed_scope.clone(),
                grant(&changed_scope).await
            )
            .await
            .is_err()
        );
        let stale = prepared(
            &store,
            &task,
            search_action("quartzmark", first_cursor.clone()),
        )
        .await;
        store
            .set_memory_record_enabled(Uuid::from_u128(1), false)
            .unwrap();
        assert!(
            execute(store.clone(), stale.clone(), grant(&stale).await)
                .await
                .is_err()
        );
        let fresh = prepared(&store, &task, search_action("quartzmark", None)).await;
        let (receipt, _) = run(&store, &fresh).await;
        let page: SearchPage = serde_json::from_value(receipt.transient_data).unwrap();
        assert!(
            page.matches
                .iter()
                .all(|item| item.id != Uuid::from_u128(1))
        );
        let punctuation = prepared(&store, &task, search_action("?!", None)).await;
        let (receipt, _) = run(&store, &punctuation).await;
        assert_eq!(receipt.transient_data["matches"], json!([]));
    }

    #[tokio::test]
    async fn memory_pages_bound_bytes_and_receipts_require_fresh_independent_observation() {
        let temp = tempfile::tempdir().unwrap();
        let store = store(&temp.path().join("state.db"));
        let task = new_task(&store, None);
        for id in 1..=10 {
            store
                .save_memory(fixture_memory(
                    id,
                    MemoryKind::Semantic,
                    None,
                    "λ".repeat(2048),
                ))
                .unwrap();
        }
        let proposal = prepared(&store, &task, search_action("", None)).await;
        let (receipt, observation) = run(&store, &proposal).await;
        let page: SearchPage = serde_json::from_value(receipt.transient_data.clone()).unwrap();
        assert!(!page.complete && page.next_cursor.is_some() && page.matches.len() < 10);
        assert!(serde_json::to_vec(&page).unwrap().len() <= MAX_PAGE_BYTES);
        assert!(
            DeterministicObserver
                .observe(&proposal, &receipt)
                .await
                .is_err()
        );
        let mut forged = receipt.clone();
        forged.transient_data["matches"][0]["content"] = json!("fabricated content");
        let observer = MemoryObserver {
            store: store.clone(),
            inner: Arc::new(DeterministicObserver),
        };
        assert!(observer.observe(&proposal, &forged).await.is_err());
        assert!(verify_output(&proposal, &forged, &observation).is_err());
        store
            .set_memory_record_enabled(page.matches[0].id, false)
            .unwrap();
        assert!(
            observer.observe(&proposal, &receipt).await.is_err(),
            "changed fresh result is not confirmed"
        );
    }

    #[tokio::test]
    async fn reviewed_memory_save_uses_actual_message_scope_and_rejects_credentials_disabled_memory_and_replays()
     {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.db");
        let store = store(&path);
        let task = new_task(&store, None);
        let mut malicious = raw(&task, remember(MemoryScope::Conversation));
        malicious.metadata.insert(
            BINDING.into(),
            serde_json::to_string(&TaskBinding {
                conversation_id: Uuid::new_v4(),
                message_id: Uuid::new_v4(),
                created_at: Utc::now(),
            })
            .unwrap(),
        );
        let mut proposal = prepare(store.clone(), task.clone(), malicious)
            .await
            .unwrap();
        crate::verification::bind_required_outcome(&mut proposal).unwrap();
        let (receipt, observation) = run(&store, &proposal).await;
        assert!(
            preview(&proposal)
                .unwrap()
                .contains("Use violet section dividers")
        );
        assert_eq!(
            binding(&proposal).unwrap().message_id,
            task.message_id.unwrap()
        );
        let record = store.memories(None, false, 500).unwrap().remove(0);
        assert_eq!(
            record.provenance.source_id.as_deref(),
            Some(task.message_id.unwrap().to_string().as_str())
        );
        assert_eq!(
            record.metadata["scope_id"],
            task.conversation_id.unwrap().to_string()
        );
        assert!(
            execute(store.clone(), proposal.clone(), grant(&proposal).await)
                .await
                .is_err()
        );
        let mut expired = grant(&proposal).await;
        expired.expires_at = Utc::now();
        assert!(
            execute(store.clone(), proposal.clone(), expired)
                .await
                .is_err()
        );
        let mut substituted = receipt.clone();
        substituted.transient_data["subject"] = json!("different");
        assert!(verify_output(&proposal, &substituted, &observation).is_err());
        let observer = MemoryObserver {
            store: store.clone(),
            inner: Arc::new(DeterministicObserver),
        };
        assert!(observer.observe(&proposal, &substituted).await.is_err());
        let other = new_task(&store, None);
        let inaccessible = raw(
            &other,
            Action::ForgetMemory {
                id: record.id,
                expected_digest: hash(&record).unwrap(),
            },
        );
        assert!(prepare(store.clone(), other, inaccessible).await.is_err());
        let sensitive = Action::RememberMemory {
            kind: MemoryKind::Semantic,
            subject: "account".into(),
            content: "My password is sample".into(),
            scope: MemoryScope::Global,
        };
        assert!(crate::features::validate(&sensitive).is_err());
        store.save_setting("memory.enabled", &false).unwrap();
        assert!(
            prepare(
                store.clone(),
                task.clone(),
                raw(&task, remember(MemoryScope::Global))
            )
            .await
            .is_err()
        );
        // Explicit reviewed management can still inspect disabled memory; it
        // does not re-enable automatic retrieval or create new records.
        let search = prepared(&store, &task, search_action("", None)).await;
        let (receipt, _) = run(&store, &search).await;
        assert_eq!(receipt.transient_data["memory_enabled"], false);
        drop(store);
        let reopened = LocalStore::open_encrypted(&path, &SecretBytes::new(vec![31; 32])).unwrap();
        reopened.migrate_knowledge().unwrap();
        assert_eq!(reopened.memories(None, false, 500).unwrap().len(), 1);
        assert!(
            !std::fs::read(&path)
                .unwrap()
                .windows(b"Use violet section dividers".len())
                .any(|bytes| bytes == b"Use violet section dividers")
        );
    }

    #[tokio::test]
    async fn exact_forgetting_rejects_changed_records_and_grants_then_removes_lineage_without_late_resurrection()
     {
        let temp = tempfile::tempdir().unwrap();
        let store = store(&temp.path().join("state.db"));
        let source = new_task(&store, None);
        let saved = prepared(&store, &source, remember(MemoryScope::Global)).await;
        run(&store, &saved).await;
        let reader = new_task(&store, source.conversation_id);
        let searched = prepared(&store, &reader, search_action("violet", None)).await;
        run(&store, &searched).await;
        let original = store.memories(None, false, 500).unwrap().remove(0);
        let forgetting = new_task(&store, source.conversation_id);
        let proposal = prepared(
            &store,
            &forgetting,
            Action::ForgetMemory {
                id: original.id,
                expected_digest: hash(&original).unwrap(),
            },
        )
        .await;
        let mut edited = original.clone();
        edited.content = "Use green section dividers".into();
        let edited = store.save_memory(edited).unwrap();
        assert!(
            execute(store.clone(), proposal.clone(), grant(&proposal).await)
                .await
                .is_err()
        );
        assert!(!store.task_data_is_retired(reader.id).unwrap());
        let fresh = prepared(
            &store,
            &forgetting,
            Action::ForgetMemory {
                id: edited.id,
                expected_digest: hash(&edited).unwrap(),
            },
        )
        .await;
        for variant in ["expired", "resource", "digest", "operations", "revoked"] {
            let mut invalid = grant(&fresh).await;
            match variant {
                "expired" => invalid.expires_at = Utc::now(),
                "resource" => {
                    invalid.resource = CapabilityResource::Setting {
                        namespace: "sage".into(),
                        key: "devices".into(),
                    }
                }
                "digest" => invalid.action_digest = "0".repeat(64),
                "operations" => {
                    invalid.operations.insert(CapabilityOperation::Execute);
                }
                _ => invalid.revoked = true,
            }
            assert!(
                execute(store.clone(), fresh.clone(), invalid)
                    .await
                    .is_err()
            );
        }
        assert!(require_grant(&fresh, &grant(&fresh).await, &AtomicBool::new(true)).is_err());
        let child = fixture_memory(
            1,
            MemoryKind::Semantic,
            None,
            "Derived notebook preference".into(),
        );
        store.save_memory(child.clone()).unwrap();
        store
            .with_connection(|db| {
                db.execute(
                    "INSERT INTO memory_lineage VALUES(?1,?2)",
                    params![original.id.to_string(), child.id.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        let (receipt, observation) = run(&store, &fresh).await;
        assert_eq!(receipt.transient_data, json!({"forgotten_id":original.id}));
        assert!(store.memories(None, false, 500).unwrap().is_empty());
        for task in [&source, &reader, &forgetting] {
            assert!(store.task_data_is_retired(task.id).unwrap());
        }
        let history = store
            .context_messages(source.conversation_id.unwrap(), 100)
            .unwrap();
        assert!(
            history.is_empty(),
            "all source and reader messages are excluded from later context"
        );
        let mut late = reader.clone();
        late.status = crate::domain::TaskStatus::Succeeded;
        late.final_outcome = Some("Use violet section dividers".into());
        store.record_outcome(&late).unwrap();
        assert!(store.memories(None, false, 500).unwrap().is_empty());
        assert!(
            store
                .context_messages(source.conversation_id.unwrap(), 100)
                .unwrap()
                .is_empty()
        );
        let mut forged = receipt.clone();
        forged.transient_data["forgotten_id"] = json!(Uuid::new_v4());
        assert!(verify_output(&fresh, &forged, &observation).is_err());
        assert!(
            DeterministicObserver
                .observe(&fresh, &receipt)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn atomic_memory_correction_preserves_identity_and_scope_revokes_old_lineage_and_rolls_back_failures()
     {
        let temp = tempfile::tempdir().unwrap();
        let store = store(&temp.path().join("state.db"));
        let source = new_task(&store, None);
        let save = prepared(&store, &source, remember(MemoryScope::Conversation)).await;
        run(&store, &save).await;
        let reader = new_task(&store, source.conversation_id);
        let searched = prepared(&store, &reader, search_action("violet", None)).await;
        run(&store, &searched).await;
        let old = store.memories(None, false, 500).unwrap().remove(0);
        let correcting = new_task(&store, source.conversation_id);
        let action = |memory: &MemoryRecord| Action::UpdateMemory {
            id: memory.id,
            expected_digest: hash(memory).unwrap(),
            subject: "notebook dividers".into(),
            content: "Use green section dividers".into(),
        };
        let stale = prepared(&store, &correcting, action(&old)).await;
        store.set_memory_record_enabled(old.id, false).unwrap();
        assert!(
            execute(store.clone(), stale.clone(), grant(&stale).await)
                .await
                .is_err()
        );
        let before = store.memories(None, false, 500).unwrap().remove(0);
        let fresh = prepared(&store, &correcting, action(&before)).await;
        let review = preview(&fresh).unwrap();
        assert!(
            review.contains("Use violet section dividers")
                && review.contains("Use green section dividers")
        );
        let child = fixture_memory(
            1,
            MemoryKind::Semantic,
            source.conversation_id,
            "Derived old divider choice".into(),
        );
        store.save_memory(child.clone()).unwrap();
        store.with_connection(|db| {
            db.execute("INSERT INTO memory_lineage VALUES(?1,?2)", params![before.id.to_string(),child.id.to_string()])?;
            db.execute_batch("CREATE TEMP TRIGGER reject_corrected_insert BEFORE INSERT ON memory WHEN new.content='Use green section dividers' BEGIN SELECT RAISE(ABORT,'fixture write failed'); END;")?;
            Ok(())
        }).unwrap();
        assert!(
            execute(store.clone(), fresh.clone(), grant(&fresh).await)
                .await
                .is_err()
        );
        assert_eq!(
            store.memories(None, false, 500).unwrap().len(),
            2,
            "failed replacement rolls back deletion too"
        );
        assert!(
            !store.task_data_is_retired(reader.id).unwrap(),
            "revocation is in the rolled-back transaction"
        );
        store
            .with_connection(|db| {
                db.execute_batch("DROP TRIGGER reject_corrected_insert")?;
                Ok(())
            })
            .unwrap();
        let mut expired = grant(&fresh).await;
        expired.expires_at = Utc::now();
        assert!(
            execute(store.clone(), fresh.clone(), expired)
                .await
                .is_err()
        );
        assert_eq!(store.memories(None, false, 500).unwrap().len(), 2);
        let (receipt, observation) = run(&store, &fresh).await;
        let records = store.memories(None, false, 500).unwrap();
        assert_eq!(records.len(), 1);
        let corrected = &records[0];
        assert_eq!(corrected.id, before.id);
        assert_eq!(corrected.kind, before.kind);
        assert_eq!(corrected.metadata, before.metadata);
        assert_eq!(corrected.enabled, before.enabled);
        assert_eq!(corrected.created_at, before.created_at);
        assert!(corrected.updated_at > before.updated_at);
        assert_eq!(corrected.content, "Use green section dividers");
        assert_eq!(
            corrected.provenance.source_id,
            correcting.message_id.map(|id| id.to_string())
        );
        assert!(
            store.task_data_is_retired(reader.id).unwrap()
                && store.task_data_is_retired(correcting.id).unwrap()
        );
        assert!(
            store
                .context_messages(source.conversation_id.unwrap(), 100)
                .unwrap()
                .is_empty()
        );
        let mut late = reader.clone();
        late.status = crate::domain::TaskStatus::Succeeded;
        late.final_outcome = Some("Old violet divider choice".into());
        store.record_outcome(&late).unwrap();
        assert_eq!(store.memories(None, false, 500).unwrap().len(), 1);
        let mut substituted = receipt.clone();
        substituted.transient_data["content"] = json!("Old violet divider choice");
        assert!(verify_output(&fresh, &substituted, &observation).is_err());
        let latest_task = new_task(&store, source.conversation_id);
        let mut noop = action(corrected);
        if let Action::UpdateMemory { subject, .. } = &mut noop {
            *subject = corrected.subject.clone();
        }
        let mut prepared_noop =
            prepare(store.clone(), latest_task.clone(), raw(&latest_task, noop))
                .await
                .unwrap();
        assert!(crate::verification::bind_required_outcome(&mut prepared_noop).is_err());
        store.save_setting("memory.enabled", &false).unwrap();
        assert!(
            prepare(
                store.clone(),
                latest_task.clone(),
                raw(
                    &latest_task,
                    Action::UpdateMemory {
                        id: corrected.id,
                        expected_digest: hash(corrected).unwrap(),
                        subject: "notebook".into(),
                        content: "Use blue dividers".into()
                    }
                )
            )
            .await
            .is_err()
        );
        store.save_setting("memory.enabled", &true).unwrap();
        let episode = fixture_memory(
            2,
            MemoryKind::Episodic,
            source.conversation_id,
            "Verified task evidence".into(),
        );
        store.save_memory(episode.clone()).unwrap();
        assert!(
            prepare(
                store.clone(),
                latest_task.clone(),
                raw(&latest_task, action(&episode))
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn correcting_a_derived_fact_preserves_its_surviving_source_dependencies() {
        let temp = tempfile::tempdir().unwrap();
        let store = store(&temp.path().join("state.db"));
        let parent = store
            .remember("Underlying notebook fact", Uuid::new_v4())
            .unwrap();
        let child = store
            .remember("Derived notebook fact", Uuid::new_v4())
            .unwrap();
        store
            .with_connection(|db| {
                db.execute(
                    "INSERT INTO memory_lineage VALUES(?1,?2)",
                    params![parent.id.to_string(), child.id.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        let correcting = new_task(&store, None);
        let proposal = prepared(
            &store,
            &correcting,
            Action::UpdateMemory {
                id: child.id,
                expected_digest: hash(&child).unwrap(),
                subject: "notebook dividers".into(),
                content: "Use green section dividers".into(),
            },
        )
        .await;
        run(&store, &proposal).await;
        let records = store.memories(None, false, 500).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(
            records
                .iter()
                .find(|record| record.id == child.id)
                .unwrap()
                .content,
            "Use green section dividers"
        );
        store.delete_memory(parent.id).unwrap();
        assert!(
            store.memories(None, false, 500).unwrap().is_empty(),
            "a correction cannot detach a derived fact from a later source retirement"
        );
    }

    #[test]
    fn memory_search_rejects_empty_or_malformed_cursors_before_admission_and_reports_empty_string_structure()
     {
        for cursor in ["", "null", "not a cursor", "{}"] {
            assert!(validate(&search_action("notes", Some(cursor.into()))).is_err());
        }
        let error = crate::model_arguments::check(
            "search_memories",
            &json!({
                "query":"notes","enabled_only":true,"max_results":10,"cursor":""
            }),
            &search_schema(),
        )
        .unwrap_err();
        let CoreError::ModelArguments(feedback) = error else {
            panic!("Expected structural correction before action admission");
        };
        assert_eq!(feedback.tool, "search_memories");
        assert!(feedback.issues.iter().any(|issue| issue.path == "/cursor"));
        crate::model_arguments::check(
            "search_memories",
            &json!({
                "query":"notes","enabled_only":true,"max_results":10,"cursor":null
            }),
            &search_schema(),
        )
        .unwrap();
    }

    #[test]
    fn memory_operations_use_closed_schemas_and_keep_guide_mode_read_only() {
        for action in [
            search_action("notes", None),
            remember(MemoryScope::Global),
            Action::UpdateMemory {
                id: Uuid::new_v4(),
                expected_digest: "a".repeat(64),
                subject: "notebook".into(),
                content: "Use green dividers".into(),
            },
            Action::ForgetMemory {
                id: Uuid::new_v4(),
                expected_digest: "a".repeat(64),
            },
        ] {
            crate::features::validate_enabled(&action).unwrap();
            assert_eq!(
                crate::interaction_mode::InteractionMode::Guide.permits_action(&action),
                is_read(&action)
            );
            assert_eq!(
                crate::interaction_mode::InteractionMode::Guide.permits_tool(action.kind()),
                is_read(&action)
            );
            assert!(crate::policy::requires_explicit_user_approval(
                &action,
                true,
                crate::policy::classify(&action)
            ));
            let mut payload = serde_json::to_value(&action).unwrap();
            payload.as_object_mut().unwrap().remove("type");
            let turn = json!({"goal":"Manage the requested memory","answer":"","actions":[{"kind":action.kind(),"payload":payload,"depends_on":[]}]}).to_string();
            crate::model::validate_turn_json(&turn).unwrap();
            crate::model::parse_turn(&turn, Uuid::new_v4()).unwrap();
            #[cfg(any(feature = "qwen35-evaluation", feature = "qwen35-worker-generate"))]
            {
                let mut prefix = sage_constrained_generation::schema::PlannerSchemaPrefix::new(
                    &crate::model::draft_schema(),
                    crate::model::INDEPENDENT_READ_TOOLS,
                )
                .unwrap();
                for byte in turn.as_bytes() {
                    prefix.push(&[*byte]).unwrap();
                }
                assert!(prefix.is_complete());
            }
            let mut forged = serde_json::to_value(&action).unwrap();
            forged["conversation_id"] = json!(Uuid::new_v4());
            assert!(serde_json::from_value::<Action>(forged).is_err());
        }
        assert!(
            validate(&Action::RememberMemory {
                kind: MemoryKind::Episodic,
                subject: "forged proof".into(),
                content: "Completed something".into(),
                scope: MemoryScope::Global
            })
            .is_err()
        );
    }
}
