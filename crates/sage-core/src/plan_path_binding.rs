//! Bind an exact file produced or found by a direct, verified task action.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::browser_download::CompletedDownload;
use crate::domain::{Action, ActionGraph, ActionNode, ActionProposal, ExpectedOutcome, Task};
use crate::execution::{
    files::PinnedPath, screenshot_metadata::VerifiedScreenshot, search::FileOrigin,
};
use crate::local_item_open::ItemStamp;
use crate::pdf_assembly::VerifiedPdf;
use crate::{CoreError, CoreResult};

pub(crate) const PATH_RECIPE_KEY: &str = "plan_path_v1";
const MATERIALIZATION_KEY: &str = "plan_path_materialization_v1";
const RETAINED_PATH_KEY: &str = "plan_retained_path_source_v1";
const UNBOUND_PATH: &str = "/__sage_verified_plan_path__";
const UNBOUND_IMAGE: &str = "/__sage_verified_plan_image__.png";

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum DraftPath {
    Earlier { from_action: usize },
    Retained { from_result: Uuid },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PathRecipe {
    pub(super) from_action: Uuid,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Materialization {
    source: Uuid,
    result: VerifiedFile,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum VerifiedFile {
    Download(CompletedDownload),
    Pdf(VerifiedPdf),
    Workbook(crate::pdf_tables::ResultFile),
    Screenshot(VerifiedScreenshot),
}

impl VerifiedFile {
    fn from_verified(source: &ActionProposal, output: &Value) -> CoreResult<Self> {
        match &source.expected_outcome {
            ExpectedOutcome::BrowserDownloadCompleted { review_digest } => {
                let result = CompletedDownload::from_verified(source, output)?;
                if &result.review_digest != review_digest {
                    return Err(invalid(
                        "The path result belongs to another download review.",
                    ));
                }
                Ok(Self::Download(result))
            }
            ExpectedOutcome::ImagePdfCreated {
                review_digest,
                page_count,
            } => {
                let result = VerifiedPdf::from_verified(source, output)?;
                if &result.review_digest != review_digest || &result.page_count != page_count {
                    return Err(invalid("The path result belongs to another PDF review."));
                }
                Ok(Self::Pdf(result))
            }
            ExpectedOutcome::PdfMerged {
                review_digest,
                source_count,
            } => {
                let result = VerifiedPdf::from_verified(source, output)?;
                if &result.review_digest != review_digest
                    || result
                        .source_page_counts
                        .as_ref()
                        .is_none_or(|counts| counts.len() != *source_count as usize)
                {
                    return Err(invalid(
                        "The path result belongs to another PDF merge review.",
                    ));
                }
                Ok(Self::Pdf(result))
            }
            ExpectedOutcome::PdfTablesExported { review_digest } => {
                let result = crate::pdf_tables::ResultFile::from_result(source, output)?;
                if &result.review_digest != review_digest {
                    return Err(invalid(
                        "The path result belongs to another workbook review.",
                    ));
                }
                Ok(Self::Workbook(result))
            }
            ExpectedOutcome::FilesSearched { .. } => Ok(Self::Screenshot(
                VerifiedScreenshot::from_verified(source, output)?,
            )),
            _ => Err(invalid("The prerequisite has no prepared file review.")),
        }
    }

    fn path(&self) -> &PathBuf {
        match self {
            Self::Download(result) => &result.path,
            Self::Pdf(result) => &result.path,
            Self::Workbook(result) => &result.path,
            Self::Screenshot(result) => &result.path,
        }
    }

    fn validate(&self) -> CoreResult<()> {
        let (stamp, review) = match self {
            Self::Download(result) if result.finished_at_unix_ms > 0 => {
                (&result.stamp_sha256, &result.review_digest)
            }
            Self::Pdf(result) => return result.validate(),
            Self::Workbook(result) => return result.validate(),
            Self::Screenshot(result) => return result.validate(),
            _ => return Err(invalid("The produced file identity is invalid.")),
        };
        crate::local_item_open::validate_input(self.path(), None)?;
        if !crate::features::valid_lower_hex_digest(stamp)
            || !crate::features::valid_lower_hex_digest(review)
            || crate::policy::protected_path_reason(self.path()).is_some()
        {
            return Err(invalid("The produced file identity is invalid."));
        }
        Ok(())
    }

    fn verify_current(&self, cancelled: &AtomicBool) -> CoreResult<()> {
        if cancelled.load(Ordering::Acquire) {
            return Err(CoreError::Cancelled);
        }
        match self {
            Self::Download(result) => {
                result.fresh_stamp(cancelled)?;
            }
            Self::Pdf(result) => result.verify_current(cancelled)?,
            Self::Workbook(result) => {
                result.verify_file(&PinnedPath::open(&result.path)?, cancelled)?
            }
            Self::Screenshot(result) => result.verify_current()?,
        }
        Ok(())
    }

    fn require_stamp(&self, stamp: &ItemStamp, cancelled: &AtomicBool) -> CoreResult<()> {
        if cancelled.load(Ordering::Acquire) {
            return Err(CoreError::Cancelled);
        }
        match self {
            Self::Download(result) => result.require_stamp(stamp, cancelled),
            Self::Pdf(result) => {
                result.check_stamp(stamp)?;
                result.verify_current(cancelled)
            }
            Self::Workbook(result) => {
                result.check_stamp(stamp)?;
                result.verify_file(&PinnedPath::open(&result.path)?, cancelled)
            }
            Self::Screenshot(result) => result.require_stamp(stamp),
        }
    }
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}

fn path_consumer(action: &Action) -> Option<&Path> {
    match action {
        Action::OpenLocalItem { path, .. } | Action::ReadImageText { path } => Some(path),
        _ => None,
    }
}

fn set_path(action: &mut Action, value: PathBuf) {
    match action {
        Action::OpenLocalItem { path, .. } | Action::ReadImageText { path } => *path = value,
        _ => unreachable!("path recipe consumer"),
    }
}

fn placeholder(kind: &str) -> &'static str {
    if kind == "read_image_text" {
        UNBOUND_IMAGE
    } else {
        UNBOUND_PATH
    }
}

pub(crate) fn path_schema() -> Value {
    json!({
        "description":"Use the exact absolute path, or a path result from a direct prerequisite in this plan.",
        "anyOf":[
            {"type":"string","minLength":2,"maxLength":4096,
                "description":"Exact absolute path from the user or verified file evidence."},
            {"type":"object","additionalProperties":false,"required":["from_action"],
                "description":"Use an exact file verified by an earlier action. Add that action to depends_on.",
                "properties":{"from_action":{"type":"integer","minimum":0,"maximum":crate::model::MAX_PLAN_ACTIONS-1,
                    "description":"Zero-based index of that earlier direct prerequisite."}}}
        ]
    })
}

pub(super) fn bind_draft(
    kind: &str,
    payload: &mut Value,
    index: usize,
    ids: &[Uuid],
    dependencies: &BTreeSet<Uuid>,
) -> CoreResult<Option<BTreeMap<String, String>>> {
    if !matches!(kind, "open_local_item" | "read_image_text")
        || !payload.get("path").is_some_and(Value::is_object)
    {
        return Ok(None);
    }
    let draft: DraftPath = serde_json::from_value(payload["path"].clone())
        .map_err(|_| invalid("Invalid verified path reference."))?;
    payload["path"] = json!(placeholder(kind));
    match draft {
        DraftPath::Earlier { from_action } => {
            let from_action = ids
                .get(from_action)
                .copied()
                .filter(|id| from_action < index && dependencies.contains(id))
                .ok_or_else(|| {
                    invalid("The path source must be an earlier direct prerequisite.")
                })?;
            PathRecipe { from_action }.metadata().map(Some)
        }
        DraftPath::Retained { from_result } => Ok(Some(BTreeMap::from([(
            RETAINED_PATH_KEY.into(),
            from_result.to_string(),
        )]))),
    }
}

pub(super) fn has_input(proposal: &ActionProposal) -> bool {
    proposal.metadata.contains_key(PATH_RECIPE_KEY)
        || proposal.metadata.contains_key(MATERIALIZATION_KEY)
        || has_retained(proposal)
}

pub(super) fn recipe(proposal: &ActionProposal) -> CoreResult<Option<PathRecipe>> {
    if has_retained(proposal) {
        return Err(invalid(
            "The retained path source has not been bound to the live task.",
        ));
    }
    let Some(encoded) = proposal.metadata.get(PATH_RECIPE_KEY) else {
        if proposal.metadata.contains_key(MATERIALIZATION_KEY) {
            return Err(invalid("The materialized path has no source recipe."));
        }
        return Ok(None);
    };
    if encoded.len() > 128
        || path_consumer(&proposal.action).is_none()
        || proposal
            .metadata
            .keys()
            .any(|key| key.starts_with("procedure_"))
    {
        return Err(invalid(
            "The step has an unsupported or conflicting path input.",
        ));
    }
    let recipe: PathRecipe =
        serde_json::from_str(encoded).map_err(|_| invalid("Malformed path recipe."))?;
    if recipe.from_action.is_nil() || recipe.from_action == proposal.id {
        return Err(invalid("Invalid path source identity."));
    }
    Ok(Some(recipe))
}

pub(crate) fn path_prerequisite(proposal: &ActionProposal) -> CoreResult<Option<Uuid>> {
    Ok(recipe(proposal)?.map(|binding| binding.from_action))
}

fn produces_verified_path(action: &Action) -> bool {
    matches!(
        action,
        Action::WatchBrowserDownload { .. }
            | Action::ComposeImagePdf { .. }
            | Action::MergePdfDocuments { .. }
            | Action::ExportPdfTables { .. }
    ) || matches!(action, Action::SearchFiles { query, filter: Some(filter), .. }
        if query.is_empty() && filter.origin == Some(FileOrigin::Screenshot))
}

pub(super) fn has_retained(proposal: &ActionProposal) -> bool {
    proposal.metadata.contains_key(RETAINED_PATH_KEY)
}

pub(crate) fn retained_path_source(proposal: &ActionProposal) -> CoreResult<Option<Uuid>> {
    let Some(source) = proposal.metadata.get(RETAINED_PATH_KEY) else {
        return Ok(None);
    };
    if path_consumer(&proposal.action) != Some(Path::new(placeholder(proposal.action.kind())))
        || proposal.metadata.contains_key(PATH_RECIPE_KEY)
        || proposal.metadata.contains_key(MATERIALIZATION_KEY)
        || proposal
            .metadata
            .keys()
            .any(|key| key.starts_with("procedure_"))
    {
        return Err(invalid("The retained path input is invalid."));
    }
    source
        .parse::<Uuid>()
        .ok()
        .filter(|id| !id.is_nil() && *id != proposal.id)
        .map(Some)
        .ok_or_else(|| invalid("The retained path source ID is invalid."))
}

pub(super) fn bind_retained(task: &Task, node: &mut ActionNode) -> CoreResult<()> {
    let Some(id) = retained_path_source(&node.proposal)? else {
        return Ok(());
    };
    let (source, result) =
        super::verified_source(task, id, produces_verified_path).ok_or_else(|| {
            invalid("The retained path does not belong to a confirmed step in this task.")
        })?;
    let file = VerifiedFile::from_verified(source, &result.output)?;
    file.validate()?;
    node.proposal.metadata.remove(RETAINED_PATH_KEY);
    node.proposal
        .metadata
        .extend(PathRecipe { from_action: id }.metadata()?);
    node.depends_on.insert(id);
    Ok(())
}

pub(crate) fn describe_retained_paths(task: &Task, planning: &mut crate::model::PlanningContext) {
    let sources = task
        .current_actions()
        .filter_map(|(id, _)| {
            let (source, result) = super::verified_source(task, *id, produces_verified_path)?;
            let file = VerifiedFile::from_verified(source, &result.output).ok()?;
            Some((
                *id,
                crate::document_worker_process::image_text::ImageFormat::for_path(file.path())
                    .is_some(),
            ))
        })
        .collect::<Vec<_>>();
    if sources.is_empty() {
        return;
    }
    for tool in &mut planning.available_tools {
        if !matches!(tool.name.as_str(), "open_local_item" | "read_image_text") {
            continue;
        }
        let ids = sources
            .iter()
            .filter_map(|(id, image)| (tool.name == "open_local_item" || *image).then_some(*id))
            .collect::<Vec<_>>();
        if !ids.is_empty()
            && let Some(branches) = tool
                .input_schema
                .pointer_mut("/properties/path/anyOf")
                .and_then(Value::as_array_mut)
        {
            branches.push(json!({
                "type":"object","additionalProperties":false,"required":["from_result"],
                "description":"Use an exact path from a completed verified result in this task.",
                "properties":{"from_result":{"type":"string","enum":ids}}
            }));
        }
    }
    planning.trusted_constraints.push(
        "Use an offered path {from_result: confirmed action ID} to open or read the exact file from a completed tool result. If its definition is missing, load it. An incomplete or ambiguous search cannot supply a path reference.".into(),
    );
}

pub(super) fn validate_node(graph: &ActionGraph, node: &ActionNode) -> CoreResult<()> {
    if let Some(id) = retained_path_source(&node.proposal)? {
        return if graph.nodes.iter().any(|source| source.proposal.id == id) {
            Err(invalid(
                "A retained path must come from a step completed before this plan.",
            ))
        } else {
            Ok(())
        };
    }
    if let Some(recipe) = recipe(&node.proposal)? {
        let id = recipe.from_action;
        if !node.depends_on.contains(&id)
            || !graph.nodes.iter().any(|source| {
                source.proposal.id == id && produces_verified_path(&source.proposal.action)
            })
        {
            return Err(invalid(
                "The path source must be a direct file-producing prerequisite.",
            ));
        }
    }
    Ok(())
}

impl PathRecipe {
    fn source<'a>(
        &self,
        task: &'a Task,
        proposal: &ActionProposal,
    ) -> CoreResult<(&'a ActionProposal, &'a crate::contracts::ToolResult)> {
        super::exact_prerequisite(task, proposal, self.from_action, produces_verified_path)
            .ok_or_else(|| invalid("The path source has no exact current verified result."))
    }

    fn metadata(&self) -> CoreResult<BTreeMap<String, String>> {
        Ok(BTreeMap::from([(
            PATH_RECIPE_KEY.into(),
            serde_json::to_string(self)?,
        )]))
    }

    pub(super) fn rebind(
        &self,
        ids: &BTreeMap<Uuid, Uuid>,
    ) -> CoreResult<BTreeMap<String, String>> {
        Self {
            from_action: *ids
                .get(&self.from_action)
                .ok_or_else(|| invalid("The skill path source is outside its graph."))?,
        }
        .metadata()
    }

    pub(super) fn source_label<'a>(
        &self,
        task: &'a Task,
        proposal: &ActionProposal,
    ) -> CoreResult<&'a crate::contracts::DataLabel> {
        Ok(&self.source(task, proposal)?.1.label)
    }

    pub(super) fn preview(
        &self,
        proposal: &ActionProposal,
        step_numbers: &BTreeMap<Uuid, usize>,
    ) -> CoreResult<String> {
        let step = step_numbers
            .get(&self.from_action)
            .ok_or_else(|| invalid("The path source is outside the displayed steps."))?;
        Ok(match &proposal.action {
            Action::OpenLocalItem { application, .. } => {
                let app = application.as_deref().unwrap_or("its default application");
                format!("Open the file verified by step {step} in {app}")
            }
            Action::ReadImageText { .. } => {
                format!("Recognize text in the image verified by step {step}")
            }
            _ => unreachable!(),
        })
    }

    pub(super) fn materialize(
        &self,
        task: &Task,
        proposal: &ActionProposal,
        cancelled: &AtomicBool,
    ) -> CoreResult<ActionProposal> {
        let (source, verified) = self.source(task, proposal)?;
        let result = VerifiedFile::from_verified(source, &verified.output)?;
        result.validate()?;
        result.verify_current(cancelled)?;
        let mut prepared = proposal.clone();
        set_path(&mut prepared.action, result.path().clone());
        let materialization = Materialization {
            source: self.from_action,
            result,
        };
        prepared.metadata.insert(
            MATERIALIZATION_KEY.into(),
            serde_json::to_string(&materialization)?,
        );
        crate::features::validate(&prepared.action)?;
        validate_materialized(&prepared)?;
        Ok(prepared)
    }
}

fn binding(proposal: &ActionProposal) -> CoreResult<Option<Materialization>> {
    let Some(recipe) = recipe(proposal)? else {
        return Ok(None);
    };
    let bound: Materialization = proposal
        .metadata
        .get(MATERIALIZATION_KEY)
        .and_then(|value| serde_json::from_str(value).ok())
        .ok_or_else(|| invalid("The path still needs to be resolved from its verified result."))?;
    bound.result.validate()?;
    if bound.source != recipe.from_action
        || path_consumer(&proposal.action).map(Path::as_os_str)
            != Some(bound.result.path().as_os_str())
    {
        return Err(invalid(
            "The materialized path differs from its prepared source.",
        ));
    }
    Ok(Some(bound))
}

pub(super) fn validate_materialized(proposal: &ActionProposal) -> CoreResult<()> {
    binding(proposal).map(|_| ())
}

pub(crate) fn bind_verified_path(task: &mut Task, sink: Uuid, source_id: Uuid) -> CoreResult<()> {
    let mut proposal = task
        .actions
        .get(&sink)
        .ok_or_else(|| invalid("The exact path consumer is missing."))?
        .proposal
        .clone();
    let recipe = PathRecipe {
        from_action: source_id,
    };
    let (source, evidence) = recipe.source(task, &proposal)?;
    let result = VerifiedFile::from_verified(source, &evidence.output)?;
    if path_consumer(&proposal.action).map(Path::as_os_str) != Some(result.path().as_os_str()) {
        return Err(invalid(
            "The planned opening does not use the verified source path.",
        ));
    }
    proposal.metadata.extend(recipe.metadata()?);
    // Persist the relationship so a captured skill resolves its own download.
    clear_materialized(&mut proposal)?;
    task.actions
        .get_mut(&sink)
        .expect("checked path consumer")
        .proposal = proposal;
    Ok(())
}

pub(crate) async fn require_verified_path_stamp(
    proposal: &ActionProposal,
    stamp: &ItemStamp,
) -> CoreResult<()> {
    if let Some(bound) = binding(proposal)? {
        let stamp = stamp.clone();
        crate::execution::io::bounded_read(move |cancelled| {
            bound.result.require_stamp(&stamp, cancelled)
        })
        .await?;
    }
    Ok(())
}

pub(crate) fn require_verified_image_pin(
    proposal: &ActionProposal,
    pinned: &PinnedPath,
    cancelled: &AtomicBool,
) -> CoreResult<()> {
    if let Some(bound) = binding(proposal)? {
        bound
            .result
            .require_stamp(&ItemStamp::read_pinned(pinned)?, cancelled)?;
    }
    Ok(())
}

pub(super) fn clear_materialized(proposal: &mut ActionProposal) -> CoreResult<()> {
    if recipe(proposal)?.is_some() {
        let unbound = placeholder(proposal.action.kind());
        set_path(&mut proposal.action, PathBuf::from(unbound));
        proposal.metadata.remove(MATERIALIZATION_KEY);
        proposal.metadata.remove(crate::local_item_open::REVIEW);
        proposal.target_resource = "verified local path".into();
        proposal.expected_outcome = ExpectedOutcome::ExternalSuccess {
            marker: "awaiting-broker-binding".into(),
        };
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::contracts::{DataLabel, ToolResult, Verdict};
    use crate::domain::ActionStatus;
    use crate::execution::files::PinnedPath;
    use crate::model::{ModelTurn, parse_turn};
    use crate::plan_bindings::{clear_materialized_content, output_label, rebind_template};

    fn draft(source: Value, path: Value, dependencies: Value) -> String {
        json!({"goal":"Open the completed file","answer":"","actions":[source,
            {"kind":"open_local_item","payload":{"path":path,"application":null},"depends_on":dependencies}
        ]}).to_string()
    }

    fn watch() -> Value {
        json!({"kind":"watch_browser_download","payload":{"selector":{"kind":"active"},"wait_seconds":10},"depends_on":[]})
    }

    fn graph(id: Uuid) -> ActionGraph {
        let input = draft(watch(), json!({"from_action":0}), json!([0]));
        let ModelTurn::Actions(graph) = parse_turn(&input, id).unwrap() else {
            panic!("expected a two-step action plan")
        };
        graph
    }

    #[test]
    fn the_typed_path_requires_an_earlier_direct_file_producer() {
        let id = Uuid::new_v4();
        let graph = graph(id);
        let source = graph.nodes[0].proposal.id;
        let sink = &graph.nodes[1].proposal;
        assert_eq!(recipe(sink).unwrap().unwrap().from_action, source);
        assert!(validate_materialized(sink).is_err());
        assert!(
            matches!(&sink.action, Action::OpenLocalItem { path, .. } if path == &PathBuf::from(UNBOUND_PATH))
        );
        for input in [
            draft(watch(), json!({"from_action":0}), json!([])),
            draft(watch(), json!({"from_action":1}), json!([0])),
            draft(
                watch(),
                json!({"from_action":0,"path":"/tmp/extra.txt"}),
                json!([0]),
            ),
            draft(
                json!({"kind":"read_file","payload":{"path":"/tmp/report.txt","max_bytes":32},"depends_on":[]}),
                json!({"from_action":0}),
                json!([0]),
            ),
        ] {
            assert!(parse_turn(&input, id).is_err(), "{input}");
        }
        let fresh_source = Uuid::new_v4();
        let mut rebound = sink.clone();
        rebound.metadata =
            rebind_template(sink, &BTreeMap::from([(source, fresh_source)])).unwrap();
        assert_eq!(recipe(&rebound).unwrap().unwrap().from_action, fresh_source);
    }

    #[tokio::test]
    async fn materialization_carries_exact_live_file_identity_and_source_lineage() {
        let cancelled = AtomicBool::new(false);
        let directory = tempfile::tempdir().unwrap();
        let directory_path = directory.path().canonicalize().unwrap();
        let path = directory_path.join("report.txt");
        std::fs::write(&path, b"fixture").unwrap();
        let stamp = ItemStamp::read_pinned(&PinnedPath::open(&path).unwrap()).unwrap();
        let mut task = Task::new("Open the file after Chrome finishes downloading it");
        let graph = graph(task.id);
        let source_id = graph.nodes[0].proposal.id;
        let sink = graph.nodes[1].proposal.clone();
        task.install_plan(graph).unwrap();
        let binding = recipe(&sink).unwrap().unwrap();
        assert!(binding.materialize(&task, &sink, &cancelled).is_err());
        let source = task.actions.get_mut(&source_id).unwrap();
        source.status = ActionStatus::Succeeded;
        source.proposal.target_resource = path.to_str().unwrap().to_owned();
        let timestamp = chrono::Utc::now().timestamp_millis();
        let review = json!({
            "browser_session":Uuid::new_v4(),
            "anchor":{"id":1,"started_at_unix_ms":timestamp-1000,"path":path},
            "canonical_path":path,
            "parent_identity":PinnedPath::open(&path).unwrap().parent_identity().unwrap(),
            "wait_seconds":10,
            "prepared_file_sha256":null,
        });
        source
            .proposal
            .metadata
            .insert(crate::browser_download::REVIEW.into(), review.to_string());
        let selected_digest =
            crate::browser_download::review_digest(&source.proposal.metadata).unwrap();
        source.proposal.expected_outcome = ExpectedOutcome::BrowserDownloadCompleted {
            review_digest: selected_digest.clone(),
        };
        task.tool_results.push(ToolResult {
            action_id: source_id,
            tool: "watch_browser_download".into(),
            verdict: Verdict::Confirmed,
            summary: "Verified the download".into(),
            output: json!({"path":path,"review_digest":selected_digest,"bytes":7,
                "stamp_sha256":stamp.stamp_digest().unwrap(),"finished_at_unix_ms":timestamp}),
            label: DataLabel::private(task.id, source_id.to_string()),
            observed_at: chrono::Utc::now(),
        });
        let mut prepared = binding.materialize(&task, &sink, &cancelled).unwrap();
        assert_eq!(
            prepared,
            binding.materialize(&task, &prepared, &cancelled).unwrap()
        );
        assert!(
            matches!(&prepared.action, Action::OpenLocalItem { path: selected, .. } if selected == &path)
        );
        assert!(
            output_label(&task, &prepared)
                .unwrap()
                .source_ids
                .contains(&source_id.to_string())
        );
        require_verified_path_stamp(&prepared, &stamp)
            .await
            .unwrap();

        task.tool_results[0].output["path"] = json!(directory_path.join("other.txt"));
        assert!(binding.materialize(&task, &sink, &cancelled).is_err());
        task.tool_results[0].output["path"] = json!(path);

        let replacement = directory_path.join("replacement.txt");
        std::fs::write(&replacement, b"fixture").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let replacement_stamp = ItemStamp::read_pinned(&PinnedPath::open(&path).unwrap()).unwrap();
        assert!(
            require_verified_path_stamp(&prepared, &replacement_stamp)
                .await
                .is_err()
        );
        assert!(binding.materialize(&task, &sink, &cancelled).is_err());

        clear_materialized_content(&mut prepared).unwrap();
        assert!(
            matches!(&prepared.action, Action::OpenLocalItem { path, .. } if path == &PathBuf::from(UNBOUND_PATH))
        );
        assert!(validate_materialized(&prepared).is_err());
    }
}
