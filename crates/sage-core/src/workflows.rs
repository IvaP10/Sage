//! Reusable graphs and durable triggers. Definitions contain no execution grants.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;

use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{
    ActionGraph, ActionNode, ActionStatus, Condition, Provenance, Task, TaskStatus,
};
use crate::error::{CoreError, CoreResult};
use crate::knowledge::{clipped, safe_memory_text};
use crate::storage::LocalStore;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skill {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<crate::skills::SkillTemplate>,
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub reviewed_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub synthesized_from: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthesis_family_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthesis_digest: Option<String>,
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub graph: ActionGraph,
    pub source_task_id: Uuid,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
}

impl Skill {
    pub fn digest(&self) -> CoreResult<String> {
        use sha2::{Digest, Sha256};
        let body = (
            self.schema_version,
            &self.name,
            &self.description,
            &self.graph,
            self.source_task_id,
        );
        let bytes = if self.synthesized_from.is_empty()
            && self.synthesis_family_id.is_none()
            && self.synthesis_digest.is_none()
        {
            // Preserve the digest format of skills created before these
            // synthesis fields existed.
            serde_json::to_vec(&body)?
        } else {
            serde_json::to_vec(&(
                body,
                &self.synthesized_from,
                &self.synthesis_family_id,
                &self.synthesis_digest,
            ))?
        };
        let bytes = if let Some(template) = &self.template {
            serde_json::to_vec(&(bytes, template))?
        } else {
            bytes
        };
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
    pub fn is_reviewed(&self) -> bool {
        self.schema_version == 2
            && self.enabled
            && self.digest().ok().as_ref() == self.reviewed_digest.as_ref()
            && self.reviewed_digest.is_some()
    }
    pub(crate) fn ordered_nodes(&self) -> CoreResult<Vec<&ActionNode>> {
        self.graph
            .validate(self.source_task_id)
            .map_err(CoreError::InvalidAction)?;
        let mut ordered = Vec::with_capacity(self.graph.nodes.len());
        let mut shown = BTreeSet::new();
        while ordered.len() < self.graph.nodes.len() {
            for node in &self.graph.nodes {
                if !shown.contains(&node.proposal.id) && node.depends_on.is_subset(&shown) {
                    shown.insert(node.proposal.id);
                    ordered.push(node);
                }
            }
        }
        Ok(ordered)
    }

    pub fn preview(&self) -> CoreResult<String> {
        let ordered = self.ordered_nodes()?;
        let step_numbers = ordered
            .iter()
            .enumerate()
            .map(|(index, node)| (node.proposal.id, index + 1))
            .collect();
        let steps = ordered
            .into_iter()
            .enumerate()
            .map(|(i, node)| {
                let preview =
                    crate::plan_bindings::template_preview(&node.proposal, &step_numbers)?
                        .unwrap_or(crate::policy::action_preview(&node.proposal.action)?);
                Ok(format!("{}. {}", i + 1, preview))
            })
            .collect::<CoreResult<Vec<_>>>()
            .map(|steps| steps.join("\n\n"))?;
        let Some(template) = &self.template else {
            return Ok(steps);
        };
        crate::skills::validate_template(self)?;
        if template.parameters.is_empty() {
            return Ok(steps);
        }
        let parameters = template
            .parameters
            .iter()
            .map(|parameter| {
                let default = parameter
                    .default
                    .as_ref()
                    .map(|value| format!("; default: {value}"))
                    .unwrap_or_else(|| "; required for each run".into());
                format!(
                    "{} ({:?}{default}): {}",
                    parameter.name, parameter.kind, parameter.description
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let bindings = template
            .bindings
            .iter()
            .map(|binding| {
                let field = binding
                    .pointer
                    .trim_start_matches('/')
                    .replace("~1", "/")
                    .replace("~0", "~")
                    .replace('/', " → ");
                format!(
                    "Step {} · {} uses {}",
                    step_numbers[&binding.action_id], field, binding.parameter
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        Ok(format!(
            "Parameters\n{parameters}\n\nParameter uses\n{bindings}\n\nRecorded example steps (inputs are substituted for each run)\n\n{steps}"
        ))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workflow {
    pub id: Uuid,
    pub name: String,
    pub skill_ids: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub skill_arguments: BTreeMap<Uuid, BTreeMap<String, serde_json::Value>>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Trigger {
    Once {
        at: DateTime<Utc>,
    },
    Interval {
        seconds: u64,
    },
    /// Weekdays are Monday=0 through Sunday=6, in the Mac's local timezone.
    Weekly {
        weekdays: BTreeSet<u32>,
        hour: u32,
        minute: u32,
    },
    FolderChanged {
        path: std::path::PathBuf,
    },
    Condition {
        condition: Condition,
    },
}

pub fn next_weekly_occurrence(
    weekdays: &BTreeSet<u32>,
    hour: u32,
    minute: u32,
    after: DateTime<Utc>,
) -> CoreResult<DateTime<Utc>> {
    next_weekly_in(&chrono::Local, weekdays, hour, minute, after)
}

fn next_weekly_in<T: TimeZone>(
    timezone: &T,
    weekdays: &BTreeSet<u32>,
    hour: u32,
    minute: u32,
    after: DateTime<Utc>,
) -> CoreResult<DateTime<Utc>> {
    if weekdays.is_empty() || weekdays.iter().any(|day| *day > 6) || hour > 23 || minute > 59 {
        return Err(CoreError::InvalidAction(
            "Choose valid weekdays and a local time for the weekly task".into(),
        ));
    }
    let date = after.with_timezone(timezone).date_naive();
    // A nonexistent local time is skipped. During a repeated clock hour use
    // the first occurrence only, preventing a second firing that day. Never add a fixed 604800
    // seconds: calendar recurrence must follow daylight-saving transitions.
    for offset in 0..=14 {
        let Some(day) = date.checked_add_days(chrono::Days::new(offset)) else {
            break;
        };
        if !weekdays.contains(&day.weekday().num_days_from_monday()) {
            continue;
        }
        let Some(candidate) = day.and_hms_opt(hour, minute, 0) else {
            continue;
        };
        let candidates = match timezone.from_local_datetime(&candidate) {
            chrono::LocalResult::Single(value) => vec![value.with_timezone(&Utc)],
            chrono::LocalResult::Ambiguous(first, second) => {
                vec![first.with_timezone(&Utc), second.with_timezone(&Utc)]
            }
            chrono::LocalResult::None => Vec::new(),
        };
        if let Some(next) = candidates.into_iter().min().filter(|time| *time > after) {
            return Ok(next);
        }
    }
    Err(CoreError::InvalidAction(
        "No valid weekly occurrence was found within two weeks".into(),
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Schedule {
    #[serde(default)]
    pub trigger_pending: bool,
    #[serde(default)]
    pub resources: Vec<crate::contracts::ResourceScope>,
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub remaining_runs: u32,
    pub id: Uuid,
    pub name: String,
    pub request: String,
    pub conversation_id: Uuid,
    pub workflow_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_plan: Option<crate::intent::CompiledIntent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) organization_scope: Option<crate::folder_organization::ScheduleScope>,
    pub trigger: Trigger,
    pub enabled: bool,
    pub next_run_at: DateTime<Utc>,
    pub last_task_id: Option<Uuid>,
    pub last_condition: bool,
    pub last_error: Option<String>,
}

impl LocalStore {
    pub fn migrate_workflows(&self) -> CoreResult<()> {
        self.with_connection(|db| {
            db.execute_batch("CREATE TABLE IF NOT EXISTS skills(id TEXT PRIMARY KEY, content_json TEXT NOT NULL); CREATE TABLE IF NOT EXISTS workflows(id TEXT PRIMARY KEY, content_json TEXT NOT NULL); CREATE TABLE IF NOT EXISTS schedules(id TEXT PRIMARY KEY, content_json TEXT NOT NULL, enabled INTEGER NOT NULL, next_run_at TEXT NOT NULL); CREATE TABLE IF NOT EXISTS schedule_runs(id TEXT PRIMARY KEY,schedule_id TEXT NOT NULL,task_id TEXT,claimed_at TEXT NOT NULL,status TEXT NOT NULL); CREATE INDEX IF NOT EXISTS schedules_due ON schedules(enabled,next_run_at); UPDATE schedules SET enabled=0,content_json=json_set(content_json,'$.enabled',json('false'),'$.last_error','A schedule dispatch was interrupted; review it before re-enabling') WHERE id IN (SELECT schedule_id FROM schedule_runs WHERE status='claimed'); UPDATE schedule_runs SET status='interrupted' WHERE status='claimed'; INSERT OR IGNORE INTO schema_migrations VALUES(3,CURRENT_TIMESTAMP);")?;
            Ok(())
        })
        ?;
        self.with_connection(|db| {
            db.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS schedule_folder_snapshots(
                    schedule_id TEXT PRIMARY KEY,
                    path TEXT NOT NULL,
                    fingerprint TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                CREATE TRIGGER IF NOT EXISTS schedule_folder_snapshot_delete
                    AFTER DELETE ON schedules BEGIN
                    DELETE FROM schedule_folder_snapshots WHERE schedule_id=old.id;
                END;
                INSERT OR IGNORE INTO schema_migrations VALUES(18,CURRENT_TIMESTAMP);
                "#,
            )?;
            Ok(())
        })?;
        self.with_connection(|db| {
            // Import earlier procedures as drafts. Stored traces never carry
            // authority forward across a protocol/security migration.
            db.execute_batch("CREATE INDEX IF NOT EXISTS schedules_due_identity ON schedules(enabled,next_run_at,id);")?;
            let migrated:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version=4)",[],|r|r.get(0))?;
            if !migrated {
                let tx=db.transaction()?;
                tx.execute("UPDATE skills SET content_json=json_set(content_json,'$.enabled',json('false'),'$.schema_version',2,'$.reviewed_digest',NULL)",[])?;
                tx.execute("UPDATE workflows SET content_json=json_set(content_json,'$.enabled',json('false'))",[])?;
                tx.execute("UPDATE schedules SET enabled=0,content_json=json_set(content_json,'$.enabled',json('false'),'$.last_error','Re-authorize this schedule after the v2 migration')",[])?;
                tx.execute("INSERT INTO schema_migrations VALUES(4,CURRENT_TIMESTAMP)",[])?;
                tx.commit()?;
            }
            Ok(())
        })
    }

    pub fn skills(&self) -> CoreResult<Vec<Skill>> {
        self.load_definitions("skills")
    }
    pub fn workflows(&self) -> CoreResult<Vec<Workflow>> {
        self.load_definitions("workflows")
    }
    pub fn schedules(&self) -> CoreResult<Vec<Schedule>> {
        self.load_definitions("schedules")
    }

    pub fn skill(&self, id: Uuid) -> CoreResult<Option<Skill>> {
        self.definition("skills", id)
    }
    pub fn workflow(&self, id: Uuid) -> CoreResult<Option<Workflow>> {
        self.definition("workflows", id)
    }
    pub fn schedule(&self, id: Uuid) -> CoreResult<Option<Schedule>> {
        self.definition("schedules", id)
    }

    fn definition<T: serde::de::DeserializeOwned>(
        &self,
        table: &str,
        id: Uuid,
    ) -> CoreResult<Option<T>> {
        self.with_connection(|db| {
            let json = db
                .query_row(
                    &format!("SELECT content_json FROM {table} WHERE id=?1"),
                    params![id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            json.map(|json| serde_json::from_str(&json).map_err(Into::into))
                .transpose()
        })
    }

    /// UI display limits must never decide which authorized triggers execute.
    /// Keyset pages bound each storage read and remain stable as rows advance.
    pub fn due_schedules(
        &self,
        at: DateTime<Utc>,
        after: Option<(DateTime<Utc>, Uuid)>,
    ) -> CoreResult<Vec<Schedule>> {
        self.with_connection(|db| {
            let (time, id) = after.map(|(time, id)| (time.to_rfc3339(), id.to_string())).unwrap_or_default();
            let mut statement = db.prepare("SELECT content_json FROM schedules WHERE enabled=1 AND next_run_at<=?1 AND (next_run_at>?2 OR (next_run_at=?2 AND id>?3)) ORDER BY next_run_at,id LIMIT 128")?;
            statement.query_map(params![at.to_rfc3339(), time, id], |row| row.get::<_, String>(0))?
                .map(|row| Ok(serde_json::from_str(&row?)?)).collect()
        })
    }

    pub fn folder_schedules(&self) -> CoreResult<Vec<Schedule>> {
        self.with_connection(|db| {
            let mut statement = db.prepare("SELECT content_json FROM schedules WHERE enabled=1 AND json_extract(content_json,'$.trigger.kind')='folder_changed' ORDER BY id")?;
            statement.query_map([], |row| row.get::<_, String>(0))?
                .map(|row| Ok(serde_json::from_str(&row?)?)).collect()
        })
    }

    fn folder_snapshot_path(&self, schedule_id: Uuid) -> CoreResult<Option<String>> {
        self.with_connection(|db| {
            Ok(db
                .query_row(
                    "SELECT path FROM schedule_folder_snapshots WHERE schedule_id=?1",
                    params![schedule_id.to_string()],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    pub(crate) fn folder_snapshot_needs_baseline(&self, schedule: &Schedule) -> CoreResult<bool> {
        if !schedule.enabled {
            return Ok(false);
        }
        let Trigger::FolderChanged { path } = &schedule.trigger else {
            return Ok(false);
        };
        let path = folder_path_text(path)?;
        Ok(self.folder_snapshot_path(schedule.id)?.as_deref() != Some(path.as_str()))
    }

    /// Seed a baseline for older schedules, or report a change since the last
    /// durable baseline. A new schedule is not fired just because it lacks a
    /// pre-upgrade snapshot.
    pub(crate) fn folder_snapshot_changed_or_seed(
        &self,
        schedule_id: Uuid,
        path: &Path,
        fingerprint: &str,
    ) -> CoreResult<bool> {
        let path_text = folder_path_text(path)?;
        self.with_connection(|db| {
            let tx = db.transaction()?;
            let Some(schedule_json) = tx
                .query_row(
                    "SELECT content_json FROM schedules WHERE id=?1",
                    params![schedule_id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            else {
                tx.commit()?;
                return Ok(false);
            };
            let schedule: Schedule = serde_json::from_str(&schedule_json)?;
            if !schedule.enabled
                || !matches!(&schedule.trigger, Trigger::FolderChanged { path: saved } if saved == path)
            {
                tx.commit()?;
                return Ok(false);
            }
            let previous: Option<(String, String)> = tx
                .query_row(
                    "SELECT path,fingerprint FROM schedule_folder_snapshots WHERE schedule_id=?1",
                    params![schedule_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let changed = match previous {
                Some((saved_path, saved_fingerprint)) if saved_path == path_text => {
                    saved_fingerprint != fingerprint
                }
                _ => {
                    tx.execute(
                        "INSERT INTO schedule_folder_snapshots(schedule_id,path,fingerprint,updated_at) VALUES(?1,?2,?3,?4) ON CONFLICT(schedule_id) DO UPDATE SET path=excluded.path,fingerprint=excluded.fingerprint,updated_at=excluded.updated_at",
                        params![schedule_id.to_string(), path_text, fingerprint, Utc::now().to_rfc3339()],
                    )?;
                    false
                }
            };
            tx.commit()?;
            Ok(changed)
        })
    }

    /// Persist a folder event and its new metadata fingerprint atomically so a
    /// process crash cannot lose the trigger between observation and journaling.
    pub(crate) fn record_folder_trigger(
        &self,
        schedule_id: Uuid,
        path: &Path,
        fingerprint: &str,
    ) -> CoreResult<bool> {
        let path_text = folder_path_text(path)?;
        self.with_connection(|db| {
            let tx = db.transaction()?;
            let Some(schedule_json) = tx
                .query_row(
                    "SELECT content_json FROM schedules WHERE id=?1",
                    params![schedule_id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            else {
                tx.commit()?;
                return Ok(false);
            };
            let mut schedule: Schedule = serde_json::from_str(&schedule_json)?;
            if !schedule.enabled
                || schedule.remaining_runs == 0
                || schedule.expires_at.is_none_or(|expiry| expiry <= Utc::now())
                || !matches!(&schedule.trigger, Trigger::FolderChanged { path: saved } if saved == path)
            {
                tx.commit()?;
                return Ok(false);
            }
            let previous: Option<(String, String)> = tx
                .query_row(
                    "SELECT path,fingerprint FROM schedule_folder_snapshots WHERE schedule_id=?1",
                    params![schedule_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if previous.as_ref().is_some_and(|(saved_path, saved_fingerprint)| {
                saved_path == &path_text && saved_fingerprint == fingerprint
            }) {
                tx.commit()?;
                return Ok(false);
            }
            schedule.trigger_pending = true;
            tx.execute(
                "UPDATE schedules SET content_json=?2,enabled=?3,next_run_at=?4 WHERE id=?1",
                params![
                    schedule_id.to_string(),
                    serde_json::to_string(&schedule)?,
                    schedule.enabled,
                    schedule.next_run_at.to_rfc3339()
                ],
            )?;
            tx.execute(
                "INSERT INTO schedule_folder_snapshots(schedule_id,path,fingerprint,updated_at) VALUES(?1,?2,?3,?4) ON CONFLICT(schedule_id) DO UPDATE SET path=excluded.path,fingerprint=excluded.fingerprint,updated_at=excluded.updated_at",
                params![schedule_id.to_string(), path_text, fingerprint, Utc::now().to_rfc3339()],
            )?;
            tx.commit()?;
            Ok(true)
        })
    }

    fn load_definitions<T: serde::de::DeserializeOwned>(&self, table: &str) -> CoreResult<Vec<T>> {
        self.with_connection(|db| {
            // table names are private compile-time callers, never IPC input.
            let mut statement = db.prepare(&format!(
                "SELECT content_json FROM {table} ORDER BY rowid DESC LIMIT 200"
            ))?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
        })
    }

    pub fn capture_skill(&self, task: &Task, name: &str) -> CoreResult<Skill> {
        let skill = Self::skill_draft(task, name)?;
        self.save_skill(&skill)?;
        Ok(skill)
    }

    pub(crate) fn skill_draft(task: &Task, name: &str) -> CoreResult<Skill> {
        if task.current_actions().any(|(_, state)| crate::browser_form::is_form(&state.proposal.action)) {
            return Err(CoreError::InvalidAction("Use a fresh request to review the current paired form.".into()));
        }
        if task.current_actions().any(|(_, state)| matches!(state.proposal.action, crate::domain::Action::WatchEditor { .. })) {
            return Err(CoreError::InvalidAction("Start a fresh request to review the current editor.".into()));
        }
        if task.is_setup_check()
            || task.status != TaskStatus::Succeeded
            || task.undo.is_some()
            || !task.undone_actions.is_empty()
            || task.actions.is_empty()
            || task
                .current_actions()
                .any(|(_, a)| a.status != ActionStatus::Succeeded)
        {
            return Err(CoreError::InvalidAction(
                "Only fully verified tasks can become skills.".into(),
            ));
        }
        let name = safe_memory_text(name)?;
        let mut graph = ActionGraph {
            goal: task.goal.clone().unwrap_or_else(|| name.clone()),
            nodes: task
                .current_actions()
                .filter(|(_, state)| {
                    !crate::folder_organization::is_member(&state.proposal)
                        && !crate::folder_organization::is_same_run_preview_application(&state.proposal)
                })
                .map(|(id, state)| ActionNode {
                    proposal: state.proposal.clone(),
                    depends_on: task.dependencies.get(id).cloned().unwrap_or_default(),
                })
                .collect(),
        };
        for node in &mut graph.nodes {
            crate::plan_bindings::clear_materialized_content(&mut node.proposal)?;
            crate::folder_organization::clear_preparation(&mut node.proposal);
            node.proposal.metadata.remove(crate::document_set::MEMBER);
            if node.proposal.metadata.remove(crate::directory_relocation::REVIEW).is_some() {
                node.proposal.metadata.remove(crate::local_item_open::REVIEW);
                node.proposal.expected_outcome = crate::domain::ExpectedOutcome::UserAnswered;
            }
            if matches!(node.proposal.action, crate::domain::Action::WatchBrowserDownload { .. }) {
                node.proposal.metadata.remove(crate::browser_download::REVIEW);
                node.proposal.target_resource = crate::resources::target_resource(&node.proposal.action);
                node.proposal.expected_outcome = crate::domain::ExpectedOutcome::UserAnswered;
            }
            if matches!(node.proposal.action, crate::domain::Action::ShowPdfMatch { .. }) {
                node.proposal.metadata.remove(crate::pdf_navigation::REVIEW);
                node.proposal.target_resource = crate::resources::target_resource(&node.proposal.action);
                node.proposal.expected_outcome = crate::domain::ExpectedOutcome::UserAnswered;
            }
            if matches!(node.proposal.action, crate::domain::Action::ComposeImagePdf { .. }) {
                node.proposal.metadata.remove(crate::pdf_assembly::IMAGE_REVIEW);
            }
            if matches!(node.proposal.action, crate::domain::Action::MergePdfDocuments { .. }) {
                node.proposal.metadata.remove(crate::pdf_assembly::MERGE_REVIEW);
                node.proposal.expected_outcome = crate::domain::ExpectedOutcome::UserAnswered;
            }
            if matches!(node.proposal.action, crate::domain::Action::ExportPdfTables { .. }) {
                node.proposal.metadata.remove(crate::pdf_tables::REVIEW);
                node.proposal.expected_outcome = crate::domain::ExpectedOutcome::UserAnswered;
            }
            if matches!(node.proposal.action, crate::domain::Action::ReviewDocumentCollection { .. }) {
                node.proposal.metadata.remove(crate::document_review::REVIEW);
                node.proposal.expected_outcome = crate::domain::ExpectedOutcome::UserAnswered;
            }
        }
        // Reject secrets in action payloads too; a skill is persistent reusable data.
        let serialized = serde_json::to_string(&graph)?;
        if serialized.len() > 1024 * 1024 || crate::knowledge::contains_sensitive(&serialized) {
            return Err(CoreError::InvalidAction(
                "Skill contains sensitive data or exceeds one MiB.".into(),
            ));
        }
        let skill = Skill {
            template: None,
            schema_version: 2,
            reviewed_digest: None,
            synthesized_from: Vec::new(),
            synthesis_family_id: None,
            synthesis_digest: None,
            id: Uuid::new_v4(),
            name,
            description: clipped(&task.request, 300),
            graph,
            source_task_id: task.id,
            enabled: false,
            created_at: Utc::now(),
        };
        Ok(skill)
    }

    pub fn save_skill(&self, skill: &Skill) -> CoreResult<()> {
        crate::skills::validate_template(skill)?;
        skill
            .graph
            .validate(skill.source_task_id)
            .map_err(CoreError::InvalidAction)?;
        if skill.graph.nodes.len() > 32 || (skill.enabled && !skill.is_reviewed()) {
            return Err(CoreError::PermissionRequired(
                "Review this exact skill before enabling it".into(),
            ));
        }
        self.with_connection(|db| {db.execute("INSERT INTO skills VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET content_json=excluded.content_json",params![skill.id.to_string(),serde_json::to_string(skill)?])?;Ok(())})
    }

    pub fn delete_definition(&self, kind: &str, id: Uuid) -> CoreResult<()> {
        let table = match kind {
            "skill" => "skills",
            "workflow" => "workflows",
            "schedule" => "schedules",
            _ => return Err(CoreError::InvalidAction("Unknown definition kind".into())),
        };
        self.with_connection(|db| {
            db.execute(
                &format!("DELETE FROM {table} WHERE id=?1"),
                params![id.to_string()],
            )?;
            Ok(())
        })
    }

    pub fn save_workflow(&self, workflow: &Workflow) -> CoreResult<()> {
        let encoded = serde_json::to_string(workflow)?;
        if encoded.len() > 1024 * 1024 || crate::knowledge::contains_sensitive(&encoded) {
            return Err(CoreError::InvalidAction(
                "Workflow inputs contain sensitive data or exceed one MiB".into(),
            ));
        }
        if workflow.name.trim().is_empty()
            || workflow.skill_ids.is_empty()
            || workflow.skill_ids.len() > 16
            || workflow
                .skill_arguments
                .keys()
                .any(|id| !workflow.skill_ids.contains(id))
        {
            return Err(CoreError::InvalidAction(
                "A workflow needs a name and 1–16 skills.".into(),
            ));
        }
        let mut action_count = 0usize;
        for id in &workflow.skill_ids {
            let Some(skill) = self.skill(*id)? else {
                return Err(CoreError::InvalidAction(
                    "A workflow references an unavailable skill.".into(),
                ));
            };
            if !skill.is_reviewed() || !self.skill_sources_current(&skill)? {
                return Err(CoreError::InvalidAction(
                    "A workflow references an unavailable skill.".into(),
                ));
            }
            action_count += skill.graph.nodes.len();
            if action_count > crate::model::MAX_PLAN_ACTIONS {
                return Err(CoreError::InvalidAction(
                    "Workflow exceeds the 32-action run budget".into(),
                ));
            }
            crate::skills::instantiate(
                &skill,
                workflow.skill_arguments.get(id).unwrap_or(&BTreeMap::new()),
                Uuid::new_v4(),
            )?;
        }
        self.with_connection(|db| {db.execute("INSERT INTO workflows VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET content_json=excluded.content_json",params![workflow.id.to_string(),serde_json::to_string(workflow)?])?;Ok(())})
    }

    pub fn workflow_graph(&self, workflow_id: Uuid, task_id: Uuid) -> CoreResult<ActionGraph> {
        let workflow = self
            .workflow(workflow_id)?
            .filter(|w| w.enabled)
            .ok_or_else(|| CoreError::InvalidAction("Workflow is disabled or missing.".into()))?;
        let mut graph = ActionGraph {
            goal: workflow.name,
            nodes: Vec::new(),
        };
        let mut previous = BTreeSet::new();
        for id in workflow.skill_ids {
            let skill = self
                .skill(id)?
                .filter(|s| s.is_reviewed())
                .ok_or_else(|| CoreError::InvalidAction("Skill is disabled or missing.".into()))?;
            if !self.skill_sources_current(&skill)? {
                return Err(CoreError::InvalidAction(
                    "A source routine changed or is no longer enabled. Review the skill and workflow before running.".into(),
                ));
            }
            let mut expanded = crate::skills::instantiate(
                &skill,
                workflow
                    .skill_arguments
                    .get(&id)
                    .unwrap_or(&BTreeMap::new()),
                task_id,
            )?;
            for node in &mut expanded.nodes {
                if node.depends_on.is_empty() {
                    node.depends_on.extend(&previous);
                }
            }
            previous = expanded.nodes.iter().map(|node| node.proposal.id).collect();
            graph.nodes.extend(expanded.nodes);
        }
        if graph.nodes.len() > 32 {
            return Err(CoreError::InvalidAction(
                "Workflow exceeds 32 actions.".into(),
            ));
        }
        graph.validate(task_id).map_err(CoreError::InvalidAction)?;
        Ok(graph)
    }

    pub(crate) fn workflow_skill_lineages(
        &self,
        workflow_id: Uuid,
    ) -> CoreResult<Vec<(String, String, Vec<String>)>> {
        let workflow = self
            .workflow(workflow_id)?
            .ok_or_else(|| CoreError::InvalidAction("Workflow is missing.".into()))?;
        workflow
            .skill_ids
            .into_iter()
            .filter_map(|id| match self.skill(id) {
                Ok(Some(skill)) if !skill.synthesized_from.is_empty() => Some(Ok((
                    skill.synthesis_family_id.unwrap_or_default(),
                    skill.synthesis_digest.unwrap_or_default(),
                    skill.synthesized_from,
                ))),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
            .collect()
    }

    pub fn save_schedule(&self, schedule: &Schedule) -> CoreResult<()> {
        let baseline = if self.folder_snapshot_needs_baseline(schedule)? {
            match &schedule.trigger {
                Trigger::FolderChanged { path } => Some(folder_tree_fingerprint(path)?),
                _ => None,
            }
        } else {
            None
        };
        self.save_schedule_with_baseline(schedule, baseline.as_deref())
    }

    pub(crate) fn save_schedule_with_baseline(
        &self,
        schedule: &Schedule,
        baseline: Option<&str>,
    ) -> CoreResult<()> {
        self.persist_schedule(schedule, baseline, false)
    }

    pub(crate) fn create_schedule_once(
        &self,
        schedule: &Schedule,
        baseline: Option<&str>,
    ) -> CoreResult<()> {
        self.persist_schedule(schedule, baseline, true)
    }

    fn persist_schedule(
        &self,
        schedule: &Schedule,
        baseline: Option<&str>,
        create_only: bool,
    ) -> CoreResult<()> {
        if schedule.enabled
            && (schedule.expires_at.is_none_or(|expiry| {
                expiry <= Utc::now() || expiry > Utc::now() + Duration::days(90)
            }) || schedule.remaining_runs == 0
                || schedule.remaining_runs > 10_000
                || schedule.resources.len() > 32)
        {
            return Err(CoreError::PermissionRequired(
                "A background task needs a current scope, expiry and run budget".into(),
            ));
        }
        if schedule.name.trim().is_empty()
            || schedule.request.trim().is_empty()
            || schedule.request.len() > 8192
        {
            return Err(CoreError::InvalidAction(
                "A schedule needs a name and bounded request.".into(),
            ));
        }
        if matches!(schedule.trigger,Trigger::Interval{seconds} if !(60..=31_536_000).contains(&seconds))
        {
            return Err(CoreError::InvalidAction(
                "Intervals must be between one minute and one year.".into(),
            ));
        }
        if let Trigger::Weekly {
            weekdays,
            hour,
            minute,
        } = &schedule.trigger
        {
            next_weekly_occurrence(weekdays, *hour, *minute, Utc::now())?;
        }
        let folder_path = match &schedule.trigger {
            Trigger::FolderChanged { path } => Some(folder_path_text(path)?),
            _ => None,
        };
        let baseline_needed = schedule.enabled && self.folder_snapshot_needs_baseline(schedule)?;
        if baseline_needed && baseline.is_none() {
            return Err(CoreError::Storage(
                "A new folder trigger requires a captured baseline.".into(),
            ));
        }
        if baseline.is_some_and(|fingerprint| {
            fingerprint.len() != 64
                || !fingerprint
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        }) {
            return Err(CoreError::InvalidAction(
                "Invalid folder snapshot fingerprint.".into(),
            ));
        }
        self.with_connection(|db| {
            let tx = db.transaction()?;
            if create_only {
                let now = Utc::now().to_rfc3339();
                tx.execute("INSERT INTO conversations(id,title,created_at,updated_at) VALUES(?1,?2,?3,?3)",
                    params![schedule.conversation_id.to_string(),crate::knowledge::clipped(&schedule.name,100),now])?;
            }
            tx.execute(
                if create_only { "INSERT INTO schedules VALUES(?1,?2,?3,?4)" }
                else { "INSERT INTO schedules VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET content_json=excluded.content_json,enabled=excluded.enabled,next_run_at=excluded.next_run_at" },
                params![schedule.id.to_string(),serde_json::to_string(schedule)?,schedule.enabled,schedule.next_run_at.to_rfc3339()],
            )?;
            if let Some(path) = folder_path {
                if let Some(fingerprint) = baseline {
                    tx.execute(
                        "INSERT INTO schedule_folder_snapshots(schedule_id,path,fingerprint,updated_at) VALUES(?1,?2,?3,?4) ON CONFLICT(schedule_id) DO UPDATE SET path=excluded.path,fingerprint=excluded.fingerprint,updated_at=excluded.updated_at",
                        params![schedule.id.to_string(),path,fingerprint,Utc::now().to_rfc3339()],
                    )?;
                }
            } else {
                tx.execute("DELETE FROM schedule_folder_snapshots WHERE schedule_id=?1", params![schedule.id.to_string()])?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Claim and advance in one transaction. An ambiguous crash never retries a firing.
    pub fn claim_schedule(&self, schedule: &mut Schedule) -> CoreResult<Option<Uuid>> {
        let now = Utc::now();
        if !schedule.enabled
            || schedule.next_run_at > now
            || schedule.remaining_runs == 0
            || schedule.expires_at.is_none_or(|expiry| expiry <= now)
        {
            return Ok(None);
        }
        let previous = serde_json::to_string(schedule)?;
        let mut candidate = schedule.clone();
        candidate.trigger_pending = false;
        candidate.next_run_at = match &candidate.trigger {
            Trigger::Weekly {
                weekdays,
                hour,
                minute,
            } => next_weekly_occurrence(weekdays, *hour, *minute, now)?,
            Trigger::Interval { seconds } => now + Duration::seconds(*seconds as i64),
            _ => now + Duration::seconds(60),
        };
        if matches!(candidate.trigger, Trigger::Once { .. }) {
            candidate.enabled = false;
        }
        candidate.remaining_runs -= 1;
        if candidate.remaining_runs == 0 {
            candidate.enabled = false;
        }
        let run = Uuid::new_v4();
        let claimed = self.with_connection(|db| {
            let tx=db.transaction()?;
            if tx.execute("UPDATE schedules SET content_json=?2,enabled=?3,next_run_at=?4 WHERE id=?1 AND enabled=1 AND content_json=?5",params![candidate.id.to_string(),serde_json::to_string(&candidate)?,candidate.enabled,candidate.next_run_at.to_rfc3339(),previous])?!=1 {return Ok(None);}
            tx.execute("INSERT INTO schedule_runs VALUES(?1,?2,NULL,?3,'claimed')",params![run.to_string(),candidate.id.to_string(),now.to_rfc3339()])?;
            tx.commit()?;Ok(Some(run))
        })?;
        if claimed.is_some() {
            *schedule = candidate;
        }
        Ok(claimed)
    }

    pub fn disable_schedule_if_current(&self, schedule: &Schedule, reason: &str) -> CoreResult<()> {
        let mut disabled = schedule.clone();
        disabled.enabled = false;
        disabled.last_error = Some(crate::redaction::redact_for_persistence(reason));
        self.with_connection(|db| {
            db.execute(
                "UPDATE schedules SET enabled=0,content_json=?2 WHERE id=?1 AND content_json=?3",
                params![
                    schedule.id.to_string(),
                    serde_json::to_string(&disabled)?,
                    serde_json::to_string(schedule)?
                ],
            )?;
            Ok(())
        })
    }

    pub fn finish_schedule_claim(&self, run: Uuid, task: Option<Uuid>) -> CoreResult<()> {
        self.with_connection(|db| {
            db.execute(
                "UPDATE schedule_runs SET task_id=?2,status=?3 WHERE id=?1",
                params![
                    run.to_string(),
                    task.map(|id| id.to_string()),
                    if task.is_some() {
                        "dispatched"
                    } else {
                        "failed"
                    }
                ],
            )?;
            Ok(())
        })
    }
}

pub fn instantiate(template: &ActionGraph, task: Uuid) -> CoreResult<ActionGraph> {
    let ids: BTreeMap<_, _> = template
        .nodes
        .iter()
        .map(|node| (node.proposal.id, Uuid::new_v4()))
        .collect();
    let mut graph = template.clone();
    for node in &mut graph.nodes {
        let bindings = crate::plan_bindings::rebind_template(&node.proposal, &ids)?;
        crate::plan_bindings::clear_materialized_content(&mut node.proposal)?;
        node.proposal.id = ids[&node.proposal.id];
        node.proposal.task_id = task;
        node.proposal.provenance = Provenance::model(vec!["reusable_skill".into()]);
        node.proposal.metadata = bindings;
        node.depends_on = node
            .depends_on
            .iter()
            .map(|id| {
                ids.get(id)
                    .copied()
                    .ok_or_else(|| CoreError::InvalidAction("Invalid skill dependency".into()))
            })
            .collect::<CoreResult<_>>()?;
    }
    graph.validate(task).map_err(CoreError::InvalidAction)?;
    Ok(graph)
}

/// OS change events are coalesced per authorized root. Channel pressure never
/// discards the dirty state; the periodic scheduler drains the same state.
#[derive(Default)]
struct WatchState {
    changed: BTreeSet<std::path::PathBuf>,
    errors: BTreeMap<std::path::PathBuf, String>,
}
pub struct FolderMonitor {
    sender: tokio::sync::mpsc::Sender<()>,
    state: std::sync::Arc<std::sync::Mutex<WatchState>>,
    watchers: BTreeMap<std::path::PathBuf, notify::RecommendedWatcher>,
}

const MAX_FOLDER_SNAPSHOT_ENTRIES: usize = 100_000;
const MAX_FOLDER_SNAPSHOT_DEPTH: usize = 48;

fn folder_path_text(path: &Path) -> CoreResult<String> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        CoreError::InvalidAction("Background folder paths must be valid Unicode.".into())
    })
}

fn folder_snapshot_failure() -> CoreError {
    CoreError::Storage(
        "The authorized folder could not be safely fingerprinted within the watcher bounds.".into(),
    )
}

fn add_metadata(hasher: &mut Sha256, relative: &Path, metadata: &std::fs::Metadata) {
    let name = relative.as_os_str().as_bytes();
    hasher.update((name.len() as u64).to_le_bytes());
    hasher.update(name);
    hasher.update(metadata.dev().to_le_bytes());
    hasher.update(metadata.ino().to_le_bytes());
    hasher.update(metadata.mode().to_le_bytes());
    hasher.update(metadata.nlink().to_le_bytes());
    hasher.update(metadata.len().to_le_bytes());
    hasher.update(metadata.mtime().to_le_bytes());
    hasher.update(metadata.mtime_nsec().to_le_bytes());
    hasher.update(metadata.ctime().to_le_bytes());
    hasher.update(metadata.ctime_nsec().to_le_bytes());
}

fn folder_tree_fingerprint_with_limit(root: &Path, maximum_entries: usize) -> CoreResult<String> {
    let root_metadata = std::fs::symlink_metadata(root).map_err(|_| folder_snapshot_failure())?;
    if !root_metadata.is_dir() || root_metadata.file_type().is_symlink() {
        return Err(folder_snapshot_failure());
    }
    let mut hasher = Sha256::new();
    hasher.update(b"sage-folder-snapshot-v1");
    add_metadata(&mut hasher, Path::new(""), &root_metadata);
    let mut pending = vec![(root.to_path_buf(), PathBuf::new(), 0usize)];
    let mut entries_seen = 0usize;
    while let Some((directory, relative_directory, depth)) = pending.pop() {
        let mut entries = std::fs::read_dir(&directory)
            .map_err(|_| folder_snapshot_failure())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| folder_snapshot_failure())?;
        entries.sort_by(|left, right| {
            left.file_name()
                .as_bytes()
                .cmp(right.file_name().as_bytes())
        });
        let mut child_directories = Vec::new();
        for entry in entries {
            entries_seen = entries_seen.saturating_add(1);
            if entries_seen > maximum_entries {
                return Err(folder_snapshot_failure());
            }
            let name = entry.file_name();
            let relative = relative_directory.join(&name);
            let metadata =
                std::fs::symlink_metadata(entry.path()).map_err(|_| folder_snapshot_failure())?;
            add_metadata(&mut hasher, &relative, &metadata);
            if metadata.is_dir() {
                if depth >= MAX_FOLDER_SNAPSHOT_DEPTH {
                    return Err(folder_snapshot_failure());
                }
                child_directories.push((entry.path(), relative, depth + 1));
            }
        }
        pending.extend(child_directories.into_iter().rev());
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub(crate) fn folder_tree_fingerprint(root: &Path) -> CoreResult<String> {
    folder_tree_fingerprint_with_limit(root, MAX_FOLDER_SNAPSHOT_ENTRIES)
}

pub(crate) async fn folder_tree_fingerprint_async(root: PathBuf) -> CoreResult<String> {
    tokio::task::spawn_blocking(move || folder_tree_fingerprint(&root))
        .await
        .map_err(|_| CoreError::Storage("Folder snapshot worker failed.".into()))?
}

impl FolderMonitor {
    pub fn new(sender: tokio::sync::mpsc::Sender<()>) -> Self {
        Self {
            sender,
            state: Default::default(),
            watchers: BTreeMap::new(),
        }
    }
    pub fn drain(
        &self,
    ) -> CoreResult<(
        BTreeSet<std::path::PathBuf>,
        BTreeMap<std::path::PathBuf, String>,
    )> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| CoreError::ExecutionFailed("Folder monitor state unavailable".into()))?;
        Ok((
            std::mem::take(&mut state.changed),
            std::mem::take(&mut state.errors),
        ))
    }
    pub fn sync(&mut self, schedules: &[Schedule]) -> BTreeSet<PathBuf> {
        use notify::Watcher;
        let mut newly_watched = BTreeSet::new();
        let paths: BTreeSet<_> = schedules
            .iter()
            .filter(|s| {
                s.enabled
                    && s.remaining_runs > 0
                    && s.expires_at.is_some_and(|expiry| expiry > Utc::now())
            })
            .filter_map(|s| match &s.trigger {
                Trigger::FolderChanged { path } => Some(path.clone()),
                _ => None,
            })
            .collect();
        self.watchers.retain(|path, _| paths.contains(path));
        for path in paths {
            if self.watchers.contains_key(&path) {
                continue;
            }
            let sender = self.sender.clone();
            let state = self.state.clone();
            let root = path.clone();
            let watcher =
                notify::recommended_watcher(move |event: Result<notify::Event, notify::Error>| {
                    if let Ok(mut state) = state.lock() {
                        match event {
                            Ok(event)
                                if matches!(
                                    event.kind,
                                    notify::EventKind::Create(_)
                                        | notify::EventKind::Modify(_)
                                        | notify::EventKind::Remove(_)
                                ) =>
                            {
                                state.changed.insert(root.clone());
                            }
                            Err(_) => {
                                state.errors.insert(
                                    root.clone(),
                                    "Folder watcher lost access; review the background scope"
                                        .into(),
                                );
                            }
                            _ => return,
                        }
                        let _ = sender.try_send(());
                    }
                })
                .and_then(|mut watcher| {
                    watcher.watch(&path, notify::RecursiveMode::Recursive)?;
                    Ok(watcher)
                });
            match watcher {
                Ok(watcher) => {
                    newly_watched.insert(path.clone());
                    self.watchers.insert(path, watcher);
                }
                Err(_) => {
                    if let Ok(mut state) = self.state.lock() {
                        state.errors.insert(
                            path,
                            "Folder watcher could not start; review the background scope".into(),
                        );
                    }
                }
            }
        }
        newly_watched
    }
}

#[cfg(test)]
mod v2_tests {
    use super::*;

    #[test]
    fn weekly_recurrence_uses_weekdays_and_local_clock_time_without_duplicate_firings() {
        let timezone = chrono::FixedOffset::east_opt(5 * 3600 + 1800).unwrap();
        let after = DateTime::parse_from_rfc3339("2026-10-26T12:00:00+05:30")
            .unwrap()
            .with_timezone(&Utc);
        let weekdays = BTreeSet::from([6]);
        let next = next_weekly_in(&timezone, &weekdays, 20, 0, after).unwrap();
        assert_eq!(next.to_rfc3339(), "2026-11-01T14:30:00+00:00");
        assert_eq!(
            next_weekly_in(&timezone, &weekdays, 20, 0, next).unwrap(),
            next + Duration::days(7)
        );
        assert_eq!(
            next_weekly_in(&timezone, &weekdays, 20, 0, next - Duration::seconds(1)).unwrap(),
            next
        );
        assert_eq!(
            next_weekly_in(&timezone, &BTreeSet::from([1, 3]), 8, 45, after)
                .unwrap()
                .with_timezone(&timezone)
                .weekday(),
            chrono::Weekday::Tue
        );
        for (days, hour, minute) in [
            (BTreeSet::new(), 8, 0),
            (BTreeSet::from([7]), 8, 0),
            (weekdays.clone(), 24, 0),
            (weekdays, 8, 60),
        ] {
            assert!(next_weekly_in(&timezone, &days, hour, minute, after).is_err());
        }
    }

    #[test]
    fn weekly_claim_persists_one_future_calendar_occurrence_and_consumes_one_run() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open_encrypted(
            &directory.path().join("state.db"),
            &crate::secrets::SecretBytes::new(vec![61; 32]),
        )
        .unwrap();
        store.migrate_workflows().unwrap();
        let mut value = schedule();
        value.trigger = Trigger::Weekly {
            weekdays: BTreeSet::from([0, 1, 2, 3, 4, 5, 6]),
            hour: 20,
            minute: 0,
        };
        store.save_schedule(&value).unwrap();
        let original = value.clone();
        let claim = store.claim_schedule(&mut value).unwrap().unwrap();
        assert_eq!(value.remaining_runs, original.remaining_runs - 1);
        assert!(value.next_run_at > Utc::now());
        assert!(store.claim_schedule(&mut value).unwrap().is_none());
        assert!(
            store
                .claim_schedule(&mut original.clone())
                .unwrap()
                .is_none()
        );
        store.finish_schedule_claim(claim, None).unwrap();
        assert_eq!(
            store.schedule(value.id).unwrap().unwrap().next_run_at,
            value.next_run_at
        );
    }
    fn schedule() -> Schedule {
        Schedule {
            trigger_pending: false,
            resources: vec![],
            expires_at: Some(Utc::now() + Duration::hours(1)),
            remaining_runs: 2,
            id: Uuid::new_v4(),
            name: "Review".into(),
            request: "Review a document".into(),
            conversation_id: Uuid::new_v4(),
            workflow_id: None,
            file_plan: None,
            organization_scope: None,
            trigger: Trigger::Interval { seconds: 60 },
            enabled: true,
            next_run_at: Utc::now() - Duration::seconds(1),
            last_task_id: None,
            last_condition: false,
            last_error: None,
        }
    }
    #[test]
    fn due_queue_and_identity_lookups_include_schedules_beyond_sidebar_limit() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open_encrypted(
            &dir.path().join("test.db"),
            &crate::secrets::SecretBytes::new(vec![12; 32]),
        )
        .unwrap();
        store.migrate_workflows().unwrap();
        let now = Utc::now();
        let watched = tempfile::tempdir().unwrap();
        let mut expected = BTreeSet::new();
        for index in 0..273 {
            let mut value = schedule();
            value.next_run_at = now - Duration::seconds(10);
            if index == 0 {
                value.trigger = Trigger::FolderChanged {
                    path: watched.path().to_path_buf(),
                };
            }
            expected.insert(value.id);
            store.save_schedule(&value).unwrap();
        }
        assert_eq!(store.schedules().unwrap().len(), 200);
        assert_eq!(store.folder_schedules().unwrap().len(), 1);
        let mut cursor = None;
        let mut found = BTreeSet::new();
        loop {
            let page = store.due_schedules(now, cursor).unwrap();
            assert!(page.len() <= 128);
            if page.is_empty() {
                break;
            }
            cursor = page.last().map(|value| (value.next_run_at, value.id));
            for mut value in page {
                assert!(found.insert(value.id));
                assert!(store.schedule(value.id).unwrap().is_some());
                // A firing advances while the page walk is still in progress.
                assert!(store.claim_schedule(&mut value).unwrap().is_some());
            }
        }
        assert_eq!(found, expected);
        assert!(store.due_schedules(now, None).unwrap().is_empty());
    }

    #[test]
    fn claim_is_single_use_and_cannot_reuse_changed_authorization() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open_encrypted(
            &dir.path().join("test.db"),
            &crate::secrets::SecretBytes::new(vec![12; 32]),
        )
        .unwrap();
        store.migrate_workflows().unwrap();
        let mut first = schedule();
        store.save_schedule(&first).unwrap();
        let mut stale = first.clone();
        assert!(store.claim_schedule(&mut first).unwrap().is_some());
        assert_eq!(first.remaining_runs, 1);
        assert!(store.claim_schedule(&mut stale).unwrap().is_none());
        assert_eq!(
            stale.remaining_runs, 2,
            "A rejected claim must not mutate caller state"
        );
        first.next_run_at = Utc::now() - Duration::seconds(1);
        store.save_schedule(&first).unwrap();
        let mut old = first.clone();
        first.request = "A materially different task".into();
        store.save_schedule(&first).unwrap();
        assert!(store.claim_schedule(&mut old).unwrap().is_none());
        store.migrate_workflows().unwrap();
        let recovered = store.schedules().unwrap().remove(0);
        assert!(!recovered.enabled);
        assert!(recovered.last_error.unwrap().contains("interrupted"));
    }
    #[test]
    fn schedules_need_unexpired_authority_and_stop_at_their_budget() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open_encrypted(
            &dir.path().join("test.db"),
            &crate::secrets::SecretBytes::new(vec![12; 32]),
        )
        .unwrap();
        store.migrate_workflows().unwrap();
        let mut value = schedule();
        value.expires_at = Some(Utc::now() - Duration::seconds(1));
        assert!(store.save_schedule(&value).is_err());
        assert!(store.claim_schedule(&mut value).unwrap().is_none());
        value.expires_at = Some(Utc::now() + Duration::minutes(10));
        value.remaining_runs = 1;
        value.trigger_pending = true;
        store.save_schedule(&value).unwrap();
        assert!(store.claim_schedule(&mut value).unwrap().is_some());
        assert!(!value.enabled);
        assert!(!value.trigger_pending);
        assert_eq!(value.remaining_runs, 0);
        assert!(store.claim_schedule(&mut value).unwrap().is_none());
    }

    #[test]
    fn folder_snapshot_tracks_nested_changes_and_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let file = nested.join("report.txt");
        std::fs::write(&file, b"first version").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("private.txt");
        std::fs::write(&outside_file, b"outside one").unwrap();
        symlink(outside.path(), root.path().join("external-link")).unwrap();

        let initial = folder_tree_fingerprint(root.path()).unwrap();
        assert_eq!(initial, folder_tree_fingerprint(root.path()).unwrap());
        std::fs::write(&file, b"a longer edited version").unwrap();
        let edited = folder_tree_fingerprint(root.path()).unwrap();
        assert_ne!(initial, edited, "nested file edits must be observed");

        std::fs::write(&outside_file, b"outside two with different size").unwrap();
        assert_eq!(edited, folder_tree_fingerprint(root.path()).unwrap());
    }

    #[test]
    fn folder_snapshot_enforces_entry_and_depth_bounds() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("one"), b"1").unwrap();
        std::fs::write(root.path().join("two"), b"2").unwrap();
        assert!(folder_tree_fingerprint_with_limit(root.path(), 1).is_err());
        assert_eq!(
            folder_tree_fingerprint_with_limit(root.path(), 2)
                .unwrap()
                .len(),
            64
        );

        let deep_root = tempfile::tempdir().unwrap();
        let mut current = deep_root.path().to_path_buf();
        for _ in 0..=MAX_FOLDER_SNAPSHOT_DEPTH {
            current.push("d");
            std::fs::create_dir(&current).unwrap();
        }
        assert!(folder_tree_fingerprint(deep_root.path()).is_err());
    }

    #[test]
    fn folder_trigger_change_and_fingerprint_commit_atomically() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("report.txt");
        std::fs::write(&file, b"before").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let database_path = dir.path().join("test.db");
        let key = crate::secrets::SecretBytes::new(vec![19; 32]);
        let store = LocalStore::open_encrypted(&database_path, &key).unwrap();
        store.migrate_workflows().unwrap();
        let mut value = schedule();
        value.trigger = Trigger::FolderChanged {
            path: root.path().to_path_buf(),
        };
        store.save_schedule(&value).unwrap();
        let initial = folder_tree_fingerprint(root.path()).unwrap();
        assert!(
            !store
                .folder_snapshot_changed_or_seed(value.id, root.path(), &initial)
                .unwrap()
        );
        value.name = "Renamed without resetting the snapshot".into();
        store.save_schedule(&value).unwrap();
        drop(store);

        std::fs::write(&file, b"after with changed length").unwrap();
        let changed = folder_tree_fingerprint(root.path()).unwrap();
        let reopened = LocalStore::open_encrypted(&database_path, &key).unwrap();
        reopened.migrate_workflows().unwrap();
        assert!(
            reopened
                .folder_snapshot_changed_or_seed(value.id, root.path(), &changed)
                .unwrap()
        );
        assert!(
            reopened
                .record_folder_trigger(value.id, root.path(), &changed)
                .unwrap()
        );
        drop(reopened);

        let recovered = LocalStore::open_encrypted(&database_path, &key).unwrap();
        recovered.migrate_workflows().unwrap();
        let saved = recovered.schedule(value.id).unwrap().unwrap();
        assert!(saved.trigger_pending);
        assert!(
            !recovered
                .folder_snapshot_changed_or_seed(value.id, root.path(), &changed)
                .unwrap()
        );
        assert!(
            !recovered
                .record_folder_trigger(value.id, root.path(), &changed)
                .unwrap()
        );
        recovered.delete_definition("schedule", value.id).unwrap();
        assert!(recovered.folder_snapshot_path(value.id).unwrap().is_none());
    }
}
