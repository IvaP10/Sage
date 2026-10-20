//! Bounded, handle-anchored recursive search over one explicitly authorized
//! directory. It indexes UTF-8 text and supported documents from the sandboxed parser.
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use cap_fs_ext::DirExt;
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{files::PinnedPath, io::bounded_read};
use crate::{CoreError, CoreResult, contracts::FileIdentity};

pub const MAX_RESULTS: u32 = 25;
pub const MAX_ROOT_BYTES: usize = 2_048;
const MAX_DEPTH: usize = 8;
const MAX_ENTRIES: usize = 1_024;
const MAX_FILES: usize = 512;
const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_DOCUMENT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_EXCERPT_CHARS: usize = 320;
const MAX_RESULT_PATH_CHARS: usize = 512;
const MAX_REPORT_BYTES: usize = 8 * 1024;
const INSPECTION_TIME: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    FileName,
    Content,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchHit {
    pub path: String,
    pub kind: MatchKind,
    pub line: Option<u32>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<crate::document_worker_process::DocumentRegion>,
    pub excerpt: String,
    pub file_identity: FileIdentity,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchReport {
    pub version: u32,
    pub root: String,
    pub root_identity: FileIdentity,
    pub query_sha256: String,
    pub max_results: u32,
    pub directories_examined: u32,
    pub files_examined: u32,
    pub bytes_examined: u64,
    pub skipped_entries: u32,
    pub redacted_paths: u32,
    pub complete: bool,
    pub results: Vec<SearchHit>,
}

struct PendingDocument {
    visible_path: String,
    parent_identity: String,
    file_identity: FileIdentity,
    sha256: String,
    format: crate::document_worker_process::DocumentFormat,
    source: PendingSource,
    file: PinnedPath,
}

enum PendingSource {
    Bytes(Vec<u8>),
    Scoped(crate::document_cache::DocumentSource),
}

impl SearchReport {
    pub fn digest(&self) -> CoreResult<String> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(self)?)))
    }

    pub fn summary(&self) -> String {
        format!(
            "Found {} matches in {} files under {}{}",
            self.results.len(),
            self.files_examined,
            self.root,
            if self.complete {
                ""
            } else {
                "; the bounded scan was incomplete"
            }
        )
    }
}

pub(crate) async fn inspect(
    pinned: Option<PinnedPath>,
    root: PathBuf,
    query: String,
    max_results: u32,
) -> CoreResult<SearchReport> {
    inspect_with_cache(pinned, root, query, max_results, None).await
}

pub(crate) async fn inspect_with_cache(
    pinned: Option<PinnedPath>,
    root: PathBuf,
    query: String,
    max_results: u32,
    cache: Option<Arc<crate::document_cache::DocumentCache>>,
) -> CoreResult<SearchReport> {
    if query.trim().is_empty() || query.len() > 512 || !(1..=MAX_RESULTS).contains(&max_results) {
        return Err(CoreError::InvalidAction(
            "Search query or result bound is invalid".into(),
        ));
    }
    let query_for_content = query.to_lowercase();
    let started = Instant::now();
    let cache_enabled = cache.is_some();
    let (mut report, documents, root_pin) = bounded_read(move |cancelled| {
        if query.trim().is_empty() || query.len() > 512 || !(1..=MAX_RESULTS).contains(&max_results)
        {
            return Err(CoreError::InvalidAction(
                "Search query or result bound is invalid".into(),
            ));
        }
        let root_text = root
            .to_str()
            .filter(|value| value.len() <= MAX_ROOT_BYTES && !value.chars().any(char::is_control))
            .ok_or_else(|| {
                CoreError::InvalidAction("Search root must be bounded Unicode".into())
            })?;
        let root_pin = match pinned {
            Some(pinned) => pinned,
            None => PinnedPath::open_directory(&root)?,
        };
        let root_identity = root_pin
            .snapshot_identity()?
            .filter(|identity| identity.directory)
            .ok_or_else(|| CoreError::InvalidAction("Search root must be a directory".into()))?;
        let root_handle = root_pin.directory_handle()?;
        let actual_identity = root_pin.validate_directory_handle(&root_handle)?;
        if actual_identity != root_identity {
            return Err(CoreError::VerificationFailed(
                "Search root changed during preparation".into(),
            ));
        }

        let mut report = SearchReport {
            version: 1,
            root: root_text.to_owned(),
            root_identity,
            query_sha256: format!("{:x}", Sha256::digest(query.as_bytes())),
            max_results,
            directories_examined: 0,
            files_examined: 0,
            bytes_examined: 0,
            skipped_entries: 0,
            redacted_paths: 0,
            complete: true,
            results: Vec::new(),
        };
        let query = query.to_lowercase();
        let mut visited_entries = 0_usize;
        let mut documents = Vec::new();
        scan_directory(
            &root_pin,
            &root_handle,
            &root,
            &root,
            cache_enabled,
            0,
            &query,
            max_results,
            started,
            cancelled,
            &mut visited_entries,
            &mut report,
            &mut documents,
        )?;
        root_pin.validate_directory_handle(&root_handle)?;
        report.complete &= report.skipped_entries == 0 && report.redacted_paths == 0;
        if serde_json::to_vec(&report)?.len() > MAX_REPORT_BYTES {
            return Err(CoreError::ExecutionFailed(
                "Search result exceeded its output bound".into(),
            ));
        }
        Ok((report, documents, root_pin))
    })
    .await?;

    let total_documents = documents.len();
    let expected_root_identity = report.root_identity.clone();
    let mut documents_checked = 0_usize;
    for (index, pending) in documents.into_iter().enumerate() {
        documents_checked = index + 1;
        let PendingDocument {
            visible_path,
            parent_identity,
            file_identity,
            sha256,
            format,
            source,
            file,
        } = pending;
        let remaining = INSPECTION_TIME.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            report.results.retain(|hit| hit.path != visible_path);
            report.skipped_entries = report.skipped_entries.saturating_add(1);
            report.complete = false;
            break;
        }

        let extracted = tokio::time::timeout(remaining, async {
            match source {
                PendingSource::Bytes(bytes) => {
                    crate::document_worker_process::extract(format, bytes)
                        .await
                        .map(crate::document_cache::CachedDocument::unretained)
                }
                PendingSource::Scoped(source) => {
                    cache
                        .as_ref()
                        .ok_or_else(|| {
                            CoreError::ExecutionFailed("Document cache ownership is missing".into())
                        })?
                        .extract(source)
                        .await
                }
            }
        })
        .await;

        let remaining = INSPECTION_TIME.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            report.results.retain(|hit| hit.path != visible_path);
            report.skipped_entries = report.skipped_entries.saturating_add(1);
            report.complete = false;
            break;
        }
        let expected_file_identity = file_identity.clone();
        let expected_parent_identity = parent_identity.clone();
        let validated = tokio::time::timeout(
            remaining,
            bounded_read(move |cancelled| {
                if cancelled.load(Ordering::Acquire) {
                    return Err(CoreError::Cancelled);
                }
                if file.snapshot_identity()?.as_ref() != Some(&expected_file_identity)
                    || file.parent_identity()? != expected_parent_identity
                {
                    return Err(CoreError::VerificationFailed(
                        "Search document changed during parsing".into(),
                    ));
                }
                Ok(())
            }),
        )
        .await;
        match validated {
            Ok(Ok(())) => {}
            Ok(Err(error @ CoreError::VerificationFailed(_))) => return Err(error),
            Ok(Err(CoreError::Timeout(_))) | Err(_) => {
                report.results.retain(|hit| hit.path != visible_path);
                report.skipped_entries = report.skipped_entries.saturating_add(1);
                report.complete = false;
                break;
            }
            Ok(Err(error)) => return Err(error),
        }

        let extraction = match extracted {
            Ok(Ok(extraction)) => extraction,
            _ => {
                report.skipped_entries = report.skipped_entries.saturating_add(1);
                report.complete = false;
                continue;
            }
        };
        report.complete &= extraction.complete;
        for section in &extraction.sections {
            if section.text.to_lowercase().contains(&query_for_content)
                && !push_hit(
                    &mut report,
                    max_results,
                    SearchHit {
                        path: visible_path.clone(),
                        kind: MatchKind::Content,
                        line: None,
                        location: Some(safe_location(&section.location)),
                        region: section.region,
                        excerpt: excerpt(&section.text),
                        file_identity: file_identity.clone(),
                        sha256: Some(sha256.clone()),
                    },
                )
            {
                break;
            }
        }
        if !report.complete && report.results.len() >= max_results as usize {
            break;
        }
    }
    if documents_checked < total_documents {
        report.skipped_entries = report
            .skipped_entries
            .saturating_add((total_documents - documents_checked).min(u32::MAX as usize) as u32);
    }

    let remaining = INSPECTION_TIME.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(CoreError::Timeout(
            "File search exceeded its time budget".into(),
        ));
    }
    match tokio::time::timeout(
        remaining,
        bounded_read(move |cancelled| {
            if cancelled.load(Ordering::Acquire) {
                return Err(CoreError::Cancelled);
            }
            if root_pin.snapshot_identity()?.as_ref() != Some(&expected_root_identity) {
                return Err(CoreError::VerificationFailed(
                    "Search root changed during parsing".into(),
                ));
            }
            Ok(())
        }),
    )
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            return Err(CoreError::Timeout(
                "File search exceeded its time budget".into(),
            ));
        }
    }

    report.complete &= report.skipped_entries == 0 && report.redacted_paths == 0;
    if serde_json::to_vec(&report)?.len() > MAX_REPORT_BYTES {
        return Err(CoreError::ExecutionFailed(
            "Search result exceeded its output bound".into(),
        ));
    }
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn scan_directory(
    pinned: &PinnedPath,
    directory: &Dir,
    absolute_path: &Path,
    authorized_root: &Path,
    cache_enabled: bool,
    depth: usize,
    query: &str,
    max_results: u32,
    started: Instant,
    cancelled: &AtomicBool,
    visited_entries: &mut usize,
    report: &mut SearchReport,
    documents: &mut Vec<PendingDocument>,
) -> CoreResult<()> {
    check(started, cancelled)?;
    let directory_identity = pinned.validate_directory_handle(directory)?;
    report.directories_examined = report.directories_examined.saturating_add(1);
    let mut entries = Vec::new();
    for entry in directory.entries()? {
        check(started, cancelled)?;
        let entry = entry?;
        if entries.len() >= crate::execution::directory::MAX_DIRECTORY_ENTRIES {
            report.complete = false;
            break;
        }
        let name = entry.file_name();
        let kind = entry.file_type()?;
        entries.push((
            name.as_encoded_bytes().to_vec(),
            name,
            kind.is_file(),
            kind.is_dir(),
            kind.is_symlink(),
        ));
    }
    entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));

    for (_, name, is_file, is_directory, is_symlink) in entries {
        check(started, cancelled)?;
        *visited_entries = visited_entries.saturating_add(1);
        if *visited_entries > MAX_ENTRIES {
            report.complete = false;
            return Ok(());
        }
        if is_symlink {
            report.complete = false;
            report.skipped_entries = report.skipped_entries.saturating_add(1);
            continue;
        }
        let Some(name_text) = name.to_str() else {
            report.complete = false;
            report.skipped_entries = report.skipped_entries.saturating_add(1);
            continue;
        };
        let child_path = absolute_path.join(&name);
        if crate::policy::protected_path_reason(&child_path).is_some() {
            report.complete = false;
            report.skipped_entries = report.skipped_entries.saturating_add(1);
            continue;
        }
        let relative_path = child_path
            .strip_prefix(Path::new(&report.root))
            .map_err(|_| {
                CoreError::VerificationFailed("Search escaped its selected folder".into())
            })?;
        let relative_text = relative_path.to_string_lossy();
        let visible_path = crate::redaction::redact_for_persistence(&relative_text);
        let path_reportable = visible_path == relative_text
            && visible_path.chars().count() <= MAX_RESULT_PATH_CHARS
            && !visible_path.chars().any(char::is_control);
        if visible_path != relative_text {
            report.redacted_paths = report.redacted_paths.saturating_add(1);
        }
        if visible_path.chars().count() > MAX_RESULT_PATH_CHARS
            || visible_path.chars().any(char::is_control)
        {
            report.complete = false;
            report.skipped_entries = report.skipped_entries.saturating_add(1);
        }

        if is_directory {
            if depth >= MAX_DEPTH {
                report.complete = false;
                continue;
            }
            let child_pin = PinnedPath::open_directory(&child_path)?;
            let child_handle = directory.open_dir_nofollow(&name)?;
            let child_identity = child_pin.validate_directory_handle(&child_handle)?;
            if !child_identity.directory {
                return Err(CoreError::VerificationFailed(
                    "Search directory changed type during traversal".into(),
                ));
            }
            if name_text.to_lowercase().contains(query)
                && path_reportable
                && !push_hit(
                    report,
                    max_results,
                    SearchHit {
                        path: visible_path.clone(),
                        kind: MatchKind::FileName,
                        line: None,
                        location: None,
                        region: None,
                        excerpt: excerpt(&format!("Folder name: {name_text}")),
                        file_identity: child_identity,
                        sha256: None,
                    },
                )
            {
                return Ok(());
            }
            scan_directory(
                &child_pin,
                &child_handle,
                &child_path,
                authorized_root,
                cache_enabled,
                depth + 1,
                query,
                max_results,
                started,
                cancelled,
                visited_entries,
                report,
                documents,
            )?;
            child_pin.validate_directory_handle(&child_handle)?;
            if report.results.len() >= max_results as usize || *visited_entries > MAX_ENTRIES {
                report.complete = false;
                return Ok(());
            }
            continue;
        }
        if !is_file {
            continue;
        }
        if report.files_examined as usize >= MAX_FILES {
            report.complete = false;
            return Ok(());
        }
        let file = PinnedPath::open(&child_path)?;
        if file.parent_identity()? != directory_identity.key {
            return Err(CoreError::VerificationFailed(
                "Search file parent changed during traversal".into(),
            ));
        }
        let Some(file_identity) = file.snapshot_identity()? else {
            return Err(CoreError::VerificationFailed(
                "Search file disappeared during traversal".into(),
            ));
        };
        if file_identity.directory {
            return Err(CoreError::VerificationFailed(
                "Search file changed type during traversal".into(),
            ));
        }

        let name_matches = name_text.to_lowercase().contains(query);
        let document_format = crate::document_worker_process::DocumentFormat::for_path(&child_path);
        let file_limit = if document_format.is_some() {
            MAX_DOCUMENT_BYTES
        } else {
            MAX_FILE_BYTES
        };
        if file_identity.size > file_limit
            || report.bytes_examined.saturating_add(file_identity.size) > MAX_TOTAL_BYTES
        {
            report.skipped_entries = report.skipped_entries.saturating_add(1);
            report.complete = false;
            if name_matches
                && path_reportable
                && !push_hit(
                    report,
                    max_results,
                    SearchHit {
                        path: visible_path,
                        kind: MatchKind::FileName,
                        line: None,
                        location: None,
                        region: None,
                        excerpt: excerpt(&format!(
                            "File name: {name_text}; content was outside the scan bound"
                        )),
                        file_identity,
                        sha256: None,
                    },
                )
            {
                return Ok(());
            }
            continue;
        }

        let bytes = file.read(file_limit)?;
        report.files_examined = report.files_examined.saturating_add(1);
        report.bytes_examined = report.bytes_examined.saturating_add(bytes.len() as u64);
        if file.snapshot_identity()?.as_ref() != Some(&file_identity)
            || file.parent_identity()? != directory_identity.key
        {
            return Err(CoreError::VerificationFailed(
                "Search file changed while it was being read".into(),
            ));
        }
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        if name_matches
            && path_reportable
            && !push_hit(
                report,
                max_results,
                SearchHit {
                    path: visible_path.clone(),
                    kind: MatchKind::FileName,
                    line: None,
                    location: None,
                    region: None,
                    excerpt: excerpt(&format!("File name: {name_text}")),
                    file_identity: file_identity.clone(),
                    sha256: Some(sha256.clone()),
                },
            )
        {
            return Ok(());
        }

        if let Some(format) = document_format {
            let source = if cache_enabled {
                PendingSource::Scoped(crate::document_cache::DocumentSource::from_authorized_read(
                    authorized_root,
                    &child_path,
                    &file_identity,
                    format,
                    bytes,
                )?)
            } else {
                PendingSource::Bytes(bytes)
            };
            documents.push(PendingDocument {
                visible_path,
                parent_identity: directory_identity.key.clone(),
                file_identity,
                sha256,
                format,
                source,
                file,
            });
            continue;
        }

        let Ok(text) = std::str::from_utf8(&bytes) else {
            report.skipped_entries = report.skipped_entries.saturating_add(1);
            report.complete = false;
            continue;
        };
        for (line_index, line) in text.lines().enumerate() {
            check(started, cancelled)?;
            if line.to_lowercase().contains(query) {
                let excerpt = excerpt(line);
                if !push_hit(
                    report,
                    max_results,
                    SearchHit {
                        path: visible_path.clone(),
                        kind: MatchKind::Content,
                        line: Some((line_index + 1).min(u32::MAX as usize) as u32),
                        location: None,
                        region: None,
                        excerpt: excerpt.chars().take(MAX_EXCERPT_CHARS).collect(),
                        file_identity: file_identity.clone(),
                        sha256: Some(sha256.clone()),
                    },
                ) {
                    return Ok(());
                }
            }
        }
    }
    pinned.validate_directory_handle(directory)?;
    Ok(())
}

fn push_hit(report: &mut SearchReport, max_results: u32, hit: SearchHit) -> bool {
    if report.results.len() >= max_results as usize {
        report.complete = false;
        return false;
    }
    report.results.push(hit);
    if serde_json::to_vec(report).map_or(true, |encoded| {
        encoded.len() > MAX_REPORT_BYTES.saturating_sub(32)
    }) {
        report.results.pop();
        report.complete = false;
        return false;
    }
    true
}

fn excerpt(text: &str) -> String {
    crate::redaction::redact_for_persistence(text)
        .chars()
        .map(|character| {
            if character.is_control() {
                '�'
            } else {
                character
            }
        })
        .take(MAX_EXCERPT_CHARS)
        .collect()
}

fn safe_location(text: &str) -> String {
    crate::redaction::redact_for_persistence(text)
        .chars()
        .map(|character| {
            if character.is_control() {
                '�'
            } else {
                character
            }
        })
        .take(160)
        .collect()
}

fn check(started: Instant, cancelled: &AtomicBool) -> CoreResult<()> {
    if cancelled.load(Ordering::Acquire) {
        return Err(CoreError::Cancelled);
    }
    if started.elapsed() > INSPECTION_TIME {
        return Err(CoreError::Timeout(
            "File search exceeded its time budget".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    struct OCRRegionParser;

    #[async_trait::async_trait]
    impl crate::document_cache::DocumentParser for OCRRegionParser {
        async fn parse(
            &self,
            format: crate::document_worker_process::DocumentFormat,
            source: Vec<u8>,
        ) -> CoreResult<crate::document_worker_process::DocumentExtraction> {
            Ok(crate::document_worker_process::DocumentExtraction {
                version: 1,
                format,
                source_sha256: format!("{:x}", sha2::Sha256::digest(&source)),
                complete: true,
                ocr_pages: Vec::new(),
                sections: vec![crate::document_worker_process::DocumentSection {
                    location: "page:1".into(),
                    text: "42817".into(),
                    region: Some(crate::document_worker_process::DocumentRegion {
                        x: 0.125,
                        y: 0.25,
                        width: 0.5,
                        height: 0.125,
                    }),
                }],
            })
        }
    }

    #[tokio::test]
    async fn document_search_preserves_the_matching_ocr_page_region() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("scan.pdf"), b"bounded PDF fixture bytes").unwrap();
        let cache = crate::document_cache::DocumentCache::for_test(Arc::new(OCRRegionParser));

        let report = inspect_with_cache(None, root, "42817".into(), 4, Some(cache))
            .await
            .unwrap();

        assert!(report.complete);
        assert_eq!(report.results.len(), 1);
        assert_eq!(report.results[0].location.as_deref(), Some("page:1"));
        assert_eq!(
            report.results[0].region,
            Some(crate::document_worker_process::DocumentRegion {
                x: 0.125,
                y: 0.25,
                width: 0.5,
                height: 0.125,
            })
        );
    }

    #[tokio::test]
    async fn search_finds_recursive_utf8_matches_and_reports_result_truncation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("notes")).unwrap();
        std::fs::write(
            root.join("notes/lecture.txt"),
            "first line\nAttention appears here\n",
        )
        .unwrap();
        std::fs::write(root.join("other.txt"), "attention again\n").unwrap();

        let pin = PinnedPath::open_directory(&root).unwrap();
        let report = inspect(Some(pin), root.clone(), "attention".into(), 10)
            .await
            .unwrap();
        assert!(report.complete);
        assert_eq!(report.results.len(), 2);
        assert!(
            report
                .results
                .iter()
                .any(|hit| { hit.path.ends_with("notes/lecture.txt") && hit.line == Some(2) })
        );

        let pin = PinnedPath::open_directory(&root).unwrap();
        let limited = inspect(Some(pin), root, "attention".into(), 1)
            .await
            .unwrap();
        assert_eq!(limited.results.len(), 1);
        assert!(!limited.complete);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn search_does_not_follow_symbolic_links_outside_the_selected_root() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let selected = root.join("selected");
        let outside = root.join("outside");
        std::fs::create_dir(&selected).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("private.txt"), "needle outside\n").unwrap();
        symlink(&outside, selected.join("linked")).unwrap();

        let pin = PinnedPath::open_directory(&selected).unwrap();
        let report = inspect(Some(pin), selected.clone(), "needle".into(), 10)
            .await
            .unwrap();
        assert!(report.results.is_empty());
        assert!(!report.complete);
        assert_eq!(report.skipped_entries, 1);
    }
}
