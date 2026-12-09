//! Publish a review of one approved folder using verified, source-linked evidence.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    CoreError, CoreResult,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    contracts::FileIdentity,
    domain::{Action, ActionProposal, ExecutionDomain, Provenance, ProvenanceSource, Task},
    execution::{
        ExecutionReceipt, RollbackOperation, RollbackPlan,
        bridge::AdapterBridge,
        files::{MAX_BYTES, PinnedPath},
        io::{bounded_read, bounded_stream_read, bounded_write},
    },
    finder_selection,
    model_configuration::ModelConfiguration,
    observation::{Evidence, Observation},
    resources::ResourceResolver,
    storage::LocalStore,
};

#[path = "document_review_evidence.rs"]
pub(crate) mod content;
#[path = "document_review_request.rs"]
pub(crate) mod request;
#[cfg(all(test, target_os = "macos"))]
#[path = "document_review_tests.rs"]
mod tests;

pub(crate) const TOOL: &str = "review_document_collection";
pub(crate) const REVIEW: &str = "document_collection_review";
const EXECUTOR: &str = "document-collection-review";
pub(crate) const MAX_SOURCES: usize = 64;
pub(crate) const MAX_DIMENSIONS: usize = 8;
pub(crate) const MAX_REPORT_BYTES: u64 = 256 * 1024;
const MAX_INVENTORY_ENTRIES: usize = 4_096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub folder: Option<PathBuf>,
    pub destination: Option<PathBuf>,
    pub dimensions: Vec<String>,
    pub expected_count: Option<usize>,
}

impl Request {
    fn from_action(action: &Action) -> CoreResult<&Self> {
        let Action::ReviewDocumentCollection { review } = action else {
            return Err(invalid("Expected a document collection review."));
        };
        review.validate()?;
        Ok(review)
    }

    pub(crate) fn validate(&self) -> CoreResult<()> {
        if let Some(folder) = &self.folder {
            valid_path(folder)?;
        }
        if let Some(path) = &self.destination {
            valid_destination(path)?;
        }
        let mut dimensions = BTreeSet::new();
        if !(1..=MAX_DIMENSIONS).contains(&self.dimensions.len())
            || self.dimensions.iter().any(|axis| {
                !safe_text(axis, 96)
                    || !axis.chars().any(char::is_alphanumeric)
                    || !dimensions.insert(axis.to_lowercase())
            })
            || self
                .expected_count
                .is_some_and(|count| !(2..=MAX_SOURCES).contains(&count))
        {
            return Err(invalid(
                "Choose up to eight comparison dimensions and two to 64 documents.",
            ));
        }
        Ok(())
    }
}

pub(crate) fn schema() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["folder","destination","dimensions","expected_count"],"properties":{
        "folder":{"type":["string","null"],"minLength":2,"maxLength":4096,"description":"Exact absolute source folder, or null for a folder selected in Finder."},
        "destination":{"type":["string","null"],"minLength":2,"maxLength":4096,"description":"Exact unused Markdown path, or null for a new review inside the source folder."},
        "dimensions":{"type":"array","minItems":1,"maxItems":MAX_DIMENSIONS,"items":{"type":"string","minLength":1,"maxLength":96},"description":"Comparison headings requested by the user."},
        "expected_count":{"type":["integer","null"],"minimum":2,"maximum":MAX_SOURCES,"description":"Exact number of documents if specified, otherwise null."}
    }})
}

fn safe_text(value: &str, limit: usize) -> bool {
    !value.is_empty()
        && value.len() <= limit
        && value == value.trim()
        && !value.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn valid_path(path: &Path) -> CoreResult<()> {
    crate::local_item_open::validate_input(path, None)?;
    crate::policy::protected_path_reason(path)
        .map_or(Ok(()), |reason| Err(CoreError::PolicyDenied(reason)))
}

fn valid_destination(path: &Path) -> CoreResult<()> {
    valid_path(path)?;
    if !path
        .extension()
        .and_then(|part| part.to_str())
        .is_some_and(|part| part.eq_ignore_ascii_case("md"))
    {
        return Err(invalid("Choose a new .md path for the review."));
    }
    Ok(())
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}

fn changed() -> CoreError {
    CoreError::VerificationFailed(
        "The reviewed document set or output path changed. Start a fresh review.".into(),
    )
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn digest(value: &impl Serialize) -> CoreResult<String> {
    Ok(hash(&serde_json::to_vec(value)?))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Source {
    name: String,
    identity: FileIdentity,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub folder: PathBuf,
    pub destination: PathBuf,
    directory_key: String,
    pub(crate) output_parent: String,
    sources: Vec<Source>,
    finder: Option<finder_selection::Binding>,
}

fn supported(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(crate::folder_topics::supported)
}

impl Review {
    pub(crate) fn source_identities(&self) -> impl Iterator<Item = &str> {
        self.sources
            .iter()
            .map(|source| source.identity.key.as_str())
    }

    pub(crate) fn source_count(&self) -> usize {
        self.sources.len()
    }

    pub(crate) fn from_proposal(proposal: &ActionProposal) -> CoreResult<Self> {
        let request = Request::from_action(&proposal.action)?;
        let review: Self = serde_json::from_str(encoded(&proposal.metadata)?)?;
        if request.folder.as_ref() != Some(&review.folder)
            || request.destination.as_ref() != Some(&review.destination)
            || review.destination.to_str() != Some(&proposal.target_resource)
            || review.directory_key.is_empty()
            || review.output_parent.is_empty()
            || !(2..=MAX_SOURCES).contains(&review.sources.len())
            || request
                .expected_count
                .is_some_and(|count| count != review.sources.len())
            || review.sources.iter().any(|source| {
                source.identity.directory
                    || !(1..=MAX_BYTES).contains(&source.identity.size)
                    || !safe_text(&source.name, 255)
                    || source.name.starts_with('.')
                    || source.name.contains(['/', '\\'])
                    || !supported(&source.name)
            })
            || review
                .sources
                .iter()
                .map(|source| &source.name)
                .collect::<BTreeSet<_>>()
                .len()
                != review.sources.len()
        {
            return Err(changed());
        }
        Ok(review)
    }

    fn directory(&self) -> CoreResult<PinnedPath> {
        let pinned = PinnedPath::open_directory(&self.folder)?;
        if pinned
            .snapshot_identity()?
            .is_none_or(|identity| identity.key != self.directory_key)
        {
            return Err(changed());
        }
        Ok(pinned)
    }

    fn output(&self, exists: bool) -> CoreResult<PinnedPath> {
        let pinned = PinnedPath::open(&self.destination)?;
        if pinned.parent_identity()? != self.output_parent
            || pinned.exists() != exists
            || pinned.is_directory()
        {
            return Err(CoreError::ApprovalRejected(
                "The Markdown destination or its parent changed.".into(),
            ));
        }
        Ok(pinned)
    }

    fn pin(&self, source: &Source) -> CoreResult<PinnedPath> {
        self.directory()?;
        let path = PinnedPath::open(&self.folder.join(&source.name))?;
        if path.parent_identity()? != self.directory_key
            || path.snapshot_identity()?.as_ref() != Some(&source.identity)
        {
            return Err(changed());
        }
        Ok(path)
    }

    fn recheck(&self, cancelled: &AtomicBool) -> CoreResult<()> {
        let current = inventory(
            &self.folder,
            &self.directory()?,
            Some(&self.destination),
            cancelled,
        )?;
        if current != self.sources {
            return Err(changed());
        }
        Ok(())
    }
}

fn encoded(metadata: &BTreeMap<String, String>) -> CoreResult<&str> {
    metadata
        .get(REVIEW)
        .filter(|value| (1..=65_536).contains(&value.len()))
        .map(String::as_str)
        .ok_or_else(changed)
}

pub(crate) fn review_digest(metadata: &BTreeMap<String, String>) -> CoreResult<String> {
    Ok(hash(encoded(metadata)?.as_bytes()))
}

fn check_cancelled(cancelled: &AtomicBool) -> CoreResult<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(CoreError::Cancelled)
    } else {
        Ok(())
    }
}

fn inventory(
    folder: &Path,
    pinned: &PinnedPath,
    destination: Option<&Path>,
    cancelled: &AtomicBool,
) -> CoreResult<Vec<Source>> {
    let directory = pinned.directory_handle()?;
    let folder_identity = pinned.validate_directory_handle(&directory)?;
    let mut sources = Vec::new();
    for (index, entry) in directory.entries()?.enumerate() {
        check_cancelled(cancelled)?;
        if index >= MAX_INVENTORY_ENTRIES {
            return Err(invalid(
                "The selected folder exceeds the 4,096-entry scan limit.",
            ));
        }
        let entry = entry?;
        let raw = entry.file_name();
        let Some(name) = raw
            .to_str()
            .filter(|value| !value.starts_with('.') && supported(value))
        else {
            continue;
        };
        let path = folder.join(name);
        if destination == Some(path.as_path()) || entry.file_type()?.is_dir() {
            continue;
        }
        valid_path(&path)?;
        if !safe_text(name, 255) || !entry.file_type()?.is_file() {
            return Err(invalid("A supported source is not a safe regular file."));
        }
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            if directory.symlink_metadata(&raw)?.nlink() != 1 {
                return Err(invalid("A review source has more than one file link."));
            }
        }
        let file = PinnedPath::open(&path)?;
        let identity = file
            .snapshot_identity()?
            .filter(|value| !value.directory && (1..=MAX_BYTES).contains(&value.size))
            .ok_or_else(|| invalid("Each source must be a nonempty regular file up to 16 MiB."))?;
        if file.parent_identity()? != folder_identity.key {
            return Err(changed());
        }
        sources.push(Source {
            name: name.to_owned(),
            identity,
        });
        if sources.len() > MAX_SOURCES {
            return Err(invalid(
                "The review supports up to 64 documents in one folder.",
            ));
        }
    }
    pinned.validate_directory_handle(&directory)?;
    sources
        .sort_by(|a, b| finder_selection::filename_order(Path::new(&a.name), Path::new(&b.name)));
    Ok(sources)
}

pub(crate) async fn prepare(
    adapters: &AdapterBridge,
    resolver: &ResourceResolver,
    task: &Task,
    proposal: &mut ActionProposal,
) -> CoreResult<()> {
    let mut request = Request::from_action(&proposal.action)?.clone();
    if request::requests_review(&task.request)
        && let Some(count) = request::stated_count(&task.request)
    {
        if !(2..=MAX_SOURCES).contains(&count) {
            return Err(invalid(
                "The review supports two to 64 documents in one folder.",
            ));
        }
        request.expected_count = Some(count);
    }
    let (folder, finder) = if let Some(folder) = &request.folder {
        (folder.clone(), None)
    } else {
        if task.background
            || task.workflow_run
            || task.recovery_attempt
            || task.continuation_of.is_some()
            || !request::allows_finder_folder(&task.request)
        {
            return Err(invalid(
                "Supply an exact local source folder or select one folder in Finder.",
            ));
        }
        let binding = finder_selection::Binding::capture(adapters).await?;
        let [folder] = binding.paths() else {
            return Err(invalid("Select exactly one source folder in Finder."));
        };
        (folder.clone(), Some(binding))
    };
    let resolver = resolver.clone();
    let prepared = bounded_read(move |cancelled| {
        valid_path(&folder)?;
        let folder = resolver.validate_scope_root(&folder)?;
        valid_path(&folder)?;
        let pinned = PinnedPath::open_directory(&folder)?;
        let directory_key = pinned.snapshot_identity()?.ok_or_else(changed)?.key;
        let destination = request
            .destination
            .unwrap_or_else(|| folder.join("Literature Review.md"));
        valid_destination(&destination)?;
        let destination = resolver.prepare_file_observation_path(&destination, true)?;
        let output = PinnedPath::open(&destination)?;
        if output.exists() {
            return Err(invalid("Choose an unused destination for the review."));
        }
        let sources = inventory(&folder, &pinned, Some(&destination), cancelled)?;
        if let Some(count) = request.expected_count
            && count != sources.len()
        {
            return Err(invalid(&format!(
                "Expected {count} documents. Found {} supported files in the selected folder.",
                sources.len()
            )));
        }
        if sources.len() < 2 {
            return Err(invalid(
                "Choose a folder with at least two supported documents.",
            ));
        }
        Ok((
            Review {
                folder,
                destination,
                directory_key,
                output_parent: output.parent_identity()?,
                sources,
                finder,
            },
            request.dimensions,
            request.expected_count,
        ))
    })
    .await?;
    let (review, dimensions, expected_count) = prepared;
    proposal.target_resource = review.destination.to_str().ok_or_else(changed)?.to_owned();
    proposal.action = Action::ReviewDocumentCollection {
        review: Request {
            folder: Some(review.folder.clone()),
            destination: Some(review.destination.clone()),
            dimensions,
            expected_count,
        },
    };
    proposal
        .metadata
        .insert(REVIEW.into(), serde_json::to_string(&review)?);
    Review::from_proposal(proposal)?;
    Ok(())
}

pub(crate) async fn refresh(adapters: &AdapterBridge, proposal: &ActionProposal) -> CoreResult<()> {
    let review = Review::from_proposal(proposal)?;
    if let Some(binding) = &review.finder {
        binding.recheck(adapters).await?;
    }
    bounded_read(move |cancelled| {
        review.output(false)?;
        review.recheck(cancelled)
    })
    .await
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    let review = Review::from_proposal(proposal)?;
    let request = Request::from_action(&proposal.action)?;
    Ok(format!(
        "Read {} documents in {} with the selected local model.\nCompare {}.\nCreate {}.\n\nSources\n{}",
        review.sources.len(),
        review.folder.display(),
        request.dimensions.join(", "),
        review.destination.display(),
        review
            .sources
            .iter()
            .map(|value| value.name.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceProof {
    sha256: String,
    citations: u32,
    extraction_complete: bool,
    used_model: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResultFile {
    destination: PathBuf,
    review_digest: String,
    report_sha256: String,
    bytes: u64,
    identity: FileIdentity,
    dimensions: u32,
    sources: Vec<SourceProof>,
}

impl ResultFile {
    fn validate(&self, review: &Review, proposal: &ActionProposal) -> CoreResult<()> {
        let dimension_count = Request::from_action(&proposal.action)?.dimensions.len() as u32;
        if self.destination != review.destination
            || self.review_digest != review_digest(&proposal.metadata)?
            || !(1..=MAX_REPORT_BYTES).contains(&self.bytes)
            || self.identity.directory
            || self.identity.size != self.bytes
            || !crate::features::valid_lower_hex_digest(&self.report_sha256)
            || self.sources.len() != review.sources.len()
            || self.dimensions != dimension_count
            || self.sources.iter().all(|source| source.citations == 0)
            || self.sources.iter().any(|source| {
                source.citations > dimension_count
                    || !crate::features::valid_lower_hex_digest(&source.sha256)
            })
        {
            return Err(changed());
        }
        Ok(())
    }

    fn verify_file(&self, review: &Review, cancelled: &AtomicBool) -> CoreResult<()> {
        let pinned = review.output(true)?;
        if pinned.snapshot_identity()?.as_ref() != Some(&self.identity) {
            return Err(changed());
        }
        let (checksum, bytes) = pinned
            .digest_with_size_until(MAX_REPORT_BYTES, || cancelled.load(Ordering::Acquire))?;
        if checksum != self.report_sha256 || bytes != self.bytes {
            return Err(changed());
        }
        Ok(())
    }

    fn summary(&self) -> String {
        let with_evidence = self
            .sources
            .iter()
            .filter(|source| source.citations > 0)
            .count();
        let incomplete = self
            .sources
            .iter()
            .filter(|source| !source.extraction_complete || source.citations < self.dimensions)
            .count();
        let mut summary = format!(
            "Saved the literature review to {} with cited evidence from {} of {} documents.",
            self.destination.display(),
            with_evidence,
            self.sources.len()
        );
        if incomplete != 0 {
            summary.push_str(&format!(
                " The report flags {incomplete} sources with limited evidence."
            ));
        }
        summary
    }
}

fn verify_sources(
    review: &Review,
    proofs: &[SourceProof],
    cancelled: &AtomicBool,
) -> CoreResult<()> {
    review.recheck(cancelled)?;
    for (source, proof) in review.sources.iter().zip(proofs) {
        let (digest, bytes) = review
            .pin(source)?
            .digest_with_size_until(MAX_BYTES, || cancelled.load(Ordering::Acquire))?;
        if digest != proof.sha256 || bytes != source.identity.size {
            return Err(changed());
        }
    }
    review.recheck(cancelled)
}

pub(crate) async fn execute(
    store: &LocalStore,
    models: Option<&ModelConfiguration>,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    let review = Review::from_proposal(proposal)?;
    let dimensions = Request::from_action(&proposal.action)?.dimensions.clone();
    let review_digest = review_digest(&proposal.metadata)?;
    if grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.domain != ExecutionDomain::Native
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.revoked
        || grant.remaining_uses != 0
        || grant.expires_at <= Utc::now()
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.resource
            != (CapabilityResource::DocumentReview {
                review_digest: review_digest.clone(),
            })
        || grant.operations
            != BTreeSet::from([CapabilityOperation::Read, CapabilityOperation::Create])
    {
        return Err(CoreError::CapabilityRejected(
            "The grant differs from the reviewed document collection.".into(),
        ));
    }
    // Only a pinned local reasoning provider can receive document evidence.
    let lease =
        crate::model_configuration::pin_local_reasoning(models, "review local documents").await?;
    let (markdown, sources) =
        content::compile(&review, proposal, &dimensions, &lease, grant.expires_at).await?;
    let (store, task_id, action_id, expiry) = (
        store.clone(),
        proposal.task_id,
        proposal.id,
        grant.expires_at,
    );
    let (file, rollback) = bounded_write(move |cancelled| {
        let target = review.output(false)?;
        let report_sha256 = hash(markdown.as_bytes());
        let (identity, rollback) = target.write_verified_new(
            markdown.as_bytes(),
            MAX_REPORT_BYTES,
            cancelled,
            |staged| {
                verify_sources(&review, &sources, cancelled)?;
                review.output(false)?;
                lease.ensure_current()?;
                let plan = RollbackPlan {
                    action_id,
                    expires_at: Utc::now() + Duration::hours(24),
                    operations: vec![RollbackOperation::RemoveGeneratedReport {
                        path: review.destination.to_str().ok_or_else(changed)?.into(),
                        expected_sha256: report_sha256.clone(),
                        expected_identity: staged.clone(),
                        parent_identity: review.output_parent.clone(),
                    }],
                };
                store.save_rollback(task_id, &plan)?;
                if expiry <= Utc::now() {
                    return Err(CoreError::CapabilityRejected(
                        "The review approval expired before publication.".into(),
                    ));
                }
                Ok(plan)
            },
        )?;
        let file = ResultFile {
            destination: review.destination.clone(),
            review_digest,
            report_sha256,
            bytes: markdown.len() as u64,
            identity,
            dimensions: dimensions.len() as u32,
            sources,
        };
        file.verify_file(&review, cancelled)?;
        Ok((file, rollback))
    })
    .await?;
    file.validate(&Review::from_proposal(proposal)?, proposal)?;
    Ok(ExecutionReceipt {
        executor: EXECUTOR.into(),
        summary: file.summary(),
        transient_data: serde_json::to_value(file)?,
        rollback: Some(rollback),
    })
}

pub(crate) async fn observe(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let review = Review::from_proposal(proposal)?;
    let result = receipt_result(proposal, receipt, &review)?;
    bounded_stream_read(move |cancelled| {
        verify_sources(&review, &result.sources, cancelled)?;
        result.verify_file(&review, cancelled)?;
        Ok(Observation {
            observed_at: Utc::now(),
            provenance: Provenance::external(
                ProvenanceSource::OperatingSystem,
                "document_review_readback",
            ),
            summary: result.summary(),
            evidence: vec![result.evidence()?],
        })
    })
    .await
}

fn receipt_result(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    review: &Review,
) -> CoreResult<ResultFile> {
    if receipt.executor != EXECUTOR {
        return Err(changed());
    }
    let result: ResultFile = serde_json::from_value(receipt.transient_data.clone())?;
    result.validate(review, proposal)?;
    Ok(result)
}

impl ResultFile {
    fn evidence(&self) -> CoreResult<Evidence> {
        Ok(Evidence::DocumentReviewPublished {
            review_digest: self.review_digest.clone(),
            result_digest: digest(self)?,
            source_count: self.sources.len() as u32,
        })
    }
}

pub(crate) fn verify_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observed: &Observation,
) -> CoreResult<()> {
    let result = receipt_result(proposal, receipt, &Review::from_proposal(proposal)?)?;
    let exact = digest(&result)?;
    if !observed.evidence.iter().any(|value| matches!(value, Evidence::DocumentReviewPublished { review_digest, result_digest, source_count }
        if review_digest == &result.review_digest && result_digest == &exact && *source_count as usize == result.sources.len())) { return Err(changed()); }
    Ok(())
}

// Comparison documents retain only source hashes and coverage in tool history.
pub(crate) fn completed(task: &Task) -> Option<String> {
    task.tool_results
        .iter()
        .rev()
        .find(|result| {
            result.tool == TOOL
                && result.verdict == crate::contracts::Verdict::Confirmed
                && result.label.scope_id == task.id
                && task.action_is_current(result.action_id)
        })
        .map(|result| result.summary.clone())
}
