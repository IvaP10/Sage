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

const REQUEST_MAGIC: &[u8; 8] = b"SAGEDOC1";
const RESPONSE_MAGIC: &[u8; 8] = b"SAGEDOR1";
const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_TEXT_BYTES: usize = 512 * 1024;
const WORKER_TIMEOUT: Duration = Duration::from_secs(20);
static DOCUMENT_WORKER_LIMIT: Semaphore = Semaphore::const_new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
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
    pub sections: Vec<DocumentSection>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentSection {
    pub location: String,
    pub text: String,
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
    let expected_sha256 = format!("{:x}", Sha256::digest(&source));
    let mut nonce = [0_u8; 32];
    getrandom::fill(&mut nonce).map_err(|_| {
        crate::CoreError::ExecutionFailed("Document worker challenge could not be created".into())
    })?;
    let mut request = Vec::with_capacity(77 + source.len());
    request.extend_from_slice(REQUEST_MAGIC);
    request.extend_from_slice(&nonce);
    request.push(format.code());
    request.extend_from_slice(
        &u32::try_from(source.len())
            .map_err(|_| crate::CoreError::InvalidAction("Document is too large".into()))?
            .to_be_bytes(),
    );
    let source_digest = Sha256::digest(&source);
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
    let response = timeout(WORKER_TIMEOUT, async {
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
        let mut payload = vec![0_u8; length];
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
        if extraction.version != 1
            || extraction.format != format
            || extraction.source_sha256 != expected_sha256
            || extraction.sections.len() > 10_000
            || extraction.sections.iter().any(|section| {
                section.location.len() > 512
                    || section.text.len() > MAX_TEXT_BYTES
                    || section.location.chars().any(char::is_control)
            })
        {
            return Err(crate::CoreError::VerificationFailed(
                "Document worker result did not match its bounded source contract".into(),
            ));
        }
        Ok(extraction)
    })
    .await
    .map_err(|_| {
        crate::CoreError::ExecutionFailed("Document parsing exceeded its 20 second deadline".into())
    })??;
    Ok(response)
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
