use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::contracts::PreparedAction;
use crate::domain::{Action, ActionProposal, ExecutionDomain};
use crate::error::{CoreError, CoreResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityOperation {
    Read,
    Write,
    Create,
    Delete,
    Execute,
    Observe,
    Control,
    Network,
    Capture,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CapabilityResource {
    ConversationView { id: Uuid },
    CompanionShare { review: crate::companion_devices::CompanionShareReview },
    AirDropShare { review_digest: String },
    LocalItemOpen { review_digest: String },
    DocumentImage { review_digest: String },
    BrowserDownload { review_digest: String },
    PdfNavigation { review_digest: String },
    SageWakeWord { revision: Uuid },
    ImagePdf { review_digest: String },
    PdfMerge { review_digest: String },
    PdfTables { review_digest: String },
    DocumentReview { review_digest: String },
    PublicResearch { target: crate::public_research::Target },
    NetworkRoute {
        url: String,
    },
    File {
        canonical_path: String,
    },
    FilePair {
        source: String,
        destination: String,
    },
    Application {
        identifier: String,
    },
    BrowserOrigin {
        origin: String,
    },
    Command {
        executable: String,
        working_directory: Option<String>,
        network: bool,
    },
    Setting {
        namespace: String,
        key: String,
    },
    UserInteraction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilityGrant {
    pub id: Uuid,
    pub task_id: Uuid,
    pub action_id: Uuid,
    pub action_digest: String,
    pub policy_version: u32,
    pub worker_session: Option<String>,
    pub domain: ExecutionDomain,
    pub resource: CapabilityResource,
    pub operations: BTreeSet<CapabilityOperation>,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub remaining_uses: u32,
    pub revoked: bool,
}

#[derive(Debug, Default, Clone)]
pub struct CapabilityBroker {
    grants: Arc<RwLock<HashMap<Uuid, StoredGrant>>>,
    cancelled: Arc<tokio::sync::Mutex<BTreeSet<Uuid>>>,
    runtime: Option<crate::runtime::RunRegistry>,
}

#[derive(Debug)]
struct StoredGrant {
    grant: CapabilityGrant,
    run: Option<crate::runtime::RunSignal>,
}

impl CapabilityBroker {
    pub(crate) fn with_runtime(runtime: crate::runtime::RunRegistry) -> Self {
        Self {
            runtime: Some(runtime),
            ..Default::default()
        }
    }
    pub async fn issue(
        &self,
        prepared: &PreparedAction,
        domain: ExecutionDomain,
    ) -> CoreResult<CapabilityGrant> {
        prepared.validate()?;
        self.issue_proposal(&prepared.intent.proposal, domain).await
    }

    #[cfg(test)]
    pub(crate) async fn issue_unprepared_for_test(
        &self,
        proposal: &ActionProposal,
        domain: ExecutionDomain,
    ) -> CoreResult<CapabilityGrant> {
        self.issue_proposal(proposal, domain).await
    }

    async fn issue_proposal(
        &self,
        proposal: &ActionProposal,
        domain: ExecutionDomain,
    ) -> CoreResult<CapabilityGrant> {
        let cancelled = self.cancelled.lock().await;
        if cancelled.contains(&proposal.task_id) {
            return Err(CoreError::Cancelled);
        }
        let run = self
            .runtime
            .as_ref()
            .map(|runtime| runtime.current(proposal.task_id))
            .transpose()?;
        if run
            .as_ref()
            .is_some_and(|run| run.action_retired(proposal.id))
        {
            return Err(CoreError::Cancelled);
        }
        let (resource, operations) = requirements(&proposal.action, &proposal.metadata)?;
        let grant = CapabilityGrant {
            id: Uuid::new_v4(),
            task_id: proposal.task_id,
            action_id: proposal.id,
            action_digest: crate::policy::approval_digest(proposal)?,
            policy_version: crate::contracts::POLICY_VERSION,
            worker_session: None,
            domain,
            resource,
            operations,
            issued_at: Utc::now(),
            expires_at: Utc::now() + Duration::minutes(5),
            remaining_uses: 1,
            revoked: false,
        };
        self.grants.write().await.insert(
            grant.id,
            StoredGrant {
                grant: grant.clone(),
                run,
            },
        );
        Ok(grant)
    }

    pub async fn bind_worker(&self, id: Uuid, session: String) -> CoreResult<CapabilityGrant> {
        let mut grants = self.grants.write().await;
        let stored = grants
            .get_mut(&id)
            .ok_or_else(|| CoreError::CapabilityRejected("Unknown grant".into()))?;
        if stored
            .run
            .as_ref()
            .is_some_and(|run| run.is_stopped() || run.action_retired(stored.grant.action_id))
        {
            return Err(CoreError::Cancelled);
        }
        let grant = &mut stored.grant;
        if grant.remaining_uses != 1 || grant.worker_session.is_some() {
            return Err(CoreError::CapabilityRejected(
                "Grant cannot be rebound".into(),
            ));
        }
        grant.worker_session = Some(session);
        Ok(grant.clone())
    }

    pub async fn consume(
        &self,
        grant_id: Uuid,
        task_id: Uuid,
        action_id: Uuid,
        expected_domain: ExecutionDomain,
    ) -> CoreResult<CapabilityGrant> {
        loop {
            let mut grants = self.grants.write().await;
            let stored = grants
                .get_mut(&grant_id)
                .ok_or_else(|| CoreError::CapabilityRejected("unknown capability".into()))?;
            if stored
                .run
                .as_ref()
                .is_some_and(|run| run.is_stopped() || run.action_retired(stored.grant.action_id))
            {
                return Err(CoreError::Cancelled);
            }
            if let Some(signal) = stored
                .run
                .as_ref()
                .filter(|signal| signal.is_held())
                .cloned()
            {
                drop(grants);
                signal.resumed().await?;
                continue;
            }
            let grant = &mut stored.grant;
            if grant.revoked {
                return Err(CoreError::CapabilityRejected(
                    "capability was revoked".into(),
                ));
            }
            if grant.expires_at <= Utc::now() {
                return Err(CoreError::CapabilityRejected("capability expired".into()));
            }
            if grant.task_id != task_id || grant.action_id != action_id {
                return Err(CoreError::CapabilityRejected(
                    "capability is bound to another task or action".into(),
                ));
            }
            if grant.domain != expected_domain {
                return Err(CoreError::CapabilityRejected(
                    "capability is bound to another executor domain".into(),
                ));
            }
            if grant.remaining_uses == 0 {
                return Err(CoreError::CapabilityRejected(
                    "capability was already used".into(),
                ));
            }
            grant.remaining_uses -= 1;
            return Ok(grant.clone());
        }
    }

    pub async fn reopen_run(&self, task_id: Uuid) -> CoreResult<()> {
        let mut cancelled = self.cancelled.lock().await;
        if let Some(runtime) = &self.runtime {
            runtime.current(task_id)?;
        }
        cancelled.remove(&task_id);
        Ok(())
    }

    pub async fn revoke_task(&self, task_id: Uuid) {
        let mut cancelled = self.cancelled.lock().await;
        cancelled.insert(task_id);
        for stored in self.grants.write().await.values_mut() {
            if stored.grant.task_id == task_id {
                stored.grant.revoked = true;
            }
        }
    }

    pub async fn revoke_action(&self, task_id: Uuid, action_id: Uuid) {
        for stored in self.grants.write().await.values_mut() {
            if stored.grant.task_id == task_id && stored.grant.action_id == action_id {
                stored.grant.revoked = true;
            }
        }
    }

    pub async fn revoke_grant(&self, grant_id: Uuid) {
        if let Some(stored) = self.grants.write().await.get_mut(&grant_id) {
            stored.grant.revoked = true;
        }
    }
}

fn requirements(
    action: &Action,
    metadata: &std::collections::BTreeMap<String, String>,
) -> CoreResult<(CapabilityResource, BTreeSet<CapabilityOperation>)> {
    use CapabilityOperation as Op;

    let (resource, operations) = match action {
        Action::ReadDocuments { .. } => return Err(CoreError::CapabilityRejected(
            "Document sets require individual authorized read capabilities".into(),
        )),
        Action::RestoreWorkSession { .. } => return Err(CoreError::CapabilityRejected(
            "Working-session restores require individual authorized opens".into(),
        )),
        Action::SaveWorkSession { .. } => (crate::workspace_capture::resource(), BTreeSet::from([Op::Observe, Op::Write])),
        Action::InspectFileActivity { .. } => (crate::file_activity::grant_resource(), BTreeSet::from([Op::Read, Op::Observe])),
        Action::InspectStoredData {} => (crate::stored_data::resource(), BTreeSet::from([Op::Read, Op::Observe])),
        action @ Action::DisableSageFeature { .. } => (crate::sage_preferences::resource(action, metadata)?, BTreeSet::from([Op::Write, Op::Observe])),
        Action::OpenLocalItem { .. } => (
            CapabilityResource::LocalItemOpen { review_digest: crate::local_item_open::review_digest(metadata)? },
            BTreeSet::from([Op::Observe, Op::Control]),
        ),
        Action::InsertDocumentImage { .. } => (
            CapabilityResource::DocumentImage { review_digest: crate::document_image::review_digest(metadata)? },
            BTreeSet::from([Op::Read, Op::Observe, Op::Control]),
        ),
        Action::SetEditorLineWrap { application, .. } => (
            CapabilityResource::Application { identifier: application.clone() },
            BTreeSet::from([Op::Observe, Op::Control]),
        ),
        Action::WatchBrowserDownload { .. } => (
            CapabilityResource::BrowserDownload { review_digest: crate::browser_download::review_digest(metadata)? },
            BTreeSet::from([Op::Observe]),
        ),
        Action::WatchEditor { .. } => (
            CapabilityResource::Application {
                identifier: crate::editor_watch::Review::from_metadata(metadata)?.target.identifier,
            },
            BTreeSet::from([Op::Observe]),
        ),
        Action::ShowPdfMatch { .. } => (
            CapabilityResource::PdfNavigation { review_digest: crate::pdf_navigation::review_digest(metadata)? },
            BTreeSet::from([Op::Observe, Op::Control]),
        ),
        Action::ComposeImagePdf { .. } => (
            CapabilityResource::ImagePdf { review_digest: crate::pdf_assembly::review_digest(action, metadata)? },
            BTreeSet::from([CapabilityOperation::Read, CapabilityOperation::Create]),
        ),
        Action::MergePdfDocuments { .. } => (
            CapabilityResource::PdfMerge { review_digest: crate::pdf_assembly::review_digest(action, metadata)? },
            BTreeSet::from([Op::Read, Op::Create]),
        ),
        Action::ExportPdfTables { .. } => (
            CapabilityResource::PdfTables { review_digest: crate::pdf_tables::review_digest(metadata)? },
            BTreeSet::from([Op::Read, Op::Create]),
        ),
        Action::ReviewDocumentCollection { .. } => (
            CapabilityResource::DocumentReview { review_digest: crate::document_review::review_digest(metadata)? },
            BTreeSet::from([Op::Read, Op::Create]),
        ),
        Action::OpenConversation { id, .. } => (CapabilityResource::ConversationView {id:*id}, BTreeSet::from([Op::Observe,Op::Control])),
        Action::ShareWithDevice { .. } if crate::airdrop::has_review(metadata) => (
            CapabilityResource::AirDropShare { review_digest: crate::airdrop::prepare_digest(metadata)? },
            BTreeSet::from([Op::Read, Op::Network]),
        ),
        Action::ShareWithCompanion { .. } | Action::ShareWithDevice { .. } => (
            CapabilityResource::CompanionShare { review: crate::companion_share::review_metadata(metadata)? },
            BTreeSet::from([Op::Read, Op::Network]),
        ),
        Action::SearchMemories { .. } | Action::RememberMemory { .. } | Action::UpdateMemory { .. } | Action::ForgetMemory { .. } => (
            CapabilityResource::Setting { namespace: "sage".into(), key: crate::memory_control::RESOURCE_KEY.into() },
            if crate::memory_control::is_read(action) { BTreeSet::from([Op::Read, Op::Observe]) }
            else { BTreeSet::from([Op::Observe, Op::Write]) },
        ),
        Action::InspectDevicePreferences {} | Action::SaveDevicePreference { .. } | Action::ForgetDevicePreference { .. } => (
            CapabilityResource::Setting { namespace: "sage".into(), key: crate::device_control::RESOURCE_KEY.into() },
            if crate::device_control::is_read(action) { BTreeSet::from([Op::Read, Op::Observe]) }
            else { BTreeSet::from([Op::Observe, Op::Write]) },
        ),
        Action::CreateSchedule { .. } => (
            CapabilityResource::Setting { namespace:"sage".into(),key:"schedules".into() },
            BTreeSet::from([Op::Observe,Op::Create]),
        ),
        Action::FindApplicationCapabilities { .. } => (
            crate::application_capabilities::resource(), BTreeSet::from([Op::Observe]),
        ),
        Action::InspectModelConnections {} | Action::SelectModelConnection { .. } => (
            CapabilityResource::Setting { namespace:"sage".into(), key:"models".into() },
            if matches!(action, Action::SelectModelConnection { .. }) {
                BTreeSet::from([Op::Observe, Op::Write])
            } else { BTreeSet::from([Op::Read, Op::Observe]) },
        ),
        Action::SearchConversations { .. } | Action::UpdateConversation { .. } => (
            CapabilityResource::Setting {
                namespace: "sage".into(),
                key: crate::conversation_control::resource_key(action)?,
            },
            if matches!(action, Action::UpdateConversation { .. }) {
                BTreeSet::from([Op::Observe, Op::Write])
            } else {
                BTreeSet::from([Op::Read, Op::Observe])
            },
        ),
        Action::FetchPublic { url, .. } => (
            CapabilityResource::NetworkRoute { url: url.clone() },
            BTreeSet::from([Op::Read, Op::Network]),
        ),
        Action::ResearchPublic { .. } => (
            crate::public_research::Target::from_action(action)?.resource(),
            BTreeSet::from([Op::Read, Op::Network]),
        ),
        Action::OrganizeFolder { organization } => (
            crate::folder_organization::capability_resource(organization, metadata)?,
            BTreeSet::from([Op::Read, Op::Observe]),
        ),
        Action::ReadFile { path, .. }
        | Action::ReadImageText { path }
        | Action::ListDirectory { path, .. }
        | Action::SearchFiles { root: path, .. } => (
            CapabilityResource::File {
                canonical_path: path.to_string_lossy().into_owned(),
            },
            BTreeSet::from([Op::Read]),
        ),
        Action::WriteFile { path, .. } => (
            CapabilityResource::File {
                canonical_path: path.to_string_lossy().into_owned(),
            },
            BTreeSet::from([Op::Write]),
        ),
        Action::CopyFile {
            source,
            destination,
        } => (
            CapabilityResource::FilePair {
                source: source.to_string_lossy().into_owned(),
                destination: destination.to_string_lossy().into_owned(),
            },
            BTreeSet::from([Op::Read, Op::Create]),
        ),
        Action::CompareFiles { first, second } => (
            CapabilityResource::FilePair {
                source: first.to_string_lossy().into_owned(),
                destination: second.to_string_lossy().into_owned(),
            },
            BTreeSet::from([Op::Read]),
        ),
        Action::MoveFile {
            source,
            destination,
        } => (
            CapabilityResource::FilePair {
                source: source.to_string_lossy().into_owned(),
                destination: destination.to_string_lossy().into_owned(),
            },
            BTreeSet::from([Op::Read, Op::Create, Op::Delete]),
        ),
        Action::DeleteFile { path } => (
            CapabilityResource::File {
                canonical_path: path.to_string_lossy().into_owned(),
            },
            BTreeSet::from([Op::Delete]),
        ),
        Action::CreateFolder { path } => (
            CapabilityResource::File {
                canonical_path: path.to_string_lossy().into_owned(),
            },
            BTreeSet::from([Op::Create]),
        ),
        Action::ClickElement { application, .. } | Action::TypeText { application, .. }
            if application.starts_with("browser:") =>
        {
            (
                CapabilityResource::BrowserOrigin {
                    origin: origin_from_url(&application[8..])?,
                },
                BTreeSet::from([Op::Observe, Op::Control, Op::Network]),
            )
        }
        Action::InspectBrowserPage {} | Action::InspectBrowserForm {} => {
            let target: crate::browser_target::BrowserTarget =
                serde_json::from_str(metadata.get("browser_target").ok_or_else(|| {
                    CoreError::CapabilityRejected("Paired browser target is missing".into())
                })?)?;
            target.validate()?;
            (
                CapabilityResource::BrowserOrigin {
                    origin: target.origin,
                },
                BTreeSet::from([Op::Observe]),
            )
        }
        Action::BrowserTabControl { .. } | Action::FindBrowserText { .. } => {
            let target: crate::browser_target::BrowserTarget =
                serde_json::from_str(metadata.get("browser_target").ok_or_else(|| {
                    CoreError::CapabilityRejected("Paired browser target is missing".into())
                })?)?;
            target.validate()?;
            if origin_from_url(&target.origin)? != target.origin {
                return Err(CoreError::CapabilityRejected(
                    "Paired browser origin is not canonical".into(),
                ));
            }
            (
                CapabilityResource::BrowserOrigin {
                    origin: target.origin,
                },
                BTreeSet::from([Op::Observe, Op::Control]),
            )
        }
        Action::FillBrowserForm { .. } => {
            // Entry targets an already paired document, including local forms.
            // Public-fetch URL rules are for network destinations chosen by Sage.
            let target = crate::browser_form::target_metadata(metadata)?;
            (
                CapabilityResource::BrowserOrigin { origin: target.origin },
                BTreeSet::from([Op::Observe, Op::Control, Op::Network]),
            )
        }
        Action::SetBrowserControl { .. }
        | Action::SearchBrowserPage { .. }
        | Action::FillBrowserField { .. }
        | Action::SelectBrowserOption { .. }
        | Action::FollowBrowserLink { .. }
        | Action::ActivateBrowserControl { .. }
        | Action::ScrollBrowserPage { .. } => {
            let target: crate::browser_target::BrowserTarget =
                serde_json::from_str(metadata.get("browser_target").ok_or_else(|| {
                    CoreError::CapabilityRejected("Paired browser target is missing".into())
                })?)?;
            target.validate()?;
            if origin_from_url(&target.origin)? != target.origin {
                return Err(CoreError::CapabilityRejected(
                    "Paired browser origin is not canonical".into(),
                ));
            }
            (
                CapabilityResource::BrowserOrigin {
                    origin: target.origin,
                },
                BTreeSet::from([Op::Observe, Op::Control, Op::Network]),
            )
        }
        Action::CloseApplication { application } => {
            let target: crate::application_target::ApplicationTarget = serde_json::from_str(
                metadata.get("application_target").ok_or_else(|| CoreError::CapabilityRejected("Application quit identity is missing".into()))?)?;
            target.validate()?;
            if &target.identifier != application {
                return Err(CoreError::CapabilityRejected("Application quit identity differs".into()));
            }
            let anchor: crate::application_target::ApplicationCloseAnchor = serde_json::from_str(
                metadata.get("application_close_anchor").ok_or_else(|| CoreError::CapabilityRejected("Application quit process binding is missing".into()))?)?;
            anchor.validate()?;
            (CapabilityResource::Application { identifier:application.clone() },
             BTreeSet::from([Op::Observe, Op::Control]))
        }
        Action::InspectApplication { application } => (
            CapabilityResource::Application {
                identifier: application.clone(),
            },
            BTreeSet::from([Op::Observe]),
        ),
        Action::OpenBrowserTab { url, .. } => {
            let operations = if crate::browser_launch::is_chrome_internal_page(url) {
                BTreeSet::from([Op::Control])
            } else {
                BTreeSet::from([Op::Network, Op::Control])
            };
            (
                CapabilityResource::BrowserOrigin {
                    origin: origin_from_url(url)?,
                },
                operations,
            )
        }
        Action::EditApplication {
            application: Some(application),
            ..
        }
        | Action::ControlApplicationWindow {
            application: Some(application),
            ..
        }
        | Action::OpenApplication { application }
        | Action::OpenUserFolder { application, .. }
        | Action::SetApplicationControl { application, .. }
        | Action::ActivateApplicationControl { application, .. }
        | Action::SetApplicationToggle { application, .. }
        | Action::ClickElement { application, .. }
        | Action::TypeText { application, .. }
        | Action::PressShortcut { application, .. }
        | Action::SendMessage { application, .. } => (
            CapabilityResource::Application {
                identifier: application.clone(),
            },
            BTreeSet::from([Op::Observe, Op::Control]),
        ),
        Action::EditApplication {
            application: None, ..
        }
        | Action::ControlApplicationWindow {
            application: None, ..
        } => {
            return Err(CoreError::CapabilityRejected(
                "The foreground editing target is not prepared".into(),
            ));
        }
        Action::NavigateUrl { url, .. } | Action::DownloadFile { url, .. } => (
            CapabilityResource::BrowserOrigin {
                origin: origin_from_url(url)?,
            },
            BTreeSet::from([Op::Network, Op::Control]),
        ),
        Action::UploadFile {
            destination_origin, ..
        }
        | Action::SubmitForm {
            origin: destination_origin,
            ..
        } => (
            CapabilityResource::BrowserOrigin {
                origin: destination_origin.clone(),
            },
            BTreeSet::from([Op::Network, Op::Control]),
        ),
        Action::RunCommand {
            program,
            working_directory,
            network,
            ..
        } => {
            let mut operations = BTreeSet::from([Op::Execute]);
            if *network {
                operations.insert(Op::Network);
            }
            (
                CapabilityResource::Command {
                    executable: program.clone(),
                    working_directory: working_directory
                        .as_ref()
                        .map(|path| path.to_string_lossy().into_owned()),
                    network: *network,
                },
                operations,
            )
        }
        Action::InstallApplication { source } => (
            CapabilityResource::Application {
                identifier: source.clone(),
            },
            BTreeSet::from([Op::Execute, Op::Write]),
        ),
        Action::ChangeSetting { namespace, key, .. } => (
            CapabilityResource::Setting {
                namespace: namespace.clone(),
                key: key.clone(),
            },
            BTreeSet::from([Op::Observe, Op::Write]),
        ),
        Action::WaitForCondition { .. } => (
            CapabilityResource::UserInteraction,
            BTreeSet::from([Op::Observe]),
        ),
        Action::AskUser { .. } => (
            CapabilityResource::UserInteraction,
            BTreeSet::from([Op::Control]),
        ),
    };
    Ok((resource, operations))
}

fn origin_from_url(url: &str) -> CoreResult<String> {
    crate::browser_launch::resource_origin(url)
}

pub fn grant_to_wire(
    grant: &CapabilityGrant,
) -> CoreResult<sage_protocol::sage::ipc::v2::ExecutionGrant> {
    use sage_protocol::sage::ipc::v2::{ExecutionGrant, FilePair, execution_grant::Resource};
    let resource = match &grant.resource {
        CapabilityResource::ConversationView {id} => Resource::ConversationView(id.to_string()),
        CapabilityResource::AirDropShare { review_digest } if crate::features::valid_lower_hex_digest(review_digest) => Resource::AirDropReviewDigest(review_digest.clone()),
        CapabilityResource::LocalItemOpen { review_digest } if crate::features::valid_lower_hex_digest(review_digest) => Resource::LocalItemReviewDigest(review_digest.clone()),
        CapabilityResource::DocumentImage { review_digest } if crate::features::valid_lower_hex_digest(review_digest) => Resource::DocumentImageReviewDigest(review_digest.clone()),
        CapabilityResource::BrowserDownload { review_digest } if crate::features::valid_lower_hex_digest(review_digest) => Resource::BrowserDownloadReviewDigest(review_digest.clone()),
        CapabilityResource::PdfNavigation { review_digest } if crate::features::valid_lower_hex_digest(review_digest) => Resource::PdfNavigationReviewDigest(review_digest.clone()),
        CapabilityResource::SageWakeWord { revision } if !revision.is_nil() => Resource::SageWakeWordRevision(revision.to_string()),
        CapabilityResource::File { canonical_path } => Resource::File(canonical_path.clone()),
        CapabilityResource::FilePair {
            source,
            destination,
        } => Resource::FilePair(FilePair {
            source: source.clone(),
            destination: destination.clone(),
        }),
        CapabilityResource::Application { identifier } => Resource::Application(identifier.clone()),
        CapabilityResource::BrowserOrigin { origin } => Resource::BrowserOrigin(origin.clone()),
        CapabilityResource::UserInteraction => Resource::UserInteraction(true),
        _ => {
            return Err(CoreError::CapabilityRejected(
                "Unqualified worker resource".into(),
            ));
        }
    };
    Ok(ExecutionGrant {
        grant_id: grant.id.to_string(),
        run_id: grant.task_id.to_string(),
        action_id: grant.action_id.to_string(),
        action_digest: grant.action_digest.clone(),
        policy_version: grant.policy_version,
        worker_session: grant.worker_session.clone().unwrap_or_default(),
        expires_at_unix_ms: grant.expires_at.timestamp_millis(),
        domain: serde_json::to_value(grant.domain)?
            .as_str()
            .unwrap_or_default()
            .into(),
        operations: grant
            .operations
            .iter()
            .map(|operation| {
                serde_json::to_value(operation).map(|v| v.as_str().unwrap_or_default().to_string())
            })
            .collect::<Result<_, _>>()?,
        resource: Some(resource),
    })
}

/// Compatibility representation inside an adapter only. Authority on the wire
/// is typed and mandatory; no JSON field supplied by a tool can replace it.
pub fn wire_grant_json(
    grant: &sage_protocol::sage::ipc::v2::ExecutionGrant,
) -> CoreResult<serde_json::Value> {
    use sage_protocol::sage::ipc::v2::execution_grant::Resource;
    use serde_json::json;
    if grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.expires_at_unix_ms <= Utc::now().timestamp_millis()
        || grant.worker_session.is_empty()
        || grant.action_digest.len() != 64
    {
        return Err(CoreError::CapabilityRejected("Invalid typed grant".into()));
    }
    let resource = match grant.resource.as_ref() {
        Some(Resource::File(path)) => json!({"kind":"file","canonical_path":path}),
        Some(Resource::FilePair(pair)) => {
            json!({"kind":"file_pair","source":pair.source,"destination":pair.destination})
        }
        Some(Resource::Application(identifier)) => {
            json!({"kind":"application","identifier":identifier})
        }
        Some(Resource::BrowserOrigin(origin)) => json!({"kind":"browser_origin","origin":origin}),
        Some(Resource::BrowserDownloadReviewDigest(digest)) if crate::features::valid_lower_hex_digest(digest) =>
            json!({"kind":"browser_download","review_digest":digest}),
        Some(Resource::UserInteraction(true)) => json!({"kind":"user_interaction"}),
        _ => {
            return Err(CoreError::CapabilityRejected(
                "Missing typed resource".into(),
            ));
        }
    };
    Ok(
        json!({"id":grant.grant_id,"task_id":grant.run_id,"action_id":grant.action_id,"action_digest":grant.action_digest,
        "policy_version":grant.policy_version,"worker_session":grant.worker_session,"domain":grant.domain,
        "expires_at":chrono::DateTime::from_timestamp_millis(grant.expires_at_unix_ms).ok_or_else(||CoreError::CapabilityRejected("Invalid expiry".into()))?.to_rfc3339(),
        "operations":grant.operations,"resource":resource,"remaining_uses":0,"revoked":false}),
    )
}

#[cfg(test)]
mod v2_tests {
    use super::*;
    fn proposal() -> ActionProposal {
        ActionProposal {
            id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            action: Action::ReadFile {
                path: "/work/a".into(),
                max_bytes: 128,
            },
            expected_outcome: crate::domain::ExpectedOutcome::UserAnswered,
            target_resource: "/work/a".into(),
            provenance: crate::domain::Provenance::model(vec![]),
            metadata: std::collections::BTreeMap::from([(
                "file_precondition".into(),
                "null".into(),
            )]),
        }
    }

    #[test]
    fn application_close_is_not_authorized_without_a_prepared_process() {
        let action = Action::CloseApplication {
            application: "com.example.browser".into(),
        };
        assert!(matches!(
            requirements(&action, &std::collections::BTreeMap::new()),
            Err(CoreError::CapabilityRejected(_))
        ));
        let target = crate::preparation::tests::target();
        let action = Action::CloseApplication { application:target.identifier.clone() };
        let anchor = crate::application_target::ApplicationCloseAnchor {
            binding_id:Uuid::new_v4(),process_id:256,
            expires_at_unix_ms:chrono::Utc::now().timestamp_millis()+60_000,
        };
        let mut metadata = std::collections::BTreeMap::from([
            ("application_target".into(),serde_json::to_string(&target).unwrap()),
            ("application_close_anchor".into(),serde_json::to_string(&anchor).unwrap()),
        ]);
        assert!(requirements(&action,&metadata).is_ok());
        for bad in [
            crate::application_target::ApplicationCloseAnchor { process_id:0,..anchor.clone() },
            crate::application_target::ApplicationCloseAnchor { binding_id:Uuid::nil(),..anchor.clone() },
            crate::application_target::ApplicationCloseAnchor { expires_at_unix_ms:0,..anchor.clone() },
            crate::application_target::ApplicationCloseAnchor { expires_at_unix_ms:i64::MAX,..anchor.clone() },
        ] {
            metadata.insert("application_close_anchor".into(),serde_json::to_string(&bad).unwrap());
            assert!(requirements(&action,&metadata).is_err());
        }
    }

    #[tokio::test]
    async fn production_grant_issue_revalidates_the_prepared_action_contract() {
        let broker = CapabilityBroker::default();
        let proposal = proposal();
        let prepared = PreparedAction::new(&proposal, BTreeSet::new()).unwrap();
        let grant = broker
            .issue(&prepared, ExecutionDomain::Native)
            .await
            .expect("exact prepared action grant");
        assert_eq!(grant.action_digest, prepared.action_digest);

        let mut forged = prepared.clone();
        forged.effects.clear();
        assert!(matches!(
            broker.issue(&forged, ExecutionDomain::Native).await,
            Err(CoreError::CapabilityRejected(_))
        ));

        let mut wrong_target = prepared;
        wrong_target.target = crate::contracts::PreparedTarget::User;
        assert!(matches!(
            broker.issue(&wrong_target, ExecutionDomain::Native).await,
            Err(CoreError::CapabilityRejected(_))
        ));
    }

    #[tokio::test]
    async fn interrupt_hold_prevents_grant_consumption_until_resume_and_stop_wins() {
        let registry = crate::runtime::RunRegistry::default();
        let broker = CapabilityBroker::with_runtime(registry.clone());
        let p = proposal();
        let _lease = registry.begin(p.task_id).unwrap();
        let grant = broker
            .issue_unprepared_for_test(&p, ExecutionDomain::Native)
            .await
            .unwrap();
        registry.hold(p.task_id, true);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(5),
                broker.consume(grant.id, p.task_id, p.id, ExecutionDomain::Native)
            )
            .await
            .is_err()
        );
        registry.hold(p.task_id, false);
        broker
            .consume(grant.id, p.task_id, p.id, ExecutionDomain::Native)
            .await
            .unwrap();
        let second = broker
            .issue_unprepared_for_test(&p, ExecutionDomain::Native)
            .await
            .unwrap();
        registry.hold(p.task_id, true);
        registry.stop(p.task_id);
        assert!(matches!(
            broker
                .consume(second.id, p.task_id, p.id, ExecutionDomain::Native)
                .await,
            Err(CoreError::Cancelled)
        ));
    }
    #[tokio::test]
    async fn capabilities_are_single_use_worker_bound_and_revoked_with_the_run() {
        let broker = CapabilityBroker::default();
        let p = proposal();
        let grant = broker
            .issue_unprepared_for_test(&p, ExecutionDomain::Native)
            .await
            .unwrap();
        broker.bind_worker(grant.id, "one".into()).await.unwrap();
        assert!(broker.bind_worker(grant.id, "two".into()).await.is_err());
        assert!(
            broker
                .consume(grant.id, p.task_id, Uuid::new_v4(), ExecutionDomain::Native)
                .await
                .is_err()
        );
        assert!(
            broker
                .consume(grant.id, p.task_id, p.id, ExecutionDomain::Browser)
                .await
                .is_err()
        );
        let used = broker
            .consume(grant.id, p.task_id, p.id, ExecutionDomain::Native)
            .await
            .unwrap();
        assert_eq!(used.remaining_uses, 0);
        assert_eq!(used.worker_session.as_deref(), Some("one"));
        assert!(
            broker
                .consume(grant.id, p.task_id, p.id, ExecutionDomain::Native)
                .await
                .is_err()
        );
        broker.revoke_task(p.task_id).await;
        assert!(
            broker
                .issue_unprepared_for_test(&p, ExecutionDomain::Native)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn revoking_one_action_grant_preserves_other_actions_in_the_same_task() {
        let broker = CapabilityBroker::default();
        let first = proposal();
        let mut second = first.clone();
        second.id = Uuid::new_v4();
        let first_grant = broker
            .issue_unprepared_for_test(&first, ExecutionDomain::Native)
            .await
            .unwrap();
        let second_grant = broker
            .issue_unprepared_for_test(&second, ExecutionDomain::Native)
            .await
            .unwrap();

        broker.revoke_action(first.task_id, first.id).await;

        assert!(matches!(
            broker
                .consume(
                    first_grant.id,
                    first.task_id,
                    first.id,
                    ExecutionDomain::Native
                )
                .await,
            Err(CoreError::CapabilityRejected(_))
        ));
        assert!(
            broker
                .consume(
                    second_grant.id,
                    second.task_id,
                    second.id,
                    ExecutionDomain::Native
                )
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn revoking_one_duplicate_grant_preserves_the_original_action_grant() {
        let broker = CapabilityBroker::default();
        let p = proposal();
        let original = broker
            .issue_unprepared_for_test(&p, ExecutionDomain::Native)
            .await
            .unwrap();
        let duplicate = broker
            .issue_unprepared_for_test(&p, ExecutionDomain::Native)
            .await
            .unwrap();

        broker.revoke_grant(duplicate.id).await;

        assert!(matches!(
            broker
                .consume(duplicate.id, p.task_id, p.id, ExecutionDomain::Native)
                .await,
            Err(CoreError::CapabilityRejected(_))
        ));
        assert!(
            broker
                .consume(original.id, p.task_id, p.id, ExecutionDomain::Native)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn retiring_one_step_invalidates_its_grants_without_revoking_unchanged_steps() {
        let registry = crate::runtime::RunRegistry::default();
        let broker = CapabilityBroker::with_runtime(registry.clone());
        let retired = proposal();
        let mut kept = retired.clone();
        kept.id = Uuid::new_v4();
        let _lease = registry.begin(retired.task_id).unwrap();
        let first = broker
            .issue_unprepared_for_test(&retired, ExecutionDomain::Native)
            .await
            .unwrap();
        let second = broker
            .issue_unprepared_for_test(&kept, ExecutionDomain::Native)
            .await
            .unwrap();
        registry.hold(retired.task_id, true);
        registry.retire_actions(retired.task_id, &BTreeSet::from([retired.id]));
        registry.hold(retired.task_id, false);
        assert!(matches!(
            broker
                .consume(
                    first.id,
                    retired.task_id,
                    retired.id,
                    ExecutionDomain::Native
                )
                .await,
            Err(CoreError::Cancelled)
        ));
        assert!(matches!(
            broker.bind_worker(first.id, "late-worker".into()).await,
            Err(CoreError::Cancelled)
        ));
        assert!(matches!(
            broker
                .issue_unprepared_for_test(&retired, ExecutionDomain::Native)
                .await,
            Err(CoreError::Cancelled)
        ));
        broker
            .consume(second.id, kept.task_id, kept.id, ExecutionDomain::Native)
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn stopped_and_completed_generations_cannot_reuse_unused_grants() {
        let registry = crate::runtime::RunRegistry::default();
        let broker = CapabilityBroker::with_runtime(registry.clone());
        let p = proposal();
        let lease = registry.begin(p.task_id).unwrap();
        let old = broker
            .issue_unprepared_for_test(&p, ExecutionDomain::Native)
            .await
            .unwrap();

        // No asynchronous capability revocation has run. The root signal alone
        // must prevent a grant from being bound, consumed or reissued.
        registry.stop(p.task_id);
        assert!(matches!(
            broker
                .consume(old.id, p.task_id, p.id, ExecutionDomain::Native)
                .await,
            Err(CoreError::Cancelled)
        ));
        assert!(matches!(
            broker.bind_worker(old.id, "stopped-worker".into()).await,
            Err(CoreError::Cancelled)
        ));
        assert!(matches!(
            broker
                .issue_unprepared_for_test(&p, ExecutionDomain::Native)
                .await,
            Err(CoreError::Cancelled)
        ));
        assert!(matches!(
            broker.reopen_run(p.task_id).await,
            Err(CoreError::Cancelled)
        ));
        registry.persisted_stop(p.task_id);
        drop(lease);

        // Reusing a task identity for recovery cannot revive an earlier grant.
        let next = registry.begin(p.task_id).unwrap();
        broker.reopen_run(p.task_id).await.unwrap();
        assert!(matches!(
            broker
                .consume(old.id, p.task_id, p.id, ExecutionDomain::Native)
                .await,
            Err(CoreError::Cancelled)
        ));
        let fresh = broker
            .issue_unprepared_for_test(&p, ExecutionDomain::Native)
            .await
            .unwrap();
        broker
            .consume(fresh.id, p.task_id, p.id, ExecutionDomain::Native)
            .await
            .unwrap();
        assert!(
            broker
                .consume(fresh.id, p.task_id, p.id, ExecutionDomain::Native)
                .await
                .is_err()
        );
        let unused = broker
            .issue_unprepared_for_test(&p, ExecutionDomain::Native)
            .await
            .unwrap();
        drop(next);
        assert!(!registry.is_active(p.task_id));
        assert!(
            !registry.is_stopped(p.task_id),
            "Normal completion needs no Stop tombstone"
        );
        assert!(matches!(
            broker
                .consume(unused.id, p.task_id, p.id, ExecutionDomain::Native)
                .await,
            Err(CoreError::Cancelled)
        ));
    }
    #[tokio::test]
    async fn every_cancel_issue_interleaving_leaves_no_live_authority() {
        for _ in 0..128 {
            let broker = CapabilityBroker::default();
            let p = proposal();
            let (grant, _) = tokio::join!(
                broker.issue_unprepared_for_test(&p, ExecutionDomain::Native),
                broker.revoke_task(p.task_id)
            );
            if let Ok(grant) = grant {
                assert!(
                    broker
                        .consume(grant.id, p.task_id, p.id, ExecutionDomain::Native)
                        .await
                        .is_err()
                );
            }
            assert!(
                broker
                    .issue_unprepared_for_test(&p, ExecutionDomain::Native)
                    .await
                    .is_err()
            );
        }
    }
    #[test]
    fn approval_digest_changes_with_payload_target_and_browser_identity() {
        let p = proposal();
        let original = crate::policy::approval_digest(&p).unwrap();
        let mut changed = p.clone();
        changed.action = Action::ReadFile {
            path: "/work/b".into(),
            max_bytes: 128,
        };
        assert_ne!(original, crate::policy::approval_digest(&changed).unwrap());
        let mut changed = p;
        changed
            .metadata
            .insert("browser_target".into(), "new-document".into());
        assert_ne!(original, crate::policy::approval_digest(&changed).unwrap());
    }

    #[tokio::test]
    async fn browser_field_grant_uses_the_prepared_paired_origin() {
        let target = crate::browser_target::BrowserTarget {
            tab_id: 7,
            window_id: 4,
            frame_id: 0,
            document_id: "document-1".into(),
            navigation_generation: 1,
            origin: "https://example.com".into(),
            url: "https://example.com/form".into(),
        };
        let mut proposal = proposal();
        proposal.action = Action::FillBrowserField {
            selector: crate::domain::ElementSelector {
                role: Some("textbox".into()),
                label: Some("Message".into()),
                automation_id: None,
                browser_selector: None,
            },
            text: "Hello".into(),
        };
        proposal.target_resource = target.origin.clone();
        proposal.metadata.insert(
            "browser_target".into(),
            serde_json::to_string(&target).unwrap(),
        );
        let prepared = PreparedAction::new(&proposal, BTreeSet::new()).unwrap();
        let grant = CapabilityBroker::default()
            .issue(&prepared, ExecutionDomain::Browser)
            .await
            .unwrap();
        assert_eq!(
            grant.resource,
            CapabilityResource::BrowserOrigin {
                origin: "https://example.com".into()
            }
        );
        assert_eq!(
            grant.operations,
            BTreeSet::from([
                CapabilityOperation::Observe,
                CapabilityOperation::Control,
                CapabilityOperation::Network,
            ])
        );

        proposal.action = Action::SelectBrowserOption {
            selector: crate::domain::ElementSelector {
                role: Some("combobox".into()),
                label: Some("Country".into()),
                automation_id: None,
                browser_selector: None,
            },
            option_label: "United States".into(),
        };
        let prepared = PreparedAction::new(&proposal, BTreeSet::new()).unwrap();
        let select_grant = CapabilityBroker::default()
            .issue(&prepared, ExecutionDomain::Browser)
            .await
            .unwrap();
        assert_eq!(
            select_grant.resource,
            CapabilityResource::BrowserOrigin {
                origin: "https://example.com".into()
            }
        );
        assert_eq!(select_grant.operations, grant.operations);

        proposal.action = Action::FollowBrowserLink {
            selector: crate::domain::ElementSelector {
                role: Some("link".into()),
                label: Some("Application deadline".into()),
                automation_id: None,
                browser_selector: None,
            },
        };
        proposal.metadata.insert(
            "browser_link_url".into(),
            "https://example.com/deadlines".into(),
        );
        let prepared = PreparedAction::new(&proposal, BTreeSet::new()).unwrap();
        let link_grant = CapabilityBroker::default()
            .issue(&prepared, ExecutionDomain::Browser)
            .await
            .unwrap();
        assert_eq!(
            link_grant.resource,
            CapabilityResource::BrowserOrigin {
                origin: "https://example.com".into()
            }
        );
        assert_eq!(link_grant.operations, grant.operations);
    }
}
