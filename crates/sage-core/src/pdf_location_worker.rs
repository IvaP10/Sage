//! Resolve a literal phrase against the approved PDF bytes in the sandbox.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{CoreError, CoreResult, features::valid_lower_hex_digest};

pub(crate) const MAX_PDF_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScanRegion {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl ScanRegion {
    fn valid(&self) -> bool {
        self.left < self.right
            && self.top < self.bottom
            && self.right <= 1_000_000
            && self.bottom <= 1_000_000
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LocatedMatch {
    pub(crate) page: u32,
    occurrence_on_page: u32,
    pub(crate) source_sha256: String,
    regions: Vec<ScanRegion>,
}

impl LocatedMatch {
    pub(crate) fn valid(&self) -> bool {
        (1..=crate::pdf_navigation::MAX_PAGES).contains(&self.page)
            && (1..=crate::pdf_navigation::MAX_OCCURRENCE).contains(&self.occurrence_on_page)
            && valid_lower_hex_digest(&self.source_sha256)
            && self.regions.len() <= 16
            && self.regions.iter().all(ScanRegion::valid)
    }

    pub(crate) fn highlight_digest(&self) -> Option<String> {
        if self.regions.is_empty() {
            return None;
        }
        let rectangles = self
            .regions
            .iter()
            .map(|r| format!("{},{},{},{}", r.left, r.top, r.right, r.bottom))
            .collect::<Vec<_>>()
            .join(";");
        let canonical = format!(
            "sage-pdf-ocr-v1\x1f{}\x1f{}\x1f{}\x1f{rectangles}",
            self.source_sha256, self.page, self.occurrence_on_page
        );
        Some(format!("{:x}", Sha256::digest(canonical.as_bytes())))
    }
}

#[cfg(target_os = "macos")]
pub(crate) async fn locate(
    source: &[u8],
    phrase: &str,
    occurrence: u32,
    page: Option<u32>,
) -> CoreResult<LocatedMatch> {
    use super::{DOCUMENT_WORKER_LIMIT, WORKER_TIMEOUT, pdf_ocr_exchange};
    use zeroize::Zeroizing;

    const REQUEST: &[u8; 8] = b"SAGEFLQ1";
    const RESPONSE: &[u8; 8] = b"SAGEFLR1";
    if source.is_empty()
        || source.len() as u64 > MAX_PDF_BYTES
        || !(1..=crate::pdf_navigation::MAX_QUERY_BYTES).contains(&phrase.len())
        || phrase.trim() != phrase
        || phrase.chars().any(char::is_control)
        || !(1..=crate::pdf_navigation::MAX_OCCURRENCE).contains(&occurrence)
        || page.is_some_and(|page| !(1..=crate::pdf_navigation::MAX_PAGES).contains(&page))
    {
        return Err(CoreError::InvalidAction(
            "PDF phrase search exceeds its file or query bounds.".into(),
        ));
    }
    let _permit = tokio::time::timeout(WORKER_TIMEOUT, DOCUMENT_WORKER_LIMIT.acquire())
        .await
        .map_err(|_| CoreError::Busy("The PDF helper is busy.".into()))?
        .map_err(|_| CoreError::ExecutorUnavailable("The PDF helper is stopping.".into()))?;
    let digest = Sha256::digest(source);
    let mut nonce = [0_u8; 32];
    getrandom::fill(&mut nonce).map_err(|_| {
        CoreError::ExecutionFailed("Could not create a PDF helper challenge.".into())
    })?;
    let mut frame = Zeroizing::new(Vec::with_capacity(82 + phrase.len() + source.len()));
    frame.extend_from_slice(REQUEST);
    frame.extend_from_slice(&nonce);
    frame.extend_from_slice(&(source.len() as u32).to_be_bytes());
    frame.extend_from_slice(&digest);
    frame.extend_from_slice(&(page.unwrap_or(0) as u16).to_be_bytes());
    frame.extend_from_slice(&(occurrence as u16).to_be_bytes());
    frame.extend_from_slice(&(phrase.len() as u16).to_be_bytes());
    frame.extend_from_slice(phrase.as_bytes());
    frame.extend_from_slice(source);
    let (status, payload) = pdf_ocr_exchange(&frame, RESPONSE, &nonce, 4096).await?;
    if status != 0 {
        if !payload.is_empty() {
            return Err(invalid_match());
        }
        return Err(match status {
            1 => CoreError::VerificationFailed(
                "The requested match could not be found in the PDF.".into(),
            ),
            2 => CoreError::ExecutionFailed(
                "The PDF search exceeded its page or text limits.".into(),
            ),
            3 => CoreError::InvalidAction("The PDF is encrypted.".into()),
            4 => CoreError::ExecutionFailed(
                "The PDF helper could not read the reviewed file.".into(),
            ),
            5 => CoreError::VerificationFailed(
                "The scanned text could not be located precisely enough to highlight.".into(),
            ),
            _ => invalid_match(),
        });
    }
    let found: LocatedMatch = serde_json::from_slice(&payload).map_err(|_| invalid_match())?;
    if !found.valid()
        || found.source_sha256 != format!("{digest:x}")
        || found.occurrence_on_page > occurrence
        || page.is_some_and(|page| page != found.page || found.occurrence_on_page != occurrence)
    {
        return Err(invalid_match());
    }
    Ok(found)
}

#[cfg(target_os = "macos")]
fn invalid_match() -> CoreError {
    CoreError::VerificationFailed(
        "The PDF helper returned a match outside the reviewed search.".into(),
    )
}

#[cfg(not(target_os = "macos"))]
pub(crate) async fn locate(_: &[u8], _: &str, _: u32, _: Option<u32>) -> CoreResult<LocatedMatch> {
    Err(CoreError::ExecutorUnavailable(
        "Scanned PDF navigation requires the macOS PDF helper.".into(),
    ))
}
