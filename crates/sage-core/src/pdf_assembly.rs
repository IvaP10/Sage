//! Publish a PDF only after checking the exact reviewed source order and output.
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use chrono::{Duration, Utc};
use sage_protocol::pdf_merge as merge;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{
    CoreError, CoreResult,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    document_worker_process::pdf_assembly as worker,
    domain::{
        Action, ActionProposal, ExecutionDomain, LocalFileInputs, Provenance, ProvenanceSource,
    },
    execution::{
        ExecutionReceipt, RollbackOperation, RollbackPlan,
        files::PinnedPath,
        io::{bounded_read, bounded_stream_read, bounded_write},
    },
    features::valid_lower_hex_digest,
    finder_selection::FilenameOrder,
    local_item_open::{self, ItemStamp},
    observation::{Evidence, Observation},
    resources::ResourceResolver,
    storage::LocalStore,
};

pub(crate) const IMAGE_REVIEW: &str = "image_pdf_review";
pub(crate) const MERGE_REVIEW: &str = "pdf_merge_review";
pub(crate) const MERGE_TOOL: &str = "merge_pdf_documents";
pub(crate) use worker::MAX_PDF_BYTES;
const MAX_REVIEW_BYTES: usize = 640 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    Images,
    Documents,
}

impl Kind {
    fn inputs(action: &Action) -> CoreResult<(Self, Option<&[PathBuf]>, &PathBuf)> {
        match action {
            Action::ComposeImagePdf {
                images,
                destination,
            } => Ok((Self::Images, images.paths(), destination)),
            Action::MergePdfDocuments {
                documents,
                destination,
            } => Ok((Self::Documents, Some(documents), destination)),
            _ => Err(invalid_review()),
        }
    }

    fn review_key(self) -> &'static str {
        match self {
            Self::Images => IMAGE_REVIEW,
            Self::Documents => MERGE_REVIEW,
        }
    }

    fn executor(self) -> &'static str {
        match self {
            Self::Images => "sage-image-pdf",
            Self::Documents => "sage-pdf-merge",
        }
    }

    fn limits(self) -> (std::ops::RangeInclusive<usize>, u64, u64) {
        match self {
            Self::Images => (
                1..=worker::MAX_IMAGES,
                worker::MAX_IMAGE_BYTES as u64,
                worker::MAX_TOTAL_IMAGE_BYTES as u64,
            ),
            Self::Documents => (
                merge::MIN_DOCUMENTS..=merge::MAX_DOCUMENTS,
                merge::MAX_SOURCE_BYTES as u64,
                merge::MAX_TOTAL_BYTES as u64,
            ),
        }
    }

    fn validate_source(self, path: &Path) -> CoreResult<()> {
        match self {
            Self::Images => validate_image_path(path),
            Self::Documents => validate_path(
                path,
                |ext| ext.eq_ignore_ascii_case("pdf"),
                "Choose an exact local PDF for each source",
            ),
        }
    }

    fn resolve_source(self, resolver: &ResourceResolver, path: &Path) -> CoreResult<PathBuf> {
        match self {
            Self::Images => resolver.prepare_image_pdf_source(path),
            Self::Documents => resolver.prepare_pdf_path(path),
        }
    }
}

pub(crate) fn supports(action: &Action) -> bool {
    Kind::inputs(action).is_ok()
}

#[cfg(all(test, target_os = "macos"))]
#[path = "image_pdf_flow_tests.rs"]
mod flow_tests;

#[cfg(all(test, target_os = "macos"))]
#[path = "pdf_merge_flow_tests.rs"]
mod merge_flow_tests;

fn invalid_review() -> CoreError {
    CoreError::CapabilityRejected(
        "PDF assembly requires the exact reviewed order and output".into(),
    )
}

fn changed() -> CoreError {
    CoreError::VerificationFailed("A reviewed source or the generated PDF changed".into())
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn validate_path(
    path: &Path,
    format: impl FnOnce(&str) -> bool,
    message: &'static str,
) -> CoreResult<()> {
    local_item_open::validate_input(path, None)?;
    if !path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(format)
    {
        return Err(CoreError::InvalidAction(message.into()));
    }
    if let Some(reason) = crate::policy::protected_path_reason(path) {
        return Err(CoreError::PolicyDenied(reason));
    }
    Ok(())
}

fn validate_image_path(path: &Path) -> CoreResult<()> {
    validate_path(
        path,
        |extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "heic" | "heif" | "tif" | "tiff"
            )
        },
        "Choose a local JPEG, PNG, HEIC or TIFF image",
    )
}

fn validate_pdf_path(path: &Path) -> CoreResult<()> {
    validate_path(
        path,
        |ext| ext.eq_ignore_ascii_case("pdf"),
        "Choose a new local PDF path",
    )
}

pub(crate) fn validate(action: &Action) -> CoreResult<()> {
    let (kind, sources, destination) = Kind::inputs(action)?;
    validate_pdf_path(destination)?;
    let Some(sources) = sources else {
        return Ok(());
    };
    validate_paths(kind, sources)
}

fn validate_paths(kind: Kind, sources: &[PathBuf]) -> CoreResult<()> {
    if !kind.limits().0.contains(&sources.len()) {
        return Err(CoreError::InvalidAction(
            match kind {
                Kind::Images => "Choose from 1 to 64 ordered images",
                Kind::Documents => "Choose from 2 to 32 ordered PDFs",
            }
            .into(),
        ));
    }
    for source in sources {
        kind.validate_source(source)?;
    }
    Ok(())
}

fn valid_parent_identity(identity: &str) -> bool {
    identity.len() <= 128
        && identity.split_once(':').is_some_and(|(device, inode)| {
            device.parse::<u64>().is_ok() && inode.parse::<u64>().is_ok_and(|number| number != 0)
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewedSource {
    pub path: PathBuf,
    pub stamp: ItemStamp,
    parent_identity: String,
}

impl ReviewedSource {
    fn inspect(kind: Kind, path: PathBuf) -> CoreResult<Self> {
        kind.validate_source(&path)?;
        let pinned = PinnedPath::open(&path)?;
        let stamp = ItemStamp::read_pinned(&pinned)?;
        let parent_identity = pinned.parent_identity()?;
        let image = Self {
            path,
            stamp,
            parent_identity,
        };
        image.bytes(kind)?;
        Ok(image)
    }

    fn bytes(&self, kind: Kind) -> CoreResult<u64> {
        self.stamp
            .regular_file_bytes()
            .filter(|bytes| (1..=kind.limits().1).contains(bytes))
            .ok_or_else(|| {
                CoreError::InvalidAction(
                    "Each source must be a regular file between 1 byte and 20 MiB".into(),
                )
            })
    }

    fn pin(&self) -> CoreResult<PinnedPath> {
        let pinned = PinnedPath::open(&self.path)?;
        if pinned.parent_identity()? != self.parent_identity
            || ItemStamp::read_pinned(&pinned)? != self.stamp
        {
            return Err(changed());
        }
        Ok(pinned)
    }

    fn capture(&self, kind: Kind, cancelled: &AtomicBool) -> CoreResult<Zeroizing<Vec<u8>>> {
        check_cancelled(cancelled)?;
        let bytes = self.bytes(kind)?;
        let pinned = self.pin()?;
        let mut result = Zeroizing::new(Vec::with_capacity(bytes as usize));
        read_exact_file(&pinned, bytes, cancelled, |chunk| {
            result.extend_from_slice(chunk)
        })?;
        if ItemStamp::read_pinned(&pinned)? != self.stamp {
            return Err(changed());
        }
        Ok(result)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    // Keep previously persisted image reviews readable.
    #[serde(rename = "images")]
    pub sources: Vec<ReviewedSource>,
    pub destination: PathBuf,
    pub parent_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) finder_order: Option<FilenameOrder>,
}

impl Review {
    pub(crate) fn from_proposal(proposal: &ActionProposal) -> CoreResult<Self> {
        validate(&proposal.action)?;
        let (kind, sources, destination) = Kind::inputs(&proposal.action)?;
        let review: Self = serde_json::from_str(encoded(kind, &proposal.metadata)?)?;
        let sources = sources.ok_or_else(invalid_review)?;
        if review.destination.as_os_str() != destination.as_os_str()
            || review.destination.to_str() != Some(proposal.target_resource.as_str())
            || !valid_parent_identity(&review.parent_identity)
            || review.sources.len() != sources.len()
            || !review
                .sources
                .iter()
                .zip(sources)
                .all(|(reviewed, proposed)| {
                    reviewed.path.as_os_str() == proposed.as_os_str()
                        && valid_parent_identity(&reviewed.parent_identity)
                })
        {
            return Err(invalid_review());
        }
        validate_budget(kind, &review.sources)?;
        if let Some(order) = review.finder_order
            && (kind != Kind::Images
                || !review
                    .sources
                    .windows(2)
                    .all(|pair| order.compare(&pair[0].path, &pair[1].path).is_lt()))
        {
            return Err(invalid_review());
        }
        Ok(review)
    }

    fn pin_destination(&self) -> CoreResult<PinnedPath> {
        let pinned = PinnedPath::open(&self.destination)?;
        if pinned.parent_identity()? != self.parent_identity || pinned.exists() {
            return Err(CoreError::ApprovalRejected(
                "The PDF destination must still be absent in the reviewed folder".into(),
            ));
        }
        Ok(pinned)
    }

    fn pin_output(&self) -> CoreResult<PinnedPath> {
        let pinned = PinnedPath::open(&self.destination)?;
        if pinned.parent_identity()? != self.parent_identity || !pinned.exists() {
            return Err(changed());
        }
        Ok(pinned)
    }
}

fn encoded(kind: Kind, metadata: &BTreeMap<String, String>) -> CoreResult<&str> {
    metadata
        .get(kind.review_key())
        .map(String::as_str)
        .filter(|value| !value.is_empty() && value.len() <= MAX_REVIEW_BYTES)
        .ok_or_else(invalid_review)
}

pub(crate) fn review_digest(
    action: &Action,
    metadata: &BTreeMap<String, String>,
) -> CoreResult<String> {
    let (kind, _, _) = Kind::inputs(action)?;
    Ok(hash(encoded(kind, metadata)?.as_bytes()))
}

async fn resolve(resolver: &ResourceResolver, action: &Action) -> CoreResult<Review> {
    validate(action)?;
    let (kind, sources, destination) = Kind::inputs(action)?;
    let sources = sources.ok_or_else(invalid_review)?.to_vec();
    let (resolver, destination) = (resolver.clone(), destination.clone());
    bounded_read(move |cancelled| {
        let destination = resolver.prepare_new_pdf_path(&destination)?;
        validate_pdf_path(&destination)?;
        let pinned = PinnedPath::open(&destination)?;
        if pinned.exists() {
            return Err(CoreError::ApprovalRejected(
                "Choose a new name for the output PDF".into(),
            ));
        }
        let parent_identity = pinned.parent_identity()?;
        let sources = inspect_sources(kind, &resolver, &sources, cancelled)?;
        Ok(Review {
            sources,
            destination,
            parent_identity,
            finder_order: None,
        })
    })
    .await
}

pub(crate) async fn prepare(
    resolver: &ResourceResolver,
    proposal: &mut ActionProposal,
) -> CoreResult<()> {
    prepare_ordered(resolver, proposal, None).await
}

pub(crate) async fn prepare_ordered(
    resolver: &ResourceResolver,
    proposal: &mut ActionProposal,
    finder: Option<(FilenameOrder, String)>,
) -> CoreResult<()> {
    let mut review = resolve(resolver, &proposal.action).await?;
    let (kind, _, _) = Kind::inputs(&proposal.action)?;
    if let Some((order, expected_images_digest)) = finder {
        if kind != Kind::Images || images_digest(&review.sources)? != expected_images_digest {
            return Err(changed());
        }
        review.finder_order = Some(order);
    }
    let serialized = serde_json::to_string(&review)?;
    if serialized.len() > MAX_REVIEW_BYTES {
        return Err(invalid_review());
    }
    let paths = review
        .sources
        .iter()
        .map(|source| source.path.clone())
        .collect();
    let destination = review.destination.clone();
    proposal.action = match kind {
        Kind::Images => Action::ComposeImagePdf {
            images: LocalFileInputs::Paths(paths),
            destination,
        },
        Kind::Documents => Action::MergePdfDocuments {
            documents: paths,
            destination,
        },
    };
    proposal.target_resource = review
        .destination
        .to_str()
        .ok_or_else(invalid_review)?
        .into();
    proposal
        .metadata
        .insert(kind.review_key().into(), serialized);
    Ok(())
}

pub(crate) fn images_digest(images: &[ReviewedSource]) -> CoreResult<String> {
    Ok(hash(&serde_json::to_vec(images)?))
}

fn validate_budget(kind: Kind, sources: &[ReviewedSource]) -> CoreResult<()> {
    let mut total = 0u64;
    for source in sources {
        total += source.bytes(kind)?;
        if total > kind.limits().2 {
            return Err(CoreError::InvalidAction(
                "The ordered sources together exceed 64 MiB".into(),
            ));
        }
    }
    Ok(())
}

fn inspect_sources(
    kind: Kind,
    resolver: &ResourceResolver,
    paths: &[PathBuf],
    cancelled: &AtomicBool,
) -> CoreResult<Vec<ReviewedSource>> {
    validate_paths(kind, paths)?;
    let sources = paths
        .iter()
        .map(|path| {
            check_cancelled(cancelled)?;
            ReviewedSource::inspect(kind, kind.resolve_source(resolver, path)?)
        })
        .collect::<CoreResult<Vec<_>>>()?;
    validate_budget(kind, &sources)?;
    Ok(sources)
}

pub(crate) async fn inspect_selection(
    resolver: &ResourceResolver,
    paths: Vec<PathBuf>,
) -> CoreResult<Vec<ReviewedSource>> {
    let resolver = resolver.clone();
    bounded_read(move |cancelled| inspect_sources(Kind::Images, &resolver, &paths, cancelled)).await
}

pub(crate) async fn refresh(
    resolver: &ResourceResolver,
    proposal: &ActionProposal,
) -> CoreResult<()> {
    let expected = Review::from_proposal(proposal)?;
    let mut current = resolve(resolver, &proposal.action).await?;
    current.finder_order = expected.finder_order;
    if current != expected {
        return Err(changed());
    }
    Ok(())
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    use std::fmt::Write;

    let review = Review::from_proposal(proposal)?;
    let (kind, _, _) = Kind::inputs(&proposal.action)?;
    let label = match kind {
        Kind::Images => "Images in page order",
        Kind::Documents => "Source PDFs in order",
    };
    let mut result = format!("Create {}\n{label}", review.destination.display());
    if let Some(order) = review.finder_order {
        let _ = write!(result, "\n{}", order.description());
    }
    for (index, source) in review.sources.iter().enumerate() {
        let _ = write!(result, "\n{}. {}", index + 1, source.path.display());
    }
    Ok(result)
}

fn check_cancelled(cancelled: &AtomicBool) -> CoreResult<()> {
    if cancelled.load(Ordering::Acquire) {
        return Err(CoreError::Cancelled);
    }
    Ok(())
}

fn read_exact_file(
    pinned: &PinnedPath,
    bytes: u64,
    cancelled: &AtomicBool,
    mut consume: impl FnMut(&[u8]),
) -> CoreResult<()> {
    let mut source = pinned.bounded_read_handle(bytes)?.take(bytes + 1);
    let mut chunk = Zeroizing::new([0_u8; 64 * 1024]);
    let mut read = 0u64;
    loop {
        check_cancelled(cancelled)?;
        let count = source.read(&mut *chunk)?;
        if count == 0 {
            break;
        }
        read += count as u64;
        if read > bytes {
            return Err(changed());
        }
        consume(&chunk[..count]);
    }
    if read != bytes {
        return Err(changed());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VerifiedPdf {
    pub(crate) path: PathBuf,
    pub(crate) bytes: u64,
    pub(crate) stamp_sha256: String,
    pub(crate) review_digest: String,
    pub(crate) sha256: String,
    pub(crate) page_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_page_counts: Option<Vec<u32>>,
}

impl VerifiedPdf {
    pub(crate) fn from_verified(proposal: &ActionProposal, output: &Value) -> CoreResult<Self> {
        let review = Review::from_proposal(proposal)?;
        let (kind, _, _) = Kind::inputs(&proposal.action)?;
        let result: Self = serde_json::from_value(output.clone())?;
        result.validate()?;
        let source_count = match (kind, &result.source_page_counts) {
            (Kind::Images, None) => result.page_count as usize,
            (Kind::Documents, Some(counts)) => counts.len(),
            _ => return Err(changed()),
        };
        if result.path.as_os_str() != review.destination.as_os_str()
            || source_count != review.sources.len()
            || result.review_digest != review_digest(&proposal.action, &proposal.metadata)?
        {
            return Err(changed());
        }
        Ok(result)
    }

    pub(crate) fn validate(&self) -> CoreResult<()> {
        validate_pdf_path(&self.path)?;
        let valid_pages = match &self.source_page_counts {
            None => (1..=worker::MAX_IMAGES as u32).contains(&self.page_count),
            Some(counts) => merge::verified_page_count(counts) == Some(self.page_count),
        };
        if !valid_pages
            || !(1..=MAX_PDF_BYTES as u64).contains(&self.bytes)
            || [&self.review_digest, &self.sha256, &self.stamp_sha256]
                .into_iter()
                .any(|digest| !valid_lower_hex_digest(digest))
        {
            return Err(changed());
        }
        Ok(())
    }

    pub(crate) fn verify_current(&self, cancelled: &AtomicBool) -> CoreResult<()> {
        let pinned = PinnedPath::open(&self.path)?;
        self.verify_file(&pinned, cancelled)
    }

    pub(crate) fn check_stamp(&self, stamp: &ItemStamp) -> CoreResult<()> {
        if stamp.regular_file_bytes() != Some(self.bytes)
            || stamp.stamp_digest()? != self.stamp_sha256
        {
            return Err(changed());
        }
        Ok(())
    }

    fn verify_file(&self, pinned: &PinnedPath, cancelled: &AtomicBool) -> CoreResult<()> {
        self.check_stamp(&ItemStamp::read_pinned(pinned)?)?;
        let (digest, size) =
            pinned.digest_with_size_until(self.bytes, || cancelled.load(Ordering::Acquire))?;
        self.check_stamp(&ItemStamp::read_pinned(pinned)?)?;
        if digest != self.sha256 || size != self.bytes {
            return Err(changed());
        }
        Ok(())
    }

    fn evidence(&self) -> Evidence {
        if let Some(counts) = &self.source_page_counts {
            return Evidence::PdfMerged {
                review_digest: self.review_digest.clone(),
                sha256: self.sha256.clone(),
                stamp_sha256: self.stamp_sha256.clone(),
                bytes: self.bytes,
                source_page_counts: counts.clone(),
            };
        }
        Evidence::ImagePdfCreated {
            review_digest: self.review_digest.clone(),
            sha256: self.sha256.clone(),
            stamp_sha256: self.stamp_sha256.clone(),
            bytes: self.bytes,
            page_count: self.page_count,
        }
    }
}

pub(crate) async fn execute(
    store: &LocalStore,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    let review = Review::from_proposal(proposal)?;
    let (kind, _, _) = Kind::inputs(&proposal.action)?;
    let digest = review_digest(&proposal.action, &proposal.metadata)?;
    let resource = match kind {
        Kind::Images => CapabilityResource::ImagePdf {
            review_digest: digest.clone(),
        },
        Kind::Documents => CapabilityResource::PdfMerge {
            review_digest: digest.clone(),
        },
    };
    if grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.domain != ExecutionDomain::Native
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.expires_at <= Utc::now()
        || grant.revoked
        || grant.remaining_uses != 0
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.resource != resource
        || grant.operations != [CapabilityOperation::Read, CapabilityOperation::Create].into()
    {
        return Err(invalid_review());
    }

    let (sources, source_hashes) = {
        let review = review.clone();
        bounded_stream_read(move |cancelled| {
            review.pin_destination()?;
            let sources = review
                .sources
                .iter()
                .map(|source| source.capture(kind, cancelled))
                .collect::<CoreResult<Vec<_>>>()?;
            let hashes = (kind == Kind::Documents).then(|| {
                sources
                    .iter()
                    .map(|source| hash(source))
                    .collect::<Vec<_>>()
            });
            Ok((sources, hashes))
        })
        .await?
    };
    let (pdf, pages, source_page_counts) = match kind {
        Kind::Images => {
            let pdf = worker::compose(&sources).await?;
            let pages = worker::verify(&sources, &pdf).await?;
            (pdf, pages, None)
        }
        Kind::Documents => {
            let pdf = worker::merge(&sources).await?;
            let counts = worker::verify_merge(&sources, &pdf).await?;
            let pages = merge::verified_page_count(&counts).ok_or_else(changed)?;
            (pdf, pages, Some(counts))
        }
    };
    drop(sources);

    let (store, task_id, action_id, expiry) = (
        store.clone(),
        proposal.task_id,
        proposal.id,
        grant.expires_at,
    );
    let (output, rollback) = bounded_write(move |cancelled| {
        check_cancelled(cancelled)?;
        let destination = review.pin_destination()?;
        let bytes = pdf.len() as u64;
        let sha256 = hash(&pdf);
        let (created, rollback) =
            destination.write_verified_new(&pdf, MAX_PDF_BYTES as u64, cancelled, |identity| {
                if expiry <= Utc::now() {
                    return Err(CoreError::CapabilityRejected(
                        "The PDF approval expired before publication".into(),
                    ));
                }
                for (index, source) in review.sources.iter().enumerate() {
                    check_cancelled(cancelled)?;
                    let pinned = source.pin()?;
                    if let Some(hashes) = &source_hashes {
                        let bytes = source.bytes(kind)?;
                        let (digest, size) = pinned
                            .digest_with_size_until(bytes, || cancelled.load(Ordering::Acquire))?;
                        if digest != hashes[index]
                            || size != bytes
                            || ItemStamp::read_pinned(&pinned)? != source.stamp
                        {
                            return Err(changed());
                        }
                    }
                }
                review.pin_destination()?;
                check_cancelled(cancelled)?;
                let rollback = RollbackPlan {
                    action_id,
                    operations: vec![RollbackOperation::RemoveGeneratedPdf {
                        path: review
                            .destination
                            .to_str()
                            .ok_or_else(invalid_review)?
                            .into(),
                        expected_sha256: sha256.clone(),
                        expected_identity: identity.clone(),
                        parent_identity: review.parent_identity.clone(),
                    }],
                    expires_at: Utc::now() + Duration::hours(24),
                };
                store.save_rollback(task_id, &rollback)?;
                if expiry <= Utc::now() {
                    return Err(CoreError::CapabilityRejected(
                        "The PDF approval expired before publication".into(),
                    ));
                }
                Ok(rollback)
            })?;
        let fresh = review.pin_output()?;
        let stamp = ItemStamp::read_pinned(&fresh)?;
        if fresh.snapshot_identity()?.as_ref() != Some(&created)
            || stamp.regular_file_bytes() != Some(bytes)
        {
            return Err(changed());
        }
        Ok((
            VerifiedPdf {
                path: review.destination,
                bytes,
                stamp_sha256: stamp.stamp_digest()?,
                review_digest: digest,
                sha256,
                page_count: pages,
                source_page_counts,
            },
            rollback,
        ))
    })
    .await?;

    Ok(ExecutionReceipt {
        executor: kind.executor().into(),
        summary: match kind {
            Kind::Images => format!("Created and checked {} PDF pages", output.page_count),
            Kind::Documents => format!(
                "Merged {} PDFs and verified {} pages in order",
                output.source_page_counts.as_ref().map_or(0, Vec::len),
                output.page_count
            ),
        },
        transient_data: serde_json::to_value(output)?,
        rollback: Some(rollback),
    })
}

fn receipt_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<VerifiedPdf> {
    let (kind, _, _) = Kind::inputs(&proposal.action)?;
    if receipt.executor != kind.executor() {
        return Err(changed());
    }
    VerifiedPdf::from_verified(proposal, &receipt.transient_data)
}

pub(crate) async fn observe(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let review = Review::from_proposal(proposal)?;
    let output = receipt_output(proposal, receipt)?;
    let (kind, _, _) = Kind::inputs(&proposal.action)?;
    bounded_stream_read(move |cancelled| {
        check_cancelled(cancelled)?;
        let pinned = review.pin_output()?;
        output.verify_file(&pinned, cancelled)?;
        output.check_stamp(&ItemStamp::read_pinned(&review.pin_output()?)?)?;
        Ok(Observation {
            observed_at: Utc::now(),
            provenance: Provenance::external(
                ProvenanceSource::OperatingSystem,
                match kind {
                    Kind::Images => "image_pdf_readback",
                    Kind::Documents => "pdf_merge_readback",
                },
            ),
            summary: format!(
                "Verified the saved PDF with {} ordered pages",
                output.page_count
            ),
            evidence: vec![output.evidence()],
        })
    })
    .await
}

pub(crate) fn verify_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
) -> CoreResult<()> {
    if !supports(&proposal.action) {
        return Ok(());
    }
    let output = receipt_output(proposal, receipt)?;
    let fields_match =
        |review_digest: &String, sha256: &String, stamp_sha256: &String, bytes: &u64| {
            review_digest == &output.review_digest
                && sha256 == &output.sha256
                && stamp_sha256 == &output.stamp_sha256
                && *bytes == output.bytes
        };
    let matched = match observation.evidence.as_slice() {
        [
            Evidence::ImagePdfCreated {
                review_digest,
                sha256,
                stamp_sha256,
                bytes,
                page_count,
            },
        ] => {
            output.source_page_counts.is_none()
                && fields_match(review_digest, sha256, stamp_sha256, bytes)
                && *page_count == output.page_count
        }
        [
            Evidence::PdfMerged {
                review_digest,
                sha256,
                stamp_sha256,
                bytes,
                source_page_counts,
            },
        ] => {
            fields_match(review_digest, sha256, stamp_sha256, bytes)
                && output.source_page_counts.as_ref() == Some(source_page_counts)
        }
        _ => false,
    };
    if !matched {
        return Err(changed());
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;

    use serde_json::json;
    use tempfile::tempdir;
    use uuid::Uuid;

    use super::*;
    use crate::domain::ExpectedOutcome;

    fn input(directory: &Path) -> ActionProposal {
        let first = directory.join("submitted first.jpg");
        let second = directory.join("submitted second.png");
        fs::write(&first, b"simulated first image").unwrap();
        fs::write(&second, b"simulated second image").unwrap();
        let destination = directory.join("album.pdf");
        ActionProposal {
            id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            action: Action::ComposeImagePdf {
                images: vec![second, first].into(),
                destination,
            },
            target_resource: String::new(),
            expected_outcome: ExpectedOutcome::UserAnswered,
            provenance: Provenance::model(vec![]),
            metadata: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn review_preserves_order_and_fences_replaced_inputs_and_the_destination() {
        let work = tempdir().unwrap();
        let directory = work.path().canonicalize().unwrap();
        let resolver = ResourceResolver::new(Vec::new()).unwrap();
        let mut proposal = input(&directory);
        prepare(&resolver, &mut proposal).await.unwrap();
        let review = Review::from_proposal(&proposal).unwrap();
        assert_eq!(
            review.sources[0].path,
            directory.join("submitted second.png")
        );
        assert_eq!(
            review.sources[1].path,
            directory.join("submitted first.jpg")
        );
        assert!(preview(&proposal).unwrap().contains("1. "));
        assert!(!review.destination.exists());
        refresh(&resolver, &proposal).await.unwrap();

        let mut reordered = proposal.clone();
        let Action::ComposeImagePdf {
            images: LocalFileInputs::Paths(images),
            ..
        } = &mut reordered.action
        else {
            unreachable!();
        };
        images.reverse();
        assert!(Review::from_proposal(&reordered).is_err());
        fs::write(&review.destination, b"existing file").unwrap();
        assert!(refresh(&resolver, &proposal).await.is_err());
        assert_eq!(fs::read(&review.destination).unwrap(), b"existing file");

        fs::remove_file(&review.destination).unwrap();
        let replacement = directory.join("replacement.png");
        fs::write(&replacement, b"simulated second image").unwrap();
        fs::rename(replacement, &review.sources[0].path).unwrap();
        assert!(refresh(&resolver, &proposal).await.is_err());
        assert!(
            review.sources[0]
                .capture(Kind::Images, &AtomicBool::new(false))
                .is_err()
        );
    }

    #[tokio::test]
    async fn independent_readback_rejects_a_changed_receipt_or_same_bytes_at_a_new_inode() {
        let work = tempdir().unwrap();
        let directory = work.path().canonicalize().unwrap();
        let mut proposal = input(&directory);
        prepare(&ResourceResolver::new(Vec::new()).unwrap(), &mut proposal)
            .await
            .unwrap();
        let review = Review::from_proposal(&proposal).unwrap();
        // This fixture exercises publication evidence only. The worker tests
        // independently prove raster, page count and order.
        let bytes = b"Simulated verified PDF bytes";
        fs::write(&review.destination, bytes).unwrap();
        let output = VerifiedPdf {
            path: review.destination.clone(),
            bytes: bytes.len() as u64,
            stamp_sha256: ItemStamp::read_pinned(&review.pin_output().unwrap())
                .unwrap()
                .stamp_digest()
                .unwrap(),
            review_digest: review_digest(&proposal.action, &proposal.metadata).unwrap(),
            sha256: hash(bytes),
            page_count: 2,
            source_page_counts: None,
        };
        let mut receipt = ExecutionReceipt {
            executor: Kind::Images.executor().into(),
            summary: "Fixture".into(),
            transient_data: serde_json::to_value(output).unwrap(),
            rollback: None,
        };
        let observed = observe(&proposal, &receipt).await.unwrap();
        verify_output(&proposal, &receipt, &observed).unwrap();
        receipt.transient_data["page_count"] = json!(3);
        assert!(verify_output(&proposal, &receipt, &observed).is_err());
        receipt.transient_data["page_count"] = json!(2);
        let replacement = directory.join("same bytes.pdf");
        fs::write(&replacement, bytes).unwrap();
        fs::rename(replacement, &review.destination).unwrap();
        assert!(observe(&proposal, &receipt).await.is_err());
    }
}
