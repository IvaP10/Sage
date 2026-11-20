//! The dated download query is scoped to one reviewed folder and Chrome session.
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Days, Local, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    CoreError, CoreResult,
    capability::{CapabilityGrant, CapabilityResource},
    execution::{
        bridge::AdapterBridge,
        files::{MAX_BYTES, PinnedPath},
    },
    folder_topics,
};

pub(crate) use crate::browser_download::HISTORY_ACTION as ACTION;
pub(crate) const RECHECK: &str = "observe_download_history";
const MAX_WINDOW_MS: i64 = 31 * 86_400_000;
const BROWSER: &str = "browser";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub from_unix_ms: i64,
    pub before_unix_ms: i64,
}

impl Window {
    fn validate(&self) -> bool {
        self.from_unix_ms > 0
            && self.before_unix_ms > self.from_unix_ms
            && self.before_unix_ms - self.from_unix_ms <= MAX_WINDOW_MS
            && self.before_unix_ms <= (Utc::now().timestamp_millis() + 86_400_000 * 2)
    }

    fn includes(&self, time: i64) -> bool {
        self.from_unix_ms <= time && time < self.before_unix_ms
    }

    pub(crate) fn local_date(expression: &str, requested_at: DateTime<Utc>) -> Option<Self> {
        let local = requested_at.with_timezone(&Local).date_naive();
        let date = match expression.to_ascii_lowercase().as_str() {
            "today" => local,
            "yesterday" => local.checked_sub_days(Days::new(1))?,
            date => NaiveDate::parse_from_str(date.strip_prefix("on ")?, "%Y-%m-%d").ok()?,
        };
        let first = |date: NaiveDate| {
            (0..24 * 60).find_map(|minute| {
                Local
                    .from_local_datetime(&date.and_hms_opt(minute / 60, minute % 60, 0)?)
                    .earliest()
                    .map(|time| time.timestamp_millis())
            })
        };
        let window = Self {
            from_unix_ms: first(date)?,
            before_unix_ms: first(date.checked_add_days(Days::new(1))?)?,
        };
        window.validate().then_some(window)
    }

    pub(crate) fn display(&self) -> CoreResult<String> {
        let local = |time| {
            DateTime::<Utc>::from_timestamp_millis(time)
                .map(|date| {
                    date.with_timezone(&Local)
                        .format("%d %b %Y %H:%M:%S%.3f %:z")
                        .to_string()
                })
                .ok_or_else(|| invalid("The download time is invalid."))
        };
        Ok(format!(
            "From {} until {} (exclusive)",
            local(self.from_unix_ms)?,
            local(self.before_unix_ms)?
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rename {
    pub topic: String,
    pub extension: String,
    pub window: Window,
    pub stem: String,
}

impl Rename {
    pub(crate) fn validate(&self) -> CoreResult<()> {
        if !self.window.validate()
            || !folder_topics::valid_subject(&self.topic)
            || self.extension.is_empty()
            || self.extension.len() > 16
            || !self
                .extension
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric())
            || !folder_topics::supported(&self.extension)
            || !valid_stem(&self.stem)
        {
            return Err(invalid(
                "Choose one supported document type, a topic, an exact download time range and a new name.",
            ));
        }
        Ok(())
    }

    pub(crate) fn subject(&self) -> folder_topics::Subject<'_> {
        folder_topics::Subject {
            topic: &self.topic,
            extensions: std::slice::from_ref(&self.extension),
        }
    }

    pub(crate) fn filename(&self, original: &Path) -> CoreResult<String> {
        let extension = original
            .extension()
            .and_then(|ext| ext.to_str())
            .filter(|ext| ext.eq_ignore_ascii_case(&self.extension))
            .ok_or_else(changed)?;
        Ok(format!("{}.{extension}", self.stem))
    }

    pub(crate) fn scope_json(&self, root: &Path, session: &str) -> CoreResult<String> {
        self.validate()?;
        Ok(serde_json::to_string(&json!({
            "browser_session": session,
            "root": root,
            "extension": self.extension,
            "from_unix_ms": self.window.from_unix_ms,
            "before_unix_ms": self.window.before_unix_ms,
        }))?)
    }
}

fn valid_stem(stem: &str) -> bool {
    !stem.is_empty()
        && stem.len() <= 230
        && stem.trim() == stem
        && !stem.starts_with('.')
        && !stem.ends_with('.')
        && !stem.contains(['/', '\\', ':'])
        && !stem.chars().any(char::is_control)
}

pub(crate) fn schema() -> Value {
    json!({
        "type":"object","additionalProperties":false,"required":["topic","extension","window","stem"],
        "properties":{
            "topic":{"type":"string","minLength":1,"maxLength":240},
            "extension":{"type":"string","minLength":1,"maxLength":16,"pattern":"^[A-Za-z0-9]+$"},
            "window":{"type":"object","additionalProperties":false,"required":["from_unix_ms","before_unix_ms"],
                "properties":{
                    "from_unix_ms":{"type":"integer","minimum":1,"maximum":9_007_199_254_740_991_i64},
                    "before_unix_ms":{"type":"integer","minimum":1,"maximum":9_007_199_254_740_991_i64}
                }},
            "stem":{"type":"string","minLength":1,"maxLength":230,"description":"New base name. Sage preserves the original extension."}
        }
    })
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}

pub(crate) fn changed() -> CoreError {
    CoreError::ApprovalRejected(
        "The reviewed Chrome downloads or local file changed. Start a fresh search.".into(),
    )
}

pub(crate) fn unavailable() -> CoreError {
    CoreError::ExecutorUnavailable("Connect Sage Browser Companion and allow Downloads to find a file by Chrome download time.".into())
}

pub(crate) async fn ready_session(adapters: &AdapterBridge) -> CoreResult<String> {
    let session = adapters.session_id(BROWSER).await.ok_or_else(unavailable)?;
    if session.parse::<Uuid>().ok().is_none_or(|id| id.is_nil())
        || !adapters
            .supports_feature(BROWSER, crate::browser_download::HISTORY_FEATURE)
            .await
        || !adapters
            .request_in_session(
                BROWSER,
                &session,
                crate::browser_download::READINESS,
                json!({}),
            )
            .await?
            .get("allowed")
            .is_some_and(|allowed| allowed.as_bool() == Some(true))
    {
        return Err(unavailable());
    }
    Ok(session)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub id: i32,
    pub path: PathBuf,
    pub started_at_unix_ms: i64,
    pub finished_at_unix_ms: i64,
    pub bytes: u64,
}

impl Record {
    pub(crate) fn observed_file(&self, pinned: &PinnedPath) -> CoreResult<()> {
        if !crate::browser_download::file_matches_transfer(
            pinned,
            self.bytes,
            self.started_at_unix_ms,
            self.finished_at_unix_ms,
        )? {
            return Err(changed());
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    lease_id: Uuid,
    records: Vec<Record>,
}

fn checked(
    history: History,
    lease: Uuid,
    request: &Rename,
    root: &Path,
) -> CoreResult<Vec<Record>> {
    if lease.is_nil()
        || history.lease_id != lease
        || history.records.len() > folder_topics::MAX_CANDIDATES
    {
        return Err(changed());
    }
    let mut ids = BTreeSet::new();
    let mut paths = BTreeSet::new();
    let mut records = history.records;
    for record in &records {
        crate::resources::validate_file_path(&record.path)?;
        if record.id < 0
            || !ids.insert(record.id)
            || !paths.insert(record.path.clone())
            || record.path.parent() != Some(root)
            || record
                .path
                .to_str()
                .is_none_or(|path| path.len() > 4096 || path.chars().any(char::is_control))
            || !record
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| !name.starts_with('.') && request.subject().applies(name))
            || record.bytes == 0
            || record.bytes > MAX_BYTES
            || !request.window.includes(record.finished_at_unix_ms)
            || record.started_at_unix_ms <= 0
            || record.started_at_unix_ms > record.finished_at_unix_ms
            || record.finished_at_unix_ms > Utc::now().timestamp_millis() + 1_000
        {
            return Err(changed());
        }
    }
    records.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(records)
}

pub(crate) async fn read(
    adapters: &AdapterBridge,
    request: &Rename,
    root: &Path,
    session: &str,
    grant: &CapabilityGrant,
) -> CoreResult<Vec<Record>> {
    let scope = request.scope_json(root, session)?;
    if grant.worker_session.as_deref() != Some(session) {
        return Err(changed());
    }
    let value = adapters
        .request_in_session(
            BROWSER,
            session,
            "execute",
            json!({
                "action":{"type":ACTION}, "scope_json":scope, "capability":grant,
            }),
        )
        .await?;
    checked(serde_json::from_value(value)?, grant.id, request, root)
}

pub(crate) async fn observe(
    adapters: &AdapterBridge,
    request: &Rename,
    root: &Path,
    session: &str,
    lease: Uuid,
) -> CoreResult<Vec<Record>> {
    let CapabilityResource::BrowserDownload { review_digest } = resource(request, root, session)?
    else {
        unreachable!("download history uses the browser review digest")
    };
    let value = adapters
        .request_in_session(
            BROWSER,
            session,
            RECHECK,
            json!({
                "lease_id":lease, "scope_sha256":review_digest,
            }),
        )
        .await?;
    checked(serde_json::from_value(value)?, lease, request, root)
}

pub(crate) fn resource(
    request: &Rename,
    root: &Path,
    session: &str,
) -> CoreResult<CapabilityResource> {
    use sha2::{Digest, Sha256};
    let body = request.scope_json(root, session)?;
    Ok(CapabilityResource::BrowserDownload {
        review_digest: format!("{:x}", Sha256::digest(body.as_bytes())),
    })
}
