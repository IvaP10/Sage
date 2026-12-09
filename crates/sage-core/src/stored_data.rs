//! An inventory of the records Sage retains in its local store.

use chrono::Utc;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    CoreError, CoreResult,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    contracts::Verdict,
    domain::{
        Action, ActionProposal, ActionStatus, ExecutionDomain, Provenance, ProvenanceSource, Task,
        TaskStatus,
    },
    execution::{ExecutionReceipt, io::bounded_read},
    observation::{Evidence, Observation},
    storage::LocalStore,
};

pub(crate) const TOOL: &str = "inspect_stored_data";
pub(crate) const FEATURE: &str = "stored_data_v1";
pub(crate) const RESOURCE: &str = "stored_data";
pub(crate) const DESCRIPTION: &str =
    "Display an inventory of the information Sage retains on this Mac. No arguments are needed.";

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Inventory {
    pub chats: u64,
    pub archived_chats: u64,
    pub messages: u64,
    pub preferences: u64,
    pub saved_memory: u64,
    pub episodic_memory: u64,
    pub task_runs: u64,
    pub skills: u64,
    pub workflows: u64,
    pub schedules: u64,
    pub saved_devices: u64,
    pub model_connections: u64,
}

fn inventory(db: &Connection) -> CoreResult<Inventory> {
    let mut result = db.query_row(
        "SELECT
            (SELECT COUNT(*) FROM conversations WHERE archived=0),
            (SELECT COUNT(*) FROM conversations WHERE archived=1),
            (SELECT COUNT(*) FROM messages),
            (SELECT COUNT(*) FROM memory WHERE kind='preference'),
            (SELECT COUNT(*) FROM memory WHERE kind='semantic'),
            (SELECT COUNT(*) FROM memory WHERE kind='episodic'),
            (SELECT COUNT(*) FROM tasks),
            (SELECT COUNT(*) FROM skills),
            (SELECT COUNT(*) FROM workflows),
            (SELECT COUNT(*) FROM schedules)",
        [],
        |row| {
            Ok(Inventory {
                chats: row.get(0)?,
                archived_chats: row.get(1)?,
                messages: row.get(2)?,
                preferences: row.get(3)?,
                saved_memory: row.get(4)?,
                episodic_memory: row.get(5)?,
                task_runs: row.get(6)?,
                skills: row.get(7)?,
                workflows: row.get(8)?,
                schedules: row.get(9)?,
                saved_devices: 0,
                model_connections: 0,
            })
        },
    )?;
    result.saved_devices = crate::companion_devices::inventory_count(db)?;
    result.model_connections = crate::model_configuration::inventory_count(db)?;
    Ok(result)
}

pub(crate) async fn read(store: LocalStore, report: Option<Uuid>) -> CoreResult<Inventory> {
    if store.is_locked() {
        return Err(CoreError::PermissionRequired(
            "Open protected history to view stored data.".into(),
        ));
    }
    bounded_read(move |_| store.with_connection(|db| {
        let snapshot = db.transaction()?;
        Ok((|| -> CoreResult<Inventory> {
            if let Some(task) = report {
                let retained: bool = snapshot.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tasks t WHERE t.id=?1 AND t.status='succeeded'
                        AND NOT EXISTS(SELECT 1 FROM retired_task_data x WHERE x.task_id=t.id)
                        AND EXISTS(SELECT 1 FROM actions a JOIN action_journal j ON j.run_id=a.task_id AND j.action_id=a.id
                            WHERE a.task_id=t.id AND a.kind=?2 AND a.status='succeeded' AND j.state='confirmed'))",
                    rusqlite::params![task.to_string(), TOOL],
                    |row| row.get(0),
                )?;
                if !retained {
                    return Err(CoreError::InvalidAction("That stored data report is no longer available.".into()));
                }
            }
            inventory(&snapshot)
        })())
    })?).await
}

pub(crate) fn requested(task: &Task) -> Option<Action> {
    if task.background || task.workflow_run || task.is_setup_check() {
        return None;
    }
    let plain = crate::share_reference::unquoted_text(&task.request);
    if plain.trim_start().starts_with(['\'', '‘']) {
        return None;
    }
    let tokens = plain
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty());
    let words: Vec<_> = tokens.collect();
    let request = words
        .strip_prefix(&["hey", "sage"])
        .or_else(|| words.strip_prefix(&["sage"]))
        .unwrap_or(&words);
    let request = request.strip_prefix(&["please"]).unwrap_or(request);
    let request = ["can", "could", "would"]
        .into_iter()
        .find_map(|prefix| request.strip_prefix(&[prefix, "you"]))
        .unwrap_or(request);
    let request = request.strip_prefix(&["please"]).unwrap_or(request);
    let has = |choices: &[&str]| request.iter().any(|word| choices.contains(word));
    let about_self = request.windows(2).any(|part| part == ["about", "me"]);
    let asks_for_inventory = has(&["data", "information", "records", "inventory"])
        || (about_self && request.first() == Some(&"what") && has(&["remember", "remembers"]));
    let inventory_request = request.first().is_some_and(|word| {
        ["what", "which", "show", "view", "display", "list", "tell"].contains(word)
    }) && has(&[
        "store",
        "stored",
        "stores",
        "save",
        "saved",
        "saves",
        "keep",
        "keeps",
        "retained",
        "retain",
        "retains",
        "remember",
        "remembers",
    ]) && asks_for_inventory
        && (about_self
            || (!has(&["about"]) && has(&["sage", "locally", "my", "local", "your", "you"])))
        && !has(&[
            "not", "dont", "don", "never", "then", "and", "also", "except", "only", "outside",
            "send", "export", "how", "if", "anyone", "else", "example", "quoted", "files",
            "folder",
        ]);
    inventory_request.then_some(Action::InspectStoredData {})
}

pub(crate) fn bind(task: &Task, proposal: &ActionProposal) -> CoreResult<()> {
    if requested(task).as_ref() != Some(&proposal.action)
        || proposal.metadata.contains_key("streamed_prefix")
        || task.current_actions().any(|(id, _)| *id != proposal.id)
    {
        return Err(CoreError::PermissionRequired(
            "Ask to view Sage's stored data in a foreground chat.".into(),
        ));
    }
    Ok(())
}

pub(crate) fn resource() -> CapabilityResource {
    CapabilityResource::Setting {
        namespace: "sage".into(),
        key: RESOURCE.into(),
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    inventory_sha256: String,
}

async fn receipt(store: &LocalStore) -> CoreResult<Receipt> {
    let inventory = read(store.clone(), None).await?;
    let inventory_sha256 = format!("{:x}", Sha256::digest(serde_json::to_vec(&inventory)?));
    Ok(Receipt { inventory_sha256 })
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
        || grant.resource != resource()
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.operations != [CapabilityOperation::Read, CapabilityOperation::Observe].into()
    {
        return Err(CoreError::CapabilityRejected(
            "The stored-data read grant changed or expired.".into(),
        ));
    }
    Ok(ExecutionReceipt {
        executor: TOOL.into(),
        summary: "Read the local data inventory".into(),
        transient_data: serde_json::to_value(receipt(store).await?)?,
        rollback: None,
    })
}

pub(crate) async fn observe(
    store: &LocalStore,
    executed: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let claimed: Receipt = serde_json::from_value(executed.transient_data.clone())?;
    let current = receipt(store).await?;
    if executed.executor != TOOL || claimed.inventory_sha256 != current.inventory_sha256 {
        return Err(CoreError::VerificationFailed(
            "Stored data changed during verification. Ask for the inventory again.".into(),
        ));
    }
    Ok(Observation {
        observed_at: Utc::now(),
        provenance: Provenance::external(ProvenanceSource::SageCore, RESOURCE),
        summary: "Independently verified the local data inventory".into(),
        evidence: vec![Evidence::StoredDataInventory {
            inventory_sha256: current.inventory_sha256,
        }],
    })
}

pub(crate) fn completed(task: &Task) -> bool {
    task.tool_results.iter().any(|result| {
        result.tool == TOOL
            && result.verdict == Verdict::Confirmed
            && serde_json::from_value::<Receipt>(result.output.clone()).is_ok_and(|receipt| {
                crate::features::valid_lower_hex_digest(&receipt.inventory_sha256)
            })
            && task.action_is_current(result.action_id)
            && task.actions.get(&result.action_id).is_some_and(|state| {
                state.status == ActionStatus::Succeeded
                    && matches!(state.proposal.action, Action::InspectStoredData {})
            })
    })
}

pub(crate) fn has_report(task: &Task) -> bool {
    task.status == TaskStatus::Succeeded && completed(task)
}

#[cfg(all(test, target_os = "macos"))]
#[path = "stored_data_tests.rs"]
mod tests;
