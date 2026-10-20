//! Volatile derived data for bytes freshly read through the file broker.
//! A cache entry never opens a path or authorizes a read.

use std::{
    collections::HashMap,
    ops::Deref,
    path::Path,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use uuid::Uuid;
use zeroize::Zeroize;

use crate::{
    CoreError, CoreResult,
    contracts::FileIdentity,
    document_worker_process::{DocumentExtraction, DocumentFormat},
};

const MAX_ENTRIES: usize = 16;
const MAX_RETAINED_BYTES: usize = 8 * 1024 * 1024;
const MAX_ENTRY_BYTES: usize = 1024 * 1024;
const MAX_AGE: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct DocumentCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub coalesced_hits: u64,
    pub parser_calls: u64,
    pub evictions: u64,
    pub retained_entries: usize,
    /// Charged allocation capacity, including entry overhead; not process RSS.
    pub retained_bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    scope: [u8; 32],
    content: [u8; 32],
    format: DocumentFormat,
}

pub(crate) struct DocumentSource {
    key: Key,
    source_sha256: String,
    bytes: Vec<u8>,
}

impl DocumentSource {
    /// Call on the bounded file lane, after the current grant and pinned read.
    /// Scope and file identity fence reuse; the digest covers every source byte.
    pub(crate) fn from_authorized_read(
        boundary: &Path,
        path: &Path,
        identity: &FileIdentity,
        format: DocumentFormat,
        bytes: Vec<u8>,
    ) -> CoreResult<Self> {
        crate::resources::validate_file_path(boundary)?;
        crate::resources::validate_file_path(path)?;
        if !boundary.is_absolute()
            || !path.is_absolute()
            || !path.starts_with(boundary)
            || identity.directory
            || identity.size != bytes.len() as u64
            || bytes.is_empty()
            || bytes.len() > crate::document_worker_process::MAX_SOURCE_BYTES
        {
            return Err(CoreError::InvalidAction(
                "Document cache requires a complete current scoped file read".into(),
            ));
        }
        let mut scope = Sha256::new();
        scope.update(b"sage-document-cache-v1");
        let identity_json = serde_json::to_vec(identity)?;
        for field in [
            boundary.as_os_str().as_encoded_bytes(),
            path.as_os_str().as_encoded_bytes(),
            &identity_json,
        ] {
            scope.update((field.len() as u64).to_be_bytes());
            scope.update(field);
        }
        let content = Sha256::digest(&bytes);
        let source_sha256 = format!("{content:x}");
        Ok(Self {
            key: Key {
                scope: scope.finalize().into(),
                content: content.into(),
                format,
            },
            source_sha256,
            bytes,
        })
    }
}

impl Drop for DocumentSource {
    fn drop(&mut self) {
        self.bytes.zeroize();
    }
}

pub(crate) struct CachedDocument(DocumentExtraction);

impl CachedDocument {
    pub(crate) fn unretained(extraction: DocumentExtraction) -> Arc<Self> {
        Arc::new(Self(extraction))
    }
}

impl Deref for CachedDocument {
    type Target = DocumentExtraction;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for CachedDocument {
    fn drop(&mut self) {
        self.0.source_sha256.zeroize();
        for section in &mut self.0.sections {
            section.location.zeroize();
            section.text.zeroize();
        }
    }
}

#[async_trait]
pub(crate) trait DocumentParser: Send + Sync {
    async fn parse(
        &self,
        format: DocumentFormat,
        source: Vec<u8>,
    ) -> CoreResult<DocumentExtraction>;
}

struct WorkerParser;

#[async_trait]
impl DocumentParser for WorkerParser {
    async fn parse(
        &self,
        format: DocumentFormat,
        source: Vec<u8>,
    ) -> CoreResult<DocumentExtraction> {
        crate::document_worker_process::extract(format, source).await
    }
}

#[derive(Clone, Copy)]
struct Limits {
    entries: usize,
    bytes: usize,
    entry_bytes: usize,
    age: Duration,
}

struct Entry {
    document: Arc<CachedDocument>,
    charged: usize,
    expires: Instant,
    used: Instant,
}

struct State {
    entries: HashMap<Key, Entry>,
    epoch: Uuid,
    driver_running: bool,
    stats: DocumentCacheStats,
}

impl State {
    fn prune(&mut self, now: Instant) {
        let stats = &mut self.stats;
        self.entries.retain(|_, entry| {
            if entry.expires > now {
                return true;
            }
            stats.retained_bytes = stats.retained_bytes.saturating_sub(entry.charged);
            stats.evictions = stats.evictions.saturating_add(1);
            false
        });
    }

    fn hit(&mut self, key: &Key, now: Instant, coalesced: bool) -> Option<Arc<CachedDocument>> {
        self.prune(now);
        let entry = self.entries.get_mut(key)?;
        entry.used = now;
        self.stats.hits = self.stats.hits.saturating_add(1);
        if coalesced {
            self.stats.coalesced_hits = self.stats.coalesced_hits.saturating_add(1);
        }
        Some(entry.document.clone())
    }

    fn remove(&mut self, key: &Key) {
        if let Some(entry) = self.entries.remove(key) {
            self.stats.retained_bytes = self.stats.retained_bytes.saturating_sub(entry.charged);
            self.stats.evictions = self.stats.evictions.saturating_add(1);
        }
    }
}

pub(crate) struct DocumentCache {
    parser: Arc<dyn DocumentParser>,
    state: Mutex<State>,
    // Parser workers already share one process slot. A miss rechecks the cache
    // after admission so simultaneous reads do not parse the same bytes twice.
    misses: AsyncMutex<()>,
    expiry_changed: Arc<Notify>,
    limits: Limits,
}

impl Default for DocumentCache {
    fn default() -> Self {
        Self::with_parser(
            Arc::new(WorkerParser),
            Limits {
                entries: MAX_ENTRIES,
                bytes: MAX_RETAINED_BYTES,
                entry_bytes: MAX_ENTRY_BYTES,
                age: MAX_AGE,
            },
        )
    }
}

impl DocumentCache {
    #[cfg(test)]
    pub(crate) fn for_test(parser: Arc<dyn DocumentParser>) -> Arc<Self> {
        Arc::new(Self {
            parser,
            ..Self::default()
        })
    }

    fn with_parser(parser: Arc<dyn DocumentParser>, limits: Limits) -> Self {
        Self {
            parser,
            state: Mutex::new(State {
                entries: HashMap::new(),
                epoch: Uuid::new_v4(),
                driver_running: false,
                stats: DocumentCacheStats::default(),
            }),
            misses: AsyncMutex::new(()),
            expiry_changed: Arc::new(Notify::new()),
            limits,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) async fn extract(
        self: &Arc<Self>,
        mut source: DocumentSource,
    ) -> CoreResult<Arc<CachedDocument>> {
        let epoch = {
            let mut state = self.state();
            if let Some(document) = state.hit(&source.key, Instant::now(), false) {
                return Ok(document);
            }
            state.stats.misses = state.stats.misses.saturating_add(1);
            state.epoch
        };
        let _lane = self.misses.lock().await;
        {
            let mut state = self.state();
            if epoch == state.epoch
                && let Some(document) = state.hit(&source.key, Instant::now(), true)
            {
                return Ok(document);
            }
            state.stats.parser_calls = state.stats.parser_calls.saturating_add(1);
        }
        let extraction = self
            .parser
            .parse(source.key.format, std::mem::take(&mut source.bytes))
            .await?;
        crate::document_worker_process::validate_extraction(
            &extraction,
            source.key.format,
            &source.source_sha256,
        )?;
        let document = Arc::new(CachedDocument(extraction));
        let charged = retained_capacity(&document);
        let now = Instant::now();
        let start_driver = {
            let mut state = self.state();
            state.prune(now);
            if state.epoch != epoch
                || charged > self.limits.entry_bytes
                || charged > self.limits.bytes
                || self.limits.entries == 0
                || self.limits.age.is_zero()
            {
                return Ok(document);
            }
            while state.entries.len() >= self.limits.entries
                || state.stats.retained_bytes.saturating_add(charged) > self.limits.bytes
            {
                let Some(key) = state
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.used)
                    .map(|(key, _)| *key)
                else {
                    break;
                };
                state.remove(&key);
            }
            state.stats.retained_bytes = state.stats.retained_bytes.saturating_add(charged);
            state.entries.insert(
                source.key,
                Entry {
                    document: document.clone(),
                    charged,
                    expires: now.checked_add(self.limits.age).unwrap_or(now),
                    used: now,
                },
            );
            let start = !state.driver_running;
            state.driver_running = true;
            start
        };
        self.expiry_changed.notify_one();
        if start_driver {
            tokio::spawn(expire(Arc::downgrade(self), self.expiry_changed.clone()));
        }
        Ok(document)
    }

    pub(crate) fn clear(&self) {
        let mut state = self.state();
        state.epoch = Uuid::new_v4();
        state.stats.evictions = state
            .stats
            .evictions
            .saturating_add(state.entries.len() as u64);
        state.entries.clear();
        state.stats.retained_bytes = 0;
        self.expiry_changed.notify_one();
    }

    pub(crate) fn stats(&self) -> DocumentCacheStats {
        let mut state = self.state();
        state.prune(Instant::now());
        DocumentCacheStats {
            retained_entries: state.entries.len(),
            ..state.stats
        }
    }
}

async fn expire(cache: Weak<DocumentCache>, changed: Arc<Notify>) {
    loop {
        let Some(cache) = cache.upgrade() else { return };
        let deadline = {
            let mut state = cache.state();
            state.prune(Instant::now());
            let next = state.entries.values().map(|entry| entry.expires).min();
            if next.is_none() {
                state.driver_running = false;
            }
            next
        };
        drop(cache);
        let Some(deadline) = deadline else { return };
        tokio::select! {
            _ = tokio::time::sleep_until(deadline.into()) => {},
            _ = changed.notified() => {},
        }
    }
}

fn retained_capacity(document: &CachedDocument) -> usize {
    let extraction = &document.0;
    // Fixed charge also covers the key, Arc counters and map entry bookkeeping.
    let mut bytes = 256usize
        .saturating_add(std::mem::size_of::<CachedDocument>())
        .saturating_add(extraction.source_sha256.capacity())
        .saturating_add(
            extraction
                .ocr_pages
                .capacity()
                .saturating_mul(std::mem::size_of::<u32>()),
        )
        .saturating_add(
            extraction
                .sections
                .capacity()
                .saturating_mul(std::mem::size_of::<
                    crate::document_worker_process::DocumentSection,
                >()),
        );
    for section in &extraction.sections {
        bytes = bytes
            .saturating_add(section.location.capacity())
            .saturating_add(section.text.capacity())
            .saturating_add(if section.region.is_some() {
                std::mem::size_of::<crate::document_worker_process::DocumentRegion>()
            } else {
                0
            });
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document_worker_process::DocumentSection;
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

    #[derive(Default)]
    struct Parser {
        calls: AtomicUsize,
        blocked: AtomicBool,
        invalid: AtomicU8,
        entered: Notify,
        release: Notify,
    }

    #[async_trait]
    impl DocumentParser for Parser {
        async fn parse(
            &self,
            format: DocumentFormat,
            bytes: Vec<u8>,
        ) -> CoreResult<DocumentExtraction> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            if self.blocked.load(Ordering::SeqCst) {
                self.release.notified().await;
            }
            let invalid = self.invalid.load(Ordering::SeqCst);
            if invalid == 1 {
                return Err(CoreError::ExecutionFailed("Fixture parser failed".into()));
            }
            Ok(DocumentExtraction {
                version: if invalid == 5 { 2 } else { 1 },
                format: if invalid == 3 {
                    if format == DocumentFormat::Pdf {
                        DocumentFormat::Docx
                    } else {
                        DocumentFormat::Pdf
                    }
                } else {
                    format
                },
                source_sha256: if invalid == 2 {
                    "0".repeat(64)
                } else {
                    format!("{:x}", Sha256::digest(&bytes))
                },
                complete: true,
                ocr_pages: Vec::new(),
                sections: vec![DocumentSection {
                    location: if invalid == 4 {
                        "paragraph:\n1".into()
                    } else {
                        "paragraph:1".into()
                    },
                    text: if invalid == 6 {
                        "x".repeat(512 * 1024 + 1)
                    } else {
                        String::from_utf8(bytes).unwrap()
                    },
                    region: None,
                }],
            })
        }
    }

    fn source(name: &str, text: &str) -> DocumentSource {
        DocumentSource::from_authorized_read(
            Path::new("/workspace"),
            &Path::new("/workspace").join(name),
            &FileIdentity {
                key: format!("file:{name}"),
                size: text.len() as u64,
                modified: "fixed metadata".into(),
                directory: false,
            },
            DocumentFormat::Docx,
            text.as_bytes().to_vec(),
        )
        .unwrap()
    }

    fn cache(parser: Arc<Parser>) -> Arc<DocumentCache> {
        DocumentCache::for_test(parser)
    }

    async fn until(mut condition: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !condition() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn document_cache_reuse_requires_exact_content_file_identity_scope_and_format() {
        let parser = Arc::new(Parser::default());
        let cache = cache(parser.clone());
        let first = cache.extract(source("paper.docx", "alpha")).await.unwrap();
        let hit = cache.extract(source("paper.docx", "alpha")).await.unwrap();
        assert!(Arc::ptr_eq(&first, &hit));
        // Same inode, size and timestamp cannot hide different source bytes.
        assert_eq!(
            cache
                .extract(source("paper.docx", "omega"))
                .await
                .unwrap()
                .sections[0]
                .text,
            "omega"
        );
        cache
            .extract(source("renamed.docx", "alpha"))
            .await
            .unwrap();
        let identity = DocumentSource::from_authorized_read(
            Path::new("/workspace"),
            Path::new("/workspace/paper.docx"),
            &FileIdentity {
                key: "replacement inode".into(),
                size: 5,
                modified: "fixed metadata".into(),
                directory: false,
            },
            DocumentFormat::Docx,
            b"alpha".to_vec(),
        )
        .unwrap();
        cache.extract(identity).await.unwrap();
        let changed_scope = DocumentSource::from_authorized_read(
            Path::new("/"),
            Path::new("/workspace/paper.docx"),
            &FileIdentity {
                key: "file:paper.docx".into(),
                size: 5,
                modified: "fixed metadata".into(),
                directory: false,
            },
            DocumentFormat::Docx,
            b"alpha".to_vec(),
        )
        .unwrap();
        cache.extract(changed_scope).await.unwrap();
        let format = DocumentSource::from_authorized_read(
            Path::new("/workspace"),
            Path::new("/workspace/paper.docx"),
            &FileIdentity {
                key: "file:paper.docx".into(),
                size: 5,
                modified: "fixed metadata".into(),
                directory: false,
            },
            DocumentFormat::Pdf,
            b"alpha".to_vec(),
        )
        .unwrap();
        cache.extract(format).await.unwrap();
        assert_eq!(parser.calls.load(Ordering::SeqCst), 6);
        assert_eq!(cache.stats().hits, 1);
    }

    #[test]
    fn document_cache_cannot_be_looked_up_without_complete_scoped_source_bytes() {
        let identity = FileIdentity {
            key: "file:one".into(),
            size: 5,
            modified: "same".into(),
            directory: false,
        };
        assert!(
            DocumentSource::from_authorized_read(
                Path::new("/selected"),
                Path::new("/outside/paper.docx"),
                &identity,
                DocumentFormat::Docx,
                b"alpha".to_vec()
            )
            .is_err()
        );
        for (size, directory, bytes) in [
            (6, false, b"alpha".to_vec()),
            (5, true, b"alpha".to_vec()),
            (0, false, Vec::new()),
            (16 * 1024 * 1024 + 1, false, vec![1; 16 * 1024 * 1024 + 1]),
        ] {
            let metadata = FileIdentity {
                size,
                directory,
                ..identity.clone()
            };
            assert!(
                DocumentSource::from_authorized_read(
                    Path::new("/selected"),
                    Path::new("/selected/paper.docx"),
                    &metadata,
                    DocumentFormat::Docx,
                    bytes
                )
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn document_cache_coalesces_simultaneous_misses_without_blocking_warm_hits() {
        let parser = Arc::new(Parser::default());
        let cache = cache(parser.clone());
        cache.extract(source("warm.docx", "warm")).await.unwrap();
        parser.blocked.store(true, Ordering::SeqCst);
        let first = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.extract(source("cold.docx", "cold")).await })
        };
        until(|| parser.calls.load(Ordering::SeqCst) == 2).await;
        let second = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.extract(source("cold.docx", "cold")).await })
        };
        until(|| cache.stats().misses == 3).await;
        let warm = tokio::time::timeout(
            Duration::from_millis(100),
            cache.extract(source("warm.docx", "warm")),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(warm.sections[0].text, "warm");
        parser.blocked.store(false, Ordering::SeqCst);
        parser.release.notify_one();
        let first = first.await.unwrap().unwrap();
        let second = second.await.unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(parser.calls.load(Ordering::SeqCst), 2);
        assert_eq!(cache.stats().coalesced_hits, 1);
    }

    #[tokio::test]
    async fn document_cache_forgetting_fences_accepted_and_queued_old_results() {
        let parser = Arc::new(Parser::default());
        parser.blocked.store(true, Ordering::SeqCst);
        let cache = cache(parser.clone());
        let first = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.extract(source("paper.docx", "alpha")).await })
        };
        until(|| parser.calls.load(Ordering::SeqCst) == 1).await;
        let second = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.extract(source("paper.docx", "alpha")).await })
        };
        until(|| cache.stats().misses == 2).await;
        cache.clear();
        parser.blocked.store(false, Ordering::SeqCst);
        parser.release.notify_one();
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        assert_eq!(cache.stats().retained_entries, 0);
        cache.extract(source("paper.docx", "alpha")).await.unwrap();
        assert_eq!(parser.calls.load(Ordering::SeqCst), 3);
        assert_eq!(cache.stats().retained_entries, 1);
    }

    #[tokio::test]
    async fn document_cache_parser_failures_and_wrong_source_contracts_are_never_reused() {
        for invalid in 1..=6 {
            let parser = Arc::new(Parser::default());
            parser.invalid.store(invalid, Ordering::SeqCst);
            let cache = cache(parser.clone());
            assert!(cache.extract(source("paper.docx", "alpha")).await.is_err());
            assert_eq!(cache.stats().retained_entries, 0);
            parser.invalid.store(0, Ordering::SeqCst);
            cache.extract(source("paper.docx", "alpha")).await.unwrap();
            assert_eq!(parser.calls.load(Ordering::SeqCst), 2);
        }
    }

    #[tokio::test]
    async fn document_cache_enforces_entry_and_byte_limits_and_evicts_least_recent_use() {
        let parser = Arc::new(Parser::default());
        let mut cache = cache(parser.clone());
        Arc::get_mut(&mut cache).unwrap().limits.entries = 2;
        cache.extract(source("a.docx", "alpha")).await.unwrap();
        cache.extract(source("b.docx", "alpha")).await.unwrap();
        cache.extract(source("a.docx", "alpha")).await.unwrap();
        cache.extract(source("c.docx", "alpha")).await.unwrap();
        cache.extract(source("a.docx", "alpha")).await.unwrap();
        assert_eq!(parser.calls.load(Ordering::SeqCst), 3);
        cache.extract(source("b.docx", "alpha")).await.unwrap();
        assert_eq!(parser.calls.load(Ordering::SeqCst), 4);
        assert_eq!(cache.stats().retained_entries, 2);
        assert!(cache.stats().retained_bytes <= MAX_RETAINED_BYTES);

        let mut tiny = DocumentCache::for_test(parser.clone());
        Arc::get_mut(&mut tiny).unwrap().limits.bytes = 1;
        for _ in 0..2 {
            tiny.extract(source("a.docx", "alpha")).await.unwrap();
        }
        assert_eq!(tiny.stats().retained_entries, 0);
        assert_eq!(tiny.stats().parser_calls, 2);
    }

    #[tokio::test]
    async fn document_cache_expiry_removes_idle_entries_and_hits_do_not_extend_retention() {
        let parser = Arc::new(Parser::default());
        let mut cache = cache(parser);
        Arc::get_mut(&mut cache).unwrap().limits.age = Duration::from_millis(100);
        let input = source("a.docx", "alpha");
        let key = input.key;
        cache.extract(input).await.unwrap();
        let expires = cache.state().entries[&key].expires;
        cache.extract(source("a.docx", "alpha")).await.unwrap();
        assert_eq!(cache.state().entries[&key].expires, expires);
        // Direct state inspection deliberately does not perform lazy pruning.
        until(|| cache.state().entries.is_empty()).await;
        assert_eq!(cache.stats().retained_bytes, 0);
    }

    #[tokio::test]
    async fn document_cache_expiry_driver_does_not_retain_its_owner() {
        let cache = cache(Arc::new(Parser::default()));
        cache.extract(source("paper.docx", "alpha")).await.unwrap();
        let weak = Arc::downgrade(&cache);
        drop(cache);
        until(|| weak.upgrade().is_none()).await;
    }
}
