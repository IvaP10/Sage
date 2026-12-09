//! Bind one Finder image to a signed editor's exact open document.

use std::{collections::BTreeMap, path::PathBuf, sync::atomic::Ordering};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    CoreError, CoreResult,
    application_target::ApplicationTarget,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    domain::{Action, ActionProposal, ExecutionDomain, Provenance, ProvenanceSource, Task},
    execution::{ExecutionReceipt, bridge::AdapterBridge, files::PinnedPath, io::bounded_read},
    finder_selection,
    local_item_open::ItemStamp,
    observation::{Evidence, Observation},
    resources::ResourceResolver,
};

pub(crate) const TOOL: &str = "insert_document_image";
pub(crate) const FEATURE: &str = "open_document_image_v1";
pub(crate) const PREPARE: &str = "prepare_document_image";
pub(crate) const RECHECK: &str = "recheck_document_image";
pub(crate) const OBSERVE: &str = "observe_document_image";
pub(crate) const DESCRIPTION: &str = "Insert the one selected Finder image into the open document in the named application. The image and document are resolved before approval.";
const REVIEW: &str = "document_image_review";
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_IMAGES: u32 = 511;
const EXECUTOR: &str = "macos-document-image";

#[cfg(all(test, target_os = "macos"))]
#[path = "document_image_tests.rs"]
mod tests;

fn strip_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())?
        .eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

pub(crate) fn requested(text: &str) -> Option<&str> {
    if text.len() > 512 || text.chars().any(char::is_control) {
        return None;
    }
    let text = text.trim().trim_end_matches(['.', '!', '?']).trim_end();
    let text = strip_prefix(text, "hey sage,").map_or(text, str::trim_start);
    let text = strip_prefix(text, "please ").unwrap_or(text);
    let body = ["insert ", "add ", "place ", "take "]
        .iter()
        .find_map(|prefix| strip_prefix(text, prefix))?;
    let lower = body.to_ascii_lowercase();
    let (lower_case_source, destination) = [
        " and insert it into ",
        " and place it into ",
        " into ",
        " to ",
    ]
    .into_iter()
    .find_map(|marker| {
        let offset = lower.find(marker)?;
        Some((&lower[..offset], &body[offset + marker.len()..]))
    })?;
    let source = lower_case_source
        .trim()
        .strip_prefix("the ")
        .unwrap_or(lower_case_source.trim());
    let source = source
        .strip_prefix("selected ")
        .or_else(|| source.strip_prefix("highlighted "))
        .or_else(|| source.strip_prefix("this "))
        .unwrap_or(source);
    let (image, scope) = source.split_once(' ')?;
    if !matches!(image, "image" | "photo" | "picture")
        || !matches!(
            scope,
            "from finder"
                | "in finder"
                | "from this finder window"
                | "from the current finder window"
        )
    {
        return None;
    }
    let application = [
        "the document i have open in ",
        "the open document in ",
        "the current document in ",
        "my open document in ",
        "the document open in ",
    ]
    .iter()
    .find_map(|prefix| strip_prefix(destination, prefix))?;
    let application = application.trim().trim_matches(['"', '“', '”']);
    valid_application(application).then_some(application)
}

pub(crate) fn valid_application(value: &str) -> bool {
    valid_name(value, 256)
        && value.chars().next().is_some_and(char::is_alphanumeric)
        && !value.contains(['/', '\\', ',', ';', '?', '!', '"', '“', '”'])
        && ![" and ", " then "]
            .iter()
            .any(|word| value.to_ascii_lowercase().contains(word))
}

pub(crate) fn for_task(task: &Task) -> Option<Action> {
    if task.background
        || task.workflow_run
        || task.recovery_attempt
        || task.continuation_of.is_some()
        || task.is_setup_check()
        || task.model_connection_check.is_some()
        || !task.actions.is_empty()
    {
        return None;
    }
    Some(Action::InsertDocumentImage {
        application: requested(&task.request)?.into(),
    })
}

fn valid_name(value: &str, max: usize) -> bool {
    !value.trim().is_empty()
        && value == value.trim()
        && value.len() <= max
        && !value.chars().any(|ch| {
            ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn invalid() -> CoreError {
    CoreError::CapabilityRejected("The image and the open document need an exact review.".into())
}

fn changed() -> CoreError {
    CoreError::VerificationFailed("The Finder image or the reviewed open document changed.".into())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Anchor {
    pub binding_id: Uuid,
    pub process_id: u32,
    pub window_id: i32,
    pub document_id_sha256: String,
    pub document_name: String,
    pub document_path: Option<PathBuf>,
    pub dictionary_sha256: String,
    pub before_image_count: u32,
    pub expires_at_unix_ms: i64,
}

impl Anchor {
    fn validate(&self) -> CoreResult<()> {
        if self.binding_id.get_version_num() != 4
            || !(1..=i32::MAX as u32).contains(&self.process_id)
            || self.window_id <= 0
            || self.before_image_count > MAX_IMAGES
            || !valid_name(&self.document_name, 256)
            || ![&self.document_id_sha256, &self.dictionary_sha256]
                .iter()
                .all(|digest| crate::features::valid_lower_hex_digest(digest))
        {
            return Err(invalid());
        }
        if let Some(path) = &self.document_path {
            crate::local_item_open::validate_input(path, None)?;
            if let Some(reason) = crate::policy::protected_path_reason(path) {
                return Err(CoreError::PolicyDenied(reason));
            }
        }
        Ok(())
    }

    fn fresh(&self) -> CoreResult<()> {
        let remaining = self
            .expires_at_unix_ms
            .saturating_sub(Utc::now().timestamp_millis());
        (1..=125_000)
            .contains(&remaining)
            .then_some(())
            .ok_or_else(changed)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub target: ApplicationTarget,
    pub path: PathBuf,
    pub stamp: ItemStamp,
    pub(crate) anchor: Anchor,
    parent_identity: String,
    native_session: String,
    finder_selection: finder_selection::Binding,
}

impl Review {
    pub(crate) fn from_proposal(proposal: &ActionProposal) -> CoreResult<Self> {
        let review: Self = serde_json::from_str(encoded(&proposal.metadata)?)?;
        review.target.validate()?;
        review.anchor.validate()?;
        let Action::InsertDocumentImage { application } = &proposal.action else {
            return Err(invalid());
        };
        let [selected] = review.finder_selection.paths() else {
            return Err(invalid());
        };
        validate_source(&review.path)?;
        if review.target.identifier != *application
            || review.path.file_name() != selected.file_name()
            || review
                .stamp
                .regular_file_bytes()
                .is_none_or(|bytes| !(1..=MAX_BYTES).contains(&bytes))
            || review.parent_identity.is_empty()
            || review.parent_identity.len() > 128
            || !Uuid::parse_str(&review.native_session).is_ok_and(|id| !id.is_nil())
        {
            return Err(invalid());
        }
        Ok(review)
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

    async fn source_digest(&self) -> CoreResult<String> {
        let source = self.clone();
        bounded_read(move |cancelled| {
            let pinned = source.pin()?;
            let (digest, bytes) =
                pinned.digest_with_size_until(MAX_BYTES, || cancelled.load(Ordering::Acquire))?;
            if Some(bytes) != source.stamp.regular_file_bytes()
                || ItemStamp::read_pinned(&pinned)? != source.stamp
            {
                return Err(changed());
            }
            Ok(digest)
        })
        .await
    }
}

fn encoded(metadata: &BTreeMap<String, String>) -> CoreResult<&str> {
    metadata.get(REVIEW).map(String::as_str).ok_or_else(invalid)
}

pub(crate) fn review_digest(metadata: &BTreeMap<String, String>) -> CoreResult<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(encoded(metadata)?.as_bytes())
    ))
}

fn validate_source(path: &std::path::Path) -> CoreResult<()> {
    crate::local_item_open::validate_input(path, None)?;
    if !matches!(
        path.extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "tif" | "tiff" | "heic")
    ) {
        return Err(CoreError::InvalidAction(
            "Select one PNG, JPEG, TIFF or HEIC in Finder.".into(),
        ));
    }
    if let Some(reason) = crate::policy::protected_path_reason(path) {
        return Err(CoreError::PolicyDenied(reason));
    }
    Ok(())
}

pub(crate) async fn prepare(
    adapters: &AdapterBridge,
    resolver: &ResourceResolver,
    proposal: &mut ActionProposal,
    target: ApplicationTarget,
) -> CoreResult<()> {
    let native_session = adapters.session_id("native").await.ok_or_else(changed)?;
    let finder_selection = finder_selection::Binding::capture(adapters).await?;
    let [selected] = finder_selection.paths() else {
        return Err(CoreError::InvalidAction(
            "Select exactly one image in Finder.".into(),
        ));
    };
    validate_source(selected)?;
    let selected = selected.clone();
    let canonicalizer = resolver.clone();
    let (path, stamp, parent_identity) = bounded_read(move |_| {
        let path = canonicalizer.prepare_file_observation_path(&selected, false)?;
        let pinned = PinnedPath::open(&path)?;
        let stamp = ItemStamp::read_pinned(&pinned)?;
        if !stamp
            .regular_file_bytes()
            .is_some_and(|bytes| (1..=MAX_BYTES).contains(&bytes))
        {
            return Err(CoreError::InvalidAction(
                "Select one image of at most 16 MiB in Finder.".into(),
            ));
        }
        Ok((path, stamp, pinned.parent_identity()?))
    })
    .await?;
    let reply = adapters
        .request_in_session(
            "native",
            &native_session,
            PREPARE,
            json!({"application_target":target}),
        )
        .await?;
    let anchor: Anchor = serde_json::from_value(reply["anchor"].clone())?;
    anchor.validate()?;
    anchor.fresh()?;
    if !same_target(&reply, &target, &anchor)?
        || anchor
            .document_path
            .as_ref()
            .is_some_and(|path| !resolver.allows_relocation_path(path))
    {
        return Err(changed());
    }
    finder_selection.recheck(adapters).await?;
    proposal.action = Action::InsertDocumentImage {
        application: target.identifier.clone(),
    };
    proposal.target_resource = target.identifier.clone();
    let review = Review {
        target,
        path,
        stamp,
        anchor,
        parent_identity,
        native_session,
        finder_selection,
    };
    proposal
        .metadata
        .insert(REVIEW.into(), serde_json::to_string(&review)?);
    Review::from_proposal(proposal).map(|_| ())
}

fn same_target(data: &Value, target: &ApplicationTarget, anchor: &Anchor) -> CoreResult<bool> {
    let observed: ApplicationTarget = serde_json::from_value(data["application_target"].clone())?;
    Ok(observed == *target
        && data["observed_process_id"].as_u64() == Some(u64::from(anchor.process_id)))
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    let review = Review::from_proposal(proposal)?;
    let location = review.anchor.document_path.as_ref().map_or_else(
        || review.anchor.document_name.clone(),
        |path| path.display().to_string(),
    );
    Ok(format!(
        "Insert {} at the end of {} in {}.",
        review.path.display(),
        location,
        review.target.identifier
    ))
}

pub(crate) async fn refresh(adapters: &AdapterBridge, proposal: &ActionProposal) -> CoreResult<()> {
    let review = Review::from_proposal(proposal)?;
    review.anchor.fresh()?;
    review.finder_selection.recheck(adapters).await?;
    let data = adapters
        .request_in_session(
            "native",
            &review.native_session,
            RECHECK,
            json!({
                "application_target":review.target, "anchor":review.anchor,
            }),
        )
        .await?;
    if data["bound"] != true || !same_target(&data, &review.target, &review.anchor)? {
        return Err(changed());
    }
    bounded_read(move |_| review.pin().map(|_| ())).await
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
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.worker_session.as_deref() != Some(&review.native_session)
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.operations
            != [
                CapabilityOperation::Read,
                CapabilityOperation::Observe,
                CapabilityOperation::Control,
            ]
            .into()
        || grant.resource
            != (CapabilityResource::DocumentImage {
                review_digest: digest.clone(),
            })
    {
        return Err(invalid());
    }
    review.anchor.fresh()?;
    review.finder_selection.recheck(adapters).await?;
    let source_sha256 = review.source_digest().await?;
    let data = adapters
        .request_in_session(
            "native",
            &review.native_session,
            "execute",
            json!({
                "application_target":review.target, "capability":grant, "action":{"type":TOOL},
                "review_json":encoded(&proposal.metadata)?, "source_sha256":source_sha256,
            }),
        )
        .await?;
    if data["review_digest"] != digest
        || data["source_sha256"] != source_sha256
        || !same_target(&data, &review.target, &review.anchor)?
    {
        return Err(changed());
    }
    Ok(ExecutionReceipt {
        executor: EXECUTOR.into(),
        summary: proposal.action.redacted_summary(),
        transient_data: json!({"review_digest":digest,"source_sha256":source_sha256}),
        rollback: None,
    })
}

pub(crate) async fn observe(
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let review = Review::from_proposal(proposal)?;
    let digest = review_digest(&proposal.metadata)?;
    let sha256 = receipt.transient_data["source_sha256"]
        .as_str()
        .filter(|hash| crate::features::valid_lower_hex_digest(hash))
        .ok_or_else(changed)?;
    if receipt.executor != EXECUTOR || receipt.transient_data["review_digest"] != digest {
        return Err(changed());
    }
    let reply = adapters
        .request_in_session(
            "native",
            &review.native_session,
            OBSERVE,
            json!({
                "application_target":review.target, "anchor":review.anchor, "review_digest":digest,
            }),
        )
        .await?;
    let count = review.anchor.before_image_count + 1;
    if reply["review_digest"] != digest
        || reply["source_sha256"] != sha256
        || reply["document_id_sha256"] != review.anchor.document_id_sha256
        || reply["image_count"].as_u64() != Some(u64::from(count))
        || !same_target(&reply, &review.target, &review.anchor)?
    {
        return Err(changed());
    }
    Ok(Observation {
        observed_at: Utc::now(),
        provenance: Provenance::external(ProvenanceSource::Application, "scriptable-document"),
        summary: format!(
            "Inserted {} into {}.",
            review
                .path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
            review.anchor.document_name
        ),
        evidence: vec![Evidence::DocumentImageInserted {
            review_digest: digest,
            document_id_sha256: review.anchor.document_id_sha256,
            source_sha256: sha256.into(),
            process_id: review.anchor.process_id,
            image_count: count,
        }],
    })
}
