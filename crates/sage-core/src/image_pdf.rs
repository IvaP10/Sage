//! Compose a reviewed sequence of local images and publish only a verified PDF.
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{
    CoreError, CoreResult,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    document_worker_process::image_pdf as worker,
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

pub(crate) const REVIEW: &str = "image_pdf_review";
pub(crate) use worker::MAX_PDF_BYTES;
const EXECUTOR: &str = "sage-image-pdf";
const MAX_REVIEW_BYTES: usize = 640 * 1024;

#[cfg(all(test, target_os = "macos"))]
#[path = "image_pdf_flow_tests.rs"]
mod flow_tests;

fn invalid_review() -> CoreError {
    CoreError::CapabilityRejected(
        "PDF assembly requires the exact reviewed order and output".into(),
    )
}

fn changed() -> CoreError {
    CoreError::VerificationFailed("A reviewed image or the generated PDF changed".into())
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
    let Action::ComposeImagePdf {
        images,
        destination,
    } = action
    else {
        return Err(invalid_review());
    };
    validate_pdf_path(destination)?;
    let Some(images) = images.paths() else {
        return Ok(());
    };
    validate_paths(images)
}

fn validate_paths(images: &[PathBuf]) -> CoreResult<()> {
    if !(1..=worker::MAX_IMAGES).contains(&images.len()) {
        return Err(CoreError::InvalidAction(
            "Choose from 1 to 64 ordered images".into(),
        ));
    }
    for image in images {
        validate_image_path(image)?;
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
pub struct ReviewedImage {
    pub path: PathBuf,
    pub stamp: ItemStamp,
    parent_identity: String,
}

impl ReviewedImage {
    fn inspect(path: PathBuf) -> CoreResult<Self> {
        validate_image_path(&path)?;
        let pinned = PinnedPath::open(&path)?;
        let stamp = ItemStamp::read_pinned(&pinned)?;
        let parent_identity = pinned.parent_identity()?;
        let image = Self {
            path,
            stamp,
            parent_identity,
        };
        image.bytes()?;
        Ok(image)
    }

    fn bytes(&self) -> CoreResult<u64> {
        self.stamp
            .regular_file_bytes()
            .filter(|bytes| (1..=worker::MAX_IMAGE_BYTES as u64).contains(bytes))
            .ok_or_else(|| {
                CoreError::InvalidAction(
                    "Each image must be a regular file between 1 byte and 20 MiB".into(),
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

    fn capture(&self, cancelled: &AtomicBool) -> CoreResult<Zeroizing<Vec<u8>>> {
        check_cancelled(cancelled)?;
        let bytes = self.bytes()?;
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
    pub images: Vec<ReviewedImage>,
    pub destination: PathBuf,
    pub parent_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) finder_order: Option<FilenameOrder>,
}

impl Review {
    pub(crate) fn from_proposal(proposal: &ActionProposal) -> CoreResult<Self> {
        validate(&proposal.action)?;
        let Action::ComposeImagePdf {
            images,
            destination,
        } = &proposal.action
        else {
            unreachable!();
        };
        let review: Self = serde_json::from_str(encoded(&proposal.metadata)?)?;
        let images = images.paths().ok_or_else(invalid_review)?;
        if review.destination.as_os_str() != destination.as_os_str()
            || review.destination.to_str() != Some(proposal.target_resource.as_str())
            || !valid_parent_identity(&review.parent_identity)
            || review.images.len() != images.len()
            || !review
                .images
                .iter()
                .zip(images)
                .all(|(reviewed, proposed)| {
                    reviewed.path.as_os_str() == proposed.as_os_str()
                        && valid_parent_identity(&reviewed.parent_identity)
                })
        {
            return Err(invalid_review());
        }
        validate_image_budget(&review.images)?;
        if let Some(order) = review.finder_order
            && !review
                .images
                .windows(2)
                .all(|pair| order.compare(&pair[0].path, &pair[1].path).is_lt())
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

fn encoded(metadata: &BTreeMap<String, String>) -> CoreResult<&str> {
    metadata
        .get(REVIEW)
        .map(String::as_str)
        .filter(|value| !value.is_empty() && value.len() <= MAX_REVIEW_BYTES)
        .ok_or_else(invalid_review)
}

pub(crate) fn review_digest(metadata: &BTreeMap<String, String>) -> CoreResult<String> {
    Ok(hash(encoded(metadata)?.as_bytes()))
}

async fn resolve(resolver: &ResourceResolver, action: &Action) -> CoreResult<Review> {
    validate(action)?;
    let Action::ComposeImagePdf {
        images,
        destination,
    } = action
    else {
        unreachable!();
    };
    let images = images.paths().ok_or_else(invalid_review)?.to_vec();
    let (resolver, destination) = (resolver.clone(), destination.clone());
    bounded_read(move |cancelled| {
        let destination = resolver.prepare_image_pdf_destination(&destination)?;
        validate_pdf_path(&destination)?;
        let pinned = PinnedPath::open(&destination)?;
        if pinned.exists() {
            return Err(CoreError::ApprovalRejected(
                "Choose a new name for the output PDF".into(),
            ));
        }
        let parent_identity = pinned.parent_identity()?;
        let images = inspect_images(&resolver, &images, cancelled)?;
        Ok(Review {
            images,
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
    if let Some((order, expected_images_digest)) = finder {
        if images_digest(&review.images)? != expected_images_digest {
            return Err(changed());
        }
        review.finder_order = Some(order);
    }
    let serialized = serde_json::to_string(&review)?;
    if serialized.len() > MAX_REVIEW_BYTES {
        return Err(invalid_review());
    }
    proposal.action = Action::ComposeImagePdf {
        images: LocalFileInputs::Paths(
            review
                .images
                .iter()
                .map(|image| image.path.clone())
                .collect(),
        ),
        destination: review.destination.clone(),
    };
    proposal.target_resource = review
        .destination
        .to_str()
        .ok_or_else(invalid_review)?
        .into();
    proposal.metadata.insert(REVIEW.into(), serialized);
    Ok(())
}

pub(crate) fn images_digest(images: &[ReviewedImage]) -> CoreResult<String> {
    Ok(hash(&serde_json::to_vec(images)?))
}

fn validate_image_budget(images: &[ReviewedImage]) -> CoreResult<()> {
    let mut total = 0u64;
    for image in images {
        total += image.bytes()?;
        if total > worker::MAX_TOTAL_IMAGE_BYTES as u64 {
            return Err(CoreError::InvalidAction(
                "The ordered images together exceed 64 MiB".into(),
            ));
        }
    }
    Ok(())
}

fn inspect_images(
    resolver: &ResourceResolver,
    paths: &[PathBuf],
    cancelled: &AtomicBool,
) -> CoreResult<Vec<ReviewedImage>> {
    validate_paths(paths)?;
    let images = paths
        .iter()
        .map(|path| {
            check_cancelled(cancelled)?;
            ReviewedImage::inspect(resolver.prepare_image_pdf_source(path)?)
        })
        .collect::<CoreResult<Vec<_>>>()?;
    validate_image_budget(&images)?;
    Ok(images)
}

pub(crate) async fn inspect_selection(
    resolver: &ResourceResolver,
    paths: Vec<PathBuf>,
) -> CoreResult<Vec<ReviewedImage>> {
    let resolver = resolver.clone();
    bounded_read(move |cancelled| inspect_images(&resolver, &paths, cancelled)).await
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
    let mut result = format!(
        "Create {}\nImages in page order",
        review.destination.display()
    );
    if let Some(order) = review.finder_order {
        let _ = write!(result, "\n{}", order.description());
    }
    for (index, image) in review.images.iter().enumerate() {
        let _ = write!(result, "\n{}. {}", index + 1, image.path.display());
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
    let mut source = pinned.native_transfer_handle(bytes)?.take(bytes + 1);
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
pub(crate) struct VerifiedImagePdf {
    pub(crate) path: PathBuf,
    pub(crate) bytes: u64,
    pub(crate) stamp_sha256: String,
    pub(crate) review_digest: String,
    pub(crate) sha256: String,
    pub(crate) page_count: u32,
}

impl VerifiedImagePdf {
    pub(crate) fn from_verified(proposal: &ActionProposal, output: &Value) -> CoreResult<Self> {
        let review = Review::from_proposal(proposal)?;
        let result: Self = serde_json::from_value(output.clone())?;
        if result.path.as_os_str() != review.destination.as_os_str()
            || result.page_count as usize != review.images.len()
            || result.review_digest != review_digest(&proposal.metadata)?
            || !(1..=MAX_PDF_BYTES as u64).contains(&result.bytes)
            || !valid_lower_hex_digest(&result.stamp_sha256)
            || !valid_lower_hex_digest(&result.sha256)
        {
            return Err(changed());
        }
        Ok(result)
    }

    pub(crate) fn fresh_stamp(&self) -> CoreResult<ItemStamp> {
        self.check_stamp(&PinnedPath::open(&self.path)?)
    }

    fn check_stamp(&self, pinned: &PinnedPath) -> CoreResult<ItemStamp> {
        let stamp = ItemStamp::read_pinned(pinned)?;
        if stamp.regular_file_bytes() != Some(self.bytes)
            || stamp.stamp_digest()? != self.stamp_sha256
        {
            return Err(changed());
        }
        Ok(stamp)
    }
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
            != (CapabilityResource::ImagePdf {
                review_digest: digest.clone(),
            })
        || grant.operations != [CapabilityOperation::Read, CapabilityOperation::Create].into()
    {
        return Err(invalid_review());
    }

    let images = {
        let review = review.clone();
        bounded_stream_read(move |cancelled| {
            review.pin_destination()?;
            review
                .images
                .iter()
                .map(|image| image.capture(cancelled))
                .collect::<CoreResult<Vec<_>>>()
        })
        .await?
    };
    let pdf = worker::compose(&images).await?;
    let pages = worker::verify(&images, &pdf).await?;
    if pages as usize != review.images.len() {
        return Err(CoreError::VerificationFailed(
            "The assembled PDF did not preserve the reviewed images in order".into(),
        ));
    }
    drop(images);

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
                for image in &review.images {
                    check_cancelled(cancelled)?;
                    image.pin()?;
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
            VerifiedImagePdf {
                path: review.destination,
                bytes,
                stamp_sha256: stamp.stamp_digest()?,
                review_digest: digest,
                sha256,
                page_count: pages,
            },
            rollback,
        ))
    })
    .await?;

    Ok(ExecutionReceipt {
        executor: EXECUTOR.into(),
        summary: format!("Created and checked {} PDF pages", output.page_count),
        transient_data: serde_json::to_value(output)?,
        rollback: Some(rollback),
    })
}

fn receipt_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<VerifiedImagePdf> {
    if receipt.executor != EXECUTOR {
        return Err(changed());
    }
    VerifiedImagePdf::from_verified(proposal, &receipt.transient_data)
}

pub(crate) async fn observe(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let review = Review::from_proposal(proposal)?;
    let output = receipt_output(proposal, receipt)?;
    bounded_stream_read(move |cancelled| {
        check_cancelled(cancelled)?;
        let pinned = review.pin_output()?;
        output.check_stamp(&pinned)?;
        let mut digest = Sha256::new();
        read_exact_file(&pinned, output.bytes, cancelled, |chunk| {
            digest.update(chunk)
        })?;
        output.check_stamp(&review.pin_output()?)?;
        let digest = format!("{:x}", digest.finalize());
        if digest != output.sha256 {
            return Err(changed());
        }
        Ok(Observation {
            observed_at: Utc::now(),
            provenance: Provenance::external(
                ProvenanceSource::OperatingSystem,
                "image_pdf_readback",
            ),
            summary: format!(
                "Verified the saved PDF with {} ordered pages",
                output.page_count
            ),
            evidence: vec![Evidence::ImagePdfCreated {
                review_digest: output.review_digest,
                sha256: digest,
                stamp_sha256: output.stamp_sha256,
                bytes: output.bytes,
                page_count: output.page_count,
            }],
        })
    })
    .await
}

pub(crate) fn verify_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
) -> CoreResult<()> {
    if !matches!(proposal.action, Action::ComposeImagePdf { .. }) {
        return Ok(());
    }
    let output = receipt_output(proposal, receipt)?;
    if !matches!(observation.evidence.as_slice(),
        [Evidence::ImagePdfCreated { review_digest, sha256, stamp_sha256, bytes, page_count }]
            if review_digest == &output.review_digest && sha256 == &output.sha256
                && stamp_sha256 == &output.stamp_sha256 && *bytes == output.bytes && *page_count == output.page_count)
    {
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
            review.images[0].path,
            directory.join("submitted second.png")
        );
        assert_eq!(review.images[1].path, directory.join("submitted first.jpg"));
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
        fs::rename(replacement, &review.images[0].path).unwrap();
        assert!(refresh(&resolver, &proposal).await.is_err());
        assert!(review.images[0].capture(&AtomicBool::new(false)).is_err());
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
        let output = VerifiedImagePdf {
            path: review.destination.clone(),
            bytes: bytes.len() as u64,
            stamp_sha256: ItemStamp::read_pinned(&review.pin_output().unwrap())
                .unwrap()
                .stamp_digest()
                .unwrap(),
            review_digest: review_digest(&proposal.metadata).unwrap(),
            sha256: hash(bytes),
            page_count: 2,
        };
        let mut receipt = ExecutionReceipt {
            executor: EXECUTOR.into(),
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
