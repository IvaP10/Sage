use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{ActionGraph, ActionProposal};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Planning,
    Running,
    WaitingForApproval,
    WaitingForUser,
    Paused,
    Succeeded,
    Answered,
    Partial,
    Failed,
    Cancelled,
    Interrupted,
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Answered | Self::Partial | Self::Failed | Self::Cancelled
        )
    }

    pub fn is_active(self) -> bool {
        !self.is_terminal() && self != Self::Interrupted
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    Pending,
    Compiling,
    WaitingForApproval,
    Running,
    Verifying,
    Uncertain,
    Succeeded,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionState {
    pub proposal: ActionProposal,
    pub status: ActionStatus,
    pub attempts: u32,
    pub summary: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_connection_check: Option<crate::setup::ModelConnectionCheck>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub setup_folder_check: bool,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub execution_attempt: u64,
    #[serde(default)]
    pub continuation_of: Option<Uuid>,
    #[serde(default)]
    pub continued_by: Option<Uuid>,
    #[serde(default)]
    pub control_scope_id: Option<Uuid>,
    #[serde(default)]
    pub budget_exhausted: bool,
    #[serde(default)]
    pub conversation_id: Option<Uuid>,
    #[serde(default)]
    pub message_id: Option<Uuid>,
    #[serde(default)]
    pub recovery_attempt: bool,
    #[serde(default)]
    pub workflow_run: bool,
    #[serde(default)]
    pub intent: Option<crate::intent::IntentState>,
    #[serde(default)]
    pub compiled_routine: Option<String>,
    #[serde(default)]
    pub synthesized_skill_sources: Vec<String>,
    #[serde(default)]
    pub synthesized_skill_lineages: Vec<(String, String, Vec<String>)>,
    /// Reviewed definitions used by this run. Definitions convey no scope or
    /// grants; changing or deleting one prevents further skill dispatch.
    #[serde(default)]
    pub reviewed_skill_bindings: BTreeMap<Uuid, String>,
    /// Untrusted planner metadata only. Selecting schemas grants no authority
    /// and contributes no completed action or verification fact.
    #[serde(default)]
    pub tool_selection: Option<crate::tool_discovery::ToolSelection>,
    #[serde(default)]
    pub tool_selection_rounds: u8,
    #[serde(default)]
    pub tool_selection_result_count: usize,
    #[serde(default)]
    pub model_argument_retries: u8,
    #[serde(default)]
    pub planner_argument_feedback: Option<crate::model_arguments::ArgumentFeedback>,
    /// Marks an explicit foreground-reference lookup as consumed. Raw
    /// selection text stays in the active run only and is never serialized.
    #[serde(default)]
    pub reference_captured: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) local_only: bool,
    #[serde(default)]
    pub background: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) organization_schedule_id: Option<Uuid>,
    #[serde(default)]
    pub contract: Option<crate::contracts::RunContract>,
    #[serde(default)]
    pub tool_results: Vec<crate::contracts::ToolResult>,
    pub request: String,
    pub status: TaskStatus,
    pub goal: Option<String>,
    pub actions: BTreeMap<Uuid, ActionState>,
    pub dependencies: BTreeMap<Uuid, BTreeSet<Uuid>>,
    pub created_resources: BTreeSet<String>,
    pub final_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) setup_suggestion: Option<String>,
    #[serde(default)]
    pub rollback_available: bool,
    #[serde(default)]
    pub rollback_action_id: Option<Uuid>,
    #[serde(default)]
    pub undo: Option<UndoProgress>,
    #[serde(default)]
    pub undone_actions: BTreeSet<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Task {
    pub fn new(request: impl Into<String>) -> Self {
        let now = Utc::now();
        let request = request.into();
        let local_only = crate::local_only::directive(&request).is_some();
        Self {
            id: Uuid::new_v4(),
            model_connection_check: None,
            setup_folder_check: false,
            revision: 0,
            execution_attempt: 0,
            continuation_of: None,
            continued_by: None,
            control_scope_id: None,
            budget_exhausted: false,
            conversation_id: None,
            message_id: None,
            recovery_attempt: false,
            workflow_run: false,
            intent: None,
            compiled_routine: None,
            synthesized_skill_sources: Vec::new(),
            synthesized_skill_lineages: Vec::new(),
            reviewed_skill_bindings: BTreeMap::new(),
            tool_selection: None,
            tool_selection_rounds: 0,
            tool_selection_result_count: 0,
            model_argument_retries: 0,
            planner_argument_feedback: None,
            reference_captured: false,
            local_only,
            background: false,
            organization_schedule_id: None,
            contract: None,
            tool_results: Vec::new(),
            request,
            status: TaskStatus::Pending,
            goal: None,
            actions: BTreeMap::new(),
            dependencies: BTreeMap::new(),
            created_resources: BTreeSet::new(),
            final_outcome: None,
            setup_suggestion: None,
            rollback_available: false,
            rollback_action_id: None,
            undo: None,
            undone_actions: BTreeSet::new(),
            created_at: now,
            updated_at: now,
        }
    }

    pub fn control_scope(&self) -> Uuid {
        self.control_scope_id.unwrap_or(self.id)
    }

    pub fn is_setup_check(&self) -> bool {
        self.model_connection_check.is_some() || self.setup_folder_check
    }

    pub(crate) fn requires_local_processing(&self) -> bool {
        self.local_only || crate::local_only::directive(&self.request).is_some()
    }

    pub fn action_is_current(&self, id: Uuid) -> bool {
        self.intent
            .as_ref()
            .is_none_or(|intent| !intent.retired.contains(&id))
    }

    pub fn current_actions(&self) -> impl Iterator<Item = (&Uuid, &ActionState)> {
        self.actions
            .iter()
            .filter(|(id, _)| self.action_is_current(**id))
    }

    /// A single current action and its independently confirmed result from this task.
    pub(crate) fn confirmed_result(&self, action: &super::Action) -> Option<&crate::contracts::ToolResult> {
        let mut matches = self
            .current_actions()
            .filter(|(_, state)| state.proposal.action == *action);
        let (&id, state) = matches.next()?;
        if matches.next().is_some()
            || state.status != ActionStatus::Succeeded
            || state.proposal.id != id
            || state.proposal.task_id != self.id
        {
            return None;
        }
        let mut results = self
            .tool_results
            .iter()
            .filter(|result| result.action_id == id);
        let result = results.next()?;
        (results.next().is_none()
            && result.tool == action.kind()
            && result.verdict == crate::contracts::Verdict::Confirmed
            && result.label.scope_id == self.id)
            .then_some(result)
    }

    pub fn install_plan(&mut self, graph: ActionGraph) -> Result<(), String> {
        if self.model_connection_check.is_some() {
            return Err("A model connection check cannot contain actions".into());
        }
        if self.setup_folder_check
            && (graph.nodes.len() != 1
                || !matches!(&graph.nodes[0].proposal.action,
            super::Action::ListDirectory {path,page_size:16,cursor:None}
                if self.contract.as_ref().is_some_and(|contract| contract.resources.len()==1 && contract.resources[0].root==*path)))
        {
            return Err("A folder check can only list its selected folder once".into());
        }
        graph.validate(self.id)?;
        crate::plan_bindings::reject_retained_inputs(&graph).map_err(|error| error.to_string())?;
        if graph.nodes.len() > 32 {
            return Err("Workflow exceeds the 32-step run budget".into());
        }
        self.workflow_run = true;
        self.goal = Some(graph.goal);
        self.actions = graph
            .nodes
            .iter()
            .map(|node| {
                (
                    node.proposal.id,
                    ActionState {
                        proposal: node.proposal.clone(),
                        status: ActionStatus::Pending,
                        attempts: 0,
                        summary: None,
                        error: None,
                    },
                )
            })
            .collect();
        self.dependencies = graph
            .nodes
            .into_iter()
            .map(|node| (node.proposal.id, node.depends_on))
            .collect();
        self.status = TaskStatus::Running;
        self.touch();
        Ok(())
    }

    pub fn append_plan(&mut self, mut graph: ActionGraph) -> Result<(), String> {
        if self.is_setup_check() {
            return Err("A setup check cannot append actions".into());
        }
        graph.validate(self.id)?;
        if graph
            .nodes
            .iter()
            .any(|n| self.actions.contains_key(&n.proposal.id))
        {
            return Err("Every turn must use fresh action identities".into());
        }
        if self.actions.len() + graph.nodes.len() > 32 {
            return Err("Task reached its 32-step budget".into());
        }
        // A later reasoning turn consumed earlier verified effects. Preserve
        // that causal boundary when the task is saved as a reusable skill;
        // UUID sort order is not execution order. Failed attempts are excluded
        // so a recovery turn can still run, and cannot be captured as a skill.
        let prior_verified = self
            .current_actions()
            .filter(|(_, state)| state.status == ActionStatus::Succeeded)
            .map(|(id, _)| *id)
            .collect::<BTreeSet<_>>();
        for node in &mut graph.nodes {
            if node.depends_on.is_empty() {
                node.depends_on.extend(prior_verified.iter().copied());
            }
        }
        crate::plan_bindings::bind_retained_inputs(self, &mut graph)
            .map_err(|error| error.to_string())?;
        self.goal = Some(graph.goal);
        for node in graph.nodes {
            self.dependencies.insert(node.proposal.id, node.depends_on);
            self.actions.insert(
                node.proposal.id,
                ActionState {
                    proposal: node.proposal,
                    status: ActionStatus::Pending,
                    attempts: 0,
                    summary: None,
                    error: None,
                },
            );
        }
        self.status = TaskStatus::Running;
        self.touch();
        Ok(())
    }

    /// Append interpreter-selected actions while preserving their exact
    /// dependency edges. Unlike `append_plan`, this does not implicitly make
    /// every prior successful action a dependency of a new root node.
    pub(crate) fn append_plan_with_exact_dependencies(
        &mut self,
        graph: ActionGraph,
    ) -> Result<(), String> {
        if self.is_setup_check() {
            return Err("A setup check cannot append actions".into());
        }
        let new_ids = graph
            .nodes
            .iter()
            .map(|node| node.proposal.id)
            .collect::<BTreeSet<_>>();
        if new_ids.len() != graph.nodes.len()
            || graph
                .nodes
                .iter()
                .any(|node| self.actions.contains_key(&node.proposal.id))
        {
            return Err("Every appended action must use a fresh identity".into());
        }
        if self.actions.len() + graph.nodes.len() > 32 {
            return Err("Task reached its 32-step budget".into());
        }
        let known = self.actions.keys().copied().collect::<BTreeSet<_>>();
        if graph.nodes.iter().any(|node| {
            node.depends_on
                .iter()
                .any(|dependency| !known.contains(dependency) && !new_ids.contains(dependency))
        }) {
            return Err("An appended action depends on an action outside the task".into());
        }
        let mut internal_graph = graph.clone();
        for node in &mut internal_graph.nodes {
            node.depends_on
                .retain(|dependency| new_ids.contains(dependency));
        }
        internal_graph.validate(self.id)?;
        crate::plan_bindings::reject_retained_inputs(&internal_graph)
            .map_err(|error| error.to_string())?;
        self.goal = Some(graph.goal);
        self.workflow_run = true;
        for node in graph.nodes {
            self.dependencies.insert(node.proposal.id, node.depends_on);
            self.actions.insert(
                node.proposal.id,
                ActionState {
                    proposal: node.proposal,
                    status: ActionStatus::Pending,
                    attempts: 0,
                    summary: None,
                    error: None,
                },
            );
        }
        self.status = TaskStatus::Running;
        self.touch();
        Ok(())
    }

    pub fn ready_actions(&self) -> Vec<Uuid> {
        self.current_actions()
            .filter(|(_, state)| state.status == ActionStatus::Pending)
            .filter(|(id, _)| {
                self.dependencies.get(id).is_none_or(|dependencies| {
                    dependencies.iter().all(|dependency| {
                        self.actions
                            .get(dependency)
                            .is_some_and(|state| state.status == ActionStatus::Succeeded)
                    })
                })
            })
            .map(|(id, _)| *id)
            .collect()
    }

    pub fn completed_count(&self) -> usize {
        super::ExecutionFacts::for_task(self).verified as usize
    }

    pub fn is_complete(&self) -> bool {
        super::ExecutionFacts::for_task(self).all_verified()
    }

    /// A failed prerequisite cannot be revived by a later reasoning turn.
    /// Retain the graph/evidence, but retire its unstarted dependent cone.
    /// Independent work and every already-dispatched state remain untouched.
    pub(crate) fn skip_pending_dependents(&mut self, failed_action_id: Uuid) {
        let mut blocked = BTreeSet::from([failed_action_id]);
        loop {
            let before = blocked.len();
            for (id, dependencies) in &self.dependencies {
                if self.action_is_current(*id) && !dependencies.is_disjoint(&blocked) {
                    blocked.insert(*id);
                }
            }
            if blocked.len() == before {
                break;
            }
        }
        blocked.remove(&failed_action_id);
        for id in blocked {
            if let Some(state) = self.actions.get_mut(&id)
                && state.status == ActionStatus::Pending
            {
                state.status = ActionStatus::Skipped;
                state.summary = Some("Skipped because a required earlier step failed.".into());
            }
        }
        self.touch();
    }

    pub fn touch(&mut self) {
        self.updated_at = Utc::now();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UndoPhase {
    Prepared,
    Dispatched,
    Uncertain,
    Verified,
}

impl UndoPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Dispatched => "dispatched",
            Self::Uncertain => "uncertain",
            Self::Verified => "verified",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            Self::Prepared => "Undo is ready but has not started. Retry Undo to continue.",
            Self::Dispatched => "Undo may have run. Check its result before continuing.",
            Self::Uncertain => {
                "Undo could not be verified. Check the file or folder; another check will not repeat the change."
            }
            Self::Verified => "Undo verified against the current file or folder.",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoProgress {
    pub action_id: Uuid,
    pub phase: UndoPhase,
}
