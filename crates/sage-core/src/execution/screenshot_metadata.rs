//! Read bounded macOS capture metadata from a pinned file without reading its contents.

use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    CoreError, CoreResult,
    contracts::FileIdentity,
    domain::{Action, ActionProposal, ExpectedOutcome},
    local_item_open::ItemStamp,
};

use super::{
    files::PinnedPath,
    search::{FileOrigin, MatchKind, SearchReport},
};

#[cfg(target_os = "macos")]
pub(super) const ATTRIBUTE: &str = "com.apple.metadata:kMDItemIsScreenCapture";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScreenshotMetadata {
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) stamp_sha256: String,
    marker_sha256: String,
}

impl ScreenshotMetadata {
    pub(crate) fn valid(&self) -> bool {
        crate::features::valid_lower_hex_digest(&self.stamp_sha256)
            && crate::features::valid_lower_hex_digest(&self.marker_sha256)
    }
}

/// The unambiguous regular file from one complete, independently verified search.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VerifiedScreenshot {
    pub(crate) path: PathBuf,
    root: PathBuf,
    root_key: String,
    identity: FileIdentity,
    metadata: ScreenshotMetadata,
}

impl VerifiedScreenshot {
    pub(crate) fn from_verified(source: &ActionProposal, output: &Value) -> CoreResult<Self> {
        let Action::SearchFiles {
            filter: Some(filter),
            query,
            ..
        } = &source.action
        else {
            return Err(unavailable_selection());
        };
        let ExpectedOutcome::FilesSearched {
            root,
            root_identity,
            query_sha256,
            max_results,
        } = &source.expected_outcome
        else {
            return Err(unavailable_selection());
        };
        if filter.origin != Some(FileOrigin::Screenshot) || !query.is_empty() {
            return Err(unavailable_selection());
        }
        let report: SearchReport = serde_json::from_value(output.clone())?;
        let [hit] = report.results.as_slice() else {
            return Err(unavailable_selection());
        };
        let metadata = hit.screenshot.as_ref().ok_or_else(unavailable_selection)?;
        let relative = Path::new(&hit.path);
        if report.version != 1
            || Path::new(&report.root) != root
            || &report.root_identity != root_identity
            || !root_identity.directory
            || &report.query_sha256 != query_sha256
            || report.max_results != *max_results
            || !report.complete
            || report.bytes_examined != 0
            || report.skipped_entries != 0
            || report.redacted_paths != 0
            || hit.kind != MatchKind::Metadata
            || hit.file_identity.directory
            || !filter
                .timestamp
                .as_ref()
                .is_some_and(|window| window.contains(metadata.created_at))
            || relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            || (filter.top_level && relative.components().count() != 1)
        {
            return Err(unavailable_selection());
        }
        let selected = Self {
            path: root.join(relative),
            root: root.clone(),
            root_key: root_identity.key.clone(),
            identity: hit.file_identity.clone(),
            metadata: metadata.clone(),
        };
        selected.validate()?;
        Ok(selected)
    }

    pub(crate) fn validate(&self) -> CoreResult<()> {
        crate::local_item_open::validate_input(&self.path, None)?;
        crate::resources::validate_file_path(&self.root)?;
        if self.path == self.root
            || !self.path.starts_with(&self.root)
            || !valid_identity_key(&self.root_key)
            || !valid_identity_key(&self.identity.key)
            || self.identity.directory
            || !self.metadata.valid()
            || crate::policy::protected_path_reason(&self.path).is_some()
            || crate::document_worker_process::image_text::ImageFormat::for_path(&self.path)
                .is_none()
        {
            return Err(unavailable_selection());
        }
        Ok(())
    }

    pub(crate) fn verify_current(&self) -> CoreResult<()> {
        let root = PinnedPath::open_directory(&self.root)?;
        let file = PinnedPath::open(&self.path)?;
        if root.current_identity()? != self.root_key
            || file.snapshot_identity()?.as_ref() != Some(&self.identity)
            || observe(&file)?.as_ref() != Some(&self.metadata)
        {
            return Err(CoreError::VerificationFailed(
                "The selected screenshot changed after discovery".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn require_stamp(&self, stamp: &ItemStamp) -> CoreResult<()> {
        if stamp.stamp_digest()? != self.metadata.stamp_sha256 {
            return Err(CoreError::VerificationFailed(
                "The reviewed item differs from the discovered screenshot".into(),
            ));
        }
        self.verify_current()
    }
}

fn valid_identity_key(key: &str) -> bool {
    key.split_once(':').is_some_and(|(device, inode)| {
        device.parse::<u64>().is_ok() && inode.parse::<u64>().is_ok_and(|inode| inode != 0)
    })
}

fn unavailable_selection() -> CoreError {
    CoreError::VerificationFailed("The search must confirm exactly one eligible screenshot".into())
}

#[cfg(target_os = "macos")]
pub(crate) fn observe(file: &PinnedPath) -> CoreResult<Option<ScreenshotMetadata>> {
    use sha2::{Digest, Sha256};

    let stamp = ItemStamp::read_pinned(file)?;
    let descriptor = file.bounded_read_handle(u64::MAX)?;
    let mut buffer = [0; 128];
    let size = match rustix::fs::fgetxattr(&descriptor, ATTRIBUTE, &mut buffer[..]) {
        Ok(size) => size,
        Err(rustix::io::Errno::NOATTR) => return Ok(None),
        Err(error) => return Err(std::io::Error::from(error).into()),
    };
    let marker = buffer.get(..size).ok_or_else(invalid_marker)?;
    if !capture_marker(marker).ok_or_else(invalid_marker)? {
        return Ok(None);
    }
    let created_at = DateTime::from(descriptor.metadata()?.created()?);
    if ItemStamp::read_pinned(file)? != stamp {
        return Err(CoreError::VerificationFailed(
            "The screenshot file changed during metadata inspection".into(),
        ));
    }
    Ok(Some(ScreenshotMetadata {
        created_at,
        stamp_sha256: stamp.stamp_digest()?,
        marker_sha256: format!("{:x}", Sha256::digest(marker)),
    }))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn observe(_: &PinnedPath) -> CoreResult<Option<ScreenshotMetadata>> {
    Err(CoreError::ExecutorUnavailable(
        "Screenshot metadata requires macOS".into(),
    ))
}

#[cfg(target_os = "macos")]
fn invalid_marker() -> CoreError {
    CoreError::VerificationFailed("The screenshot marker has unsupported metadata".into())
}

// The Spotlight attribute is a scalar binary plist. Accept a Boolean or an
// integer with the value one. Reject containers, bad offsets and trailing data.
#[cfg(target_os = "macos")]
fn capture_marker(data: &[u8]) -> Option<bool> {
    let body = data.strip_prefix(b"bplist00")?;
    let (body, trailer) = body.split_last_chunk::<32>()?;
    let offset_width = usize::from(trailer[6]);
    let reference_width = usize::from(trailer[7]);
    if !matches!(offset_width, 1 | 2 | 4 | 8)
        || !matches!(reference_width, 1 | 2 | 4 | 8)
        || big_endian(&trailer[8..16]) != 1
        || big_endian(&trailer[16..24]) != 0
    {
        return None;
    }
    let (object, offset) = body.split_at_checked(body.len().checked_sub(offset_width)?)?;
    if big_endian(offset) != 8 || big_endian(&trailer[24..32]) != (8 + object.len()) as u64 {
        return None;
    }
    match object {
        [0x08] => Some(false),
        [0x09] => Some(true),
        [kind @ 0x10..=0x13, bytes @ ..] if bytes.len() == 1 << (kind - 0x10) => {
            Some(big_endian(bytes) == 1)
        }
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn big_endian(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0_u64, |value, byte| (value << 8) | u64::from(*byte))
}
