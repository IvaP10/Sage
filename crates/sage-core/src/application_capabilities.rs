//! Read-only lookup across installed application declarations and verified controls.
#[cfg(all(test, target_os = "macos"))]
#[path = "application_capabilities_tests.rs"]
mod tests;

use std::collections::BTreeSet;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::capability::{CapabilityGrant, CapabilityOperation, CapabilityResource};
use crate::domain::{Action, ActionProposal, ExecutionDomain, Provenance, ProvenanceSource, Task};
use crate::execution::{ExecutionReceipt, bridge::AdapterBridge};
use crate::model::{PlanningContext, TurnContext};
use crate::observation::{Evidence, Observation};
use crate::storage::LocalStore;
use crate::world_model::{CapabilityEvidenceState, SystemKind};
use crate::{CoreError, CoreResult};

pub(crate) const TOOL: &str = "find_application_capabilities";
pub(crate) const FEATURE: &str = "installed_application_capabilities_v1";
pub(crate) const READ: &str = "read_application_capabilities";
pub(crate) const VERIFY: &str = "verify_application_capabilities";
pub(crate) const SESSION: &str = "application_capabilities_session";
pub(crate) const RESOURCE: &str = "installed_application_capabilities";
const GUIDANCE: &str = "Propose one find_application_capabilities lookup. In subjects include the user's exact object or file type. Use the user's action verb in operations, with optional synonyms. App names belong only in application. Use null for application when the user asks about all installed apps.";
const ABILITY_WORDS: &[&str] = &[
    "can", "could", "support", "supports", "offer", "offers", "handle", "capable",
];
const MAX_MATCHES: usize = 8;
const MAX_LEARNED: usize = 32;
const MERGE_VERBS: &[&str] = &["merge", "merging", "combine", "combining", "join", "joining", "concatenate", "concatenating"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub operations: Vec<String>,
    pub subjects: Vec<String>,
    pub application: Option<String>,
}

impl Query {
    pub(crate) fn from_action(action: &Action) -> CoreResult<Self> {
        let Action::FindApplicationCapabilities {
            operations,
            subjects,
            application,
        } = action
        else {
            return Err(invalid());
        };
        if subjects.len() > 3
            || subjects.iter().any(|subject| {
                !text(subject, 32) || !subject.chars().all(|c| c.is_alphanumeric() || c == ' ')
            })
        {
            return Err(invalid());
        }
        let mut distinct_subjects = BTreeSet::new();
        let query = Self {
            operations: operations.clone(),
            subjects: subjects
                .iter()
                .flat_map(|subject| subject.split_whitespace())
                .map(word)
                .filter(|term| distinct_subjects.insert(term.clone()))
                .collect(),
            application: application.clone(),
        };
        if !query.valid() {
            return Err(invalid());
        }
        Ok(query)
    }

    fn valid(&self) -> bool {
        (1..=4).contains(&self.operations.len())
            && self.subjects.len() <= 3
            && [&self.operations, &self.subjects].into_iter().all(|terms| {
                terms.iter().all(|term| {
                    (2..=32).contains(&term.len()) && term.chars().all(char::is_alphanumeric)
                }) && terms
                    .iter()
                    .map(|term| word(term))
                    .collect::<BTreeSet<_>>()
                    .len()
                    == terms.len()
            })
            && self.application.as_deref().is_none_or(|value| {
                text(value, 256) && !value.contains(['/', '\\']) && !matches!(value, "." | "..")
            })
    }

    fn matches(&self, title: &str, detail: Option<&str>) -> bool {
        let words = words(title)
            .chain(detail.into_iter().flat_map(words))
            .collect::<BTreeSet<_>>();
        self.operations
            .iter()
            .any(|term| words.contains(&word(term)))
            && self.subjects.iter().all(|term| words.contains(&word(term)))
    }
}

fn word(raw: &str) -> String {
    let lower = raw.to_lowercase();
    if lower.chars().count() > 3
        && !lower.ends_with("ss")
        && let Some(stem) = lower.strip_suffix('s')
    {
        return stem.into();
    }
    lower
}

fn words(value: &str) -> impl Iterator<Item = String> + '_ {
    value
        .split(|c: char| !c.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(word)
}

fn text(value: &str, limit: usize) -> bool {
    !value.is_empty()
        && value.len() <= limit
        && value == value.trim()
        && !value.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn identifier(value: &str) -> bool {
    (1..=256).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

fn invalid() -> CoreError {
    CoreError::InvalidAction("Give one to four operation words and up to three object or format words for the app lookup.".into())
}

pub(crate) fn unavailable() -> CoreError {
    CoreError::ExecutorUnavailable(
        "Connect a compatible Sage Mac client to check installed app capabilities.".into(),
    )
}

fn changed() -> CoreError {
    CoreError::VerificationFailed(
        "The installed application evidence could not be confirmed.".into(),
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Learned {
    pub(crate) bundle_identifier: String,
    pub(crate) code_digest: String,
    pub(crate) title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

fn learned_capabilities(store: &LocalStore, query: &Query) -> CoreResult<Vec<Learned>> {
    let mut learned: Vec<_> = crate::editor_line_wrap::learned_controls(store)?.into_iter()
        .filter(|entry| query.matches(&entry.title, entry.detail.as_deref())).take(MAX_LEARNED).collect();
    if learned.len() == MAX_LEARNED { return Ok(learned); }
    for system in store
        .observed_systems()?
        .into_iter()
        .filter(|system| {
            system.kind == SystemKind::Application
                && identifier(&system.key)
                && query.application.as_ref().is_none_or(|app| {
                    system.key.eq_ignore_ascii_case(app) || system.label.eq_ignore_ascii_case(app)
                })
        })
        .take(MAX_LEARNED)
    {
        for assessment in store.capability_assessments(system.id)? {
            let descriptor = assessment.descriptor;
            if assessment.evidence_state != CapabilityEvidenceState::ReversiblyExperimented
                || descriptor.system_fingerprint != system.fingerprint
                || !crate::features::valid_lower_hex_digest(&descriptor.system_fingerprint)
                || !text(&descriptor.label, 256)
                || !query.matches(&descriptor.label, None)
            {
                continue;
            }
            learned.push(Learned {
                bundle_identifier: system.key.clone(),
                code_digest: system.fingerprint.clone(),
                title: descriptor.label,
                detail: None,
            });
            if learned.len() == MAX_LEARNED {
                return Ok(learned);
            }
        }
    }
    Ok(learned)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    SystemAutomatorAction,
    MacosService,
    ScriptingDictionary,
    TestedControl,
}

impl Source {
    fn description(self) -> &'static str {
        match self {
            Self::SystemAutomatorAction => "built-in action",
            Self::MacosService => "declared macOS Service",
            Self::ScriptingDictionary => "declared scripting command",
            Self::TestedControl => "previously verified control",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Match {
    application: String,
    bundle_identifier: String,
    code_digest: String,
    source: Source,
    title: String,
    detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    matches: Vec<Match>,
    more_matches: bool,
}

impl Report {
    fn from_value(raw: Value, query: &Query, learned: &[Learned]) -> CoreResult<Self> {
        if serde_json::to_vec(&raw)?.len() > 12 * 1024 {
            return Err(changed());
        }
        let report: Self = serde_json::from_value(raw).map_err(|_| changed())?;
        let mut distinct = BTreeSet::new();
        if report.matches.len() > MAX_MATCHES
            || report.matches.iter().any(|row| {
                !identifier(&row.bundle_identifier)
                    || !text(&row.application, 256)
                    || !text(&row.title, 256)
                    || row
                        .detail
                        .as_deref()
                        .is_some_and(|detail| !text(detail, 384))
                    || !crate::features::valid_lower_hex_digest(&row.code_digest)
                    || !query.matches(&row.title, row.detail.as_deref())
                    || !distinct.insert((
                        &row.bundle_identifier,
                        row.source,
                        &row.title,
                        &row.detail,
                    ))
                    || (row.source == Source::TestedControl
                        && !learned.iter().any(|prior| {
                            prior.bundle_identifier == row.bundle_identifier
                                && prior.code_digest == row.code_digest
                                && prior.title == row.title
                                && prior.detail == row.detail
                        }))
            })
        {
            return Err(changed());
        }
        Ok(report)
    }

    fn answer(&self, request: &str, merge_available: bool) -> String {
        fn literal(raw: &str) -> String {
            let mut escaped = String::new();
            for c in raw.chars() {
                if "\\`*_{}[]<>#|~".contains(c) {
                    escaped.push('\\');
                }
                escaped.push(c);
            }
            escaped
        }
        let mut answer = if self.matches.is_empty() {
            "I found no matching capabilities in the installed app declarations and verified controls I checked.".to_string()
        } else {
            self.matches
                .iter()
                .map(|row| {
                    let mut line = format!(
                        "- **{}** offers **{}** ({})",
                        literal(&row.application),
                        literal(&row.title),
                        row.source.description()
                    );
                    if let Some(detail) = &row.detail {
                        line.push_str(&format!(". {}", literal(detail)));
                    }
                    line
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        if self.more_matches {
            answer.push_str("\n\nUse more specific words to narrow the lookup.");
        }
        if merge_available && self.supports_pdf_merge(request) {
            answer.push_str("\n\nI can merge your static PDFs into a new file. Give me the files in the order you want and the output location.");
        }
        answer
    }

    fn supports_pdf_merge(&self, request: &str) -> bool {
        let (clause, _) = operation_clause(request);
        if !clause.first().is_some_and(|verb| MERGE_VERBS.contains(&verb.as_str()))
            || !clause.iter().any(|word| word == "pdf")
        {
            return false;
        }
        self.matches.iter().any(|row| {
            let mut matched_pdf = false;
            let mut matched_verb = false;
            for word in words(&row.title).chain(row.detail.iter().flat_map(|detail| words(detail))) {
                matched_pdf |= word == "pdf";
                matched_verb |= MERGE_VERBS.contains(&word.as_str());
            }
            matched_pdf && matched_verb
        })
    }
}

pub(crate) fn digest<T: Serialize>(value: &T) -> CoreResult<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}

pub(crate) fn requests_lookup(request: &str) -> bool {
    let terms = request
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .collect::<BTreeSet<_>>();
    [
        "app",
        "apps",
        "application",
        "applications",
        "program",
        "programs",
        "software",
    ]
    .iter()
    .any(|term| terms.contains(*term))
        && ABILITY_WORDS.iter().any(|term| terms.contains(*term))
        && ["which", "what", "any", "does", "do", "find", "show", "list"]
            .iter()
            .any(|term| terms.contains(*term))
        && !terms.contains("then")
}

fn operation_clause(request: &str) -> (Vec<String>, bool) {
    let terms = words(request).collect::<Vec<_>>();
    let Some(index) = terms
        .iter()
        .rposition(|term| ABILITY_WORDS.contains(&term.as_str()))
    else {
        return (Vec::new(), false);
    };
    let tail = &terms[index + 1..];
    let filler = |word: &str| {
        [
            "a", "an", "the", "to", "for", "of", "into", "with", "command", "service", "action",
            "option", "feature", "multiple", "one", "that",
        ]
        .contains(&word)
    };
    let starts_with_verb = matches!(terms[index].as_str(), "can" | "could")
        || tail
            .iter()
            .take_while(|term| filler(term))
            .any(|term| term == "to");
    let terms = tail.iter().filter(|term| !filler(term)).cloned().collect();
    (terms, starts_with_verb)
}

fn named_application(request: &str) -> Option<String> {
    let mut words = request.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("does") {
        return None;
    }
    let rest = words.collect::<Vec<_>>();
    let start = usize::from(rest.first()?.eq_ignore_ascii_case("the"));
    let end = rest.windows(2).enumerate().find_map(|(index, adjacent)| {
        (index > start
            && ["app", "application", "program"]
                .contains(&adjacent[0].to_ascii_lowercase().as_str())
            && ABILITY_WORDS.contains(&adjacent[1].to_ascii_lowercase().as_str()))
        .then_some(index)
    })?;
    let name = rest[start..end].join(" ");
    let name = name.trim_matches(['\'', '"', '“', '”']);
    let generic = ["a", "an", "any", "my", "our", "some", "every", "installed"];
    let first = name.split_whitespace().next()?.to_ascii_lowercase();
    (text(name, 256) && !generic.contains(&first.as_str()) && !name.contains(['/', '\\']))
        .then(|| name.to_owned())
}

pub(crate) fn describe(task: &Task, planning: &mut PlanningContext) -> CoreResult<bool> {
    if !requests_lookup(&task.request)
        || !task
            .current_actions()
            .all(|(_, state)| matches!(state.proposal.action, Action::AskUser { .. }))
    {
        return Ok(false);
    }
    planning.available_tools.retain(|tool| tool.name == TOOL);
    let tool = planning
        .available_tools
        .first_mut()
        .ok_or_else(unavailable)?;
    if operation_clause(&task.request).0.len() > 1 {
        tool.input_schema["properties"]["subjects"]["minItems"] = json!(1);
    }
    planning.current_state["installed_app_lookup"] = json!(true);
    planning.current_state["planning_phase"] = json!(crate::tool_discovery::ARGUMENT_PHASE);
    planning.current_state["remaining_steps"] = json!(1);
    planning.trusted_constraints.push(GUIDANCE.into());
    Ok(true)
}

pub(crate) fn planning_messages(context: &TurnContext, schema: &Value) -> Option<Vec<Value>> {
    (context.planning.current_state["installed_app_lookup"] == true).then(|| {
        let replies = context.user_clarifications.iter().map(|reply| (&reply.question, &reply.answer)).collect::<Vec<_>>();
        vec![
            json!({"role":"system", "content":format!("{GUIDANCE} Return exactly one JSON object matching this closed schema.\n{schema}")}),
            json!({"role":"user", "content":json!({"request":context.planning.user_request,"authenticated_user_replies":replies}).to_string()}),
        ]
    })
}

pub(crate) fn prepare(
    proposal: &mut ActionProposal,
    session: String,
    request: &str,
) -> CoreResult<()> {
    if requests_lookup(request) {
        let (clause, starts_with_verb) = operation_clause(request);
        if let Action::FindApplicationCapabilities {
            operations,
            subjects,
            application,
        } = &mut proposal.action
        {
            if let Some(name) = named_application(request) {
                *application = Some(name);
            }
            // Keep the user's literal verb alongside equivalent model terms.
            // A short clause with one object also fixes that exact search word.
            if starts_with_verb
                && let Some(operation) =
                    clause.first().filter(|term| (2..=32).contains(&term.len()))
                && !operations.iter().any(|term| word(term) == *operation)
            {
                operations.insert(0, operation.clone());
                operations.truncate(4);
            }
            if starts_with_verb
                && let [_, object] = clause.as_slice()
                && (2..=32).contains(&object.len())
            {
                *subjects = vec![object.clone()];
            } else if clause.len() > 1 && subjects.is_empty() {
                return Err(CoreError::InvalidAction(
                    "Include the requested object or format in the installed app lookup.".into(),
                ));
            }
        }
    }
    Query::from_action(&proposal.action)?;
    proposal.metadata.insert(SESSION.into(), session);
    Ok(())
}

fn session(proposal: &ActionProposal) -> CoreResult<&str> {
    proposal
        .metadata
        .get(SESSION)
        .map(String::as_str)
        .ok_or_else(unavailable)
}

pub(crate) fn resource() -> CapabilityResource {
    CapabilityResource::Setting {
        namespace: "sage".into(),
        key: RESOURCE.into(),
    }
}

async fn read(
    adapter: &AdapterBridge,
    store: &LocalStore,
    proposal: &ActionProposal,
    operation: &str,
) -> CoreResult<Report> {
    let session = session(proposal)?;
    let query = Query::from_action(&proposal.action)?;
    let learned = learned_capabilities(store, &query)?;
    let raw = adapter
        .request_in_session(
            "native",
            session,
            operation,
            json!({"query":query,"learned":learned}),
        )
        .await?;
    if adapter.session_id("native").await.as_deref() != Some(session) {
        return Err(changed());
    }
    Report::from_value(raw, &query, &learned)
}

pub(crate) async fn execute(
    adapter: &AdapterBridge,
    store: &LocalStore,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    if grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.worker_session.as_deref() != Some(session(proposal)?)
        || grant.domain != ExecutionDomain::Native
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.resource != resource()
        || grant.operations != BTreeSet::from([CapabilityOperation::Observe])
        || grant.revoked
        || grant.expires_at <= Utc::now()
    {
        return Err(CoreError::CapabilityRejected(
            "Installed app lookup grant differs from its prepared request.".into(),
        ));
    }
    let report = read(adapter, store, proposal, READ).await?;
    Ok(ExecutionReceipt {
        executor: "installed-application-capabilities".into(),
        summary: format!(
            "Found {} matching installed app capabilities.",
            report.matches.len()
        ),
        transient_data: serde_json::to_value(report)?,
        rollback: None,
    })
}

pub(crate) async fn observe(
    adapter: &AdapterBridge,
    store: &LocalStore,
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let current = read(adapter, store, proposal, VERIFY).await?;
    if serde_json::to_value(&current)? != receipt.transient_data {
        return Err(changed());
    }
    Ok(Observation {
        observed_at: Utc::now(),
        provenance: Provenance::external(ProvenanceSource::OperatingSystem, FEATURE),
        summary: receipt.summary.clone(),
        evidence: vec![Evidence::ApplicationCapabilities {
            request_digest: digest(&proposal.action)?,
            result_digest: digest(&receipt.transient_data)?,
        }],
    })
}

pub(crate) fn verify_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
) -> CoreResult<()> {
    let action_digest = digest(&proposal.action)?;
    let output_digest = digest(&receipt.transient_data)?;
    if !observation.evidence.iter().any(|evidence| {
        matches!(evidence,
        Evidence::ApplicationCapabilities { request_digest, result_digest }
            if request_digest == &action_digest && result_digest == &output_digest)
    }) {
        return Err(changed());
    }
    Ok(())
}

pub(crate) fn answer(task: &Task, merge_available: bool) -> CoreResult<Option<String>> {
    let result = task.tool_results.iter().find(|result| {
        result.tool == TOOL
            && result.verdict == crate::contracts::Verdict::Confirmed
            && result.label.scope_id == task.id
            && task.action_is_current(result.action_id)
    });
    result
        .map(|result| {
            serde_json::from_value::<Report>(result.output.clone())
                .map(|report| report.answer(&task.request, merge_available))
                .map_err(|_| changed())
        })
        .transpose()
}
