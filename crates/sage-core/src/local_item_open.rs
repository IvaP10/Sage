//! Reviewed Launch Services handoff plus independent focused-window readback.
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{
    CoreError, CoreResult,
    application_target::ApplicationTarget,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    directory_relocation::DirectoryId,
    domain::{
        Action, ActionGraph, ActionProposal, ExecutionDomain, Provenance, ProvenanceSource, Task,
    },
    execution::{ExecutionReceipt, bridge::AdapterBridge, files::PinnedPath, io::bounded_read},
    model::PlanningContext,
    model_arguments::{ArgumentFeedback, ArgumentIssue},
    observation::{Evidence, Observation},
};

pub(crate) const FEATURE: &str = "local_item_open_v1";
pub(crate) const PREPARE: &str = "prepare_local_item";
pub(crate) const OBSERVE: &str = "observe_local_item";
pub(crate) const REVIEW: &str = "local_item_open_review";
const EXECUTOR: &str = "macos-local-item-open";

/// Directory contents may change without changing the directory being opened.
/// For a regular file, also fence modifications, replacement and mode changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ItemStamp {
    device: u64,
    inode: u64,
    mode: u32,
    directory: bool,
    file: Option<FileStamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileStamp {
    bytes: u64,
    modified_seconds: i64,
    modified_nanos: i64,
    changed_seconds: i64,
    changed_nanos: i64,
}

impl ItemStamp {
    pub(crate) fn inspect(path: &Path) -> CoreResult<(Self, Option<DirectoryId>)> {
        let pinned = PinnedPath::open(path)?;
        if !pinned.exists() && pinned.snapshot_identity()?.is_none() {
            return Err(std::io::Error::new(
                ErrorKind::NotFound,
                "The reviewed local item is missing",
            )
            .into());
        }
        let (stamp, directory_id) = Self::inspect_pinned(&pinned)?;
        if !stamp.directory && stamp.mode & 0o111 != 0 {
            return Err(CoreError::PolicyDenied(
                "Choose a regular data file or folder to open".into(),
            ));
        }
        Ok((stamp, directory_id))
    }

    pub(crate) fn read_pinned(pinned: &PinnedPath) -> CoreResult<Self> {
        Self::inspect_pinned(pinned).map(|(stamp, _)| stamp)
    }

    fn inspect_pinned(pinned: &PinnedPath) -> CoreResult<(Self, Option<DirectoryId>)> {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            let metadata = pinned.snapshot_metadata()?;
            let directory = metadata.is_dir();
            let stamp = Self {
                device: metadata.dev(),
                inode: metadata.ino(),
                mode: metadata.mode(),
                directory,
                file: (!directory).then(|| FileStamp {
                    bytes: metadata.len(),
                    modified_seconds: metadata.mtime(),
                    modified_nanos: metadata.mtime_nsec(),
                    changed_seconds: metadata.ctime(),
                    changed_nanos: metadata.ctime_nsec(),
                }),
            };
            Ok((stamp, DirectoryId::from_metadata(&metadata)))
        }
        #[cfg(not(unix))]
        {
            let _ = pinned;
            Err(CoreError::ExecutorUnavailable(
                "Local item opening is unavailable".into(),
            ))
        }
    }

    pub(crate) fn identity_key(&self) -> String {
        format!("{}:{}", self.device, self.inode)
    }

    pub(crate) fn matches_directory_id(&self, device: u64, inode: u64) -> bool {
        self.directory && (self.device, self.inode) == (device, inode)
    }

    pub(crate) fn regular_file_bytes(&self) -> Option<u64> {
        self.file.as_ref().map(|file| file.bytes)
    }

    pub(crate) fn stamp_digest(&self) -> CoreResult<String> {
        Ok(hash(&serde_json::to_vec(self)?))
    }

    pub(crate) fn stamp_digest_with_contents(
        &self,
        birth_nanos: u128,
        content_sha256: &str,
    ) -> CoreResult<String> {
        let mut stable = self.clone();
        let file = stable.file.as_mut().ok_or_else(invalid_review)?;
        // macOS can update a download's metadata after completion. Bind the
        // exact inode, creation time and bytes independently of that update.
        file.changed_seconds = 0;
        file.changed_nanos = 0;
        Ok(hash(&serde_json::to_vec(&(stable, birth_nanos, content_sha256))?))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub path: PathBuf,
    pub stamp: ItemStamp,
    pub application: ApplicationTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) directory_id: Option<DirectoryId>,
    content_type: String,
    default_handler: bool,
    native_session: String,
}

pub(crate) fn validate_input(path: &Path, application: Option<&str>) -> CoreResult<()> {
    crate::resources::validate_file_path(path)?;
    let text = path
        .to_str()
        .filter(|text| text.len() <= 4096 && !text.chars().any(char::is_control));
    if text.is_none()
        || path.file_name().is_none()
        || application.is_some_and(|name| {
            name.is_empty()
                || name.len() > 256
                || name.trim() != name
                || matches!(name, "." | "..")
                || name.contains(['/', '\\'])
                || name.chars().any(char::is_control)
        })
    {
        return Err(CoreError::InvalidAction(
            "Specify an absolute local file or folder and an optional installed application".into(),
        ));
    }
    Ok(())
}

/// Preserve an operand for a simple, explicit opening request. The planner
/// still chooses the operation. Discovery-based paths use the ordinary schema.
pub(crate) struct RequestedOpen {
    path: PathBuf,
    application: Option<String>,
}

impl RequestedOpen {
    pub(crate) fn parse(request: &str) -> Option<Self> {
        let quote_at = request.find(['"', '\'', '`'])?;
        let (prefix, tail) = request.split_at(quote_at);
        let quote = tail.chars().next()?;
        let (literal, qualifier) = tail[1..].split_once(quote)?;
        let mut words = prefix.split_whitespace();
        let mut verb = words.next()?;
        if verb.eq_ignore_ascii_case("please") {
            verb = words.next()?;
        }
        if !verb.eq_ignore_ascii_case("open")
            || !words.all(|word| {
                [
                    "the",
                    "local",
                    "file",
                    "document",
                    "item",
                    "folder",
                    "directory",
                    "at",
                ]
                .iter()
                .any(|allowed| word.eq_ignore_ascii_case(allowed))
            })
        {
            return None;
        }
        let path = PathBuf::from(literal);
        let qualifier = qualifier
            .trim()
            .trim_end_matches(['.', '!', '?'])
            .trim_end();
        let application = if qualifier.is_empty() {
            None
        } else {
            let (preposition, name) = qualifier.split_once(char::is_whitespace)?;
            if !["in", "with", "using"]
                .iter()
                .any(|word| preposition.eq_ignore_ascii_case(word))
            {
                return None;
            }
            let name = name.trim();
            let normalized = name.to_ascii_lowercase();
            let target = normalized
                .strip_prefix("the ")
                .or_else(|| normalized.strip_prefix("its "))
                .unwrap_or(&normalized);
            if matches!(
                target,
                "default app" | "default application" | "default handler"
            ) {
                None
            } else {
                let name = if name.starts_with('"') {
                    let (name, remaining) = crate::intent::quoted_literal(name)?;
                    if !remaining.is_empty() {
                        return None;
                    }
                    name
                } else {
                    crate::intent::application_literal(name)?
                };
                Some(name.to_owned())
            }
        };
        validate_input(&path, application.as_deref()).ok()?;
        Some(Self { path, application })
    }

    pub(crate) fn describe(task: &Task, planning: &mut PlanningContext) -> Option<Self> {
        let requested =
            Self::parse(&task.request).or_else(|| Self::remembered(&task.request, planning))?;
        let tool = planning
            .available_tools
            .iter_mut()
            .find(|tool| tool.name == "open_local_item")?;
        tool.input_schema["properties"]["path"]["const"] = json!(requested.path);
        tool.input_schema["properties"]["application"]["const"] = json!(requested.application);
        tool.description = "Open the local item with the handler already specified in this request. All inputs are bound. Use an empty argument object.".into();
        if planning
            .current_state
            .get(crate::tool_discovery::PREPARED_SCHEMA)
            .is_none()
        {
            planning.current_state[crate::tool_discovery::PREPARED_SCHEMA] =
                json!("open_local_item");
        }
        Some(requested)
    }

    fn remembered(request: &str, planning: &PlanningContext) -> Option<Self> {
        let normalize = |label: &str| {
            label
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        };
        let request = normalize(request.trim().trim_end_matches(['.', '!', '?']));
        let request = request
            .strip_prefix("please ")
            .unwrap_or(&request)
            .strip_prefix("open ")?;
        let label = without_article(request);
        if label.is_empty() {
            return None;
        }
        let recalled = planning
            .untrusted_context
            .iter()
            .find(|context| context.source == "relevant_memories")?;
        let records: Vec<crate::knowledge::MemoryRecord> =
            serde_json::from_str(&recalled.content).ok()?;
        let mut paths = records
            .iter()
            .filter(|record| {
                record.enabled
                    && record.kind != crate::knowledge::MemoryKind::Episodic
                    && matches!(
                        record.provenance.source,
                        ProvenanceSource::User | ProvenanceSource::Message
                    )
                    && without_article(&normalize(&record.subject)) == label
            })
            .filter_map(|record| {
                let path = PathBuf::from(&record.content);
                validate_input(&path, None).ok()?;
                Some(path)
            });
        let path = paths.next()?;
        if paths.any(|candidate| candidate != path) {
            return None;
        }
        Some(Self {
            path,
            application: None,
        })
    }

    pub(crate) fn validate_proposals(&self, graph: &ActionGraph) -> CoreResult<()> {
        for node in &graph.nodes {
            let Action::OpenLocalItem { path, application } = &node.proposal.action else {
                continue;
            };
            let field = if path.as_os_str() != self.path.as_os_str() {
                "/path"
            } else if *application != self.application {
                "/application"
            } else {
                continue;
            };
            return Err(CoreError::ModelArguments(ArgumentFeedback {
                tool: "open_local_item".into(),
                issues: vec![ArgumentIssue {
                    path: field.into(),
                    problem: "Use the exact literal operand already bound from the user's request."
                        .into(),
                }],
            }));
        }
        Ok(())
    }
}

fn without_article(label: &str) -> &str {
    label
        .strip_prefix("my ")
        .or_else(|| label.strip_prefix("the "))
        .unwrap_or(label)
}

impl Review {
    fn validate(&self, action: &Action) -> CoreResult<()> {
        let Action::OpenLocalItem { path, application } = action else {
            return Err(invalid_review());
        };
        validate_input(path, application.as_deref())?;
        self.application.validate()?;
        if self.path != *path
            || self.default_handler != application.is_none()
            || self.stamp.directory == self.stamp.file.is_some()
            || self.stamp.inode == 0
            || self
                .directory_id
                .as_ref()
                .is_some_and(|identity| !identity.matches_stamp(&self.stamp))
            || self.content_type.is_empty()
            || self.content_type.len() > 256
            || !self
                .content_type
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte))
            || uuid::Uuid::parse_str(&self.native_session).is_err()
        {
            return Err(invalid_review());
        }
        Ok(())
    }

    pub(crate) fn from_proposal(proposal: &ActionProposal) -> CoreResult<Self> {
        let review: Self = serde_json::from_str(encoded(&proposal.metadata)?)?;
        review.validate(&proposal.action)?;
        Ok(review)
    }

    pub(crate) fn path_digest(&self) -> String {
        hash(self.path.as_os_str().as_encoded_bytes())
    }
}

fn invalid_review() -> CoreError {
    CoreError::CapabilityRejected(
        "The local item and its signed application need an exact review".into(),
    )
}

fn encoded(metadata: &std::collections::BTreeMap<String, String>) -> CoreResult<&str> {
    metadata
        .get(REVIEW)
        .map(String::as_str)
        .ok_or_else(invalid_review)
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn review_digest(
    metadata: &std::collections::BTreeMap<String, String>,
) -> CoreResult<String> {
    Ok(hash(encoded(metadata)?.as_bytes()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreparedItem {
    stamp: ItemStamp,
    content_type: String,
    application_target: ApplicationTarget,
    observed_process_id: u32,
}

async fn prepare(adapters: &AdapterBridge, action: &Action) -> CoreResult<Review> {
    let Action::OpenLocalItem { path, application } = action else {
        return Err(invalid_review());
    };
    validate_input(path, application.as_deref())?;
    if let Some(reason) = crate::policy::prohibited_reason(action) {
        return Err(CoreError::PolicyDenied(reason));
    }
    let session = adapters.session_id("native").await.ok_or_else(|| {
        CoreError::ExecutorUnavailable("Connect the native Sage client to open local items".into())
    })?;
    let (stamp, directory_id) = {
        let path = path.clone();
        bounded_read(move |_| ItemStamp::inspect(&path)).await?
    };
    let value = adapters
        .request_in_session(
            "native",
            &session,
            PREPARE,
            json!({"path":path,"application":application}),
        )
        .await?;
    let prepared: PreparedItem = serde_json::from_value(value)?;
    if prepared.stamp != stamp || prepared.observed_process_id != 0 {
        return Err(CoreError::VerificationFailed(
            "The native file identity differs from Core's observation".into(),
        ));
    }
    let review = Review {
        path: path.clone(),
        stamp,
        directory_id,
        application: prepared.application_target,
        content_type: prepared.content_type,
        default_handler: application.is_none(),
        native_session: session,
    };
    review.validate(action)?;
    Ok(review)
}

pub(crate) async fn bind(
    adapters: &AdapterBridge,
    proposal: &mut ActionProposal,
) -> CoreResult<()> {
    let review = prepare(adapters, &proposal.action).await?;
    crate::plan_bindings::require_verified_path_stamp(proposal, &review.stamp).await?;
    crate::directory_relocation::require_review_identity(proposal, &review)?;
    proposal
        .metadata
        .insert(REVIEW.into(), serde_json::to_string(&review)?);
    Ok(())
}

pub(crate) async fn refresh(adapters: &AdapterBridge, proposal: &ActionProposal) -> CoreResult<()> {
    let reviewed = Review::from_proposal(proposal)?;
    if adapters.session_id("native").await.as_deref() != Some(&reviewed.native_session) {
        return Err(CoreError::ApprovalRejected(
            "The native client changed while awaiting approval.".into(),
        ));
    }
    let mut current = prepare(adapters, &proposal.action).await?;
    if reviewed.directory_id.is_none() {
        current.directory_id = None;
    }
    crate::plan_bindings::require_verified_path_stamp(proposal, &current.stamp).await?;
    if current != reviewed {
        return Err(CoreError::ApprovalRejected("The local item or its selected application changed. Review the current target before opening it.".into()));
    }
    Ok(())
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    let review = Review::from_proposal(proposal)?;
    let location = crate::directory_relocation::previous_path(proposal)?;
    let previous = location.map_or(String::new(), |path| {
        format!(
            "\nSage matched the folder previously opened at {}.",
            path.display()
        )
    });
    Ok(format!(
        "Open {}{}\nApplication: {}\nBundle: {}\nSigner: {}\nCode identity: {}",
        review.path.display(),
        previous,
        review.application.identifier,
        review.application.bundle_path,
        review.application.signer,
        review.application.code_digest
    ))
}

pub(crate) async fn execute(
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    let review = Review::from_proposal(proposal)?;
    let digest = review_digest(&proposal.metadata)?;
    if grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.domain != ExecutionDomain::Native
        || grant.revoked
        || grant.remaining_uses != 0
        || grant.expires_at <= Utc::now()
        || grant.worker_session.as_deref() != Some(&review.native_session)
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.operations != [CapabilityOperation::Observe, CapabilityOperation::Control].into()
        || grant.resource
            != (CapabilityResource::LocalItemOpen {
                review_digest: digest.clone(),
            })
    {
        return Err(invalid_review());
    }
    let data = adapters
        .request_in_session(
            "native",
            &review.native_session,
            "execute",
            json!({
                "action":{"type":"open_local_item"}, "review_json":encoded(&proposal.metadata)?,
                "application_target":review.application, "capability":grant,
            }),
        )
        .await?;
    let process_id = process(&data, &review.application)?;
    if data["review_digest"] != digest {
        return Err(CoreError::VerificationFailed(
            "The native handoff did not match the approved item".into(),
        ));
    }
    Ok(ExecutionReceipt {
        executor: EXECUTOR.into(),
        summary: proposal.action.redacted_summary(),
        transient_data: json!({"review_digest":digest,"process_id":process_id}),
        rollback: None,
    })
}

fn process(data: &serde_json::Value, expected: &ApplicationTarget) -> CoreResult<u32> {
    let target: ApplicationTarget = serde_json::from_value(data["application_target"].clone())?;
    data["observed_process_id"]
        .as_u64()
        .and_then(|id| u32::try_from(id).ok())
        .filter(|id| *id > 0 && target == *expected)
        .ok_or_else(|| {
            CoreError::VerificationFailed(
                "The signed application process did not match the review".into(),
            )
        })
}

pub(crate) async fn observe(
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let review = Review::from_proposal(proposal)?;
    let digest = review_digest(&proposal.metadata)?;
    if receipt.executor != EXECUTOR || receipt.transient_data["review_digest"] != digest {
        return Err(CoreError::VerificationFailed(
            "The native handoff receipt is missing".into(),
        ));
    }
    let data = adapters
        .request_in_session(
            "native",
            &review.native_session,
            OBSERVE,
            json!({
                "application_target":review.application,"review_json":encoded(&proposal.metadata)?,
                "process_id":receipt.transient_data["process_id"],
            }),
        )
        .await?;
    let process_id = process(&data, &review.application)?;
    let path_sha256 = review.path_digest();
    let path = review.path.clone();
    let (fresh_stamp, fresh_directory_id) =
        bounded_read(move |_| ItemStamp::inspect(&path)).await?;
    if receipt.transient_data["process_id"] != process_id
        || data["review_digest"] != digest
        || data["path_sha256"] != path_sha256
        || fresh_stamp != review.stamp
        || review
            .directory_id
            .as_ref()
            .is_some_and(|id| Some(id) != fresh_directory_id.as_ref())
    {
        return Err(CoreError::VerificationFailed(
            "A fresh focused window did not confirm the approved local item".into(),
        ));
    }
    let summary = if crate::directory_relocation::previous_path(proposal)?.is_some() {
        format!(
            "Verified the same folder opened at its new location, {}",
            review.path.display()
        )
    } else {
        format!(
            "Observed {} open in {}",
            review.path.display(),
            review.application.identifier
        )
    };
    Ok(Observation {
        observed_at: Utc::now(),
        provenance: Provenance::external(ProvenanceSource::OperatingSystem, "local_item_window"),
        summary,
        evidence: vec![Evidence::OpenedLocalItem {
            review_digest: digest,
            path_sha256,
            process_id,
        }],
    })
}

#[cfg(all(test, target_os = "macos"))]
#[path = "local_item_open_tests.rs"]
mod tests;
