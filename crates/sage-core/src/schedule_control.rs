//! Reviewed creation of bounded background tasks. The model proposes a
//! definition; the action grant authorizes that exact future scope once.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::capability::{CapabilityGrant, CapabilityOperation, CapabilityResource};
use crate::contracts::{Effect, ResourceScope};
use crate::domain::{
    Action, ActionProposal, Condition, ExpectedOutcome, Provenance, ProvenanceSource, TrustClass,
};
use crate::execution::ExecutionReceipt;
use crate::observation::{Evidence, Observation, Observer};
use crate::resources::ResourceResolver;
use crate::storage::LocalStore;
use crate::workflows::{Schedule, Trigger};
use crate::{CoreError, CoreResult};

const ANCHOR: &str = "prepared_schedule";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileCondition {
    FileExists,
    FileAbsent,
    FolderExists,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ScheduleTrigger {
    Once {
        at: DateTime<Utc>,
    },
    Interval {
        starts_at: DateTime<Utc>,
        seconds: u64,
    },
    Weekly {
        weekdays: BTreeSet<u32>,
        hour: u32,
        minute: u32,
    },
    FolderChanged {
        path: PathBuf,
    },
    FileCondition {
        path: PathBuf,
        condition: FileCondition,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleRequest {
    pub name: String,
    pub instructions: String,
    pub trigger: ScheduleTrigger,
    pub resources: Vec<ResourceScope>,
    pub expires_at: DateTime<Utc>,
    pub maximum_runs: u32,
}

impl ScheduleRequest {
    pub(crate) fn validate(&self) -> CoreResult<()> {
        let text = |value: &str, maximum: usize| {
            !value.trim().is_empty()
                && value.len() <= maximum
                && !value.contains('\0')
                && crate::redaction::redact_for_persistence(value) == value
        };
        if !text(&self.name, 256)
            || self.name.chars().any(char::is_control)
            || !text(&self.instructions, 8192)
            || self.resources.len() > 8
            || !(1..=10_000).contains(&self.maximum_runs)
            || self.resources.iter().any(|scope| {
                scope.effects.is_empty()
                    || scope
                        .effects
                        .iter()
                        .any(|effect| !matches!(effect, Effect::Read | Effect::Create))
                    || crate::resources::validate_file_path(&scope.root).is_err()
                    || !scope.root.is_absolute()
                    || scope.root.as_os_str().len() > 2048
            })
        {
            return Err(invalid(
                "A schedule needs bounded instructions, read/create folders and a finite run budget",
            ));
        }
        match &self.trigger {
            ScheduleTrigger::Interval { seconds, .. } if !(60..=31_536_000).contains(seconds) => {
                return Err(invalid(
                    "Schedule intervals must be between one minute and one year",
                ));
            }
            ScheduleTrigger::Weekly {
                weekdays,
                hour,
                minute,
            } => {
                crate::workflows::next_weekly_occurrence(weekdays, *hour, *minute, Utc::now())?;
            }
            ScheduleTrigger::FolderChanged { path }
            | ScheduleTrigger::FileCondition { path, .. } => {
                crate::resources::validate_file_path(path)?;
                if !path.is_absolute() || path.as_os_str().len() > 2048 {
                    return Err(invalid("A trigger needs one bounded absolute path"));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn trigger_description(&self) -> String {
        match &self.trigger {
            ScheduleTrigger::Once { at } => format!("Once at {}", at.with_timezone(&chrono::Local)),
            ScheduleTrigger::Interval { starts_at, seconds } => {
                let (count, unit) = if seconds % 86_400 == 0 {
                    (seconds / 86_400, "day")
                } else if seconds % 3_600 == 0 {
                    (seconds / 3_600, "hour")
                } else if seconds % 60 == 0 {
                    (seconds / 60, "minute")
                } else {
                    (*seconds, "second")
                };
                format!(
                    "Every {count} {unit}{}, starting {}",
                    if count == 1 { "" } else { "s" },
                    starts_at.with_timezone(&chrono::Local)
                )
            }
            ScheduleTrigger::Weekly {
                weekdays,
                hour,
                minute,
            } => {
                let days = [
                    "Monday",
                    "Tuesday",
                    "Wednesday",
                    "Thursday",
                    "Friday",
                    "Saturday",
                    "Sunday",
                ];
                format!(
                    "{} at {hour:02}:{minute:02} in the Mac's local time",
                    weekdays
                        .iter()
                        .map(|day| days[*day as usize])
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
            ScheduleTrigger::FolderChanged { path } => {
                format!("When files change in {path:?} or its subfolders")
            }
            ScheduleTrigger::FileCondition { path, condition } => format!(
                "When {}: {path:?}",
                match condition {
                    FileCondition::FileExists => "this path exists",
                    FileCondition::FileAbsent => "this path is absent",
                    FileCondition::FolderExists => "this folder exists",
                }
            ),
        }
    }

    fn native_trigger(&self) -> Trigger {
        match &self.trigger {
            ScheduleTrigger::Once { at } => Trigger::Once { at: *at },
            ScheduleTrigger::Interval { seconds, .. } => Trigger::Interval { seconds: *seconds },
            ScheduleTrigger::Weekly {
                weekdays,
                hour,
                minute,
            } => Trigger::Weekly {
                weekdays: weekdays.clone(),
                hour: *hour,
                minute: *minute,
            },
            ScheduleTrigger::FolderChanged { path } => {
                Trigger::FolderChanged { path: path.clone() }
            }
            ScheduleTrigger::FileCondition { path, condition } => Trigger::Condition {
                condition: match condition {
                    FileCondition::FileExists => Condition::FileExists { path: path.clone() },
                    FileCondition::FileAbsent => Condition::FileAbsent { path: path.clone() },
                    FileCondition::FolderExists => Condition::FolderExists { path: path.clone() },
                },
            },
        }
    }

    fn first_run(&self, created_at: DateTime<Utc>) -> CoreResult<DateTime<Utc>> {
        match &self.trigger {
            ScheduleTrigger::Once { at } => Ok(*at),
            ScheduleTrigger::Interval { starts_at, .. } => Ok(*starts_at),
            ScheduleTrigger::Weekly {
                weekdays,
                hour,
                minute,
            } => crate::workflows::next_weekly_occurrence(weekdays, *hour, *minute, created_at),
            _ => Ok(created_at),
        }
    }

    fn validate_time(&self, first: DateTime<Utc>) -> CoreResult<()> {
        let now = Utc::now();
        if self.expires_at <= now
            || self.expires_at > now + Duration::days(90)
            || first >= self.expires_at
        {
            return Err(invalid(
                "Review a schedule with an expiry within 90 days and at least one firing before expiry",
            ));
        }
        if matches!(
            self.trigger,
            ScheduleTrigger::Once { .. }
                | ScheduleTrigger::Interval { .. }
                | ScheduleTrigger::Weekly { .. }
        ) && first <= now
        {
            return Err(invalid(
                "The first scheduled time has passed. Propose a fresh future time",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedSchedule {
    pub id: Uuid,
    pub creator_task_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub first_run_at: DateTime<Utc>,
    pub request: ScheduleRequest,
    pub root_identities: BTreeMap<PathBuf, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_plan: Option<crate::intent::CompiledIntent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) organization_scope: Option<crate::folder_organization::ScheduleScope>,
}

impl PreparedSchedule {
    pub fn digest(&self) -> CoreResult<String> {
        crate::conversation_control::hash(self)
    }

    pub(crate) fn schedule(&self) -> Schedule {
        Schedule {
            id: self.id,
            conversation_id: self.id,
            name: self.request.name.clone(),
            request: self.request.instructions.clone(),
            workflow_id: None,
            file_plan: self.file_plan.clone(),
            organization_scope: self.organization_scope.clone(),
            trigger: self.request.native_trigger(),
            enabled: true,
            next_run_at: self.first_run_at,
            resources: self.request.resources.clone(),
            expires_at: Some(self.request.expires_at),
            remaining_runs: self.request.maximum_runs,
            trigger_pending: false,
            last_task_id: None,
            last_condition: false,
            last_error: None,
        }
    }
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}

fn reviewed_file_plan(
    metadata: &BTreeMap<String, String>,
    instructions: &str,
) -> CoreResult<Option<crate::intent::CompiledIntent>> {
    match metadata.get(crate::schedule_request::FILE_PLAN_MARKER).map(String::as_str) {
        None => Ok(None),
        Some("1") => crate::schedule_request::file_plan(instructions)
            .map(Some)
            .ok_or_else(|| invalid("The scheduled file steps could not be compiled")),
        Some(_) => Err(invalid("The scheduled file plan binding is invalid")),
    }
}

pub(crate) fn from_proposal(proposal: &ActionProposal) -> CoreResult<PreparedSchedule> {
    let prepared: PreparedSchedule = serde_json::from_str(
        proposal
            .metadata
            .get(ANCHOR)
            .ok_or_else(|| invalid("Schedule preparation is missing"))?,
    )?;
    let Action::CreateSchedule { schedule } = &proposal.action else {
        return Err(invalid("Expected a schedule creation"));
    };
    schedule.validate()?;
    if prepared.id != proposal.id
        || prepared.creator_task_id != proposal.task_id
        || prepared.request != *schedule
        || prepared.file_plan != reviewed_file_plan(&proposal.metadata, &schedule.instructions)?
        || prepared.organization_scope.is_some() != crate::folder_organization::planned_request(prepared.file_plan.as_ref()).is_some()
        || prepared.first_run_at != schedule.first_run(prepared.created_at)?
        || prepared.root_identities.len() != schedule.resources.len()
        || schedule
            .resources
            .iter()
            .any(|scope| !prepared.root_identities.contains_key(&scope.root))
    {
        return Err(CoreError::CapabilityRejected(
            "Prepared schedule does not match this exact proposal".into(),
        ));
    }
    Ok(prepared)
}

pub(crate) fn prepare(
    resolver: &ResourceResolver,
    proposal: &mut ActionProposal,
    created_at: DateTime<Utc>,
) -> CoreResult<()> {
    let Action::CreateSchedule { schedule } = &mut proposal.action else {
        return Err(invalid("Expected a schedule creation"));
    };
    schedule.validate()?;
    let mut roots = BTreeMap::new();
    for scope in &mut schedule.resources {
        scope.root = resolver.validate_scope_root(&scope.root)?;
        let identity = crate::execution::files::PinnedPath::open(&scope.root)?
            .snapshot_identity()?
            .filter(|identity| identity.directory)
            .ok_or_else(|| invalid("A schedule scope must be an existing directory"))?;
        if roots.insert(scope.root.clone(), identity.key).is_some() {
            return Err(invalid("Schedule folders must not repeat"));
        }
    }
    match &mut schedule.trigger {
        ScheduleTrigger::FolderChanged { path } => {
            *path = resolver.validate_scope_root(path)?;
            let condition = Condition::FolderExists { path: path.clone() };
            let probe = ActionProposal {
                id: proposal.id,
                task_id: proposal.task_id,
                action: Action::WaitForCondition {
                    condition: condition.clone(),
                    timeout_ms: 1000,
                },
                expected_outcome: ExpectedOutcome::Condition { condition },
                target_resource: "schedule trigger".into(),
                metadata: Default::default(),
                provenance: Provenance::user(),
            };
            resolver.prepare_proposal(&probe)?;
            crate::execution::files::PinnedPath::open(path)?;
        }
        ScheduleTrigger::FileCondition { path, condition } => {
            let condition = match condition {
                FileCondition::FileExists => Condition::FileExists { path: path.clone() },
                FileCondition::FileAbsent => Condition::FileAbsent { path: path.clone() },
                FileCondition::FolderExists => Condition::FolderExists { path: path.clone() },
            };
            let probe = ActionProposal {
                id: proposal.id,
                task_id: proposal.task_id,
                action: Action::WaitForCondition {
                    condition: condition.clone(),
                    timeout_ms: 1000,
                },
                expected_outcome: ExpectedOutcome::Condition { condition },
                target_resource: "schedule trigger".into(),
                metadata: Default::default(),
                provenance: Provenance::user(),
            };
            let resolved = resolver.prepare_proposal(&probe)?;
            let Action::WaitForCondition { condition, .. } = resolved.action else {
                unreachable!()
            };
            *path = match condition {
                Condition::FileExists { path }
                | Condition::FileAbsent { path }
                | Condition::FolderExists { path } => path,
                _ => unreachable!(),
            };
            crate::execution::files::PinnedPath::open(path)?;
        }
        _ => {}
    }
    if let ScheduleTrigger::FolderChanged { path } | ScheduleTrigger::FileCondition { path, .. } =
        &schedule.trigger
        && !schedule
            .resources
            .iter()
            .any(|scope| path.starts_with(&scope.root) && scope.effects.contains(&Effect::Read))
    {
        return Err(CoreError::PermissionRequired(
            "A folder or file-condition trigger needs a matching future read scope".into(),
        ));
    }
    let first_run_at = schedule.first_run(created_at)?;
    schedule.validate_time(first_run_at)?;
    let file_plan = reviewed_file_plan(&proposal.metadata, &schedule.instructions)?;
    let organization_scope = crate::folder_organization::schedule_scope(resolver, file_plan.as_ref(), &schedule.resources)?;
    let prepared = PreparedSchedule {
        id: proposal.id,
        creator_task_id: proposal.task_id,
        created_at,
        first_run_at,
        request: schedule.clone(),
        root_identities: roots,
        file_plan,
        organization_scope,
    };
    proposal
        .metadata
        .insert(ANCHOR.into(), serde_json::to_string(&prepared)?);
    Ok(())
}

pub(crate) async fn prepare_async(
    resolver: ResourceResolver,
    mut proposal: ActionProposal,
    created_at: DateTime<Utc>,
) -> CoreResult<ActionProposal> {
    crate::execution::io::bounded_read(move |cancelled| {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(CoreError::Cancelled);
        }
        prepare(&resolver, &mut proposal, created_at)?;
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(CoreError::Cancelled);
        }
        Ok(proposal)
    })
    .await
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    let prepared = from_proposal(proposal)?;
    let scope = prepared
        .request
        .resources
        .iter()
        .map(|scope| {
            format!(
                "{:?}: {}",
                scope.root,
                scope
                    .effects
                    .iter()
                    .map(|effect| match effect {
                        Effect::Read => "read files",
                        Effect::Create => "create new files without overwriting",
                        _ => unreachable!("validated schedule effect"),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let file_plan = prepared.file_plan.as_ref().map(|plan| {
        format!("\nReviewed file steps\n{}", plan.summaries().join("\n"))
    }).unwrap_or_default();
    let organization = prepared.organization_scope.as_ref().map(|_| {
        "\nGroup eligible files in the reviewed folder by extension. Each run allows up to 31 moves and folder creations combined. Existing destinations are skipped."
    }).unwrap_or_default();
    Ok(format!(
        "Schedule: {}\nInstructions: {}\nTrigger: {}\nFirst eligible time: {}\nExpires: {}\nMaximum runs: {}\nFuture folder access:\n{}{file_plan}{organization}\nEach run checks its permissions again. Deletion, overwriting and sending data to a model service require separate authorization. Creating this schedule does not perform its future task.",
        prepared.request.name,
        prepared.request.instructions,
        prepared.request.trigger_description(),
        prepared.first_run_at.with_timezone(&chrono::Local),
        prepared.request.expires_at.with_timezone(&chrono::Local),
        prepared.request.maximum_runs,
        if scope.is_empty() {
            "No folder access"
        } else {
            &scope
        }
    ))
}

pub(crate) async fn execute(
    store: &LocalStore,
    resolver: &ResourceResolver,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    let prepared = from_proposal(proposal)?;
    if grant.resource
        != (CapabilityResource::Setting {
            namespace: "sage".into(),
            key: "schedules".into(),
        })
        || grant.operations
            != [CapabilityOperation::Observe, CapabilityOperation::Create]
                .into_iter()
                .collect()
        || grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.domain != crate::domain::ExecutionDomain::Native
        || grant.expires_at <= Utc::now()
        || grant.revoked
    {
        return Err(CoreError::CapabilityRejected(
            "Schedule grant does not match its exact future authorization".into(),
        ));
    }
    let refreshed = prepare_async(resolver.clone(), proposal.clone(), prepared.created_at).await?;
    if refreshed != *proposal {
        return Err(CoreError::ApprovalRejected(
            "A schedule folder changed while awaiting approval".into(),
        ));
    }
    let schedule = prepared.schedule();
    let baseline = if let Trigger::FolderChanged { path } = &schedule.trigger {
        Some(crate::workflows::folder_tree_fingerprint_async(path.clone()).await?)
    } else {
        None
    };
    let after_scan = prepare_async(resolver.clone(), proposal.clone(), prepared.created_at).await?;
    if after_scan != *proposal {
        return Err(CoreError::ApprovalRejected(
            "A schedule folder changed during baseline capture".into(),
        ));
    }
    // No await follows this final grant/time check and the atomic insert.
    if grant.expires_at <= Utc::now() {
        return Err(CoreError::CapabilityRejected(
            "Schedule creation grant expired".into(),
        ));
    }
    prepared.request.validate_time(prepared.first_run_at)?;
    store.create_schedule_once(&schedule, baseline.as_deref())?;
    Ok(ExecutionReceipt {
        executor: "sage-scheduler".into(),
        summary: format!(
            "Scheduled {:?}; up to {} future runs, expiring {}. Future work runs separately.",
            prepared.request.name,
            prepared.request.maximum_runs,
            prepared.request.expires_at.with_timezone(&chrono::Local)
        ),
        transient_data: output(&prepared)?,
        rollback: None,
    })
}

fn output(prepared: &PreparedSchedule) -> CoreResult<Value> {
    Ok(
        json!({"schedule_id":prepared.id,"definition_digest":prepared.digest()?,"first_run_at":prepared.first_run_at,"expires_at":prepared.request.expires_at,"maximum_runs":prepared.request.maximum_runs,"future_task_pending":true}),
    )
}

pub(crate) struct ScheduleObserver {
    pub store: LocalStore,
    pub inner: Arc<dyn Observer>,
}
#[async_trait]
impl Observer for ScheduleObserver {
    async fn observe(
        &self,
        proposal: &ActionProposal,
        receipt: &ExecutionReceipt,
    ) -> CoreResult<Observation> {
        if !matches!(proposal.action, Action::CreateSchedule { .. }) {
            return self.inner.observe(proposal, receipt).await;
        }
        let prepared = from_proposal(proposal)?;
        let current = self
            .store
            .schedule(prepared.id)?
            .ok_or_else(|| CoreError::VerificationFailed("Created schedule is missing".into()))?;
        if serde_json::to_value(&current)? != serde_json::to_value(prepared.schedule())?
            || receipt.executor != "sage-scheduler"
            || receipt.transient_data != output(&prepared)?
        {
            return Err(CoreError::VerificationFailed(
                "Schedule readback differs from the approved future authorization".into(),
            ));
        }
        Ok(Observation {
            observed_at: Utc::now(),
            provenance: Provenance {
                source: ProvenanceSource::SageCore,
                trust: TrustClass::Observation,
                source_id: Some(proposal.id.to_string()),
                parent_ids: vec![],
            },
            summary: format!(
                "Verified saved schedule {:?}; its future task is pending",
                current.name
            ),
            evidence: vec![Evidence::ScheduleCreated {
                id: prepared.id,
                definition_digest: prepared.digest()?,
            }],
        })
    }
}

pub(crate) fn verify_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
) -> CoreResult<()> {
    if !matches!(proposal.action, Action::CreateSchedule { .. }) {
        return Ok(());
    }
    let prepared = from_proposal(proposal)?;
    let digest = prepared.digest()?;
    if receipt.transient_data!=output(&prepared)? || !observation.evidence.iter().any(|evidence|matches!(evidence,Evidence::ScheduleCreated{id,definition_digest} if *id==prepared.id && *definition_digest==digest))
    { return Err(CoreError::VerificationFailed("Schedule result is not bound to its independently verified definition".into())); }
    Ok(())
}

pub(crate) fn input_schema() -> Value {
    let text = |maximum| json!({"type":"string","minLength":1,"maxLength":maximum});
    let date = || json!({"type":"string","format":"date-time","maxLength":64});
    let object = |properties: Value, required: Vec<&str>| json!({"type":"object","additionalProperties":false,"properties":properties,"required":required});
    let trigger = json!({"anyOf":[
        object(json!({"kind":{"enum":["once"]},"at":date()}),vec!["kind","at"]),
        object(json!({"kind":{"enum":["interval"]},"starts_at":date(),"seconds":{"type":"integer","minimum":60,"maximum":31536000}}),vec!["kind","starts_at","seconds"]),
        object(json!({"kind":{"enum":["weekly"]},"weekdays":{"type":"array","minItems":1,"maxItems":7,"uniqueItems":true,"items":{"type":"integer","minimum":0,"maximum":6}},"hour":{"type":"integer","minimum":0,"maximum":23},"minute":{"type":"integer","minimum":0,"maximum":59}}),vec!["kind","weekdays","hour","minute"]),
        object(json!({"kind":{"enum":["folder_changed"]},"path":text(2048)}),vec!["kind","path"]),
        object(json!({"kind":{"enum":["file_condition"]},"path":text(2048),"condition":{"enum":["file_exists","file_absent","folder_exists"]}}),vec!["kind","path","condition"])
    ]});
    object(
        json!({"schedule":object(json!({"name":text(256),"instructions":text(8192),"trigger":trigger,"expires_at":date(),"maximum_runs":{"type":"integer","minimum":1,"maximum":10000},"resources":{"type":"array","maxItems":8,"items":object(json!({"root":text(2048),"effects":{"type":"array","minItems":1,"maxItems":2,"uniqueItems":true,"items":{"enum":["read","create"]}}}),vec!["root","effects"])}}),vec!["name","instructions","trigger","expires_at","maximum_runs","resources"])}),
        vec!["schedule"],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::CapabilityBroker;
    use crate::observation::DeterministicObserver;

    fn fixture(root: &std::path::Path) -> (LocalStore, ResourceResolver, PathBuf) {
        let data = root.join("sage");
        let folder = root.join("documents");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let store = LocalStore::open_encrypted(
            &data.join("state.db"),
            &crate::secrets::SecretBytes::new(vec![43; 32]),
        )
        .unwrap();
        store.migrate_knowledge().unwrap();
        store.migrate_workflows().unwrap();
        let resolver = ResourceResolver::platform_default(data).unwrap();
        (store, resolver, folder.canonicalize().unwrap())
    }
    fn request(folder: PathBuf) -> ScheduleRequest {
        ScheduleRequest {
            name: "Review selected files".into(),
            instructions: "Inspect the selected material".into(),
            trigger: ScheduleTrigger::Once {
                at: Utc::now() + Duration::minutes(10),
            },
            resources: vec![ResourceScope {
                root: folder,
                effects: [Effect::Read].into_iter().collect(),
            }],
            expires_at: Utc::now() + Duration::hours(1),
            maximum_runs: 1,
        }
    }
    fn proposal(resolver: &ResourceResolver, schedule: ScheduleRequest) -> ActionProposal {
        let mut proposal = ActionProposal {
            id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            action: Action::CreateSchedule { schedule },
            expected_outcome: ExpectedOutcome::UserAnswered,
            target_resource: "sage:schedules".into(),
            provenance: Provenance::model(vec![]),
            metadata: Default::default(),
        };
        prepare(resolver, &mut proposal, Utc::now()).unwrap();
        crate::verification::bind_required_outcome(&mut proposal).unwrap();
        proposal
    }
    async fn grant(proposal: &ActionProposal) -> CapabilityGrant {
        CapabilityBroker::default()
            .issue_unprepared_for_test(proposal, crate::domain::ExecutionDomain::Native)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn schedule_creation_is_exact_atomic_and_cannot_replace_an_existing_definition() {
        let root = tempfile::tempdir().unwrap();
        let (store, resolver, folder) = fixture(root.path());
        let proposal = proposal(&resolver, request(folder));
        let grant = grant(&proposal).await;
        let mut wrong = grant.clone();
        wrong.operations.insert(CapabilityOperation::Write);
        assert!(execute(&store, &resolver, &proposal, &wrong).await.is_err());
        assert!(store.schedules().unwrap().is_empty());
        let receipt = execute(&store, &resolver, &proposal, &grant).await.unwrap();
        assert_eq!(receipt.transient_data["future_task_pending"], true);
        let observer = ScheduleObserver {
            store: store.clone(),
            inner: Arc::new(DeterministicObserver),
        };
        let observation = observer.observe(&proposal, &receipt).await.unwrap();
        crate::verification::Verifier
            .verify(&proposal.expected_outcome, &observation)
            .unwrap();
        verify_output(&proposal, &receipt, &observation).unwrap();
        assert_eq!(
            store.conversation(proposal.id).unwrap().unwrap().title,
            "Review selected files"
        );
        assert!(execute(&store, &resolver, &proposal, &grant).await.is_err());
        assert_eq!(store.schedules().unwrap().len(), 1);
        assert_eq!(store.conversations().unwrap().len(), 1);
        let mut forged = receipt.clone();
        forged.transient_data["maximum_runs"] = json!(99);
        assert!(observer.observe(&proposal, &forged).await.is_err());
        assert!(verify_output(&proposal, &forged, &observation).is_err());
    }

    #[tokio::test]
    async fn failed_schedule_insert_rolls_back_its_conversation_and_future_authority() {
        let root = tempfile::tempdir().unwrap();
        let (store, resolver, folder) = fixture(root.path());
        let proposal = proposal(&resolver, request(folder));
        store.with_connection(|db|{db.execute_batch("CREATE TEMP TRIGGER refuse_schedule BEFORE INSERT ON schedules BEGIN SELECT RAISE(ABORT,'fixture storage refusal'); END;")?;Ok(())}).unwrap();
        assert!(
            execute(&store, &resolver, &proposal, &grant(&proposal).await)
                .await
                .is_err()
        );
        assert!(store.schedules().unwrap().is_empty());
        assert!(store.conversations().unwrap().is_empty());
    }

    #[tokio::test]
    async fn replacing_a_reviewed_schedule_folder_invalidates_creation() {
        let root = tempfile::tempdir().unwrap();
        let (store, resolver, folder) = fixture(root.path());
        let proposal = proposal(&resolver, request(folder.clone()));
        std::fs::rename(&folder, root.path().join("earlier-documents")).unwrap();
        std::fs::create_dir(&folder).unwrap();
        assert!(
            execute(&store, &resolver, &proposal, &grant(&proposal).await)
                .await
                .is_err()
        );
        assert!(store.schedules().unwrap().is_empty());
    }

    #[tokio::test]
    async fn folder_schedules_capture_a_baseline_without_firing_existing_files() {
        let root = tempfile::tempdir().unwrap();
        let (store, resolver, folder) = fixture(root.path());
        std::fs::write(folder.join("existing.txt"), "existing material").unwrap();
        let mut request = request(folder.clone());
        request.trigger = ScheduleTrigger::FolderChanged {
            path: folder.clone(),
        };
        let proposal = proposal(&resolver, request);
        let receipt = execute(&store, &resolver, &proposal, &grant(&proposal).await)
            .await
            .unwrap();
        let schedule = store.schedule(proposal.id).unwrap().unwrap();
        assert!(!schedule.trigger_pending);
        assert!(!store.folder_snapshot_needs_baseline(&schedule).unwrap());
        assert_eq!(receipt.transient_data["future_task_pending"], true);
        let rows: i64 = store
            .with_connection(|db| {
                Ok(db.query_row("SELECT COUNT(*) FROM schedule_runs", [], |row| row.get(0))?)
            })
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn schedule_authority_is_finite_protected_and_separate_from_current_task_folders() {
        let root = tempfile::tempdir().unwrap();
        let (_store, resolver, folder) = fixture(root.path());
        for effect in [
            Effect::Delete,
            Effect::Modify,
            Effect::ExecuteCode,
            Effect::ReleaseData,
            Effect::ControlApplication,
        ] {
            let mut request = request(folder.clone());
            request.resources[0].effects.insert(effect);
            assert!(request.validate().is_err());
        }
        for expiry in [
            Utc::now() - Duration::hours(1),
            Utc::now() + Duration::days(91),
        ] {
            let mut request = request(folder.clone());
            request.expires_at = expiry;
            let mut proposal = ActionProposal {
                id: Uuid::new_v4(),
                task_id: Uuid::new_v4(),
                action: Action::CreateSchedule { schedule: request },
                expected_outcome: ExpectedOutcome::UserAnswered,
                target_resource: "sage:schedules".into(),
                provenance: Provenance::model(vec![]),
                metadata: Default::default(),
            };
            assert!(prepare(&resolver, &mut proposal, Utc::now()).is_err());
        }
        let ancestor = root.path().canonicalize().unwrap();
        let mut protected = request(ancestor.clone());
        protected.trigger = ScheduleTrigger::FolderChanged { path: ancestor };
        let mut protected_proposal = ActionProposal {
            id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            action: Action::CreateSchedule {
                schedule: protected,
            },
            expected_outcome: ExpectedOutcome::UserAnswered,
            target_resource: "schedule".into(),
            provenance: Provenance::model(vec![]),
            metadata: Default::default(),
        };
        assert!(
            prepare(&resolver, &mut protected_proposal, Utc::now())
                .unwrap_err()
                .to_string()
                .contains("Sage internal")
        );
        let action = Action::CreateSchedule {
            schedule: request(folder.clone()),
        };
        let mut contract = crate::contracts::RunContract::local(Uuid::new_v4());
        contract.resources.push(ResourceScope {
            root: folder,
            effects: [Effect::Read, Effect::Create].into_iter().collect(),
        });
        assert!(!contract.covers(&action));
        assert!(crate::policy::requires_explicit_user_approval(
            &action,
            true,
            crate::policy::RiskLevel::Consequential
        ));
        assert!(!crate::interaction_mode::InteractionMode::Guide.permits_action(&action));
    }

    #[tokio::test]
    async fn schedule_trigger_schemas_match_typed_proposals_and_the_worker_decoder() {
        let root = tempfile::tempdir().unwrap();
        let (store, resolver, folder) = fixture(root.path());
        for trigger in [
            ScheduleTrigger::Once {
                at: Utc::now() + Duration::hours(1),
            },
            ScheduleTrigger::Interval {
                starts_at: Utc::now() + Duration::hours(1),
                seconds: 60,
            },
            ScheduleTrigger::Weekly {
                weekdays: [0, 4].into_iter().collect(),
                hour: 9,
                minute: 15,
            },
            ScheduleTrigger::FolderChanged {
                path: folder.clone(),
            },
            ScheduleTrigger::FileCondition {
                path: folder.join("event.txt"),
                condition: FileCondition::FileAbsent,
            },
        ] {
            let mut schedule = request(folder.clone());
            schedule.trigger = trigger;
            schedule.expires_at = Utc::now() + Duration::days(30);
            let turn=json!({"goal":"Schedule requested work","answer":"","actions":[{"kind":"create_schedule","payload":{"schedule":schedule},"depends_on":[]}]}).to_string();
            crate::model::validate_turn_json(&turn).unwrap();
            assert!(matches!(
                crate::model::parse_turn(&turn, Uuid::new_v4()).unwrap(),
                crate::model::ModelTurn::Actions(_)
            ));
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
            let prepared = proposal(&resolver, schedule);
            let receipt = execute(&store, &resolver, &prepared, &grant(&prepared).await)
                .await
                .unwrap();
            let observer = ScheduleObserver {
                store: store.clone(),
                inner: Arc::new(DeterministicObserver),
            };
            let observation = observer.observe(&prepared, &receipt).await.unwrap();
            crate::verification::Verifier
                .verify(&prepared.expected_outcome, &observation)
                .unwrap();
        }
    }
}
