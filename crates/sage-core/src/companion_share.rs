//! One reviewed disclosure to a live companion. The saved directory resolves
//! the user reference. The approval and capability bind the actual session,
//! recipient and source bytes, and only an authenticated receipt can finish it.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::Utc;
use sage_companion::{
    CompanionError, ReviewedContent, SessionHandle, ShareSource, TransferControl, TransferId,
    VerifiedDelivery,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    CoreError, CoreResult,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    companion_devices::{
        CompanionContent, CompanionRecipient, CompanionShareReview, DeviceDirectory, DeviceKind,
        DeviceProfile, ShareMethod, ShareRoute, parse_peer_id,
    },
    companion_sessions::CompanionSessions,
    contracts::RunContract,
    domain::{
        Action, ActionProposal, ExecutionDomain, Provenance, ProvenanceSource, Task, TrustClass,
    },
    execution::{
        ExecutionReceipt,
        bridge::AdapterBridge,
        files::PinnedPath,
        io::{bounded_read, bounded_stream_read},
    },
    observation::{Evidence, Observation, Observer},
    peer_identity::PeerIdentityVault,
    resources::ResourceResolver,
    runtime::RunRegistry,
    storage::LocalStore,
};

const REVIEW: &str = "companion_share_review";
const EXECUTOR: &str = "sage-companion-share";
const MAX_PENDING_RECEIPTS: usize = 32;

/// A user reference to one kind of device with an existing opted-in default.
/// This binds proposal arguments only. Preparation still resolves the current
/// directory and obtains an exact release approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RequestedRecipient {
    pub(crate) device_kind: DeviceKind,
    pub(crate) method: ShareMethod,
}

impl RequestedRecipient {
    pub(crate) fn from_reference(request: &str) -> Option<Self> {
        let unquoted = crate::share_reference::unquoted_text(request);
        let words = unquoted.split_whitespace().collect::<Vec<_>>();
        let alias = |words: &[&str]| match words {
            ["to" | "with", "my", kind] => match kind.trim_end_matches(['.', '!', '?', ',']) {
                "iphone" => Some(DeviceKind::Iphone),
                "ipad" => Some(DeviceKind::Ipad),
                "mac" => Some(DeviceKind::Mac),
                _ => None,
            },
            _ => None,
        };
        let device_kind = alias(words.get(words.len().checked_sub(3)?..)?)?;
        if words.windows(3).filter_map(alias).count() != 1 {
            return None;
        }
        let method = crate::airdrop::requested_method(request).unwrap_or(ShareMethod::SavedRoute);
        Some(Self { device_kind, method })
    }

    pub(crate) fn from_request(request: &str, directory: &DeviceDirectory) -> Option<Self> {
        let requested = Self::from_reference(request)?;
        let device = directory.resolve(&requested.selector()).ok()?;
        if !matches!(
            (requested.method, &device.route),
            (ShareMethod::SavedRoute, _)
                | (ShareMethod::Airdrop, ShareRoute::Airdrop { .. })
                | (ShareMethod::Companion, ShareRoute::Companion { .. })
        ) {
            return None;
        }
        Some(requested)
    }

    pub(crate) fn selector(&self) -> CompanionRecipient {
        CompanionRecipient::Default {
            device_kind: self.device_kind,
        }
    }
}

pub(crate) fn validate(action: &Action) -> CoreResult<()> {
    let Some((method, recipient, content)) = action.sharing_request() else {
        return Err(CoreError::InvalidAction(
            "Expected a companion share".into(),
        ));
    };
    if matches!(recipient, Some(CompanionRecipient::Saved { id }) if id.is_nil())
        || (recipient.is_none() && method != ShareMethod::Airdrop)
    {
        return Err(CoreError::InvalidAction(
            "Choose an exact saved device".into(),
        ));
    }
    match content {
        CompanionContent::File { path } => {
            if path
                .to_str()
                .is_none_or(|s| s.len() > 4096 || s.chars().any(char::is_control))
            {
                return Err(CoreError::InvalidAction(
                    "The sharing path exceeds its bound".into(),
                ));
            }
            crate::resources::validate_file_path(path)
        }
        CompanionContent::HttpsLink { url } => sage_companion::validate_https_link(url.as_bytes())
            .map_err(|_| {
                CoreError::InvalidAction(
                    "Share one bounded HTTPS link without URL credentials".into(),
                )
            }),
        CompanionContent::CurrentItem { .. } => Ok(()),
    }
}

pub(crate) fn device_input_schema(
    current_item_first: bool,
    requested: Option<&RequestedRecipient>,
) -> Value {
    let mut saved = input_schema();
    saved["properties"]["method"] = json!({"type":"string","enum":["saved_route","airdrop","companion"],
        "description":"Use saved_route for a device with a remembered route. Use airdrop or companion if requested."});
    saved["required"] = json!(["method", "recipient", "content"]);
    if current_item_first {
        saved["properties"]["content"]["anyOf"]
            .as_array_mut()
            .expect("content variants")
            .rotate_right(1);
    }
    if let Some(requested) = requested {
        saved["properties"]["method"] = json!({"type":"string","const":requested.method});
        saved["properties"]["recipient"] = json!({"type":"object","const":requested.selector()});
        return saved;
    }
    let mut picker = saved.clone();
    picker["description"] =
        json!("AirDrop through the macOS picker when the user will choose the device.");
    picker["properties"]["method"] = json!({"type":"string","const":"airdrop"});
    picker["properties"]["recipient"] = json!({"type":"null",
        "description":"Use null only for an explicitly requested AirDrop share without a saved recipient."});
    json!({"anyOf":[saved,picker]})
}

pub(crate) fn input_schema() -> Value {
    json!({
        "type": "object", "additionalProperties": false,
        "properties": {
            "recipient": {
                "description": "For the user's saved default, send only kind=default and device_kind. For a specific saved device, send only kind=saved and its exact id from inspect_device_preferences.",
                "anyOf": [
                    {"type":"object", "additionalProperties":false, "properties":{
                        "kind":{"type":"string","const":"default"},
                        "device_kind":{"type":"string","enum":["iphone","ipad","mac"]}
                    }, "required":["kind","device_kind"]},
                    {"type":"object", "additionalProperties":false, "properties":{
                        "kind":{"type":"string","const":"saved"},
                        "id":{"type":"string","format":"uuid"}
                    }, "required":["kind","id"]}
                ]
            },
            "content": {
                "description": "For an exact path or URL use file or https_link. For a current document, active page, or 'this', use kind=current_item and source. Core resolves the item.",
                "anyOf": [
                    {"type":"object","additionalProperties":false,"properties":{
                        "kind":{"type":"string","const":"file"},
                        "path":{"type":"string","minLength":1,"maxLength":4096}
                    },"required":["kind","path"]},
                    {"type":"object","additionalProperties":false,"properties":{
                        "kind":{"type":"string","const":"https_link"},
                        "url":{"type":"string","minLength":8,"maxLength":sage_companion::MAX_LINK_BYTES}
                    },"required":["kind","url"]},
                    {"type":"object","additionalProperties":false,"properties":{
                        "kind":{"type":"string","const":"current_item"},
                        "source":{"type":"string","enum":["foreground","file","https_link"],
                            "description":"Use foreground when the user refers to the current item without naming its type."}
                    },"required":["kind","source"]}
                ]
            }
        },
        "required": ["recipient","content"]
    })
}

pub(crate) fn review(proposal: &ActionProposal) -> CoreResult<CompanionShareReview> {
    validate(&proposal.action)?;
    review_metadata(&proposal.metadata)
}

pub(crate) fn review_metadata(
    metadata: &BTreeMap<String, String>,
) -> CoreResult<CompanionShareReview> {
    let value = metadata.get(REVIEW).ok_or_else(|| {
        CoreError::CapabilityRejected(
            "The exact companion target and content require preparation".into(),
        )
    })?;
    let review: CompanionShareReview = serde_json::from_str(value)?;
    parse_peer_id(&review.peer_id)?;
    if review.profile_id.is_nil()
        || review.session_id.is_nil()
        || review.directory_revision == 0
        || review.name.is_empty()
        || review.name.len() > 128
        || !crate::features::valid_lower_hex_digest(&review.sha256)
        || review.bytes > sage_companion::MAX_FILE_BYTES
    {
        return Err(CoreError::CapabilityRejected(
            "The companion review is incomplete".into(),
        ));
    }
    Ok(review)
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    if crate::airdrop::prepared(proposal) {
        return crate::airdrop::preview(proposal);
    }
    let review = review(proposal)?;
    let Some((_, _, content)) = proposal.action.sharing_request() else {
        unreachable!()
    };
    let value = match content {
        CompanionContent::File { path } => path.to_string_lossy(),
        CompanionContent::HttpsLink { url } => url.as_str().into(),
        CompanionContent::CurrentItem { .. } => return Err(unresolved_reference()),
    };
    Ok(format!(
        "Share with {}\nPaired fingerprint {}\n{}\n{} bytes\nSHA-256 {}",
        review.name, review.peer_id, value, review.bytes, review.sha256
    ))
}

pub(crate) struct DeviceShare {
    store: LocalStore,
    peers: PeerIdentityVault,
    sessions: CompanionSessions,
    adapters: Arc<AdapterBridge>,
    resolver: ResourceResolver,
    profile: PathBuf,
    runtime: RunRegistry,
    receipts: Mutex<BTreeMap<(Uuid, Uuid), ReceiptSlot>>,
}

struct ReceiptSlot {
    until: Instant,
    delivery: Option<VerifiedDelivery>,
}

struct ReceiptReservation<'a> {
    share: &'a DeviceShare,
    key: (Uuid, Uuid),
    recorded: bool,
}

impl Drop for ReceiptReservation<'_> {
    fn drop(&mut self) {
        if !self.recorded
            && let Ok(mut receipts) = self.share.receipts.lock()
        {
            receipts.remove(&self.key);
        }
    }
}

impl DeviceShare {
    pub(crate) fn new(
        store: LocalStore,
        peers: PeerIdentityVault,
        sessions: CompanionSessions,
        adapters: Arc<AdapterBridge>,
        resolver: ResourceResolver,
        profile: PathBuf,
        runtime: RunRegistry,
    ) -> Self {
        Self {
            store,
            peers,
            sessions,
            adapters,
            resolver,
            profile,
            runtime,
            receipts: Mutex::new(BTreeMap::new()),
        }
    }

    async fn resolve(
        &self,
        recipient: &CompanionRecipient,
    ) -> CoreResult<(u64, DeviceProfile, Uuid, SessionHandle)> {
        let store = self.store.clone();
        let peers = self.peers.clone();
        let recipient = recipient.clone();
        let (revision, device, trust) = bounded_read(move |_| {
            let directory = store.device_directory()?;
            let (device, peer) = directory.resolve_companion(&recipient)?;
            let trust = peers
                .load_peer_trust(peer)?
                .ok_or(CoreError::AuthenticationFailed)?;
            Ok((directory.revision, device.clone(), trust))
        })
        .await?;
        let (session, handle, version) = self
            .sessions
            .ready_share_session(trust.identity().peer_id())?;
        if trust.version() != version {
            return Err(CoreError::AuthenticationFailed);
        }
        Ok((revision, device, session, handle))
    }

    pub(crate) async fn prepare(
        &self,
        proposal: &mut ActionProposal,
        contract: &RunContract,
        task: &Task,
    ) -> CoreResult<()> {
        validate(&proposal.action)?;
        if let Some(reason) = crate::policy::prohibited_reason(&proposal.action) {
            return Err(CoreError::PolicyDenied(reason));
        }
        let run = self.runtime.current(proposal.task_id)?;
        crate::share_reference::revalidate(proposal, &self.adapters, &self.resolver).await?;
        let Some((method, recipient, content)) = proposal.action.sharing_request() else {
            unreachable!()
        };
        let method = tokio::select! {
            biased;
            _ = run.cancelled() => return Err(CoreError::Cancelled),
            result = self.resolve_method(method, recipient) => result?,
        };
        crate::airdrop::check_requested_method(&task.request, method)?;
        if (crate::airdrop::prepared(proposal) && method != ShareMethod::Airdrop)
            || (proposal.metadata.contains_key(REVIEW) && method != ShareMethod::Companion)
        {
            return Err(CoreError::ApprovalRejected(
                "The reviewed sharing route changed. Start a fresh share request.".into(),
            ));
        }
        if method == ShareMethod::Airdrop && task.background {
            return Err(CoreError::PermissionRequired(
                "AirDrop requires a foreground request and a recipient choice".into(),
            ));
        }
        let companion = if method == ShareMethod::Companion {
            let recipient = companion_recipient(recipient)?;
            Some(tokio::select! {
                biased;
                _ = run.cancelled() => return Err(CoreError::Cancelled),
                result = self.resolve(recipient) => result?,
            })
        } else {
            None
        };
        let air_drop = if method == ShareMethod::Airdrop {
            Some(crate::airdrop::prepare_recipient(&self.store, &self.adapters, recipient).await?)
        } else {
            None
        };
        let (bytes, sha256) = match content {
            CompanionContent::HttpsLink { url } => (
                url.len() as u64,
                format!("{:x}", Sha256::digest(url.as_bytes())),
            ),
            CompanionContent::File { path } => {
                contract.validate(proposal.task_id)?;
                let scopes = contract.resources.clone();
                let path = path.clone();
                let resolver = self.resolver.clone();
                let read = bounded_stream_read(move |cancelled| {
                    resolver.prepare_scoped_read(&path, &scopes)?;
                    let source = PinnedPath::open(&path)?
                        .bounded_read_handle(sage_companion::MAX_FILE_BYTES)?;
                    read_source(source, &mut std::io::sink(), || {
                        cancelled.load(Ordering::Acquire)
                    })
                });
                tokio::select! {
                    biased;
                    _ = run.cancelled() => return Err(CoreError::Cancelled),
                    result = read => result?,
                }
            }
            CompanionContent::CurrentItem { .. } => return Err(unresolved_reference()),
        };
        if let Some((revision, device, session_id, _)) = companion {
            let ShareRoute::Companion { peer_id } = device.route else {
                unreachable!()
            };
            let review = CompanionShareReview {
                profile_id: device.id,
                name: device.name,
                peer_id,
                session_id,
                directory_revision: revision,
                bytes,
                sha256,
            };
            proposal
                .metadata
                .insert(REVIEW.into(), serde_json::to_string(&review)?);
        } else if let Some(recipient) = air_drop {
            crate::airdrop::bind(proposal, recipient, bytes, sha256)?;
        }
        Ok(())
    }

    async fn resolve_method(
        &self,
        method: ShareMethod,
        recipient: Option<&CompanionRecipient>,
    ) -> CoreResult<ShareMethod> {
        if method != ShareMethod::SavedRoute {
            return Ok(method);
        }
        let store = self.store.clone();
        let recipient = companion_recipient(recipient)?.clone();
        bounded_read(move |_| {
            let directory = store.device_directory()?;
            Ok(match directory.resolve(&recipient)?.route {
                ShareRoute::Companion { .. } => ShareMethod::Companion,
                ShareRoute::Airdrop { .. } => ShareMethod::Airdrop,
            })
        })
        .await
    }

    pub(crate) async fn refresh(&self, proposal: &ActionProposal) -> CoreResult<()> {
        crate::share_reference::revalidate(proposal, &self.adapters, &self.resolver).await?;
        if crate::airdrop::prepared(proposal) {
            crate::airdrop::refresh(&self.store, &self.adapters, proposal).await
        } else {
            self.companion_session(proposal).await.map(|_| ())
        }
    }

    async fn companion_session(&self, proposal: &ActionProposal) -> CoreResult<SessionHandle> {
        let review = review(proposal)?;
        let Some((_, recipient, _)) = proposal.action.sharing_request() else {
            unreachable!()
        };
        let recipient = companion_recipient(recipient)?;
        let (revision, device, session, handle) = self.resolve(recipient).await?;
        if revision != review.directory_revision
            || device.id != review.profile_id
            || device.name != review.name
            || device.route
                != (ShareRoute::Companion {
                    peer_id: review.peer_id.clone(),
                })
            || session != review.session_id
        {
            return Err(CoreError::ApprovalRejected(
                "The saved device or live connection changed. Review a fresh share request.".into(),
            ));
        }
        Ok(handle)
    }

    fn reserve(&self, proposal: &ActionProposal) -> CoreResult<ReceiptReservation<'_>> {
        let now = Instant::now();
        let key = (proposal.task_id, proposal.id);
        let mut receipts = self
            .receipts
            .lock()
            .map_err(|_| CoreError::Busy("Companion receipt storage is busy".into()))?;
        receipts.retain(|_, slot| slot.until > now);
        if receipts.len() >= MAX_PENDING_RECEIPTS || receipts.contains_key(&key) {
            return Err(CoreError::Busy(
                "This companion share is settling or the receipt limit was reached".into(),
            ));
        }
        receipts.insert(
            key,
            ReceiptSlot {
                until: now + Duration::from_secs(15 * 60),
                delivery: None,
            },
        );
        Ok(ReceiptReservation {
            share: self,
            key,
            recorded: false,
        })
    }

    pub(crate) async fn execute(
        &self,
        proposal: &ActionProposal,
        grant: &CapabilityGrant,
    ) -> CoreResult<ExecutionReceipt> {
        let run = self.runtime.current(proposal.task_id)?;
        tokio::select! {
            biased;
            _ = run.cancelled() => Err(CoreError::Cancelled),
            result = self.execute_reviewed(proposal, grant) => result,
        }
    }

    async fn execute_reviewed(
        &self,
        proposal: &ActionProposal,
        grant: &CapabilityGrant,
    ) -> CoreResult<ExecutionReceipt> {
        if crate::airdrop::prepared(proposal) {
            return self.execute_airdrop(proposal, grant).await;
        }
        let review = review(proposal)?;
        if grant.task_id != proposal.task_id
            || grant.action_id != proposal.id
            || grant.domain != ExecutionDomain::Native
            || grant.revoked
            || grant.policy_version != crate::contracts::POLICY_VERSION
            || grant.remaining_uses != 0
            || !grant.operations.contains(&CapabilityOperation::Network)
            || grant.resource
                != (CapabilityResource::CompanionShare {
                    review: review.clone(),
                })
            || grant.action_digest != crate::policy::approval_digest(proposal)?
        {
            return Err(CoreError::CapabilityRejected(
                "The grant does not cover this companion share".into(),
            ));
        }
        let Some((_, _, content)) = proposal.action.sharing_request() else {
            unreachable!()
        };
        let source = match content {
            CompanionContent::HttpsLink { url } => ShareSource::Link(url.clone()),
            CompanionContent::File { path } => {
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| {
                        CoreError::InvalidAction("Choose a sharing file with a valid name".into())
                    })?
                    .to_owned();
                let (source, bytes, sha256) = snapshot_file(
                    self.resolver.clone(),
                    self.profile.clone(),
                    path.clone(),
                    None,
                )
                .await?;
                if bytes != review.bytes || sha256 != review.sha256 {
                    return Err(CoreError::ApprovalRejected(
                        "The file changed after the sharing review".into(),
                    ));
                }
                ShareSource::File(source, name)
            }
            CompanionContent::CurrentItem { .. } => return Err(unresolved_reference()),
        };
        crate::share_reference::revalidate(proposal, &self.adapters, &self.resolver).await?;
        let handle = self.companion_session(proposal).await?;
        if grant.expires_at <= Utc::now() {
            return Err(CoreError::CapabilityRejected(
                "The companion sharing approval expired".into(),
            ));
        }
        let run = self.runtime.current(proposal.task_id)?;
        if run.is_stopped() || run.action_retired(proposal.id) {
            return Err(CoreError::Cancelled);
        }
        let mut reservation = self.reserve(proposal)?;
        let transfer = handle
            .send_reviewed(
                TransferId::from_bytes(*proposal.id.as_bytes()).map_err(transfer_error)?,
                source,
                ReviewedContent {
                    bytes: review.bytes,
                    sha256: crate::companion_sessions::digest(&review.sha256)?,
                },
            )
            .map_err(transfer_error)?;
        let delivery = transfer.delivery().await.map_err(transfer_error)?;
        validate_delivery(&review, &delivery)?;
        let result = receipt(&review, &delivery);
        let mut receipts = self.receipts.lock().map_err(|_| {
            CoreError::VerificationFailed("Companion receipt could not be retained".into())
        })?;
        receipts
            .get_mut(&reservation.key)
            .ok_or_else(|| {
                CoreError::VerificationFailed(
                    "The companion receipt arrived after its review expired".into(),
                )
            })?
            .delivery = Some(delivery);
        reservation.recorded = true;
        Ok(result)
    }

    async fn execute_airdrop(
        &self,
        proposal: &ActionProposal,
        grant: &CapabilityGrant,
    ) -> CoreResult<ExecutionReceipt> {
        let review = crate::airdrop::review(proposal)?;
        let (_, _, content) = proposal
            .action
            .sharing_request()
            .ok_or_else(unresolved_reference)?;
        let mut staging = None;
        let source = match content {
            CompanionContent::HttpsLink { url } => json!({"kind":"https_link","url":url}),
            CompanionContent::File { path } => {
                let (directory, staged, bytes, sha256) =
                    self.stage_for_airdrop(path.clone()).await?;
                if bytes != review.bytes || sha256 != review.sha256 {
                    return Err(CoreError::ApprovalRejected(
                        "The file changed after the AirDrop review".into(),
                    ));
                }
                staging = Some(directory);
                json!({"kind":"file","path":staged})
            }
            CompanionContent::CurrentItem { .. } => return Err(unresolved_reference()),
        };
        self.refresh(proposal).await?;
        let run = self.runtime.current(proposal.task_id)?;
        if run.is_stopped() || run.action_retired(proposal.id) {
            return Err(CoreError::Cancelled);
        }
        let receipt = crate::airdrop::execute(&self.adapters, proposal, grant, source).await;
        drop(staging);
        receipt
    }

    async fn stage_for_airdrop(
        &self,
        path: PathBuf,
    ) -> CoreResult<(tempfile::TempDir, PathBuf, u64, String)> {
        let profile = self.profile.clone();
        let resolver = self.resolver.clone();
        bounded_stream_read(move |cancelled| {
            use std::os::unix::fs::OpenOptionsExt;
            resolver.validate_sharing_file(&path)?;
            let source =
                PinnedPath::open(&path)?.bounded_read_handle(sage_companion::MAX_FILE_BYTES)?;
            let directory = tempfile::Builder::new()
                .prefix("sage-airdrop-item-")
                .tempdir_in(profile)?;
            let staged = directory
                .path()
                .join(path.file_name().ok_or_else(unresolved_reference)?);
            let mut output = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&staged)?;
            let (bytes, sha256) =
                read_source(source, &mut output, || cancelled.load(Ordering::Acquire))?;
            Ok((directory, staged, bytes, sha256))
        })
        .await
    }
}

fn companion_recipient(recipient: Option<&CompanionRecipient>) -> CoreResult<&CompanionRecipient> {
    recipient.ok_or_else(|| CoreError::InvalidAction("Choose a saved device before sharing".into()))
}

fn unresolved_reference() -> CoreError {
    CoreError::CapabilityRejected("Resolve the current item before reviewing a share".into())
}

pub(crate) async fn snapshot_file(
    resolver: ResourceResolver,
    profile: PathBuf,
    path: PathBuf,
    control: Option<TransferControl>,
) -> CoreResult<(File, u64, String)> {
    bounded_stream_read(move |cancelled| {
        resolver.validate_sharing_file(&path)?;
        let source =
            PinnedPath::open(&path)?.bounded_read_handle(sage_companion::MAX_FILE_BYTES)?;
        let mut snapshot = tempfile::tempfile_in(profile)?;
        let (bytes, digest) = read_source(source, &mut snapshot, || {
            cancelled.load(Ordering::Acquire)
                || control
                    .as_ref()
                    .is_some_and(TransferControl::stop_requested)
        })?;
        snapshot.seek(SeekFrom::Start(0))?;
        Ok((snapshot, bytes, digest))
    })
    .await
}

fn read_source(
    mut source: File,
    output: &mut impl Write,
    cancelled: impl Fn() -> bool,
) -> CoreResult<(u64, String)> {
    let metadata = source.metadata()?;
    let size = metadata.len();
    let modified = metadata.modified()?;
    let mut total = 0_u64;
    let mut digest = Sha256::new();
    let mut buffer = Zeroizing::new(vec![0_u8; sage_companion::MAX_CHUNK_BYTES]);
    loop {
        if cancelled() {
            return Err(CoreError::Cancelled);
        }
        let n = source.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > size {
            break;
        }
        digest.update(&buffer[..n]);
        output.write_all(&buffer[..n])?;
    }
    if total != size || source.metadata()?.modified()? != modified {
        return Err(CoreError::ApprovalRejected(
            "The sharing file changed while it was read".into(),
        ));
    }
    Ok((total, format!("{:x}", digest.finalize())))
}

fn transfer_error(error: CompanionError) -> CoreError {
    match error {
        CompanionError::Cancelled => CoreError::Cancelled,
        CompanionError::Rejected(_) => CoreError::ApprovalRejected(error.to_string()),
        CompanionError::UncertainDelivery => CoreError::VerificationFailed(error.to_string()),
        _ => CoreError::ExecutionFailed(error.to_string()),
    }
}

fn validate_delivery(review: &CompanionShareReview, delivery: &VerifiedDelivery) -> CoreResult<()> {
    let receipt = delivery.receipt();
    if parse_peer_id(&review.peer_id)? != delivery.receiver_peer()
        || review.bytes != receipt.size_bytes()
        || &crate::companion_sessions::digest(&review.sha256)? != receipt.content_digest()
    {
        return Err(CoreError::VerificationFailed(
            "The authenticated receipt differed from the reviewed share".into(),
        ));
    }
    Ok(())
}

fn receipt(review: &CompanionShareReview, delivery: &VerifiedDelivery) -> ExecutionReceipt {
    let id = Uuid::from_bytes(*delivery.receipt().transfer_id().as_bytes());
    ExecutionReceipt {
        executor: EXECUTOR.into(),
        summary: format!("{} reported verified storage of the item", review.name),
        transient_data: json!({"device_id":review.profile_id, "device_name":review.name, "transfer_id":id,
            "receiver_reported_stored":true, "bytes":review.bytes, "sha256":review.sha256}),
        rollback: None,
    }
}

pub(crate) struct ShareObserver {
    pub inner: Arc<dyn Observer>,
    pub share: Arc<DeviceShare>,
}

#[async_trait]
impl Observer for ShareObserver {
    async fn observe(
        &self,
        proposal: &ActionProposal,
        result: &ExecutionReceipt,
    ) -> CoreResult<Observation> {
        if proposal.action.sharing_request().is_none() {
            return self.inner.observe(proposal, result).await;
        }
        if crate::airdrop::prepared(proposal) {
            return crate::airdrop::observe(&self.share.adapters, proposal, result).await;
        }
        let review = review(proposal)?;
        let delivery = self
            .share
            .receipts
            .lock()
            .map_err(|_| CoreError::VerificationFailed("Companion receipt unavailable".into()))?
            .remove(&(proposal.task_id, proposal.id))
            .and_then(|slot| slot.delivery)
            .ok_or_else(|| {
                CoreError::VerificationFailed(
                    "The receiver did not provide a matching authenticated receipt".into(),
                )
            })?;
        validate_delivery(&review, &delivery)?;
        let expected = receipt(&review, &delivery);
        if result.executor != EXECUTOR || result.transient_data != expected.transient_data {
            return Err(CoreError::VerificationFailed(
                "The transfer result differed from the authenticated receipt".into(),
            ));
        }
        let transfer_id = Uuid::from_bytes(*delivery.receipt().transfer_id().as_bytes());
        Ok(Observation {
            observed_at: Utc::now(),
            provenance: Provenance {
                source: ProvenanceSource::SageCore,
                trust: TrustClass::Observation,
                source_id: Some(transfer_id.to_string()),
                parent_ids: vec![],
            },
            summary: expected.summary,
            evidence: vec![Evidence::CompanionStorageReceipt {
                review,
                transfer_id,
            }],
        })
    }
}
