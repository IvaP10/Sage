//! Review a PDF and a fresh workbook path, then publish only checked XLSX bytes.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use chrono::{Duration, Utc};
use sage_protocol::pdf_tables::{Coverage, MAX_WORKBOOK_BYTES};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{
    CoreError, CoreResult,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    document_worker_process::{MAX_SOURCE_BYTES, pdf_tables as worker},
    domain::{Action, ActionProposal, ExecutionDomain, Provenance, ProvenanceSource},
    execution::{
        ExecutionReceipt, RollbackOperation, RollbackPlan,
        bridge::AdapterBridge,
        files::PinnedPath,
        io::{bounded_read, bounded_stream_read, bounded_write},
    },
    features::valid_lower_hex_digest,
    local_item_open::{self, ItemStamp},
    observation::{Evidence, Observation},
    resources::ResourceResolver,
    storage::LocalStore,
};

pub(crate) const REVIEW: &str = "pdf_tables_review";
const EXECUTOR: &str = "sage-pdf-tables";

#[cfg(all(test, target_os = "macos"))]
#[path = "pdf_tables_flow_tests.rs"]
mod tests;

fn invalid_review() -> CoreError {
    CoreError::CapabilityRejected(
        "PDF table export needs the exact reviewed file and destination".into(),
    )
}

fn changed() -> CoreError {
    CoreError::VerificationFailed("The reviewed PDF or the generated workbook changed".into())
}

fn validate_path(path: &Path, extension: &str) -> CoreResult<()> {
    local_item_open::validate_input(path, None)?;
    if !path
        .extension()
        .and_then(|part| part.to_str())
        .is_some_and(|part| part.eq_ignore_ascii_case(extension))
    {
        return Err(CoreError::InvalidAction(format!(
            "Choose an absolute local .{extension} path"
        )));
    }
    if let Some(reason) = crate::policy::protected_path_reason(path) {
        return Err(CoreError::PolicyDenied(reason));
    }
    Ok(())
}

pub(crate) fn validate(action: &Action) -> CoreResult<()> {
    let Action::ExportPdfTables {
        source,
        destination,
    } = action
    else {
        return Err(invalid_review());
    };
    if let Some(path) = source {
        validate_path(path, "pdf")?;
    }
    if let Some(path) = destination {
        validate_path(path, "xlsx")?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub source: PathBuf,
    pub stamp: ItemStamp,
    source_parent: String,
    pub destination: PathBuf,
    pub parent_identity: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    native_session: Option<String>,
}

impl Review {
    pub(crate) fn from_proposal(proposal: &ActionProposal) -> CoreResult<Self> {
        validate(&proposal.action)?;
        let Action::ExportPdfTables {
            source: Some(source),
            destination: Some(destination),
        } = &proposal.action
        else {
            return Err(invalid_review());
        };
        let review: Self = serde_json::from_str(encoded(&proposal.metadata)?)?;
        if &review.source != source
            || &review.destination != destination
            || destination.to_str() != Some(&proposal.target_resource)
            || !valid_parent_identity(&review.source_parent)
            || !valid_parent_identity(&review.parent_identity)
            || review.native_session.as_ref().is_some_and(|session| {
                !uuid::Uuid::parse_str(session)
                    .is_ok_and(|id| !id.is_nil() && id.to_string() == *session)
            })
        {
            return Err(invalid_review());
        }
        review.source_bytes()?;
        Ok(review)
    }

    fn source_bytes(&self) -> CoreResult<u64> {
        self.stamp
            .regular_file_bytes()
            .filter(|bytes| (1..=MAX_SOURCE_BYTES as u64).contains(bytes))
            .ok_or_else(|| CoreError::InvalidAction("Choose a nonempty PDF up to 16 MiB".into()))
    }

    fn pin_source(&self) -> CoreResult<PinnedPath> {
        let pinned = PinnedPath::open(&self.source)?;
        if pinned.parent_identity()? != self.source_parent
            || ItemStamp::read_pinned(&pinned)? != self.stamp
        {
            return Err(changed());
        }
        Ok(pinned)
    }

    fn pin_destination(&self, published: bool) -> CoreResult<PinnedPath> {
        let pinned = PinnedPath::open(&self.destination)?;
        if pinned.parent_identity()? != self.parent_identity || pinned.exists() != published {
            return Err(CoreError::ApprovalRejected(
                "The workbook path or its reviewed parent changed".into(),
            ));
        }
        Ok(pinned)
    }
}

fn valid_parent_identity(identity: &str) -> bool {
    identity.split_once(':').is_some_and(|(device, inode)| {
        device.parse::<u64>().is_ok() && inode.parse::<u64>().is_ok_and(|value| value > 0)
    })
}

fn encoded(metadata: &BTreeMap<String, String>) -> CoreResult<&str> {
    metadata
        .get(REVIEW)
        .map(String::as_str)
        .filter(|value| (1..=24_576).contains(&value.len()))
        .ok_or_else(invalid_review)
}

pub(crate) fn review_digest(metadata: &BTreeMap<String, String>) -> CoreResult<String> {
    Ok(hash(encoded(metadata)?.as_bytes()))
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) async fn prepare(
    adapters: &AdapterBridge,
    resolver: &ResourceResolver,
    proposal: &mut ActionProposal,
) -> CoreResult<()> {
    validate(&proposal.action)?;
    let Action::ExportPdfTables {
        source,
        destination,
    } = &proposal.action
    else {
        return Err(invalid_review());
    };
    let (source, session) = if let Some(path) = source {
        (path.clone(), None)
    } else {
        if !adapters
            .supports_feature("native", crate::pdf_navigation::FEATURE)
            .await
        {
            return Err(CoreError::ExecutorUnavailable(
                "Select or name a local PDF".into(),
            ));
        }
        let session = adapters
            .session_id("native")
            .await
            .ok_or_else(invalid_review)?;
        (
            crate::pdf_navigation::resolve_source_reference(adapters, &session).await?,
            Some(session),
        )
    };
    let resolver = resolver.clone();
    let mut destination = destination.clone();
    let review = bounded_read(move |_| {
        validate_path(&source, "pdf")?;
        let source = resolver.prepare_pdf_path(&source)?;
        let pinned = PinnedPath::open(&source)?;
        if destination.is_none() {
            let stem = source
                .file_stem()
                .and_then(|name| name.to_str())
                .ok_or_else(invalid_review)?;
            destination = Some(source.with_file_name(format!("{stem} Tables.xlsx")));
        }
        let destination = destination.ok_or_else(invalid_review)?;
        validate_path(&destination, "xlsx")?;
        let destination = resolver.prepare_file_observation_path(&destination, true)?;
        let target = PinnedPath::open(&destination)?;
        if target.exists() {
            return Err(CoreError::ApprovalRejected(
                "Choose an unused workbook path".into(),
            ));
        }
        Ok(Review {
            source,
            stamp: ItemStamp::read_pinned(&pinned)?,
            source_parent: pinned.parent_identity()?,
            destination,
            parent_identity: target.parent_identity()?,
            native_session: session,
        })
    })
    .await?;
    proposal.action = Action::ExportPdfTables {
        source: Some(review.source.clone()),
        destination: Some(review.destination.clone()),
    };
    proposal.target_resource = review
        .destination
        .to_str()
        .ok_or_else(invalid_review)?
        .into();
    proposal
        .metadata
        .insert(REVIEW.into(), serde_json::to_string(&review)?);
    Review::from_proposal(proposal)?;
    Ok(())
}

pub(crate) async fn refresh(
    adapters: &AdapterBridge,
    resolver: &ResourceResolver,
    proposal: &ActionProposal,
) -> CoreResult<()> {
    let review = Review::from_proposal(proposal)?;
    let selected = if let Some(session) = &review.native_session {
        if adapters.session_id("native").await.as_deref() != Some(session.as_str()) {
            return Err(changed());
        }
        Some(crate::pdf_navigation::resolve_source_reference(adapters, session).await?)
    } else {
        None
    };
    let resolver = resolver.clone();
    bounded_read(move |_| {
        if let Some(selected) = selected
            && resolver.prepare_pdf_path(&selected)? != review.source
        {
            return Err(changed());
        }
        review.pin_source()?;
        review.pin_destination(false)?;
        Ok(())
    })
    .await
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    let review = Review::from_proposal(proposal)?;
    Ok(format!(
        "Read {}\nCreate {}\nExport detected tables. Scanned cells use local OCR. The Sources sheet flags inferred columns and OCR text for review.",
        review.source.display(),
        review.destination.display()
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResultFile {
    pub(crate) path: PathBuf,
    pub(crate) bytes: u64,
    pub(crate) sha256: String,
    pub(crate) stamp_sha256: String,
    pub(crate) review_digest: String,
    source_sha256: String,
    coverage: Coverage,
}

impl ResultFile {
    pub(crate) fn from_result(
        proposal: &ActionProposal,
        value: &serde_json::Value,
    ) -> CoreResult<Self> {
        let review = Review::from_proposal(proposal)?;
        let file: Self = serde_json::from_value(value.clone())?;
        file.validate()?;
        if file.path != review.destination
            || file.review_digest != review_digest(&proposal.metadata)?
        {
            return Err(changed());
        }
        Ok(file)
    }

    pub(crate) fn validate(&self) -> CoreResult<()> {
        validate_path(&self.path, "xlsx")?;
        if !(1..=MAX_WORKBOOK_BYTES as u64).contains(&self.bytes)
            || !self.coverage.is_valid()
            || self.coverage.table_count() == 0
            || [
                &self.sha256,
                &self.stamp_sha256,
                &self.review_digest,
                &self.source_sha256,
            ]
            .iter()
            .any(|digest| !valid_lower_hex_digest(digest))
        {
            return Err(changed());
        }
        Ok(())
    }

    fn summary(&self) -> String {
        use std::fmt::Write as _;
        let scanned = self.coverage.ocr_tables + self.coverage.mixed_tables;
        let mut text = format!(
            "Saved {} tables from {} inspected PDF pages to {}. Workbook cells verified.",
            self.coverage.table_count(),
            self.coverage.pages,
            self.path.display()
        );
        if self.coverage.merged_ranges > 0 {
            let _ = write!(
                text,
                " Preserved {} merged ranges.",
                self.coverage.merged_ranges
            );
        }
        if scanned > 0 {
            let _ = write!(text, " Check OCR text in {scanned} tables.");
        }
        if self.coverage.borderless_tables > 0 {
            let _ = write!(
                text,
                " Check inferred columns in {} borderless tables.",
                self.coverage.borderless_tables
            );
        }
        if self.coverage.no_grid_pages > 0 {
            let _ = write!(
                text,
                " {} pages had no detected table.",
                self.coverage.no_grid_pages
            );
        }
        if self.coverage.unresolved_pages > 0 {
            let _ = write!(
                text,
                " {} pages need manual review.",
                self.coverage.unresolved_pages
            );
        }
        text
    }

    pub(crate) fn check_stamp(&self, stamp: &ItemStamp) -> CoreResult<()> {
        if stamp.regular_file_bytes() != Some(self.bytes)
            || stamp.stamp_digest()? != self.stamp_sha256
        {
            return Err(changed());
        }
        Ok(())
    }

    pub(crate) fn verify_file(
        &self,
        pinned: &PinnedPath,
        cancelled: &AtomicBool,
    ) -> CoreResult<()> {
        self.check_stamp(&ItemStamp::read_pinned(pinned)?)?;
        verify_digest(pinned, self.bytes, &self.sha256, cancelled)?;
        self.check_stamp(&ItemStamp::read_pinned(pinned)?)
    }
}

fn verify_digest(
    pinned: &PinnedPath,
    bytes: u64,
    digest: &str,
    cancelled: &AtomicBool,
) -> CoreResult<()> {
    let (observed, size) =
        pinned.digest_with_size_until(bytes, || cancelled.load(Ordering::Acquire))?;
    if observed != digest || size != bytes {
        return Err(changed());
    }
    Ok(())
}

pub(crate) async fn execute(
    store: &LocalStore,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    let review = Review::from_proposal(proposal)?;
    let digest = review_digest(&proposal.metadata)?;
    if grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.domain != ExecutionDomain::Native
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.expires_at <= Utc::now()
        || grant.revoked
        || grant.remaining_uses != 0
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.resource
            != (CapabilityResource::PdfTables {
                review_digest: digest.clone(),
            })
        || grant.operations != [CapabilityOperation::Read, CapabilityOperation::Create].into()
    {
        return Err(invalid_review());
    }
    let source = {
        let review = review.clone();
        bounded_stream_read(move |_| {
            review.pin_destination(false)?;
            let bytes = Zeroizing::new(review.pin_source()?.read(review.source_bytes()?)?);
            review.pin_source()?;
            Ok(bytes)
        })
        .await?
    };
    let tables = worker::extract(&source).await?;
    let coverage = tables.validate().ok_or_else(changed)?;
    if coverage.table_count() == 0 {
        let message = if coverage.unresolved_pages == 0 {
            "No supported tables were detected in the PDF."
        } else {
            "No tables could be exported. Some pages need manual review."
        };
        return Err(CoreError::ExecutionFailed(message.into()));
    }
    let source_sha256 = tables.source_sha256.clone();
    let workbook = worker::build_workbook(&tables).await?;
    drop((source, tables));

    let (store, task_id, action_id, expiry) = (
        store.clone(),
        proposal.task_id,
        proposal.id,
        grant.expires_at,
    );
    let (result, rollback) = bounded_write(move |cancelled| {
        let destination = review.pin_destination(false)?;
        let sha256 = hash(&workbook);
        let (identity, rollback) = destination.write_verified_new(
            &workbook,
            MAX_WORKBOOK_BYTES as u64,
            cancelled,
            |staged| {
                verify_digest(
                    &review.pin_source()?,
                    review.source_bytes()?,
                    &source_sha256,
                    cancelled,
                )?;
                review.pin_destination(false)?;
                let rollback = RollbackPlan {
                    action_id,
                    operations: vec![RollbackOperation::RemoveGeneratedWorkbook {
                        path: review
                            .destination
                            .to_str()
                            .ok_or_else(invalid_review)?
                            .into(),
                        expected_sha256: sha256.clone(),
                        expected_identity: staged.clone(),
                        parent_identity: review.parent_identity.clone(),
                    }],
                    expires_at: Utc::now() + Duration::hours(24),
                };
                store.save_rollback(task_id, &rollback)?;
                if expiry <= Utc::now() {
                    return Err(CoreError::CapabilityRejected(
                        "Workbook approval expired before publication".into(),
                    ));
                }
                Ok(rollback)
            },
        )?;
        let saved = review.pin_destination(true)?;
        let stamp = ItemStamp::read_pinned(&saved)?;
        if saved.snapshot_identity()?.as_ref() != Some(&identity)
            || stamp.regular_file_bytes() != Some(workbook.len() as u64)
        {
            return Err(changed());
        }
        let result = ResultFile {
            path: review.destination,
            bytes: workbook.len() as u64,
            sha256,
            stamp_sha256: stamp.stamp_digest()?,
            review_digest: digest,
            source_sha256,
            coverage,
        };
        Ok((result, rollback))
    })
    .await?;
    Ok(ExecutionReceipt {
        executor: EXECUTOR.into(),
        summary: result.summary(),
        transient_data: serde_json::to_value(result)?,
        rollback: Some(rollback),
    })
}

pub(crate) async fn observe(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let review = Review::from_proposal(proposal)?;
    let result = receipt_result(proposal, receipt)?;
    bounded_stream_read(move |cancelled| {
        result.verify_file(&review.pin_destination(true)?, cancelled)?;
        Ok(Observation {
            observed_at: Utc::now(),
            provenance: Provenance::external(
                ProvenanceSource::OperatingSystem,
                "workbook_readback",
            ),
            summary: result.summary(),
            evidence: vec![result.evidence()],
        })
    })
    .await
}

impl ResultFile {
    fn evidence(&self) -> Evidence {
        Evidence::PdfTablesExported {
            review_digest: self.review_digest.clone(),
            bytes: self.bytes,
            sha256: self.sha256.clone(),
            stamp_sha256: self.stamp_sha256.clone(),
            source_sha256: self.source_sha256.clone(),
            coverage: self.coverage,
        }
    }
}

fn receipt_result(proposal: &ActionProposal, receipt: &ExecutionReceipt) -> CoreResult<ResultFile> {
    if receipt.executor != EXECUTOR {
        return Err(changed());
    }
    ResultFile::from_result(proposal, &receipt.transient_data)
}

pub(crate) fn verify_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
) -> CoreResult<()> {
    if !matches!(proposal.action, Action::ExportPdfTables { .. }) {
        return Ok(());
    }
    let result = receipt_result(proposal, receipt)?;
    if !matches!(observation.evidence.as_slice(),
        [Evidence::PdfTablesExported { review_digest, sha256, stamp_sha256, source_sha256, bytes, coverage }]
            if review_digest == &result.review_digest && sha256 == &result.sha256
                && stamp_sha256 == &result.stamp_sha256 && source_sha256 == &result.source_sha256
                && *bytes == result.bytes && *coverage == result.coverage)
    {
        return Err(changed());
    }
    Ok(())
}
