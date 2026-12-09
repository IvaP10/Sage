//! One-shot, bounded document parsing in a separate helper process.
//!
//! Core reads a document only after ordinary file authorization and sends its bytes to the
//! helper over stdin. The helper receives no pathname and returns location-tagged untrusted text.

use std::{path::Path, time::Duration};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::Semaphore,
    time::timeout,
};
use zeroize::Zeroizing;

#[path = "image_text_worker.rs"]
pub(crate) mod image_text;
#[path = "pdf_assembly_worker.rs"]
pub(crate) mod pdf_assembly;
#[path = "pdf_location_worker.rs"]
pub(crate) mod pdf_location;
#[path = "table_document_worker.rs"]
pub(crate) mod pdf_tables;

const REQUEST_MAGIC: &[u8; 8] = b"SAGEDOC1";
const RESPONSE_MAGIC: &[u8; 8] = b"SAGEDOR1";
const OCR_REQUEST_MAGIC: &[u8; 8] = b"SAGEOCR1";
const OCR_RESPONSE_MAGIC: &[u8; 8] = b"SAGEORR1";
pub(crate) const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_TEXT_BYTES: usize = 512 * 1024;
const MAX_PDF_PAGES: usize = 4_096;
const WORKER_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(target_os = "macos")]
const MAX_WORKER_MEMORY_BYTES: u64 = 512 * 1024 * 1024;
static DOCUMENT_WORKER_LIMIT: Semaphore = Semaphore::const_new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentFormat {
    Pdf,
    Docx,
    Pptx,
    Xls,
    Xlsx,
    Xlsb,
    Xlsm,
    Ods,
}

impl DocumentFormat {
    fn code(self) -> u8 {
        match self {
            Self::Pdf => 0,
            Self::Docx => 1,
            Self::Pptx => 2,
            Self::Xls => 3,
            Self::Xlsx => 4,
            Self::Xlsb => 5,
            Self::Xlsm => 6,
            Self::Ods => 7,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Pdf => "PDF",
            Self::Docx => "Word document",
            Self::Pptx => "PowerPoint presentation",
            Self::Xls => "Excel workbook",
            Self::Xlsx | Self::Xlsm => "Excel workbook",
            Self::Xlsb => "Excel binary workbook",
            Self::Ods => "OpenDocument spreadsheet",
        }
    }

    pub fn for_path(path: &Path) -> Option<Self> {
        Self::for_extension(path.extension()?.to_str()?)
    }

    pub(crate) fn for_extension(extension: &str) -> Option<Self> {
        match extension.to_ascii_lowercase().as_str() {
            "pdf" => Some(Self::Pdf),
            "docx" => Some(Self::Docx),
            "pptx" => Some(Self::Pptx),
            "xls" => Some(Self::Xls),
            "xlsx" => Some(Self::Xlsx),
            "xlsb" => Some(Self::Xlsb),
            "xlsm" => Some(Self::Xlsm),
            "ods" => Some(Self::Ods),
            _ => None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentExtraction {
    pub version: u32,
    pub format: DocumentFormat,
    pub source_sha256: String,
    pub complete: bool,
    #[serde(default)]
    pub ocr_pages: Vec<u32>,
    pub sections: Vec<DocumentSection>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentSection {
    pub location: String,
    pub text: String,
    #[serde(default)]
    pub region: Option<DocumentRegion>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentRegion {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PDFOCRResponse {
    version: u32,
    source_sha256: String,
    complete: bool,
    processed_pages: Vec<u32>,
    sections: Vec<DocumentSection>,
}

impl DocumentExtraction {
    pub fn render_text(&self) -> String {
        let mut text = String::new();
        let suffix = "\n[The bounded extraction is incomplete.]";
        let mut incomplete = !self.complete;
        let content_limit = MAX_TEXT_BYTES.saturating_sub(suffix.len());
        for section in &self.sections {
            if !text.is_empty() && !push_clean(&mut text, "\n", content_limit) {
                incomplete = true;
                break;
            }
            if !push_clean(&mut text, "[", content_limit)
                || !push_clean(&mut text, &section.location, content_limit)
                || !push_region(&mut text, section.region, content_limit)
                || !push_clean(&mut text, "]\n", content_limit)
                || !push_clean(&mut text, &section.text, content_limit)
            {
                incomplete = true;
                break;
            }
        }
        if incomplete {
            text.push_str(suffix);
        }
        text
    }
}

pub(crate) fn display_location(location: String) -> String {
    match location.split_once(':') {
        Some((kind @ ("page" | "slide" | "paragraph"), number))
            if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            format!("{kind} {number}")
        }
        _ => location,
    }
}

fn push_region(target: &mut String, region: Option<DocumentRegion>, maximum: usize) -> bool {
    let Some(region) = region else { return true };
    let label = format!(
        " region:normalized-top-left x={:.4} y={:.4} width={:.4} height={:.4}",
        region.x, region.y, region.width, region.height
    );
    push_clean(target, &label, maximum)
}

fn push_clean(target: &mut String, input: &str, maximum: usize) -> bool {
    for character in input.chars() {
        let character = if character.is_control() && !matches!(character, '\n' | '\t') {
            '\u{fffd}'
        } else {
            character
        };
        if target.len().saturating_add(character.len_utf8()) > maximum {
            return false;
        }
        target.push(character);
    }
    true
}

/// Starts a fresh helper for each document so parser state and malformed input cannot persist
/// across operations. The semaphore bounds total parser memory to one worker at a time.
pub async fn extract(
    format: DocumentFormat,
    source: Vec<u8>,
) -> crate::CoreResult<DocumentExtraction> {
    extract_document(format, source, PdfOcr::BestEffort).await
}

pub(crate) async fn extract_pdf_text_layer(
    source: Vec<u8>,
) -> crate::CoreResult<DocumentExtraction> {
    extract_document(DocumentFormat::Pdf, source, PdfOcr::Disabled).await
}

pub(crate) async fn extract_pdf_navigation_text(
    source: Vec<u8>,
) -> crate::CoreResult<DocumentExtraction> {
    extract_document(DocumentFormat::Pdf, source, PdfOcr::Required).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PdfOcr {
    Disabled,
    BestEffort,
    Required,
}

async fn extract_document(
    format: DocumentFormat,
    source: Vec<u8>,
    ocr_mode: PdfOcr,
) -> crate::CoreResult<DocumentExtraction> {
    let source = Zeroizing::new(source);
    if source.is_empty() || source.len() > MAX_SOURCE_BYTES {
        return Err(crate::CoreError::InvalidAction(
            "Document exceeds its 16 MiB extraction limit".into(),
        ));
    }
    let _permit = DOCUMENT_WORKER_LIMIT
        .acquire()
        .await
        .map_err(|_| crate::CoreError::ExecutorUnavailable("Document worker is stopping".into()))?;
    let worker_path = worker_path()?;
    let source_digest = Sha256::digest(source.as_slice());
    let expected_sha256 = format!("{source_digest:x}");
    let mut nonce = [0_u8; 32];
    getrandom::fill(&mut nonce).map_err(|_| {
        crate::CoreError::ExecutionFailed("Document worker challenge could not be created".into())
    })?;
    let mut request = Zeroizing::new(Vec::with_capacity(77 + source.len()));
    request.extend_from_slice(REQUEST_MAGIC);
    request.extend_from_slice(&nonce);
    request.push(format.code());
    request.extend_from_slice(
        &u32::try_from(source.len())
            .map_err(|_| crate::CoreError::InvalidAction("Document is too large".into()))?
            .to_be_bytes(),
    );
    request.extend_from_slice(source_digest.as_slice());
    request.extend_from_slice(&source);

    let mut command = Command::new(&worker_path);
    command
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(target_os = "macos")]
    command.current_dir("/");
    let mut child = command.spawn().map_err(|_| {
        crate::CoreError::ExecutorUnavailable("The document parser could not be started".into())
    })?;
    #[cfg(target_os = "macos")]
    let process_id = child.id().ok_or_else(|| {
        crate::CoreError::ExecutorUnavailable("The document parser has no process identity".into())
    })?;
    #[cfg(target_os = "macos")]
    let process_start = sage_host_memory::process_memory_snapshot(process_id)
        .map_err(|_| {
            crate::CoreError::ExecutorUnavailable(
                "The document parser's process identity could not be observed".into(),
            )
        })?
        .map(|snapshot| snapshot.process_start_ticks);
    let work = async {
        let mut stdin = child.stdin.take().ok_or_else(|| {
            crate::CoreError::ExecutionFailed("Document worker input was unavailable".into())
        })?;
        stdin.write_all(&request).await.map_err(|_| {
            crate::CoreError::ExecutionFailed("Document worker input was interrupted".into())
        })?;
        stdin.shutdown().await.map_err(|_| {
            crate::CoreError::ExecutionFailed("Document worker input could not be closed".into())
        })?;
        drop(stdin);

        let mut stdout = child.stdout.take().ok_or_else(|| {
            crate::CoreError::ExecutionFailed("Document worker output was unavailable".into())
        })?;
        let mut header = [0_u8; 45];
        stdout.read_exact(&mut header).await.map_err(|_| {
            crate::CoreError::VerificationFailed("Document worker returned no result header".into())
        })?;
        if &header[..8] != RESPONSE_MAGIC || header[8..40] != nonce {
            return Err(crate::CoreError::VerificationFailed(
                "Document worker response identity did not match".into(),
            ));
        }
        let length = u32::from_be_bytes(header[41..45].try_into().map_err(|_| {
            crate::CoreError::VerificationFailed("Document worker length was malformed".into())
        })?) as usize;
        if length > MAX_RESPONSE_BYTES {
            return Err(crate::CoreError::VerificationFailed(
                "Document worker result exceeded its byte limit".into(),
            ));
        }
        let mut payload = Zeroizing::new(vec![0_u8; length]);
        stdout.read_exact(&mut payload).await.map_err(|_| {
            crate::CoreError::VerificationFailed("Document worker result was truncated".into())
        })?;
        let status = child.wait().await.map_err(|_| {
            crate::CoreError::ExecutionFailed("Document worker exit could not be observed".into())
        })?;
        if !status.success() {
            return Err(crate::CoreError::ExecutionFailed(
                "Document worker exited before extraction completed".into(),
            ));
        }
        if header[40] != 0 {
            return Err(crate::CoreError::ExecutionFailed(
                "Document is malformed, encrypted, or exceeds the parser limits".into(),
            ));
        }
        let extraction: DocumentExtraction = serde_json::from_slice(&payload).map_err(|_| {
            crate::CoreError::VerificationFailed("Document worker result was malformed".into())
        })?;
        validate_extraction(&extraction, format, &expected_sha256)?;
        Ok(extraction)
    };
    let result = timeout(WORKER_TIMEOUT, async {
        #[cfg(target_os = "macos")]
        {
            tokio::pin!(work);
            tokio::select! {
                biased;
                result = &mut work => result,
                budget = watch_memory_budget(process_id, process_start, MAX_WORKER_MEMORY_BYTES) => {
                    budget?;
                    work.await
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            work.await
        }
    })
    .await
    .unwrap_or_else(|_| {
        Err(crate::CoreError::ExecutionFailed(
            "Document parsing exceeded its 20 second deadline".into(),
        ))
    });
    if result.is_err() {
        settle_failed_worker(&mut child).await;
    }
    let mut extraction = result?;
    if format == DocumentFormat::Pdf && !extraction.ocr_pages.is_empty() {
        if ocr_mode == PdfOcr::Disabled {
            extraction.complete = false;
            extraction.ocr_pages.clear();
            return Ok(extraction);
        }
        let pages = std::mem::take(&mut extraction.ocr_pages);
        #[cfg(target_os = "macos")]
        match extract_scanned_pdf_pages(source.as_slice(), &pages).await {
            Ok(ocr) => {
                if !ocr.complete && ocr_mode == PdfOcr::Required {
                    return Err(crate::CoreError::VerificationFailed(
                        "The scanned PDF could not be read completely for passage search".into(),
                    ));
                }
                extraction.complete &= ocr.complete;
                let mut text_bytes = extraction
                    .sections
                    .iter()
                    .map(|section| section.text.len())
                    .sum::<usize>();
                for section in ocr.sections {
                    if extraction.sections.len() >= 10_000
                        || text_bytes.saturating_add(section.text.len()) > MAX_TEXT_BYTES
                    {
                        extraction.complete = false;
                        break;
                    }
                    text_bytes = text_bytes.saturating_add(section.text.len());
                    extraction.sections.push(section);
                }
                extraction.sections.sort_by_key(|section| {
                    section
                        .location
                        .strip_prefix("page:")
                        .and_then(|page| page.parse::<u32>().ok())
                        .unwrap_or(u32::MAX)
                });
            }
            Err(error) if ocr_mode == PdfOcr::Required => return Err(error),
            Err(_) => extraction.complete = false,
        }
        #[cfg(not(target_os = "macos"))]
        {
            if ocr_mode == PdfOcr::Required {
                return Err(crate::CoreError::ExecutorUnavailable(
                    "Scanned PDF search needs the macOS OCR helper.".into(),
                ));
            }
            extraction.complete = false;
        }
    }
    extraction.ocr_pages.clear();
    validate_extraction(&extraction, format, &expected_sha256)?;
    Ok(extraction)
}

#[cfg(target_os = "macos")]
async fn extract_scanned_pdf_pages(
    source: &[u8],
    pages: &[u32],
) -> crate::CoreResult<PDFOCRResponse> {
    if source.is_empty()
        || source.len() > MAX_SOURCE_BYTES
        || pages.is_empty()
        || pages.len() > MAX_PDF_PAGES
        || pages
            .iter()
            .any(|page| *page == 0 || *page as usize > MAX_PDF_PAGES)
        || pages
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            != pages.len()
    {
        return Err(crate::CoreError::InvalidAction(
            "Scanned PDF OCR request exceeded its page or byte limits".into(),
        ));
    }
    let source_digest = sha2::Sha256::digest(source);
    let expected_sha256 = format!("{source_digest:x}");
    let mut nonce = [0_u8; 32];
    getrandom::fill(&mut nonce).map_err(|_| {
        crate::CoreError::ExecutionFailed("Document OCR challenge could not be created".into())
    })?;
    let page_count = u16::try_from(pages.len()).map_err(|_| {
        crate::CoreError::InvalidAction("Scanned PDF page selection is too large".into())
    })?;
    let mut request = Zeroizing::new(Vec::with_capacity(78 + pages.len() * 4 + source.len()));
    request.extend_from_slice(OCR_REQUEST_MAGIC);
    request.extend_from_slice(&nonce);
    request.extend_from_slice(
        &u32::try_from(source.len())
            .map_err(|_| crate::CoreError::InvalidAction("PDF is too large".into()))?
            .to_be_bytes(),
    );
    request.extend_from_slice(source_digest.as_slice());
    request.extend_from_slice(&page_count.to_be_bytes());
    for page in pages {
        request.extend_from_slice(&page.to_be_bytes());
    }
    request.extend_from_slice(source);

    let (status, payload) =
        pdf_ocr_exchange(&request, OCR_RESPONSE_MAGIC, &nonce, MAX_RESPONSE_BYTES).await?;
    if status != 0 {
        return Err(crate::CoreError::ExecutionFailed(
            "Scanned PDF text could not be extracted within the configured limits".into(),
        ));
    }
    let result: PDFOCRResponse = serde_json::from_slice(&payload)
        .map_err(|_| crate::CoreError::VerificationFailed("PDF OCR result was malformed".into()))?;
    validate_pdf_ocr_response(&result, pages, &expected_sha256)?;
    Ok(result)
}

#[cfg(target_os = "macos")]
async fn pdf_ocr_exchange(
    request: &[u8],
    response_magic: &[u8; 8],
    nonce: &[u8; 32],
    response_limit: usize,
) -> crate::CoreResult<(u8, Zeroizing<Vec<u8>>)> {
    let worker = ocr_worker_path()?;
    let mut command = Command::new(&worker);
    command
        .env_clear()
        .current_dir("/")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|_| {
        crate::CoreError::ExecutorUnavailable(
            "The local PDF OCR worker could not be started".into(),
        )
    })?;
    let process_id = child.id().ok_or_else(|| {
        crate::CoreError::ExecutorUnavailable("The PDF OCR worker has no process identity".into())
    })?;
    let process_start = sage_host_memory::process_memory_snapshot(process_id)
        .map_err(|_| {
            crate::CoreError::ExecutorUnavailable(
                "The PDF OCR worker's process identity could not be observed".into(),
            )
        })?
        .map(|snapshot| snapshot.process_start_ticks);
    let work = async {
        let mut stdin = child.stdin.take().ok_or_else(|| {
            crate::CoreError::ExecutionFailed("PDF OCR input was unavailable".into())
        })?;
        stdin.write_all(request).await.map_err(|_| {
            crate::CoreError::ExecutionFailed("PDF OCR input was interrupted".into())
        })?;
        stdin.shutdown().await.map_err(|_| {
            crate::CoreError::ExecutionFailed("PDF OCR input could not be closed".into())
        })?;
        drop(stdin);
        let mut stdout = child.stdout.take().ok_or_else(|| {
            crate::CoreError::ExecutionFailed("PDF OCR output was unavailable".into())
        })?;
        let mut header = [0_u8; 45];
        stdout.read_exact(&mut header).await.map_err(|_| {
            crate::CoreError::VerificationFailed("PDF OCR worker returned no result header".into())
        })?;
        if &header[..8] != response_magic || header[8..40] != *nonce {
            return Err(crate::CoreError::VerificationFailed(
                "PDF OCR worker response identity did not match".into(),
            ));
        }
        let length = u32::from_be_bytes(header[41..45].try_into().map_err(|_| {
            crate::CoreError::VerificationFailed("PDF OCR result length was malformed".into())
        })?) as usize;
        if length > response_limit {
            return Err(crate::CoreError::VerificationFailed(
                "PDF OCR result exceeded its byte limit".into(),
            ));
        }
        let mut payload = Zeroizing::new(vec![0_u8; length]);
        stdout.read_exact(&mut payload).await.map_err(|_| {
            crate::CoreError::VerificationFailed("PDF OCR result was truncated".into())
        })?;
        let mut trailing = [0_u8; 1];
        if stdout.read(&mut trailing).await? != 0 {
            return Err(crate::CoreError::VerificationFailed(
                "Unexpected data after the PDF helper response".into(),
            ));
        }
        let status = child.wait().await.map_err(|_| {
            crate::CoreError::ExecutionFailed("PDF OCR worker exit could not be observed".into())
        })?;
        if !status.success() {
            return Err(crate::CoreError::ExecutionFailed(
                "PDF OCR worker exited before extraction completed".into(),
            ));
        }
        Ok((header[40], payload))
    };
    let result = timeout(WORKER_TIMEOUT, async {
        tokio::pin!(work);
        tokio::select! {
            biased;
            result = &mut work => result,
            budget = watch_memory_budget(process_id, process_start, MAX_WORKER_MEMORY_BYTES) => {
                budget?;
                work.await
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        Err(crate::CoreError::ExecutionFailed(
            "Scanned PDF OCR exceeded its 20 second deadline".into(),
        ))
    });
    if result.is_err() {
        settle_failed_worker(&mut child).await;
    }
    result
}

#[cfg(target_os = "macos")]
fn validate_pdf_ocr_response(
    response: &PDFOCRResponse,
    requested_pages: &[u32],
    expected_sha256: &str,
) -> crate::CoreResult<()> {
    let requested = requested_pages
        .iter()
        .copied()
        .collect::<std::collections::BTreeSet<_>>();
    let processed = response
        .processed_pages
        .iter()
        .copied()
        .collect::<std::collections::BTreeSet<_>>();
    if response.version != 1
        || response.source_sha256 != expected_sha256
        || processed.len() != response.processed_pages.len()
        || !processed.is_subset(&requested)
        || (response.complete && processed != requested)
        || response.sections.len() > 10_000
        || response.sections.iter().any(|section| {
            let page = section
                .location
                .strip_prefix("page:")
                .and_then(|value| value.parse::<u32>().ok());
            page.is_none_or(|page| !processed.contains(&page)) || section.region.is_none()
        })
    {
        return Err(crate::CoreError::VerificationFailed(
            "PDF OCR result did not match the requested pages and source".into(),
        ));
    }
    validate_extraction(
        &DocumentExtraction {
            version: 1,
            format: DocumentFormat::Pdf,
            source_sha256: response.source_sha256.clone(),
            complete: response.complete,
            ocr_pages: Vec::new(),
            sections: response.sections.clone(),
        },
        DocumentFormat::Pdf,
        expected_sha256,
    )
}

pub(crate) fn validate_extraction(
    extraction: &DocumentExtraction,
    format: DocumentFormat,
    expected_sha256: &str,
) -> crate::CoreResult<()> {
    if extraction.version != 1
        || extraction.format != format
        || extraction.source_sha256 != expected_sha256
        || extraction.sections.len() > 10_000
        || extraction.ocr_pages.len() > MAX_PDF_PAGES
        || (format != DocumentFormat::Pdf && !extraction.ocr_pages.is_empty())
        || extraction
            .ocr_pages
            .iter()
            .any(|page| *page == 0 || *page as usize > MAX_PDF_PAGES)
        || extraction
            .ocr_pages
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            != extraction.ocr_pages.len()
        || extraction.sections.iter().any(|section| {
            section.location.len() > 512
                || section.text.len() > MAX_TEXT_BYTES
                || section.location.chars().any(char::is_control)
                || section.region.is_some_and(|region| {
                    !region.x.is_finite()
                        || !region.y.is_finite()
                        || !region.width.is_finite()
                        || !region.height.is_finite()
                        || region.x < 0.0
                        || region.y < 0.0
                        || region.width <= 0.0
                        || region.height <= 0.0
                        || region.x + region.width > 1.000_001
                        || region.y + region.height > 1.000_001
                        || !section.location.starts_with("page:")
                })
        })
    {
        return Err(crate::CoreError::VerificationFailed(
            "Document worker result did not match its bounded source contract".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod extraction_validation_tests {
    use super::*;

    fn extraction(format: DocumentFormat) -> DocumentExtraction {
        DocumentExtraction {
            version: 1,
            format,
            source_sha256: format!("{:x}", Sha256::digest(b"pdf bytes")),
            complete: false,
            ocr_pages: vec![1],
            sections: Vec::new(),
        }
    }

    #[test]
    fn pending_ocr_pages_are_bounded_pdf_only_and_unique() {
        let expected = format!("{:x}", Sha256::digest(b"pdf bytes"));
        assert!(
            validate_extraction(
                &extraction(DocumentFormat::Pdf),
                DocumentFormat::Pdf,
                &expected
            )
            .is_ok()
        );
        assert!(
            validate_extraction(
                &extraction(DocumentFormat::Docx),
                DocumentFormat::Docx,
                &expected
            )
            .is_err()
        );

        let mut duplicate = extraction(DocumentFormat::Pdf);
        duplicate.ocr_pages = vec![1, 1];
        assert!(validate_extraction(&duplicate, DocumentFormat::Pdf, &expected).is_err());
        let mut out_of_range = extraction(DocumentFormat::Pdf);
        out_of_range.ocr_pages = vec![MAX_PDF_PAGES as u32 + 1];
        assert!(validate_extraction(&out_of_range, DocumentFormat::Pdf, &expected).is_err());
    }

    #[test]
    fn page_regions_must_be_finite_and_normalized() {
        let expected = format!("{:x}", Sha256::digest(b"pdf bytes"));
        let mut valid = extraction(DocumentFormat::Pdf);
        valid.ocr_pages.clear();
        valid.sections.push(DocumentSection {
            location: "page:1".into(),
            text: "SAGE OCR".into(),
            region: Some(DocumentRegion {
                x: 0.1,
                y: 0.2,
                width: 0.3,
                height: 0.4,
            }),
        });
        assert!(validate_extraction(&valid, DocumentFormat::Pdf, &expected).is_ok());
        valid.sections[0].region = Some(DocumentRegion {
            x: 0.9,
            y: 0.2,
            width: 0.3,
            height: 0.4,
        });
        assert!(validate_extraction(&valid, DocumentFormat::Pdf, &expected).is_err());
    }

    #[test]
    fn render_text_keeps_ocr_page_and_region_with_the_recognized_text() {
        let mut extraction = extraction(DocumentFormat::Pdf);
        extraction.ocr_pages.clear();
        extraction.complete = true;
        extraction.sections.push(DocumentSection {
            location: "page:2".into(),
            text: "42817".into(),
            region: Some(DocumentRegion {
                x: 0.125,
                y: 0.25,
                width: 0.5,
                height: 0.125,
            }),
        });

        assert_eq!(
            extraction.render_text(),
            "[page:2 region:normalized-top-left x=0.1250 y=0.2500 width=0.5000 height=0.1250]\n42817"
        );
    }
}

#[cfg(all(test, target_os = "macos"))]
mod ocr_pipeline_tests {
    use super::*;
    use std::{env, fs, time::Instant};

    #[tokio::test]
    #[ignore = "run through scripts/test-document-ocr-pipeline.sh with signed sandbox helpers"]
    async fn scanned_pdf_runs_through_both_sandboxed_workers() {
        let fixture = env::var_os("SAGE_PDF_OCR_PIPELINE_FIXTURE")
            .expect("pipeline script must provide the generated scanned PDF fixture");
        let source = fs::read(fixture).expect("generated raster PDF fixture must be readable");
        let started = Instant::now();
        let extraction = extract(DocumentFormat::Pdf, source)
            .await
            .expect("embedded-text and Vision workers should complete the scanned PDF");

        assert!(extraction.complete, "{}", extraction.render_text());
        assert!(extraction.ocr_pages.is_empty());
        let recognized = extraction
            .sections
            .iter()
            .find(|section| section.text.contains("42817"))
            .expect("OCR should recognize the fixture text");
        assert_eq!(recognized.location, "page:1");
        assert!(recognized.region.is_some());
        println!(
            "Scanned PDF passed through the Rust and signed macOS helper pipeline in {} ms.",
            started.elapsed().as_millis()
        );
    }
}

async fn settle_failed_worker(child: &mut tokio::process::Child) {
    if matches!(child.try_wait(), Ok(None)) {
        let _ = child.start_kill();
    }
    // Keep the parsing slot while the failed worker settles. Cancellation
    // also retains kill_on_drop as the final process cleanup boundary.
    let _ = timeout(Duration::from_secs(1), child.wait()).await;
}

#[cfg(target_os = "macos")]
async fn watch_memory_budget(
    process_id: u32,
    process_start: Option<u64>,
    byte_limit: u64,
) -> crate::CoreResult<()> {
    let Some(identity) = process_start else {
        return Ok(());
    };
    loop {
        let Some(snapshot) =
            sage_host_memory::process_memory_snapshot(process_id).map_err(|_| {
                crate::CoreError::ExecutorUnavailable(
                    "The document parser's memory budget could not be observed".into(),
                )
            })?
        else {
            return Ok(());
        };
        if identity != snapshot.process_start_ticks {
            // The original child exited. Never apply its budget to a reused PID.
            return Ok(());
        }
        if snapshot
            .resident_bytes
            .max(snapshot.physical_footprint_bytes)
            > byte_limit
        {
            return Err(crate::CoreError::ExecutionFailed(
                "Document parsing exceeded its memory budget".into(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(all(test, target_os = "macos"))]
mod memory_budget_tests {
    use super::*;

    #[tokio::test]
    async fn document_memory_budget_observes_real_usage_and_refuses_excess() {
        let pid = std::process::id();
        let initial = sage_host_memory::process_memory_snapshot(pid)
            .unwrap()
            .unwrap();
        let result = watch_memory_budget(pid, Some(initial.process_start_ticks), 0).await;
        assert!(result.unwrap_err().to_string().contains("memory budget"));
        assert!(
            timeout(
                Duration::from_millis(30),
                watch_memory_budget(pid, Some(initial.process_start_ticks), u64::MAX)
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn document_memory_budget_does_not_follow_a_reused_or_exited_pid() {
        let pid = std::process::id();
        let initial = sage_host_memory::process_memory_snapshot(pid)
            .unwrap()
            .unwrap();
        watch_memory_budget(pid, Some(initial.process_start_ticks.wrapping_add(1)), 0)
            .await
            .unwrap();
        watch_memory_budget(pid, None, 0).await.unwrap();
    }

    #[tokio::test]
    async fn document_memory_budget_terminates_and_reaps_its_over_budget_child() {
        let mut child = Command::new("/bin/sleep")
            .arg("15")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let initial = sage_host_memory::process_memory_snapshot(pid)
            .unwrap()
            .unwrap();
        assert!(
            watch_memory_budget(pid, Some(initial.process_start_ticks), 0)
                .await
                .is_err()
        );
        settle_failed_worker(&mut child).await;
        assert!(
            child
                .try_wait()
                .unwrap()
                .is_some_and(|status| !status.success())
        );
    }
}

fn worker_path() -> crate::CoreResult<std::path::PathBuf> {
    #[cfg(all(target_os = "macos", debug_assertions))]
    if let Some(path) = std::env::var_os("SAGE_DOCUMENT_WORKER_EXECUTABLE") {
        return canonical_executable(path.into());
    }

    #[cfg(target_os = "macos")]
    {
        let core = std::env::current_exe().map_err(|_| {
            crate::CoreError::ExecutorUnavailable("Sage Core executable path is unavailable".into())
        })?;
        let helpers = core.parent().ok_or_else(|| {
            crate::CoreError::ExecutorUnavailable("Sage Core has no helper directory".into())
        })?;
        let candidate = helpers.join("SageDocumentWorker.app/Contents/MacOS/sage-document-worker");
        canonical_executable(candidate)
    }

    #[cfg(not(target_os = "macos"))]
    {
        Err(crate::CoreError::ExecutorUnavailable(
            "Document parsing is not packaged for this platform".into(),
        ))
    }
}

#[cfg(target_os = "macos")]
fn ocr_worker_path() -> crate::CoreResult<std::path::PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("SAGE_PDF_OCR_WORKER_EXECUTABLE") {
        return canonical_executable(path.into());
    }

    let core = std::env::current_exe().map_err(|_| {
        crate::CoreError::ExecutorUnavailable("Sage Core executable path is unavailable".into())
    })?;
    let helpers = core.parent().ok_or_else(|| {
        crate::CoreError::ExecutorUnavailable("Sage Core has no helper directory".into())
    })?;
    canonical_executable(helpers.join("SagePDFOCRWorker.app/Contents/MacOS/sage-pdf-ocr-worker"))
}

#[cfg(target_os = "macos")]
fn canonical_executable(path: std::path::PathBuf) -> crate::CoreResult<std::path::PathBuf> {
    let path = path.canonicalize().map_err(|_| {
        crate::CoreError::ExecutorUnavailable("The document parser is missing".into())
    })?;
    if !path.is_file() {
        return Err(crate::CoreError::ExecutorUnavailable(
            "The document parser is not a regular file".into(),
        ));
    }
    Ok(path)
}
