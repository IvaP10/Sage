//! AirDrop uses a task-bound native sharing operation. Its OS callback can
//! establish a reported handoff, while the system picker owns the recipient.
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    CoreError, CoreResult,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    companion_devices::{CompanionContent, CompanionRecipient, ShareMethod, ShareRoute},
    domain::{Action, ActionProposal, ExecutionDomain, Provenance, ProvenanceSource, TrustClass},
    execution::{ExecutionReceipt, bridge::AdapterBridge, io::bounded_read},
    observation::{Evidence, Observation},
    storage::LocalStore,
};

pub(crate) const FEATURE: &str = "airdrop_task_v1";
pub(crate) const OBSERVE: &str = "observe_airdrop_report";
const REVIEW: &str = "airdrop_review";
const EXECUTOR: &str = "macos-airdrop";
pub(crate) const OS_REPORTED: &str =
    "macOS reported that AirDrop completed. Check the receiving device to confirm receipt.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedRecipient {
    id: Uuid,
    revision: u64,
    name: String,
    hint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Recipient {
    native_session: String,
    saved: Option<SavedRecipient>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Review {
    recipient: Recipient,
    file_name: Option<String>,
    pub(crate) bytes: u64,
    pub(crate) sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    action_id: Uuid,
    review_digest: String,
    bytes: u64,
    sha256: String,
    reported_at_unix_ms: i64,
}

pub(crate) fn prepared(proposal: &ActionProposal) -> bool {
    has_review(&proposal.metadata)
}

pub(crate) fn has_review(metadata: &std::collections::BTreeMap<String, String>) -> bool {
    metadata.contains_key(REVIEW)
}

pub(crate) fn prepare_digest(
    metadata: &std::collections::BTreeMap<String, String>,
) -> CoreResult<String> {
    let encoded = metadata.get(REVIEW).ok_or_else(invalid_review)?;
    let _: Review = serde_json::from_str(encoded)?;
    Ok(format!("{:x}", Sha256::digest(encoded.as_bytes())))
}

pub(crate) fn review(proposal: &ActionProposal) -> CoreResult<Review> {
    let encoded = proposal.metadata.get(REVIEW).ok_or_else(invalid_review)?;
    let review: Review = serde_json::from_str(encoded)?;
    let (_, _, content) = proposal
        .action
        .sharing_request()
        .ok_or_else(invalid_review)?;
    if !matches!(
        proposal.action,
        Action::ShareWithDevice {
            method: ShareMethod::Airdrop | ShareMethod::SavedRoute,
            ..
        }
    ) || review.file_name != file_name(content)?
        || !crate::features::valid_lower_hex_digest(&review.sha256)
        || review.bytes > sage_companion::MAX_FILE_BYTES
        || Uuid::parse_str(&review.recipient.native_session).is_err()
        || review
            .recipient
            .saved
            .as_ref()
            .is_some_and(|saved| saved.id.is_nil() || saved.revision == 0)
    {
        return Err(invalid_review());
    }
    Ok(review)
}

pub(crate) fn bind(
    proposal: &mut ActionProposal,
    recipient: Recipient,
    bytes: u64,
    sha256: String,
) -> CoreResult<()> {
    let (_, _, content) = proposal
        .action
        .sharing_request()
        .ok_or_else(invalid_review)?;
    let review = Review {
        recipient,
        file_name: file_name(content)?,
        bytes,
        sha256,
    };
    proposal
        .metadata
        .insert(REVIEW.into(), serde_json::to_string(&review)?);
    self::review(proposal)?;
    Ok(())
}

fn file_name(content: &CompanionContent) -> CoreResult<Option<String>> {
    match content {
        CompanionContent::File { path } => path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| {
                !name.is_empty() && name.len() <= 255 && !name.chars().any(char::is_control)
            })
            .map(|name| Some(name.to_owned()))
            .ok_or_else(invalid_review),
        CompanionContent::HttpsLink { .. } => Ok(None),
        CompanionContent::CurrentItem { .. } => Err(invalid_review()),
    }
}

pub(crate) async fn prepare_recipient(
    store: &LocalStore,
    adapters: &AdapterBridge,
    recipient: Option<&CompanionRecipient>,
) -> CoreResult<Recipient> {
    let native_session = adapters
        .session_id("native")
        .await
        .filter(|id| Uuid::parse_str(id).is_ok())
        .ok_or_else(|| {
            CoreError::ExecutorUnavailable("Connect the Sage macOS app to open AirDrop".into())
        })?;
    if !adapters.supports_feature("native", FEATURE).await {
        return Err(CoreError::ExecutorUnavailable(
            "This native client does not support AirDrop from chat".into(),
        ));
    }
    let saved = if let Some(recipient) = recipient.cloned() {
        let store = store.clone();
        Some(bounded_read(move |_| {
            let directory = store.device_directory()?;
            let device = directory.resolve(&recipient)?;
            let ShareRoute::Airdrop { recipient_hint } = &device.route else {
                return Err(CoreError::InvalidAction("The saved device has no AirDrop route. Choose the device in AirDrop or supply its saved AirDrop entry.".into()));
            };
            Ok(SavedRecipient { id: device.id, revision: directory.revision,
                name: device.name.clone(), hint: recipient_hint.clone() })
        }).await?)
    } else {
        None
    };
    Ok(Recipient {
        native_session,
        saved,
    })
}

pub(crate) async fn refresh(
    store: &LocalStore,
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
) -> CoreResult<()> {
    let expected = review(proposal)?;
    let (_, recipient, _) = proposal
        .action
        .sharing_request()
        .ok_or_else(invalid_review)?;
    if prepare_recipient(store, adapters, recipient).await? != expected.recipient {
        return Err(CoreError::ApprovalRejected(
            "The saved AirDrop device or native session changed. Review a fresh share request."
                .into(),
        ));
    }
    Ok(())
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    let review = review(proposal)?;
    let (_, _, content) = proposal
        .action
        .sharing_request()
        .ok_or_else(invalid_review)?;
    let source = match content {
        CompanionContent::File { path } => path.to_string_lossy(),
        CompanionContent::HttpsLink { url } => url.as_str().into(),
        CompanionContent::CurrentItem { .. } => return Err(invalid_review()),
    };
    let target = match review.recipient.saved {
        Some(saved) => format!(
            "{}\nChoose ‘{}’ in the system picker",
            saved.name, saved.hint
        ),
        None => "Choose a recipient in the system picker".into(),
    };
    Ok(format!(
        "AirDrop\n{target}\n{source}\n{} bytes\nSHA-256 {}",
        review.bytes, review.sha256
    ))
}

pub(crate) async fn execute(
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
    source: Value,
) -> CoreResult<ExecutionReceipt> {
    let review = review(proposal)?;
    let digest = prepare_digest(&proposal.metadata)?;
    if grant.action_id != proposal.id
        || grant.task_id != proposal.task_id
        || grant.domain != ExecutionDomain::Native
        || grant.revoked
        || grant.remaining_uses != 0
        || grant.expires_at <= Utc::now()
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.worker_session.as_deref() != Some(&review.recipient.native_session)
        || grant.resource
            != (CapabilityResource::AirDropShare {
                review_digest: digest.clone(),
            })
        || grant.operations != [CapabilityOperation::Read, CapabilityOperation::Network].into()
    {
        return Err(CoreError::CapabilityRejected(
            "The grant does not cover this AirDrop handoff".into(),
        ));
    }
    let response = adapters
        .request_in_session(
            "native",
            &review.recipient.native_session,
            "execute",
            json!({
                "action":{"type":proposal.action.kind()},
                "capability":grant,
                "review_json":proposal.metadata[REVIEW],
                "source":source,
            }),
        )
        .await?;
    let report = decode_report(response, proposal.id, &review, &digest)?;
    Ok(ExecutionReceipt {
        executor: EXECUTOR.into(),
        summary: OS_REPORTED.into(),
        transient_data: output(&report),
        rollback: None,
    })
}

pub(crate) async fn observe(
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let review = review(proposal)?;
    let digest = prepare_digest(&proposal.metadata)?;
    let response = adapters
        .request_in_session(
            "native",
            &review.recipient.native_session,
            OBSERVE,
            json!({"action_id":proposal.id,"review_digest":digest}),
        )
        .await?;
    let report = decode_report(response, proposal.id, &review, &digest)?;
    if receipt.executor != EXECUTOR || receipt.transient_data != output(&report) {
        return Err(CoreError::VerificationFailed(
            "AirDrop report differs from independent native readback".into(),
        ));
    }
    Ok(Observation {
        observed_at: Utc::now(),
        provenance: Provenance {
            source: ProvenanceSource::SageCore,
            trust: TrustClass::Observation,
            source_id: Some(proposal.id.to_string()),
            parent_ids: vec![],
        },
        summary: OS_REPORTED.into(),
        evidence: vec![Evidence::AirDropReport {
            action_id: proposal.id,
            review_digest: digest,
        }],
    })
}

fn decode_report(
    value: Value,
    action_id: Uuid,
    review: &Review,
    digest: &str,
) -> CoreResult<Report> {
    let report: Report = serde_json::from_value(value)?;
    if report.action_id != action_id
        || report.review_digest != digest
        || report.bytes != review.bytes
        || report.sha256 != review.sha256
        || Utc::now()
            .timestamp_millis()
            .abs_diff(report.reported_at_unix_ms)
            > 30_000
    {
        return Err(CoreError::VerificationFailed(
            "AirDrop returned a stale or mismatched system report".into(),
        ));
    }
    Ok(report)
}

fn output(report: &Report) -> Value {
    json!({"macos_reported_completion":true, "recipient_verified":false, "review_digest":report.review_digest,
        "bytes":report.bytes, "sha256":report.sha256, "reported_at_unix_ms":report.reported_at_unix_ms})
}

fn invalid_review() -> CoreError {
    CoreError::CapabilityRejected("AirDrop needs an exact reviewed item and native session".into())
}

/// A named transport narrows the request. It cannot authorize a second route.
pub(crate) fn check_requested_method(request: &str, method: ShareMethod) -> CoreResult<()> {
    match (requested_method(request), method) {
        (Some(ShareMethod::Airdrop), ShareMethod::Companion) => Err(CoreError::ApprovalRejected(
            "This request specifies AirDrop. Review an AirDrop share.".into(),
        )),
        (Some(ShareMethod::Companion), ShareMethod::Airdrop) => Err(CoreError::ApprovalRejected(
            "This request specifies Sage Companion. Review a paired companion share.".into(),
        )),
        _ => Ok(()),
    }
}

pub(crate) fn requested_method(request: &str) -> Option<ShareMethod> {
    let unquoted = crate::share_reference::unquoted_text(request);
    let words = unquoted
        .split_whitespace()
        .filter(|token| {
            !token.contains("://") && !token.trim_start_matches(['(', '<', '[']).starts_with('/')
        })
        .flat_map(|token| token.split(|ch: char| !ch.is_alphanumeric() && ch != '\'' && ch != '’'))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    if words
        .iter()
        .any(|word| matches!(*word, "not" | "don't" | "dont" | "don’t" | "without"))
    {
        return None;
    }
    let air_drop = words.contains(&"airdrop");
    let companion = words.windows(2).any(|words| words == ["sage", "companion"]);
    match (air_drop, companion) {
        (true, false) => Some(ShareMethod::Airdrop),
        (false, true) => Some(ShareMethod::Companion),
        _ => None,
    }
}

#[cfg(all(test, target_os = "macos"))]
#[path = "airdrop_tests.rs"]
mod tests;
