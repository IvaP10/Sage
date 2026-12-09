//! Broker-owned v2 contracts. Models may propose actions, never these grants.
use std::{collections::BTreeSet, path::PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{Action, Provenance};
use crate::{CoreError, CoreResult};

pub const POLICY_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Read,
    Create,
    Modify,
    Delete,
    ExternalCommitment,
    ControlApplication,
    ExecuteCode,
    ReleaseData,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceScope {
    pub root: PathBuf,
    pub effects: BTreeSet<Effect>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunContract {
    pub run_id: Uuid,
    pub principal: String,
    pub resources: Vec<ResourceScope>,
    /// Exact provider destinations explicitly approved by the user for this run.
    pub data_destinations: BTreeSet<String>,
    pub expires_at: DateTime<Utc>,
    pub max_steps: u32,
    pub max_repairs: u32,
    pub policy_version: u32,
}

impl RunContract {
    pub fn local(run_id: Uuid) -> Self {
        Self {
            run_id,
            principal: "local-user".into(),
            resources: Vec::new(),
            data_destinations: BTreeSet::new(),
            expires_at: Utc::now() + Duration::hours(2),
            max_steps: 32,
            max_repairs: 0,
            policy_version: POLICY_VERSION,
        }
    }

    pub fn validate(&self, run_id: Uuid) -> CoreResult<()> {
        if self.run_id != run_id
            || self.expires_at <= Utc::now()
            || self.policy_version != POLICY_VERSION
            || self.max_steps == 0
            || self.max_steps > 32
            || self.max_repairs > 2
            || self.resources.len() > 32
            || self.resources.iter().any(|scope| {
                crate::resources::validate_file_path(&scope.root).is_err()
                    || scope.effects.is_empty()
                    || scope
                        .effects
                        .iter()
                        .any(|effect| !matches!(effect, Effect::Read | Effect::Create))
            })
        {
            return Err(CoreError::PermissionRequired(
                "Task scope expired or is invalid; authorize a new scope.".into(),
            ));
        }
        Ok(())
    }

    /// Only reads and non-overwriting creation can inherit a folder grant.
    /// Destruction and external effects always require a prepared-action approval.
    pub fn covers(&self, action: &Action) -> bool {
        if self.validate(self.run_id).is_err() {
            return false;
        }
        if let Action::CompareFiles { first, second } = action {
            if crate::resources::validate_file_path(first).is_err()
                || crate::resources::validate_file_path(second).is_err()
            {
                return false;
            }
            let covered = |path: &PathBuf| {
                self.resources.iter().any(|scope| {
                    scope.effects.contains(&Effect::Read) && path.starts_with(&scope.root)
                })
            };
            return covered(first) && covered(second);
        }
        if let Action::SearchFiles { root, .. } = action {
            if crate::resources::validate_file_path(root).is_err() {
                return false;
            }
            return self.resources.iter().any(|scope| {
                scope.effects.contains(&Effect::Read) && root.starts_with(&scope.root)
            });
        }
        let (path, effect) = match action {
            Action::ReadFile { path, .. } | Action::ReadImageText { path } | Action::ListDirectory { path, .. } => {
                (path, Effect::Read)
            }
            Action::WriteFile {
                path,
                overwrite: false,
                ..
            }
            | Action::CreateFolder { path } => (path, Effect::Create),
            _ => return false,
        };
        if crate::resources::validate_file_path(path).is_err() {
            return false;
        }
        self.resources
            .iter()
            .any(|scope| path.starts_with(&scope.root) && scope.effects.contains(&effect))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sensitivity {
    Public,
    Private,
    Restricted,
    Secret,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataLabel {
    pub sensitivity: Sensitivity,
    pub scope_id: Uuid,
    pub source_ids: BTreeSet<String>,
}

impl DataLabel {
    pub fn private(scope_id: Uuid, source: String) -> Self {
        Self {
            sensitivity: Sensitivity::Private,
            scope_id,
            source_ids: BTreeSet::from([source]),
        }
    }
    pub fn derive(&self, other: &Self) -> CoreResult<Self> {
        if self.scope_id != other.scope_id {
            return Err(CoreError::PolicyDenied(
                "Cross-scope context combination requires explicit permission.".into(),
            ));
        }
        Ok(Self {
            sensitivity: self.sensitivity.max(other.sensitivity),
            scope_id: self.scope_id,
            source_ids: self.source_ids.union(&other.source_ids).cloned().collect(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextItem {
    pub id: Uuid,
    pub label: DataLabel,
    pub provenance: Provenance,
    pub observed_at: DateTime<Utc>,
    pub content_ref: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileIdentity {
    pub key: String,
    pub size: u64,
    pub modified: String,
    pub directory: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PreparedTarget {
    CompanionShare { review: crate::companion_devices::CompanionShareReview },
    AirDropShare { review_digest: String },
    LocalItemOpen { review: Box<crate::local_item_open::Review> },
    DocumentImage { review: Box<crate::document_image::Review> },
    BrowserDownload { review: Box<crate::browser_download::Review> },
    PdfNavigation { review: Box<crate::pdf_navigation::Review> },
    ImagePdf { review: Box<crate::pdf_assembly::Review> },
    PdfMerge { review: Box<crate::pdf_assembly::Review> },
    PdfTables { review: Box<crate::pdf_tables::Review> },
    DocumentReview { review: Box<crate::document_review::Review> },
    EditorWatch { review: Box<crate::editor_watch::Review> },
    FolderOrganization { root: PathBuf },
    SageState {
        key: String,
    },
    SystemAudio {
        anchor: crate::system_audio::AudioAnchor,
    },
    File {
        path: PathBuf,
        before: Option<FileIdentity>,
    },
    FilePair {
        source: PathBuf,
        destination: PathBuf,
        source_before: FileIdentity,
        destination_before: Option<FileIdentity>,
        source_parent_identity: String,
        destination_parent_identity: String,
        content_sha256: String,
        destination_sha256: Option<String>,
    },
    Browser {
        document: crate::browser_target::BrowserTarget,
    },
    Application {
        identity: crate::application_target::ApplicationTarget,
    },
    Network {
        url: String,
    },
    PublicResearch {
        target: crate::public_research::Target,
    },
    User,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionIntent {
    pub schema_version: u32,
    pub tool_version: u32,
    pub proposal: crate::domain::ActionProposal,
    pub input_refs: BTreeSet<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedAction {
    pub intent: ActionIntent,
    pub action_digest: String,
    pub policy_version: u32,
    pub target: PreparedTarget,
    pub effects: BTreeSet<Effect>,
    pub preview: String,
    pub prepared_at: DateTime<Utc>,
}

impl PreparedAction {
    pub fn new(
        proposal: &crate::domain::ActionProposal,
        input_refs: BTreeSet<Uuid>,
    ) -> CoreResult<Self> {
        crate::plan_bindings::validate_materialized(proposal)?;
        crate::features::validate_enabled(&proposal.action)?;
        let file = |path: &PathBuf| -> CoreResult<PreparedTarget> {
            let before = proposal.metadata.get("file_precondition").ok_or_else(|| {
                CoreError::CapabilityRejected("File preparation identity is missing".into())
            })?;
            Ok(PreparedTarget::File {
                path: path.clone(),
                before: serde_json::from_str(before)?,
            })
        };
        let (target, effects) = match &proposal.action {
            Action::ShareWithDevice { .. } if crate::airdrop::prepared(proposal) => (
                PreparedTarget::AirDropShare { review_digest: crate::airdrop::prepare_digest(&proposal.metadata)? },
                BTreeSet::from([Effect::Read, Effect::ReleaseData]),
            ),
            Action::ShareWithCompanion { .. } | Action::ShareWithDevice { .. } => (
                PreparedTarget::CompanionShare { review: crate::companion_share::review(proposal)? },
                BTreeSet::from([Effect::Read, Effect::ReleaseData]),
            ),
            Action::OpenConversation { .. } => {
                crate::conversation_navigation::anchor(proposal)?;
                (PreparedTarget::SageState {key:"conversation_view".into()}, BTreeSet::from([Effect::ControlApplication]))
            }
            Action::SearchMemories { .. } | Action::RememberMemory { .. } | Action::UpdateMemory { .. } | Action::ForgetMemory { .. } => {
                crate::memory_control::check_prepared(proposal)?;
                (PreparedTarget::SageState { key: crate::memory_control::RESOURCE_KEY.into() },
                    if crate::memory_control::is_read(&proposal.action) { BTreeSet::from([Effect::Read]) }
                    else { BTreeSet::from([Effect::Read, Effect::Modify]) })
            }
            Action::InspectDevicePreferences {} | Action::SaveDevicePreference { .. } | Action::ForgetDevicePreference { .. } => {
                if !crate::device_control::is_read(&proposal.action) { crate::device_control::expected(proposal)?; }
                (PreparedTarget::SageState { key: crate::device_control::RESOURCE_KEY.into() },
                    if crate::device_control::is_read(&proposal.action) { BTreeSet::from([Effect::Read]) }
                    else { BTreeSet::from([Effect::Read, Effect::Modify]) })
            }
            Action::CreateSchedule { .. } => {
                crate::schedule_control::from_proposal(proposal)?;
                (PreparedTarget::SageState {key:"schedules".into()},BTreeSet::from([Effect::Read,Effect::Create]))
            }
            Action::OrganizeFolder { organization } => {
                crate::folder_organization::review_digest(proposal)?;
                (PreparedTarget::FolderOrganization { root: organization.root.clone() }, BTreeSet::from([Effect::Read]))
            }
            Action::InspectModelConnections {} | Action::SelectModelConnection { .. } => {
                if matches!(proposal.action, Action::SelectModelConnection { .. }) {
                    crate::model_control::expected(proposal)?;
                }
                (
                    PreparedTarget::SageState {
                        key: "models".into(),
                    },
                    if matches!(proposal.action, Action::SelectModelConnection { .. }) {
                        BTreeSet::from([Effect::Read, Effect::Modify])
                    } else {
                        BTreeSet::from([Effect::Read])
                    },
                )
            }
            Action::SearchConversations { .. } | Action::UpdateConversation { .. } => {
                if matches!(proposal.action, Action::UpdateConversation { .. }) {
                    crate::conversation_control::before(proposal)?;
                }
                (
                    PreparedTarget::SageState {
                        key: crate::conversation_control::resource_key(&proposal.action)?,
                    },
                    if matches!(proposal.action, Action::UpdateConversation { .. }) {
                        BTreeSet::from([Effect::Read, Effect::Modify])
                    } else {
                        BTreeSet::from([Effect::Read])
                    },
                )
            }
            Action::ControlApplicationWindow { .. } => {
                crate::application_window::WindowAnchor::from_proposal(proposal)?;
                (
                    PreparedTarget::Application {
                        identity: crate::application_target::ApplicationTarget::from_proposal(
                            proposal,
                        )?,
                    },
                    BTreeSet::from([Effect::Read, Effect::ControlApplication]),
                )
            }
            Action::ChangeSetting { .. } => (
                PreparedTarget::SystemAudio {
                    anchor: crate::system_audio::AudioAnchor::from_proposal(proposal)?,
                },
                BTreeSet::from([Effect::Read, Effect::Modify]),
            ),
            Action::ReadFile { path, .. } | Action::ReadImageText { path } | Action::ListDirectory { path, .. } => {
                (file(path)?, BTreeSet::from([Effect::Read]))
            }
            Action::SearchFiles { root, .. } => {
                let target = file(root)?;
                if !matches!(
                    &target,
                    PreparedTarget::File {
                        before: Some(identity),
                        ..
                    } if identity.directory
                ) {
                    return Err(CoreError::CapabilityRejected(
                        "Search preparation requires an existing directory identity".into(),
                    ));
                }
                (target, BTreeSet::from([Effect::Read]))
            }
            Action::WriteFile {
                path, overwrite, ..
            } => (
                file(path)?,
                BTreeSet::from([if *overwrite {
                    Effect::Modify
                } else {
                    Effect::Create
                }]),
            ),
            Action::CreateFolder { path } => (file(path)?, BTreeSet::from([Effect::Create])),
            Action::DeleteFile { path } => {
                let target = file(path)?;
                let PreparedTarget::File {
                    before: Some(before),
                    ..
                } = &target
                else {
                    return Err(CoreError::CapabilityRejected(
                        "Delete preparation requires an existing regular file".into(),
                    ));
                };
                if before.directory
                    || !proposal
                        .metadata
                        .get("file_sha256")
                        .is_some_and(|digest| crate::features::valid_lower_hex_digest(digest))
                    || !proposal
                        .metadata
                        .get("file_parent_identity")
                        .is_some_and(|identity| !identity.is_empty())
                {
                    return Err(CoreError::CapabilityRejected(
                        "Delete preparation identity or content fingerprint is invalid".into(),
                    ));
                }
                (target, BTreeSet::from([Effect::Delete]))
            }
            Action::CopyFile {
                source,
                destination,
            } => {
                let source_before: Option<FileIdentity> = serde_json::from_str(
                    proposal
                        .metadata
                        .get("file_source_precondition")
                        .ok_or_else(|| {
                            CoreError::CapabilityRejected(
                                "Copy source preparation identity is missing".into(),
                            )
                        })?,
                )?;
                let source_before = source_before
                    .filter(|identity| !identity.directory)
                    .ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Copy source must be an existing regular file".into(),
                        )
                    })?;
                let destination_before: Option<FileIdentity> = serde_json::from_str(
                    proposal.metadata.get("file_precondition").ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Copy destination preparation identity is missing".into(),
                        )
                    })?,
                )?;
                let content_sha256 = proposal
                    .metadata
                    .get("file_sha256")
                    .filter(|digest| crate::features::valid_lower_hex_digest(digest))
                    .ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Copy source content fingerprint is missing".into(),
                        )
                    })?
                    .clone();
                let source_parent_identity = proposal
                    .metadata
                    .get("file_source_parent_identity")
                    .filter(|identity| !identity.is_empty())
                    .ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Copy source parent identity is missing".into(),
                        )
                    })?
                    .clone();
                let destination_parent_identity = proposal
                    .metadata
                    .get("file_parent_identity")
                    .filter(|identity| !identity.is_empty())
                    .ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Copy destination parent identity is missing".into(),
                        )
                    })?
                    .clone();
                if destination_before.is_some() {
                    return Err(CoreError::CapabilityRejected(
                        "Copy destination must remain absent during preparation".into(),
                    ));
                }
                (
                    PreparedTarget::FilePair {
                        source: source.clone(),
                        destination: destination.clone(),
                        source_before,
                        destination_before,
                        source_parent_identity,
                        destination_parent_identity,
                        content_sha256,
                        destination_sha256: None,
                    },
                    BTreeSet::from([Effect::Read, Effect::Create]),
                )
            }
            Action::MoveFile {
                source,
                destination,
            } => {
                let source_before: Option<FileIdentity> = serde_json::from_str(
                    proposal
                        .metadata
                        .get("file_source_precondition")
                        .ok_or_else(|| {
                            CoreError::CapabilityRejected(
                                "Move source preparation identity is missing".into(),
                            )
                        })?,
                )?;
                let source_before = source_before
                    .filter(|identity| !identity.directory)
                    .ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Move source must be an existing regular file".into(),
                        )
                    })?;
                let destination_before: Option<FileIdentity> = serde_json::from_str(
                    proposal.metadata.get("file_precondition").ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Move destination preparation identity is missing".into(),
                        )
                    })?,
                )?;
                let content_sha256 = proposal
                    .metadata
                    .get("file_sha256")
                    .filter(|digest| crate::features::valid_lower_hex_digest(digest))
                    .ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Move source content fingerprint is missing".into(),
                        )
                    })?
                    .clone();
                let source_parent_identity = proposal
                    .metadata
                    .get("file_source_parent_identity")
                    .filter(|identity| !identity.is_empty())
                    .ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Move source parent identity is missing".into(),
                        )
                    })?
                    .clone();
                let destination_parent_identity = proposal
                    .metadata
                    .get("file_parent_identity")
                    .filter(|identity| !identity.is_empty())
                    .ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Move destination parent identity is missing".into(),
                        )
                    })?
                    .clone();
                if destination_before.is_some() {
                    return Err(CoreError::CapabilityRejected(
                        "Move destination must remain absent during preparation".into(),
                    ));
                }
                (
                    PreparedTarget::FilePair {
                        source: source.clone(),
                        destination: destination.clone(),
                        source_before,
                        destination_before,
                        source_parent_identity,
                        destination_parent_identity,
                        content_sha256,
                        destination_sha256: None,
                    },
                    BTreeSet::from([Effect::Read, Effect::Delete, Effect::Create]),
                )
            }
            Action::CompareFiles { first, second } => {
                let first_before: Option<FileIdentity> = serde_json::from_str(
                    proposal
                        .metadata
                        .get("file_source_precondition")
                        .ok_or_else(|| {
                            CoreError::CapabilityRejected(
                                "First comparison file identity is missing".into(),
                            )
                        })?,
                )?;
                let first_before = first_before
                    .filter(|identity| !identity.directory)
                    .ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "First comparison target must be a regular file".into(),
                        )
                    })?;
                let second_before: Option<FileIdentity> = serde_json::from_str(
                    proposal.metadata.get("file_precondition").ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Second comparison file identity is missing".into(),
                        )
                    })?,
                )?;
                let second_before = second_before
                    .filter(|identity| !identity.directory)
                    .ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Second comparison target must be a regular file".into(),
                        )
                    })?;
                let first_sha256 = proposal
                    .metadata
                    .get("file_sha256")
                    .filter(|digest| crate::features::valid_lower_hex_digest(digest))
                    .ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "First comparison fingerprint is missing".into(),
                        )
                    })?
                    .clone();
                let second_sha256 = proposal
                    .metadata
                    .get("file_second_sha256")
                    .filter(|digest| crate::features::valid_lower_hex_digest(digest))
                    .ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Second comparison fingerprint is missing".into(),
                        )
                    })?
                    .clone();
                let first_parent_identity = proposal
                    .metadata
                    .get("file_source_parent_identity")
                    .filter(|identity| !identity.is_empty())
                    .ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "First comparison parent identity is missing".into(),
                        )
                    })?
                    .clone();
                let second_parent_identity = proposal
                    .metadata
                    .get("file_parent_identity")
                    .filter(|identity| !identity.is_empty())
                    .ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Second comparison parent identity is missing".into(),
                        )
                    })?
                    .clone();
                (
                    PreparedTarget::FilePair {
                        source: first.clone(),
                        destination: second.clone(),
                        source_before: first_before,
                        destination_before: Some(second_before),
                        source_parent_identity: first_parent_identity,
                        destination_parent_identity: second_parent_identity,
                        content_sha256: first_sha256,
                        destination_sha256: Some(second_sha256),
                    },
                    BTreeSet::from([Effect::Read]),
                )
            }
            Action::FetchPublic { url, .. } => (
                PreparedTarget::Network { url: url.clone() },
                BTreeSet::from([Effect::Read, Effect::ReleaseData]),
            ),
            Action::ResearchPublic { .. } => (
                PreparedTarget::PublicResearch { target: crate::public_research::Target::from_action(&proposal.action)? },
                BTreeSet::from([Effect::Read, Effect::ReleaseData]),
            ),
            Action::InspectApplication { .. } => (
                PreparedTarget::Application {
                    identity: crate::application_target::ApplicationTarget::from_proposal(
                        proposal,
                    )?,
                },
                BTreeSet::from([Effect::Read]),
            ),
            Action::FindApplicationCapabilities { .. } => (
                PreparedTarget::SageState { key: crate::application_capabilities::RESOURCE.into() },
                BTreeSet::from([Effect::Read]),
            ),
            Action::SaveWorkSession { .. } => (
                PreparedTarget::SageState { key: crate::workspace_capture::RESOURCE_KEY.into() },
                BTreeSet::from([Effect::Read, Effect::Create]),
            ),
            Action::InspectFileActivity { .. } => (
                PreparedTarget::SageState { key: crate::file_activity::RESOURCE.into() },
                BTreeSet::from([Effect::Read]),
            ),
            Action::InspectStoredData {} => (
                PreparedTarget::SageState { key: crate::stored_data::RESOURCE.into() },
                BTreeSet::from([Effect::Read]),
            ),
            Action::DisableSageFeature { feature } => (
                PreparedTarget::SageState { key: match feature {
                    crate::sage_preferences::Feature::CloudModels => "models".into(),
                    crate::sage_preferences::Feature::WakeWordListening => "wake-word".into(),
                } },
                BTreeSet::from([Effect::Modify]),
            ),
            Action::OpenLocalItem { .. } => (
                PreparedTarget::LocalItemOpen { review: Box::new(crate::local_item_open::Review::from_proposal(proposal)?) },
                BTreeSet::from([Effect::ControlApplication, Effect::ReleaseData]),
            ),
            Action::InsertDocumentImage { .. } => (
                PreparedTarget::DocumentImage { review: Box::new(crate::document_image::Review::from_proposal(proposal)?) },
                BTreeSet::from([Effect::Read, Effect::ControlApplication, Effect::Modify, Effect::ReleaseData]),
            ),
            Action::SetEditorLineWrap { .. } => (
                PreparedTarget::Application { identity: crate::editor_line_wrap::Review::from_proposal(proposal)?.target },
                BTreeSet::from([Effect::ControlApplication, Effect::Modify]),
            ),
            Action::WatchBrowserDownload { .. } => (
                PreparedTarget::BrowserDownload { review: Box::new(crate::browser_download::Review::from_proposal(proposal)?) },
                BTreeSet::from([Effect::Read]),
            ),
            Action::ShowPdfMatch { .. } => (
                PreparedTarget::PdfNavigation { review: Box::new(crate::pdf_navigation::Review::from_proposal(proposal)?) },
                BTreeSet::from([Effect::Read, Effect::ControlApplication]),
            ),
            Action::ComposeImagePdf { .. } => (
                PreparedTarget::ImagePdf { review: Box::new(crate::pdf_assembly::Review::from_proposal(proposal)?) },
                BTreeSet::from([Effect::Read, Effect::Create]),
            ),
            Action::MergePdfDocuments { .. } => (
                PreparedTarget::PdfMerge { review: Box::new(crate::pdf_assembly::Review::from_proposal(proposal)?) },
                BTreeSet::from([Effect::Read, Effect::Create]),
            ),
            Action::ExportPdfTables { .. } => (
                PreparedTarget::PdfTables { review: Box::new(crate::pdf_tables::Review::from_proposal(proposal)?) },
                BTreeSet::from([Effect::Read, Effect::Create]),
            ),
            Action::ReviewDocumentCollection { .. } => (
                PreparedTarget::DocumentReview { review: Box::new(crate::document_review::Review::from_proposal(proposal)?) },
                BTreeSet::from([Effect::Read, Effect::Create]),
            ),
            Action::WatchEditor { .. } => (
                PreparedTarget::EditorWatch { review: Box::new(crate::editor_watch::Review::from_metadata(&proposal.metadata)?) },
                BTreeSet::from([Effect::Read]),
            ),
            Action::OpenApplication { .. }
            | Action::CloseApplication { .. }
            | Action::OpenUserFolder { .. } => (
                PreparedTarget::Application {
                    identity: crate::application_target::ApplicationTarget::from_proposal(
                        proposal,
                    )?,
                },
                BTreeSet::from([Effect::ControlApplication]),
            ),
            Action::OpenBrowserTab { url, .. } => {
                let origin = crate::browser_launch::resource_origin(url)?;
                if proposal.target_resource != origin {
                    return Err(CoreError::CapabilityRejected(
                        "Browser URL approval resource differs from its origin".into(),
                    ));
                }
                let effects = if crate::browser_launch::is_chrome_internal_page(url) {
                    BTreeSet::from([Effect::ControlApplication])
                } else {
                    BTreeSet::from([Effect::ReleaseData, Effect::ControlApplication])
                };
                (PreparedTarget::Network { url: url.clone() }, effects)
            }
            Action::SetApplicationControl { .. } => (
                PreparedTarget::Application {
                    identity: crate::application_target::ApplicationTarget::from_proposal(
                        proposal,
                    )?,
                },
                BTreeSet::from([Effect::ControlApplication]),
            ),
            Action::EditApplication { .. } => {
                crate::application_edit::EditingAnchor::from_proposal(proposal)?;
                (
                    PreparedTarget::Application {
                        identity: crate::application_target::ApplicationTarget::from_proposal(
                            proposal,
                        )?,
                    },
                    BTreeSet::from([
                        Effect::Read,
                        Effect::ControlApplication,
                        Effect::ExternalCommitment,
                    ]),
                )
            }
            Action::SetApplicationToggle { .. } => {
                crate::application_target::ApplicationToggleAnchor::from_proposal(proposal)?;
                let identity =
                    crate::application_target::ApplicationTarget::from_proposal(proposal)?;
                if proposal.target_resource != identity.identifier {
                    return Err(CoreError::CapabilityRejected(
                        "Native toggle resource changed".into(),
                    ));
                }
                (
                    PreparedTarget::Application { identity },
                    BTreeSet::from([Effect::ControlApplication, Effect::ExternalCommitment]),
                )
            }
            Action::ActivateApplicationControl { .. } => {
                crate::application_target::ApplicationActivationAnchor::from_proposal(proposal)?;
                let identity =
                    crate::application_target::ApplicationTarget::from_proposal(proposal)?;
                if proposal.target_resource != identity.identifier {
                    return Err(CoreError::CapabilityRejected(
                        "Native activation resource changed".into(),
                    ));
                }
                (
                    PreparedTarget::Application { identity },
                    BTreeSet::from([Effect::ControlApplication, Effect::ExternalCommitment]),
                )
            }
            Action::TypeText { .. } => (
                PreparedTarget::Application {
                    identity: crate::application_target::ApplicationTarget::from_proposal(
                        proposal,
                    )?,
                },
                BTreeSet::from([Effect::ControlApplication, Effect::ExternalCommitment]),
            ),
            Action::InspectBrowserPage {} | Action::InspectBrowserForm {} => {
                let document: crate::browser_target::BrowserTarget = serde_json::from_str(
                    proposal.metadata.get("browser_target").ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Browser inspection identity is missing".into(),
                        )
                    })?,
                )?;
                document.validate()?;
                if proposal.target_resource != document.origin {
                    return Err(CoreError::CapabilityRejected(
                        "Browser inspection differs from its prepared origin".into(),
                    ));
                }
                (
                    PreparedTarget::Browser { document },
                    BTreeSet::from([Effect::Read]),
                )
            }
            Action::BrowserTabControl { .. } | Action::FindBrowserText { .. } => {
                let document: crate::browser_target::BrowserTarget = serde_json::from_str(
                    proposal.metadata.get("browser_target").ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Browser preparation identity is missing".into(),
                        )
                    })?,
                )?;
                document.validate()?;
                if proposal.target_resource != document.origin {
                    return Err(CoreError::CapabilityRejected(
                        "Browser control resource differs from its prepared tab".into(),
                    ));
                }
                (
                    PreparedTarget::Browser { document },
                    if matches!(proposal.action, Action::FindBrowserText { .. }) {
                        BTreeSet::from([Effect::Read, Effect::ControlApplication])
                    } else {
                        BTreeSet::from([Effect::ControlApplication])
                    },
                )
            }
            Action::NavigateUrl { .. }
            | Action::SearchBrowserPage { .. }
            | Action::FollowBrowserLink { .. }
            | Action::ActivateBrowserControl { .. }
            | Action::SetBrowserControl { .. }
            | Action::FillBrowserField { .. }
            | Action::FillBrowserForm { .. }
            | Action::SelectBrowserOption { .. }
            | Action::ScrollBrowserPage { .. } => {
                let document: crate::browser_target::BrowserTarget = serde_json::from_str(
                    proposal.metadata.get("browser_target").ok_or_else(|| {
                        CoreError::CapabilityRejected(
                            "Browser preparation identity is missing".into(),
                        )
                    })?,
                )?;
                document.validate()?;
                if matches!(proposal.action, Action::ActivateBrowserControl { .. }) {
                    crate::browser_target::BrowserActivationAnchor::from_proposal(proposal)?;
                }
                if matches!(
                    &proposal.action,
                    Action::SetBrowserControl { .. }
                        | Action::SearchBrowserPage { .. }
                        | Action::FillBrowserField { .. }
                        | Action::FillBrowserForm { .. }
                        | Action::SelectBrowserOption { .. }
                        | Action::FollowBrowserLink { .. }
                        | Action::ActivateBrowserControl { .. }
                        | Action::ScrollBrowserPage { .. }
                ) && proposal.target_resource != document.origin
                {
                    return Err(CoreError::CapabilityRejected(
                        "Browser control resource differs from its prepared document".into(),
                    ));
                }
                (
                    PreparedTarget::Browser { document },
                    if matches!(
                        &proposal.action,
                        Action::NavigateUrl { .. }
                            | Action::FollowBrowserLink { .. }
                            | Action::SearchBrowserPage { .. }
                    ) {
                        BTreeSet::from([Effect::ExternalCommitment, Effect::ReleaseData])
                    } else {
                        BTreeSet::from([
                            Effect::ControlApplication,
                            Effect::ExternalCommitment,
                            Effect::ReleaseData,
                        ])
                    },
                )
            }
            Action::AskUser { .. } => (PreparedTarget::User, BTreeSet::new()),
            _ => {
                return Err(CoreError::ExecutorUnavailable(
                    "No prepared feature contract is installed".into(),
                ));
            }
        };
        Ok(Self {
            intent: ActionIntent {
                schema_version: 2,
                tool_version: 2,
                proposal: proposal.clone(),
                input_refs,
            },
            action_digest: crate::policy::approval_digest(proposal)?,
            policy_version: POLICY_VERSION,
            target,
            effects,
            preview: crate::policy::prepared_preview(proposal)?,
            prepared_at: Utc::now(),
        })
    }

    /// Rebuild every broker-owned authority field from the proposal before a
    /// grant may be issued. `prepared_at` is observation metadata and is not
    /// reused to authorize a new action.
    pub fn validate(&self) -> CoreResult<()> {
        let expected = Self::new(&self.intent.proposal, self.intent.input_refs.clone())?;
        if self.intent.schema_version != expected.intent.schema_version
            || self.intent.tool_version != expected.intent.tool_version
            || self.intent.input_refs != expected.intent.input_refs
            || self.action_digest != expected.action_digest
            || self.policy_version != expected.policy_version
            || serde_json::to_value(&self.target)? != serde_json::to_value(&expected.target)?
            || self.effects != expected.effects
            || self.preview != expected.preview
        {
            return Err(CoreError::CapabilityRejected(
                "Prepared action contract differs from its exact proposal".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Confirmed,
    Failed,
    Cancelled,
    Uncertain,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub action_id: Uuid,
    pub tool: String,
    pub verdict: Verdict,
    pub summary: String,
    pub output: serde_json::Value,
    pub label: DataLabel,
    pub observed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationRecord {
    pub run_id: Uuid,
    pub action_id: Uuid,
    pub target: String,
    pub action_digest: String,
    pub expected: crate::domain::ExpectedOutcome,
    pub observed_at: DateTime<Utc>,
    pub verdict: Verdict,
    pub evidence: Vec<crate::observation::Evidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub approval_id: Uuid,
    pub task_id: Uuid,
    pub action_id: Uuid,
    pub digest: String,
    pub explanation: String,
    pub resource: String,
    pub risk: crate::policy::RiskLevel,
    pub expires_at: DateTime<Utc>,
    pub reversible: bool,
    pub requires_native_authentication: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ActionProposal, ApplicationControlValue, Provenance};
    use std::collections::BTreeMap;

    #[test]
    fn scope_never_grants_overwrite_or_external_effects() {
        let root = PathBuf::from("/work");
        let mut contract = RunContract::local(Uuid::new_v4());
        contract.resources.push(ResourceScope {
            root: root.clone(),
            effects: BTreeSet::from([Effect::Read, Effect::Create]),
        });
        assert!(contract.covers(&Action::ReadFile {
            path: root.join("a"),
            max_bytes: 64
        }));
        assert!(!contract.covers(&Action::ReadFile {
            path: root.with_file_name("work-other").join("a"),
            max_bytes: 64
        }));
        assert!(!contract.covers(&Action::ReadFile {
            path: root.join("..").join("private/key"),
            max_bytes: 64
        }));
        assert!(!contract.covers(&Action::WriteFile {
            path: root.join("a"),
            content: "x".into(),
            overwrite: true
        }));
        contract.expires_at = Utc::now() - Duration::seconds(1);
        assert!(!contract.covers(&Action::ReadFile {
            path: root.join("a"),
            max_bytes: 64
        }));
    }
    #[test]
    fn derived_data_retains_restrictions() {
        let id = Uuid::new_v4();
        let a = DataLabel::private(id, "file".into());
        let mut b = DataLabel::private(id, "history".into());
        b.sensitivity = Sensitivity::Restricted;
        let derived = a.derive(&b).unwrap();
        assert_eq!(derived.sensitivity, Sensitivity::Restricted);
        assert_eq!(derived.source_ids.len(), 2);
        assert!(
            a.derive(&DataLabel::private(Uuid::new_v4(), "other".into()))
                .is_err()
        );
    }

    #[test]
    fn prepared_learned_control_binds_the_signed_application_target() {
        let task_id = Uuid::new_v4();
        let target = crate::application_target::ApplicationTarget {
            platform: "macos".into(),
            bundle_path: "/Applications/Example.app".into(),
            identifier: "com.example.Editor".into(),
            code_digest: crate::application_target::ApplicationTarget::code_set_digest(&[
                "ab".repeat(20)
            ]),
            code_digests: vec!["ab".repeat(20)],
            signer: "TEAM".into(),
        };
        let proposal = ActionProposal {
            id: Uuid::new_v4(),
            task_id,
            action: Action::SetApplicationControl {
                application: target.identifier.clone(),
                system_id: Uuid::new_v4(),
                system_fingerprint: "a".repeat(64),
                capability_id: "ui.control.slider.test".into(),
                control_id: "b".repeat(64),
                value: ApplicationControlValue::Number(0.5),
            },
            expected_outcome: crate::domain::ExpectedOutcome::ApplicationControlValue {
                target: target.clone(),
                control_id: "b".repeat(64),
                value: ApplicationControlValue::Number(0.5),
            },
            target_resource: target.identifier.clone(),
            provenance: Provenance::user(),
            metadata: BTreeMap::from([
                (
                    "application_target".into(),
                    serde_json::to_string(&target).unwrap(),
                ),
                ("capability_label".into(), "Set Volume".into()),
            ]),
        };

        let prepared = PreparedAction::new(&proposal, BTreeSet::new()).unwrap();
        assert_eq!(
            prepared.effects,
            BTreeSet::from([Effect::ControlApplication])
        );
        assert!(matches!(
            prepared.target,
            PreparedTarget::Application { identity } if identity == target
        ));
    }
}
