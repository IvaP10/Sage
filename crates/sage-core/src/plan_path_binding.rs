//! Bind one exact file produced by a direct, verified action in the same plan.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::browser_download::CompletedDownload;
use crate::domain::{Action, ActionGraph, ActionNode, ActionProposal, ExpectedOutcome, Task};
use crate::execution::files::PinnedPath;
use crate::image_pdf::VerifiedImagePdf;
use crate::local_item_open::ItemStamp;
use crate::{CoreError, CoreResult};

pub(crate) const PATH_RECIPE_KEY: &str = "plan_path_v1";
const MATERIALIZATION_KEY: &str = "plan_path_materialization_v1";
const UNBOUND_PATH: &str = "/__sage_verified_plan_path__";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftPath {
    from_action: usize,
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
    ImagePdf(VerifiedImagePdf),
    Workbook(crate::pdf_tables::ResultFile),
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
                let result = VerifiedImagePdf::from_verified(source, output)?;
                if &result.review_digest != review_digest || &result.page_count != page_count {
                    return Err(invalid("The path result belongs to another PDF review."));
                }
                Ok(Self::ImagePdf(result))
            }
            ExpectedOutcome::PdfTablesExported { review_digest } => {
                let result = crate::pdf_tables::ResultFile::from_result(source, output)?;
                if &result.review_digest != review_digest {
                    return Err(invalid("The path result belongs to another workbook review."));
                }
                Ok(Self::Workbook(result))
            }
            _ => Err(invalid("The prerequisite has no prepared file review.")),
        }
    }

    fn path(&self) -> &PathBuf {
        match self {
            Self::Download(result) => &result.path,
            Self::ImagePdf(result) => &result.path,
            Self::Workbook(result) => &result.path,
        }
    }

    fn validate(&self) -> CoreResult<()> {
        let (stamp, review) = match self {
            Self::Download(result) if result.finished_at_unix_ms > 0 => {
                (&result.stamp_sha256, &result.review_digest)
            }
            Self::ImagePdf(result) if (1..=64).contains(&result.page_count) => {
                (&result.stamp_sha256, &result.review_digest)
            }
            Self::Workbook(result) => return result.validate(),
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
        match self {
            Self::Download(result) => {
                result.fresh_stamp(cancelled)?;
            }
            Self::ImagePdf(result) => {
                result.fresh_stamp()?;
            }
            Self::Workbook(result) => result.verify_file(&PinnedPath::open(&result.path)?, cancelled)?,
        }
        Ok(())
    }

    fn require_stamp(&self, stamp: &ItemStamp, cancelled: &AtomicBool) -> CoreResult<()> {
        let result = match self {
            Self::Download(result) => return result.require_stamp(stamp, cancelled),
            Self::ImagePdf(result) => result,
            Self::Workbook(result) => {
                result.check_stamp(stamp)?;
                return result.verify_file(&PinnedPath::open(&result.path)?, cancelled);
            }
        };
        if stamp.regular_file_bytes() != Some(result.bytes)
            || stamp.stamp_digest()? != result.stamp_sha256
        {
            return Err(CoreError::VerificationFailed(
                "The produced file changed after it was verified".into(),
            ));
        }
        Ok(())
    }
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}

pub(crate) fn path_schema() -> Value {
    json!({
        "description":"Use the exact absolute path, or a path result from a direct prerequisite in this plan.",
        "anyOf":[
            {"type":"string","minLength":2,"maxLength":4096,
                "description":"Exact absolute path from the user or verified file evidence."},
            {"type":"object","additionalProperties":false,"required":["from_action"],
                "description":"Use the exact file verified by an earlier watch_browser_download, compose_image_pdf or export_pdf_tables step. Add that step to depends_on.",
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
    if kind != "open_local_item" || !payload.get("path").is_some_and(Value::is_object) {
        return Ok(None);
    }
    let draft: DraftPath = serde_json::from_value(payload["path"].clone())
        .map_err(|_| invalid("Invalid verified path reference."))?;
    let from_action = ids
        .get(draft.from_action)
        .copied()
        .filter(|id| draft.from_action < index && dependencies.contains(id))
        .ok_or_else(|| invalid("The path source must be an earlier direct prerequisite."))?;
    payload["path"] = json!(UNBOUND_PATH);
    PathRecipe { from_action }.metadata().map(Some)
}

pub(super) fn has_input(proposal: &ActionProposal) -> bool {
    proposal.metadata.contains_key(PATH_RECIPE_KEY)
        || proposal.metadata.contains_key(MATERIALIZATION_KEY)
}

pub(super) fn recipe(proposal: &ActionProposal) -> CoreResult<Option<PathRecipe>> {
    let Some(encoded) = proposal.metadata.get(PATH_RECIPE_KEY) else {
        if proposal.metadata.contains_key(MATERIALIZATION_KEY) {
            return Err(invalid("The materialized path has no source recipe."));
        }
        return Ok(None);
    };
    if encoded.len() > 128
        || !matches!(proposal.action, Action::OpenLocalItem { .. })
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

fn produces_verified_path(action: &Action) -> bool {
    matches!(
        action,
        Action::WatchBrowserDownload { .. } | Action::ComposeImagePdf { .. } | Action::ExportPdfTables { .. }
    )
}

pub(super) fn validate_node(graph: &ActionGraph, node: &ActionNode) -> CoreResult<()> {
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
        let Action::OpenLocalItem { application, .. } = &proposal.action else {
            unreachable!()
        };
        let app = application.as_deref().unwrap_or("its default application");
        Ok(format!("Open the file verified by step {step} in {app}"))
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
        let Action::OpenLocalItem { path, .. } = &mut prepared.action else {
            unreachable!()
        };
        *path = result.path().clone();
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
    let Action::OpenLocalItem { path, .. } = &proposal.action else {
        unreachable!()
    };
    bound.result.validate()?;
    if bound.source != recipe.from_action || bound.result.path().as_os_str() != path.as_os_str() {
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
    if !matches!(&proposal.action, Action::OpenLocalItem { path, .. } if path == result.path()) {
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

pub(super) fn clear_materialized(proposal: &mut ActionProposal) -> CoreResult<()> {
    if recipe(proposal)?.is_some() {
        let Action::OpenLocalItem { path, .. } = &mut proposal.action else {
            unreachable!()
        };
        *path = PathBuf::from(UNBOUND_PATH);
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
